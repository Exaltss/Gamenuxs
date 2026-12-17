use rusqlite::{Connection, OpenFlags};
use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
};

const PACKAGED_CATALOG: &[u8] = include_bytes!("../assets/gamenuxs-catalog.sqlite");
const PACKAGED_CATALOG_VERSION: i64 = 6;

#[derive(Clone, Debug)]
pub struct Game {
    pub id: i64,
    pub name: String,
    pub size: String,
    pub magnet: String,
    pub platform: String,
    pub runtime: String,
    pub cover: String,
    pub cover_local: String,
    pub summary: String,
    pub seeders: i64,
    pub leechers: i64,
    pub date: String,
    pub category: String,
    pub url: String,
    pub tags: String,
    pub previews: Vec<String>,
}

impl Game {
    pub fn platform_label(&self) -> &'static str {
        match self.platform.to_ascii_lowercase().as_str() {
            "native" => "Linux Native",
            "wine" => "Wine / Proton",
            _ => "Linux",
        }
    }

    pub fn playable(&self) -> bool {
        matches!(
            self.platform.to_ascii_lowercase().as_str(),
            "native" | "wine"
        )
    }
}

pub fn configured_catalog_path() -> PathBuf {
    if let Some(path) = env::var_os("GAMENUXS_CATALOG_PATH") {
        return PathBuf::from(path);
    }

    data_dir().join("catalog.sqlite")
}

fn data_dir() -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("gamenuxs")
}

pub fn load_catalog() -> Result<Vec<Game>, String> {
    let path = configured_catalog_path();
    if env::var_os("GAMENUXS_CATALOG_PATH").is_none() {
        install_packaged_catalog(&path)?;
    }
    if !path.is_file() {
        return Err(format!(
            "Database katalog Gamenuxs tidak ditemukan: {}\n\nSimpan katalog SQLite Anda di lokasi tersebut atau atur GAMENUXS_CATALOG_PATH ke lokasi katalog.",
            path.display()
        ));
    }

    let conn = Connection::open(&path)
        .map_err(|e| format!("Tidak bisa membuka katalog SQLite Gamenuxs: {e}"))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| format!("Tidak bisa mengunci katalog SQLite Gamenuxs: {e}"))?;
    ensure_extension_columns(&conn)?;
    repair_polluted_tags_on_connection(&conn)?;
    backfill_summary_genres_on_connection(&conn)?;

    read_games(&conn)
}

fn read_games(conn: &Connection) -> Result<Vec<Game>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, COALESCE(size, ''), COALESCE(magnet, ''), \
                    COALESCE(pltfrm, ''), COALESCE(runtime, ''), COALESCE(cover, ''), \
                    COALESCE(cover_local, ''), COALESCE(summary, ''), \
                    COALESCE(seeders, 0), COALESCE(leechers, 0), COALESCE(date, ''), \
                    COALESCE(category, ''), COALESCE(url, ''), COALESCE(tags, ''), \
                    COALESCE(previews, '[]') \
             FROM games ORDER BY seeders DESC, name COLLATE NOCASE ASC",
        )
        .map_err(|e| format!("Skema tabel games tidak cocok dengan katalog Gamenuxs: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok(Game {
                id: row.get(0)?,
                name: row.get(1)?,
                size: row.get(2)?,
                magnet: row.get(3)?,
                platform: row.get(4)?,
                runtime: row.get(5)?,
                cover: row.get(6)?,
                cover_local: row.get(7)?,
                summary: row.get(8)?,
                seeders: row.get(9)?,
                leechers: row.get(10)?,
                date: row.get(11)?,
                category: row.get(12)?,
                url: row.get(13)?,
                tags: row.get(14)?,
                previews: row
                    .get::<_, String>(15)
                    .ok()
                    .and_then(|value| serde_json::from_str(&value).ok())
                    .unwrap_or_default(),
            })
        })
        .map_err(|e| format!("Gagal membaca katalog Gamenuxs: {e}"))?;

    rows.map(|row| row.map_err(|error| format!("Baris katalog tidak valid: {error}")))
        .collect()
}

fn ensure_extension_columns(conn: &Connection) -> Result<(), String> {
    let mut statement = conn
        .prepare("PRAGMA table_info(games)")
        .map_err(|error| format!("Tidak bisa memeriksa skema katalog: {error}"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| format!("Tidak bisa membaca skema katalog: {error}"))?
        .filter_map(Result::ok)
        .collect::<std::collections::HashSet<_>>();
    if !columns.contains("tags") {
        conn.execute(
            "ALTER TABLE games ADD COLUMN tags TEXT NOT NULL DEFAULT ''",
            [],
        )
        .map_err(|error| format!("Tidak bisa menambah kolom tag katalog: {error}"))?;
    }
    if !columns.contains("previews") {
        conn.execute(
            "ALTER TABLE games ADD COLUMN previews TEXT NOT NULL DEFAULT '[]'",
            [],
        )
        .map_err(|error| format!("Tidak bisa menambah kolom preview katalog: {error}"))?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS gamenuxs_image_cache (\
            source_url TEXT PRIMARY KEY,\
            local_path TEXT NOT NULL,\
            fetched_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP\
        )",
    )
    .map_err(|error| format!("Tidak bisa menyiapkan indeks gambar lokal: {error}"))?;
    Ok(())
}

pub fn backfill_summary_genres() -> Result<usize, String> {
    let connection = Connection::open(configured_catalog_path())
        .map_err(|error| format!("Tidak bisa membuka katalog untuk pemetaan tag: {error}"))?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| format!("Tidak bisa mengunci katalog untuk pemetaan tag: {error}"))?;
    ensure_extension_columns(&connection)?;
    backfill_summary_genres_on_connection(&connection)
}

fn backfill_summary_genres_on_connection(conn: &Connection) -> Result<usize, String> {
    let mut statement = conn
        .prepare(
            "SELECT id, COALESCE(summary, '') FROM games \
             WHERE TRIM(COALESCE(tags, '')) = '' AND LOWER(COALESCE(summary, '')) LIKE '%genre%'",
        )
        .map_err(|error| format!("Tidak bisa membaca deskripsi untuk pemetaan tag: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| format!("Tidak bisa mengambil deskripsi untuk pemetaan tag: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("Baris deskripsi katalog tidak valid: {error}"))?;
    drop(statement);

    let transaction = conn
        .unchecked_transaction()
        .map_err(|error| format!("Tidak bisa memulai pembaruan tag katalog: {error}"))?;
    let mut updated = 0;
    for (id, summary) in rows {
        let Some((tags, cleaned_summary)) = extract_summary_genres(&summary) else {
            continue;
        };
        transaction
            .execute(
                "UPDATE games SET tags = ?1, summary = ?2 \
                 WHERE id = ?3 AND TRIM(COALESCE(tags, '')) = ''",
                rusqlite::params![tags, cleaned_summary, id],
            )
            .map_err(|error| format!("Tidak bisa menyimpan tag game {id}: {error}"))?;
        updated += 1;
    }
    transaction
        .commit()
        .map_err(|error| format!("Tidak bisa menyelesaikan pembaruan tag katalog: {error}"))?;
    Ok(updated)
}

pub fn extract_summary_genres(summary: &str) -> Option<(String, String)> {
    let (tags, start, end) = parse_genre_field(summary)?;
    let cleaned = format!("{} {}", &summary[..start], &summary[end..])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    Some((tags, cleaned))
}

/// Parse only the genre field and return its tags plus byte offsets in `text`.
/// Newlines and known metadata labels end the field; when the source flattened
/// a genre list and its prose together, only a recognized genre prefix is kept.
fn parse_genre_field(text: &str) -> Option<(String, usize, usize)> {
    let lower = text.to_ascii_lowercase();
    let (start, value_start) = ["genres/tags:", "genres:", "genre:"]
        .iter()
        .filter_map(|marker| {
            lower
                .find(marker)
                .map(|start| (start, start + marker.len()))
        })
        .min_by_key(|(start, _)| *start)?;
    let tail = &text[value_start..];
    let lower_tail = &lower[value_start..];
    let boundary = [
        "\n",
        "\r",
        "\u{00c2}",
        "\u{00a0}",
        " developer:",
        " publisher:",
        " producer:",
        " studio:",
        " creator:",
        " director:",
        " platform:",
        " engine:",
        " minimum requirements:",
        " minimum system requirements:",
        " operating system:",
        " system requirements",
        " release date:",
        " language:",
        " languages:",
        " available languages:",
        " manufacturer:",
        " memory:",
        " processor:",
        " graphics:",
        " description:",
        " synopsis:",
        " release:",
        " support on ",
    ]
    .iter()
    .filter_map(|marker| lower_tail.find(marker))
    .min();

    let (tags, consumed) = if let Some(end) = boundary {
        parse_explicit_tag_list(&tail[..end])
            .map(|tags| (tags, end))
            .or_else(|| parse_known_genre_prefix(tail))?
    } else {
        parse_known_genre_prefix(tail)?
    };
    let end = value_start + consumed;
    Some((tags, start, end))
}

fn parse_explicit_tag_list(raw: &str) -> Option<String> {
    if !raw.contains([',', ';', '|']) {
        let value = raw.trim();
        return parse_known_genre_prefix(value)
            .filter(|(_, consumed)| *consumed == value.len())
            .map(|(tags, _)| tags);
    }
    let candidates = raw
        .split([',', ';', '|'])
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .collect::<Vec<_>>();
    if candidates.is_empty() || candidates.len() > 16 {
        return None;
    }
    if candidates.iter().any(|tag| {
        tag.len() > 48
            || tag.split_whitespace().count() > 5
            || tag.contains(['.', '!', '?'])
            || tag.contains(['\u{00c2}', '\u{00a0}', '\n', '\r'])
            || contains_description_marker(tag)
    }) {
        return None;
    }
    let tags = candidates.join(", ");
    (tags.len() <= 240).then_some(tags)
}

fn contains_description_marker(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "experience the original",
        "system requirements",
        "minimum requirements",
        "available languages:",
        "language:",
        "developer:",
        "publisher:",
        "producer:",
        "studio:",
        "creator:",
        "director:",
        "platform:",
        "engine:",
        "description:",
        "synopsis:",
        "release:",
        "processor:",
        "memory:",
        "graphics:",
        "support on matrix",
        "language:",
        "system requirements",
        "minimum requirements",
        "available languages:",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

pub fn is_display_safe_tag(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= 48
        && value.split_whitespace().count() <= 6
        && !value.contains(':')
        && !value.contains(['.', '!', '?'])
        && !value.contains(['\u{00c2}', '\u{00c3}', '\u{00a0}'])
        && !contains_description_marker(value)
}

fn sanitize_tag_prefix(value: &str) -> Option<String> {
    let mut tags = Vec::new();
    for tag in value.split([',', ';', '|']).map(str::trim) {
        let lower = tag.to_ascii_lowercase();
        let metadata_start = [
            " language:",
            " languages:",
            " available languages:",
            " system requirements",
            " minimum requirements",
            " developer:",
            " publisher:",
            " producer:",
            " platform:",
            " engine:",
            " description:",
        ]
        .iter()
        .filter_map(|marker| lower.find(marker))
        .min();
        if let Some(end) = metadata_start {
            let safe_prefix = tag[..end].trim();
            if is_display_safe_tag(safe_prefix) {
                tags.push(safe_prefix);
            }
            break;
        }
        if !is_display_safe_tag(tag) {
            break;
        }
        tags.push(tag);
        if tags.len() == 32 {
            break;
        }
    }
    (!tags.is_empty()).then(|| tags.join(", "))
}

fn parse_known_genre_prefix(tail: &str) -> Option<(String, usize)> {
    const KNOWN_GENRES: &[&str] = &[
        "Real-Time Strategy",
        "Turn-based Strategy",
        "Action & Adventure",
        "Action RPG",
        "Tactical RPG",
        "Puzzle Platformer",
        "Walking Simulator",
        "Post-apocalyptic",
        "Design & Illustration",
        "Animation & Modeling",
        "Massively Multiplayer",
        "Third-Person Shooter",
        "First-Person Shooter",
        "Beat 'em up",
        "Bullet Hell",
        "Card Battler",
        "Deckbuilding",
        "Metroidvania",
        "Souls-like",
        "Real-Time with Pause",
        "Life Simulation",
        "Farming Simulation",
        "Open World",
        "Story Rich",
        "Survival Horror",
        "Point & Click",
        "Visual Novel",
        "Early Access",
        "Free to Play",
        "Jump and run",
        "Role-playing",
        "Sci-fi",
        "Atmospheric",
        "Singleplayer",
        "Multiplayer",
        "Co-op",
        "Sandbox",
        "Roguelike",
        "Roguelite",
        "MMORPG",
        "MMO",
        "FPS",
        "TPS",
        "TPP",
        "RTS",
        "4X",
        "CRPG",
        "JRPG",
        "Indie",
        "Strategy",
        "Simulation",
        "Adventure",
        "Action",
        "RPG",
        "Casual",
        "Racing",
        "Sports",
        "Puzzle",
        "Platformer",
        "Shooter",
        "Fighting",
        "Horror",
        "Survival",
        "Fantasy",
        "Arcade",
        "3D",
        "2D",
        "Anime",
        "Stealth",
        "Board Game",
        "Utilities",
        "Education",
        "Retro",
        "Western",
        "Linear",
        "Exploration",
        "Moddable",
        "Software Training",
        "Audio Production",
        "Video Production",
        "Web Publishing",
        "Accounting",
        "Photo Editing",
    ];
    let mut tags = Vec::new();
    let mut consumed = 0usize;
    let mut position = 0usize;
    for part in tail.split_inclusive([',', ';', '|']) {
        let separator = part
            .chars()
            .last()
            .filter(|character| matches!(character, ',' | ';' | '|'));
        let value_part = if separator.is_some() {
            &part[..part.len() - 1]
        } else {
            part
        };
        let leading = value_part.len() - value_part.trim_start().len();
        let value = value_part.trim();
        let lower = value.to_ascii_lowercase();
        let Some(genre) = KNOWN_GENRES.iter().find(|genre| {
            let genre_lower = genre.to_ascii_lowercase();
            lower == genre_lower
                || lower
                    .strip_prefix(&genre_lower)
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(|character| {
                        character.is_whitespace() || matches!(character, '.' | ':' | '-')
                    })
        }) else {
            break;
        };
        tags.push((*genre).to_owned());
        let matched_len = genre.len();
        consumed = position + leading + matched_len;
        if value.len() > matched_len || separator.is_none() {
            break;
        }
        position += part.len();
        consumed = position;
        if tags.len() == 16 {
            break;
        }
    }
    (!tags.is_empty()).then(|| (tags.join(", "), consumed))
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TagRepairReport {
    pub inspected: usize,
    pub repaired: usize,
    pub cleared: usize,
}

pub fn repair_polluted_tags() -> Result<TagRepairReport, String> {
    let path = configured_catalog_path();
    let connection = Connection::open(&path)
        .map_err(|error| format!("Tidak bisa membuka katalog untuk audit tag: {error}"))?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| format!("Tidak bisa mengunci katalog untuk audit tag: {error}"))?;
    ensure_extension_columns(&connection)?;
    repair_polluted_tags_on_connection(&connection)
}

fn repair_polluted_tags_on_connection(conn: &Connection) -> Result<TagRepairReport, String> {
    let mut statement = conn
        .prepare("SELECT id, name, COALESCE(tags, ''), COALESCE(summary, '') FROM games")
        .map_err(|error| format!("Tidak bisa mengaudit tag katalog: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|error| format!("Tidak bisa membaca tag katalog: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("Baris tag katalog tidak valid: {error}"))?;
    drop(statement);

    let suspicious = rows
        .into_iter()
        .filter(|(_, _, tags, _)| is_suspicious_tag_value(tags))
        .collect::<Vec<_>>();
    let mut report = TagRepairReport {
        inspected: suspicious.len(),
        ..TagRepairReport::default()
    };
    if suspicious.is_empty() {
        return Ok(report);
    }

    let packaged_summaries = load_packaged_summaries().unwrap_or_default();
    let mut changes = Vec::new();
    for (id, name, current_tags, active_summary) in suspicious {
        let package_summary = packaged_summaries
            .get(&id)
            .filter(|(package_name, _)| package_name.eq_ignore_ascii_case(&name))
            .map(|(_, summary)| summary.as_str());
        let recovered = package_summary
            .and_then(|summary| extract_summary_genres(summary).map(|(tags, _)| tags))
            .or_else(|| extract_summary_genres(&active_summary).map(|(tags, _)| tags))
            .or_else(|| parse_known_genre_prefix(&current_tags).map(|(tags, _)| tags));
        let next_tags = recovered
            .or_else(|| sanitize_tag_prefix(&current_tags))
            .unwrap_or_default();
        if next_tags != current_tags {
            if next_tags.is_empty() {
                report.cleared += 1;
            } else {
                report.repaired += 1;
            }
            changes.push((id, next_tags));
        }
    }
    if changes.is_empty() {
        return Ok(report);
    }

    let backup_path =
        configured_catalog_path().with_file_name("catalog.sqlite.before-tag-repair.bak");
    if !backup_path.exists() {
        if let Some(parent) = backup_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("Tidak bisa menyiapkan cadangan katalog: {error}"))?;
        }
        conn.backup("main", &backup_path, None).map_err(|error| {
            format!("Tidak bisa membuat cadangan sebelum memperbaiki tag: {error}")
        })?;
    }

    let transaction = conn
        .unchecked_transaction()
        .map_err(|error| format!("Tidak bisa memulai perbaikan tag katalog: {error}"))?;
    for (id, tags) in changes {
        transaction
            .execute(
                "UPDATE games SET tags = ?1 WHERE id = ?2",
                rusqlite::params![tags, id],
            )
            .map_err(|error| format!("Tidak bisa memperbaiki tag game {id}: {error}"))?;
    }
    transaction
        .commit()
        .map_err(|error| format!("Tidak bisa menyelesaikan perbaikan tag katalog: {error}"))?;
    Ok(report)
}

fn is_suspicious_tag_value(tags: &str) -> bool {
    let lower = tags.to_ascii_lowercase();
    tags.split([',', ';', '|']).any(|tag| tag.trim().len() > 48)
        || tags.len() > 480
        || tags.contains(':')
        || tags.contains(['\u{00c2}', '\u{00c3}', '\u{00a0}'])
        || contains_description_marker(&lower)
        || [
            "experience the original",
            "system requirements",
            "available languages:",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
}

fn load_packaged_summaries() -> Result<std::collections::HashMap<i64, (String, String)>, String> {
    let connection = Connection::open_in_memory().map_err(|error| {
        format!("Tidak bisa membuka katalog paket untuk perbaikan tag: {error}")
    })?;
    let mut connection = connection;
    connection
        .deserialize_bytes("main", PACKAGED_CATALOG)
        .map_err(|error| {
            format!("Tidak bisa membaca katalog paket untuk perbaikan tag: {error}")
        })?;
    let mut statement = connection
        .prepare("SELECT id, name, COALESCE(summary, '') FROM games")
        .map_err(|error| format!("Skema katalog paket tidak cocok untuk perbaikan tag: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|error| format!("Tidak bisa membaca deskripsi katalog paket: {error}"))?;
    let mut summaries = std::collections::HashMap::new();
    for row in rows {
        let (id, name, summary) =
            row.map_err(|error| format!("Baris katalog paket tidak valid: {error}"))?;
        summaries.insert(id, (name, summary));
    }
    Ok(summaries)
}

pub fn persist_local_image(source_url: &str, local_path: &Path) -> Result<(), String> {
    if !(source_url.starts_with("https://") || source_url.starts_with("http://")) {
        return Ok(());
    }
    let connection = Connection::open(configured_catalog_path()).map_err(|error| {
        format!("Tidak bisa membuka katalog untuk menyimpan gambar lokal: {error}")
    })?;
    connection
        .execute(
            "INSERT INTO gamenuxs_image_cache (source_url, local_path, fetched_at) \
             VALUES (?1, ?2, CURRENT_TIMESTAMP) \
             ON CONFLICT(source_url) DO UPDATE SET \
                 local_path = excluded.local_path, fetched_at = CURRENT_TIMESTAMP",
            rusqlite::params![source_url, local_path.to_string_lossy().as_ref()],
        )
        .map_err(|error| format!("Tidak bisa menyimpan indeks gambar lokal: {error}"))?;
    Ok(())
}

pub fn persist_cover_url(id: i64, url: &str) -> Result<(), String> {
    if id <= 0 {
        return Ok(());
    }
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Ok(());
    }
    let connection = Connection::open(configured_catalog_path())
        .map_err(|error| format!("Tidak bisa memperbarui sampul katalog: {error}"))?;
    connection
        .execute(
            "UPDATE games SET cover = ?1 WHERE id = ?2 AND \
             (TRIM(COALESCE(cover, '')) = '' OR LOWER(cover) LIKE '%fakes.jpg%' OR LOWER(cover) LIKE '%fakes2.jpg%')",
            rusqlite::params![url, id],
        )
        .map_err(|error| format!("Tidak bisa menyimpan alamat sampul: {error}"))?;
    Ok(())
}

pub fn persist_game_details(
    id: i64,
    tags: &str,
    previews: &[String],
    summary: &str,
) -> Result<(), String> {
    let connection = Connection::open(configured_catalog_path())
        .map_err(|error| format!("Tidak bisa memperbarui detail katalog: {error}"))?;
    let previews = serde_json::to_string(previews)
        .map_err(|error| format!("Tidak bisa menyiapkan preview: {error}"))?;
    connection
        .execute(
            "UPDATE games SET \
                tags = CASE WHEN TRIM(?1) <> '' THEN ?1 ELSE tags END, \
                previews = CASE WHEN ?2 <> '[]' THEN ?2 ELSE previews END, \
                summary = CASE WHEN TRIM(?3) <> '' THEN ?3 ELSE summary END \
             WHERE id = ?4",
            rusqlite::params![tags, previews, summary, id],
        )
        .map_err(|error| format!("Tidak bisa menyimpan metadata game: {error}"))?;
    Ok(())
}

pub fn persist_missing_magnet(id: i64, magnet: &str) -> Result<(), String> {
    let Some(hash) = torrent_hash(magnet) else {
        return Ok(());
    };
    let connection = Connection::open(configured_catalog_path())
        .map_err(|error| format!("Tidak bisa memperbarui tautan torrent: {error}"))?;
    let already_present: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM games WHERE id <> ?1 AND LOWER(magnet) LIKE '%' || ?2 || '%')",
            rusqlite::params![id, hash],
            |row| row.get(0),
        )
        .map_err(|error| format!("Tidak bisa memeriksa hash torrent katalog: {error}"))?;
    if already_present {
        return Ok(());
    }
    connection
        .execute(
            "UPDATE games SET magnet = ?1 WHERE id = ?2 AND TRIM(COALESCE(magnet, '')) = ''",
            rusqlite::params![magnet, id],
        )
        .map_err(|error| format!("Tidak bisa menyimpan tautan torrent: {error}"))?;
    Ok(())
}

/// Return canonical torrent detail paths already represented in SQLite.
/// The 1337x mirrors use the same paths, so this also avoids fetching the same
/// torrent once per mirror during every catalog refresh.
pub fn known_game_urls() -> Result<std::collections::HashSet<String>, String> {
    let connection = Connection::open(configured_catalog_path())
        .map_err(|error| format!("Tidak bisa membaca URL katalog: {error}"))?;
    let mut statement = connection
        .prepare("SELECT COALESCE(url, '') FROM games WHERE TRIM(COALESCE(url, '')) <> '' AND TRIM(COALESCE(magnet, '')) <> ''")
        .map_err(|error| format!("Tidak bisa menyiapkan pemeriksaan URL katalog: {error}"))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("Tidak bisa membaca URL katalog: {error}"))?;
    let mut known = std::collections::HashSet::new();
    for row in rows {
        let url = row.map_err(|error| format!("URL katalog tidak valid: {error}"))?;
        if let Some(path) = canonical_torrent_path(&url) {
            known.insert(path);
        }
    }
    Ok(known)
}

pub fn canonical_torrent_path(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let path = rest.split_once('/')?.1;
    let path = format!("/{}", path.split(['?', '#']).next()?);
    let path = path.trim_end_matches('/').to_ascii_lowercase();
    path.starts_with("/torrent/").then_some(path)
}

pub fn insert_live_games(games: &[Game]) -> Result<Vec<Game>, String> {
    if games.is_empty() {
        return Ok(Vec::new());
    }
    let mut connection = Connection::open(configured_catalog_path())
        .map_err(|error| format!("Tidak bisa memperbarui katalog SQLite: {error}"))?;
    ensure_extension_columns(&connection)?;
    let transaction = connection
        .transaction()
        .map_err(|error| format!("Tidak bisa memulai pembaruan katalog: {error}"))?;
    let mut inserted = Vec::new();
    let mut incomplete_paths = std::collections::HashMap::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT id, COALESCE(url, '') FROM games WHERE TRIM(COALESCE(magnet, '')) = ''",
            )
            .map_err(|error| format!("Tidak bisa membaca entri katalog tanpa magnet: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| format!("Tidak bisa memeriksa entri katalog tanpa magnet: {error}"))?;
        for row in rows {
            let (id, url) =
                row.map_err(|error| format!("Entri katalog tanpa magnet tidak valid: {error}"))?;
            if let Some(path) = canonical_torrent_path(&url) {
                incomplete_paths.insert(path, id);
            }
        }
    }
    for game in games {
        let Some(hash) = torrent_hash(&game.magnet) else {
            continue;
        };
        let exists: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM games WHERE LOWER(magnet) LIKE '%' || ?1 || '%')",
                [&hash],
                |row| row.get(0),
            )
            .map_err(|error| format!("Tidak bisa memeriksa hash katalog: {error}"))?;
        if exists {
            continue;
        }
        if let Some(id) =
            canonical_torrent_path(&game.url).and_then(|path| incomplete_paths.remove(&path))
        {
            transaction
                .execute(
                    "UPDATE games SET name = ?1, seeders = ?2, leechers = ?3, size = ?4, date = ?5, magnet = ?6, pltfrm = ?7, runtime = ?8, cover = CASE WHEN TRIM(COALESCE(cover, '')) = '' THEN ?9 ELSE cover END, summary = CASE WHEN TRIM(COALESCE(summary, '')) = '' THEN ?10 ELSE summary END, category = ?11, url = ?12, tags = ?13, previews = ?14 WHERE id = ?15 AND TRIM(COALESCE(magnet, '')) = ''",
                    rusqlite::params![
                        game.name,
                        game.seeders,
                        game.leechers,
                        game.size,
                        game.date,
                        game.magnet,
                        game.platform,
                        game.runtime,
                        game.cover,
                        game.summary,
                        game.category,
                        game.url,
                        game.tags,
                        serde_json::to_string(&game.previews)
                            .unwrap_or_else(|_| "[]".to_owned()),
                        id
                    ],
                )
                .map_err(|error| {
                    format!("Tidak bisa melengkapi data game di katalog: {error}")
                })?;
            let mut saved = game.clone();
            saved.id = id;
            inserted.push(saved);
            continue;
        }
        transaction
            .execute(
                "INSERT INTO games \
                 (name, seeders, leechers, size, date, magnet, pltfrm, runtime, cover, cover_local, summary, category, url, tags, previews) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                rusqlite::params![
                    game.name, game.seeders, game.leechers, game.size, game.date,
                    game.magnet, game.platform, game.runtime, game.cover, game.cover_local,
                    game.summary, game.category, game.url, game.tags,
                    serde_json::to_string(&game.previews).unwrap_or_else(|_| "[]".to_owned())
                ],
            )
            .map_err(|error| format!("Tidak bisa menambah game baru: {error}"))?;
        let mut saved = game.clone();
        saved.id = transaction.last_insert_rowid();
        inserted.push(saved);
    }
    transaction
        .commit()
        .map_err(|error| format!("Tidak bisa menyelesaikan pembaruan katalog: {error}"))?;
    Ok(inserted)
}

fn torrent_hash(magnet: &str) -> Option<String> {
    let lower = magnet.to_ascii_lowercase();
    let marker = "urn:btih:";
    let start = lower.find(marker)? + marker.len();
    let hash = lower[start..].split(['&', '"', '\'', ' ']).next()?.trim();
    (hash.len() == 40 || hash.len() == 32).then(|| hash.to_owned())
}

fn install_packaged_catalog(path: &Path) -> Result<(), String> {
    if installed_catalog_version(path).is_some_and(|version| version >= PACKAGED_CATALOG_VERSION) {
        return Ok(());
    }

    let local_games = if path.is_file() {
        let local = Connection::open(path).map_err(|error| {
            format!("Tidak bisa membaca katalog lokal sebelum pembaruan: {error}")
        })?;
        ensure_extension_columns(&local)?;
        read_games(&local)?
    } else {
        Vec::new()
    };

    let parent = path
        .parent()
        .ok_or_else(|| "Lokasi katalog Gamenuxs tidak valid.".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Tidak bisa menyiapkan folder katalog Gamenuxs: {error}"))?;
    let temporary_path = parent.join(format!(".gamenuxs-catalog-{}.tmp", std::process::id()));
    fs::write(&temporary_path, PACKAGED_CATALOG)
        .map_err(|error| format!("Tidak bisa memasang katalog bawaan Gamenuxs: {error}"))?;

    if installed_catalog_version(&temporary_path) != Some(PACKAGED_CATALOG_VERSION) {
        let _ = fs::remove_file(&temporary_path);
        return Err("Katalog bawaan Gamenuxs tidak lolos pemeriksaan.".to_owned());
    }

    if let Err(error) = merge_local_catalog(&temporary_path, &local_games) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }

    if let Err(error) = fs::rename(&temporary_path, path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(format!("Tidak bisa memperbarui katalog Gamenuxs: {error}"));
    }
    Ok(())
}

fn merge_local_catalog(database_path: &Path, local_games: &[Game]) -> Result<(), String> {
    if local_games.is_empty() {
        return Ok(());
    }

    let mut connection = Connection::open(database_path)
        .map_err(|error| format!("Tidak bisa membuka katalog paket untuk migrasi: {error}"))?;
    ensure_extension_columns(&connection)?;
    let transaction = connection
        .transaction()
        .map_err(|error| format!("Tidak bisa memulai penggabungan katalog: {error}"))?;
    let packaged_games = read_games(&transaction)?;
    let mut games_by_id = packaged_games
        .into_iter()
        .map(|game| (game.id, game))
        .collect::<HashMap<_, _>>();
    let mut ids_by_hash = games_by_id
        .values()
        .filter_map(|game| torrent_hash(&game.magnet).map(|hash| (hash, game.id)))
        .collect::<HashMap<_, _>>();
    let mut next_id = games_by_id.keys().copied().max().unwrap_or_default();

    for local in local_games {
        let local_hash = torrent_hash(&local.magnet);
        let target_id = local_hash
            .as_ref()
            .and_then(|hash| ids_by_hash.get(hash).copied())
            .or_else(|| {
                games_by_id.get(&local.id).and_then(|packaged| {
                    let packaged_hash = torrent_hash(&packaged.magnet);
                    (local_hash.is_none() || packaged_hash.is_none() || local_hash == packaged_hash)
                        .then_some(packaged.id)
                })
            });

        if let Some(target_id) = target_id {
            let Some(packaged) = games_by_id.get(&target_id) else {
                continue;
            };
            let merged = merge_local_metadata(packaged, local);
            transaction
                .execute(
                    "UPDATE games SET magnet = ?1, pltfrm = ?2, runtime = ?3, cover = ?4, \
                     cover_local = ?5, summary = ?6, category = ?7, url = ?8, tags = ?9, \
                     previews = ?10 WHERE id = ?11",
                    rusqlite::params![
                        merged.magnet,
                        merged.platform,
                        merged.runtime,
                        merged.cover,
                        merged.cover_local,
                        merged.summary,
                        merged.category,
                        merged.url,
                        merged.tags,
                        serde_json::to_string(&merged.previews).unwrap_or_else(|_| "[]".to_owned()),
                        target_id
                    ],
                )
                .map_err(|error| {
                    format!("Tidak bisa mempertahankan detail katalog lokal: {error}")
                })?;
            if let Some(hash) = torrent_hash(&merged.magnet) {
                ids_by_hash.insert(hash, target_id);
            }
            games_by_id.insert(target_id, merged);
            continue;
        }

        let mut preserved = local.clone();
        if games_by_id.contains_key(&preserved.id) {
            next_id = next_id.saturating_add(1);
            preserved.id = next_id;
        }
        transaction
            .execute(
                "INSERT INTO games \
                 (id, name, seeders, leechers, size, date, magnet, pltfrm, runtime, cover, \
                  cover_local, summary, category, url, tags, previews) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                rusqlite::params![
                    preserved.id,
                    preserved.name,
                    preserved.seeders,
                    preserved.leechers,
                    preserved.size,
                    preserved.date,
                    preserved.magnet,
                    preserved.platform,
                    preserved.runtime,
                    preserved.cover,
                    preserved.cover_local,
                    preserved.summary,
                    preserved.category,
                    preserved.url,
                    preserved.tags,
                    serde_json::to_string(&preserved.previews).unwrap_or_else(|_| "[]".to_owned()),
                ],
            )
            .map_err(|error| format!("Tidak bisa mempertahankan game lokal: {error}"))?;
        if let Some(hash) = torrent_hash(&preserved.magnet) {
            ids_by_hash.insert(hash, preserved.id);
        }
        games_by_id.insert(preserved.id, preserved);
    }

    transaction
        .commit()
        .map_err(|error| format!("Tidak bisa menyelesaikan penggabungan katalog: {error}"))
}

fn merge_local_metadata(packaged: &Game, local: &Game) -> Game {
    let mut merged = packaged.clone();
    if merged.magnet.trim().is_empty() {
        merged.magnet = local.magnet.clone();
    }
    if merged.platform.trim().is_empty() {
        merged.platform = local.platform.clone();
    }
    if merged.runtime.trim().is_empty() {
        merged.runtime = local.runtime.clone();
    }
    if !usable_cover(&merged.cover) {
        merged.cover = local.cover.clone();
    }
    if !local.cover_local.trim().is_empty() && Path::new(&local.cover_local).is_file() {
        merged.cover_local = local.cover_local.clone();
    }
    if merged.summary.trim().is_empty() {
        merged.summary = local.summary.clone();
    }
    if merged.category.trim().is_empty() {
        merged.category = local.category.clone();
    }
    if merged.url.trim().is_empty() {
        merged.url = local.url.clone();
    }
    if merged.tags.trim().is_empty() {
        merged.tags = sanitize_tag_prefix(&local.tags).unwrap_or_default();
    }
    for preview in &local.previews {
        if merged.previews.len() >= 12 {
            break;
        }
        if !preview.trim().is_empty() && !merged.previews.contains(preview) {
            merged.previews.push(preview.clone());
        }
    }
    merged
}

fn usable_cover(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let path = lower.split(['?', '#']).next().unwrap_or_default();
    !path.is_empty() && !path.ends_with("/fakes.jpg") && !path.ends_with("/fakes2.jpg")
}

fn installed_catalog_version(path: &Path) -> Option<i64> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    connection
        .query_row("SELECT 1 FROM games LIMIT 1", [], |row| {
            row.get::<_, i64>(0)
        })
        .ok()?;
    connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .ok()
}

#[cfg(test)]
mod tag_parser_tests {
    use super::{
        extract_summary_genres, is_display_safe_tag, parse_known_genre_prefix, sanitize_tag_prefix,
    };

    #[test]
    fn explicit_genre_line_does_not_absorb_the_description() {
        let summary = "Genres: Action, Adventure\nExperience the original game in a large world.";
        let (tags, cleaned) = extract_summary_genres(summary).expect("genre field should parse");
        assert_eq!(tags, "Action, Adventure");
        assert!(cleaned.contains("Experience the original game"));
    }

    #[test]
    fn inline_genre_field_stops_at_language_and_requirements() {
        let summary = "Genre: Post-apocalyptic, FPS, Atmospheric, Open World Language: English System requirements: 8 GB RAM";
        let (tags, cleaned) = extract_summary_genres(summary).expect("genre field should parse");
        assert_eq!(tags, "Post-apocalyptic, FPS, Atmospheric, Open World");
        assert!(cleaned.contains("Language: English"));
    }

    #[test]
    fn producer_metadata_is_not_part_of_the_genre_field() {
        let summary = "Genre: RPG, TPP, Science Fiction, Sandbox, Mechs and Robots Producer: Monolith Software";
        let (tags, cleaned) = extract_summary_genres(summary).expect("genre field should parse");
        assert_eq!(tags, "RPG, TPP, Science Fiction, Sandbox, Mechs and Robots");
        assert!(cleaned.contains("Producer: Monolith Software"));
    }

    #[test]
    fn mojibake_and_description_suffix_keep_only_known_genre_prefix() {
        let polluted = "Action Â Â Experience the original F.E.A.R. along with the expansion.";
        let (tags, _) = parse_known_genre_prefix(polluted).expect("safe genre prefix should parse");
        assert_eq!(tags, "Action");
        assert!(!is_display_safe_tag(polluted));
    }

    #[test]
    fn safe_genres_before_languages_and_description_are_retained() {
        let polluted = "Space, Grand Strategy, Sci-fi, Strategy, Exploration, 4X, Sandbox, Simulation, Moddable, Multiplayer, Real-Time with Pause, Singleplayer, Diplomacy, Management, Futuristic, Procedural Generation, Military, Replay Value, Atmospheric Language: English, French System requirements: 4 GB RAM";
        assert_eq!(
            sanitize_tag_prefix(polluted).as_deref(),
            Some(
                "Space, Grand Strategy, Sci-fi, Strategy, Exploration, 4X, Sandbox, Simulation, Moddable, Multiplayer, Real-Time with Pause, Singleplayer, Diplomacy, Management, Futuristic, Procedural Generation, Military, Replay Value, Atmospheric"
            )
        );
    }
}
