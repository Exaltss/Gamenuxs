use crate::catalog::{self, Game};
use scraper::{ElementRef, Html, Selector};
use std::{
    collections::HashSet,
    env, fs,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{self, Sender},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug)]
pub struct RefreshResult {
    pub added: Vec<Game>,
    pub message: String,
}

#[derive(Debug)]
pub struct GameDetails {
    pub game: Game,
    pub error: Option<String>,
}

struct DetailsPrefetcher {
    queue: Sender<Game>,
    queued_ids: Arc<Mutex<HashSet<i64>>>,
}

static DETAILS_PREFETCHER: OnceLock<DetailsPrefetcher> = OnceLock::new();

const DEFAULT_ENDPOINTS: &str =
    "https://1337x.la/cat/Games/{page}/,https://1337x.to/cat/Games/{page}/";

pub fn prefetch_metadata(games: Vec<Game>, updates: Sender<Game>) {
    let prefetcher = DETAILS_PREFETCHER.get_or_init(|| {
        let (queue, receiver) = mpsc::channel::<Game>();
        let queued_ids = Arc::new(Mutex::new(HashSet::new()));
        let queued_ids_for_worker = queued_ids.clone();
        thread::spawn(move || {
            while let Ok(game) = receiver.recv() {
                let id = game.id;
                let result = fetch_game_details(game);
                if result.error.is_some() {
                    queued_ids_for_worker
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&id);
                } else {
                    let _ = updates.send(result.game);
                }
                thread::sleep(Duration::from_millis(250));
            }
        });
        DetailsPrefetcher { queue, queued_ids }
    });

    for game in games {
        if game.id <= 0 || (!game.tags.is_empty() && !game.previews.is_empty()) {
            continue;
        }
        let should_queue = prefetcher
            .queued_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(game.id);
        if should_queue && prefetcher.queue.send(game.clone()).is_err() {
            prefetcher
                .queued_ids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&game.id);
        }
    }
}

pub fn load_dotenv() {
    let config_dir = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("gamenuxs");
    let paths = [
        config_dir.join(".env"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".env"),
    ];
    let mut loaded_paths = std::collections::HashSet::new();

    for path in paths {
        if !loaded_paths.insert(path.clone()) {
            continue;
        }
        let Ok(contents) = fs::read_to_string(path) else {
            continue;
        };
        for line in contents.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim().trim_matches(['"', '\'']);
            if !key.is_empty() && env::var_os(key).is_none() {
                // SAFETY: this runs once before any worker threads are started.
                unsafe { env::set_var(key, value) };
            }
        }
    }
}

pub fn start_refresh_if_due(sender: Sender<RefreshResult>) {
    let refresh_hours = env::var("GAMENUXS_1337X_REFRESH_HOURS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(24)
        .clamp(1, 24 * 30);
    let stamp = refresh_stamp_path();
    let now = unix_now();
    let last = fs::read_to_string(&stamp)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if now.saturating_sub(last) < refresh_hours.saturating_mul(3600) {
        return;
    }

    thread::spawn(move || {
        let result = refresh();
        if result.is_ok() {
            if let Some(parent) = stamp.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(stamp, unix_now().to_string());
        }
        let refresh_result = match result {
            Ok((added, note)) => RefreshResult {
                message: format!(
                    "Pembaruan katalog selesai: {} game ditambahkan atau dilengkapi. {note}",
                    added.len()
                ),
                added,
            },
            Err(error) => RefreshResult {
                added: Vec::new(),
                message: format!("Pembaruan katalog live belum berhasil: {error}"),
            },
        };
        let _ = sender.send(refresh_result);
    });
}

fn refresh() -> Result<(Vec<Game>, String), String> {
    let endpoints = env::var("GAMENUXS_1337X_ENDPOINTS")
        .unwrap_or_else(|_| DEFAULT_ENDPOINTS.to_owned())
        .split(',')
        .map(str::trim)
        .filter(|url| url.contains("{page}") && url.starts_with("https://"))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if endpoints.is_empty() {
        return Err("GAMENUXS_1337X_ENDPOINTS tidak berisi URL https dengan {page}.".to_owned());
    }
    let pages = env::var("GAMENUXS_1337X_SCAN_PAGES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(150)
        .clamp(1, 150);
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(14))
        .connect_timeout(Duration::from_secs(6))
        .user_agent("Gamenuxs/0.1 (+Linux game catalog; contact: local app)")
        .build()
        .map_err(|error| format!("Tidak bisa menyiapkan koneksi katalog: {error}"))?;

    let mut candidates = Vec::new();
    let mut failed_hosts = HashSet::new();
    let mut successful_pages = 0usize;
    for template in endpoints {
        let host = host_for_template(&template);
        if failed_hosts.contains(&host) {
            continue;
        }
        for page in 1..=pages {
            let url = template.replace("{page}", &page.to_string());
            let response = match client.get(&url).send() {
                Ok(response) if response.status().is_success() => response,
                Ok(response) => {
                    if response.status().as_u16() == 403 || response.status().as_u16() == 429 {
                        failed_hosts.insert(host.clone());
                        break;
                    }
                    continue;
                }
                Err(_error) => {
                    if page == 1 {
                        failed_hosts.insert(host.clone());
                    }
                    break;
                }
            };
            let Ok(body) = response.text() else { continue };
            let rows = parse_listing(&body, &host);
            successful_pages += 1;
            candidates.extend(rows.into_iter().filter(|row| is_linux_game(&row.name)));
            thread::sleep(Duration::from_millis(220));
        }
    }
    if successful_pages == 0 {
        return Err("semua mirror menolak atau tidak menjawab permintaan. Mirror .to membutuhkan akses yang diizinkan Cloudflare; .la juga tidak dapat dibaca.".to_owned());
    }

    let mut scraped = Vec::new();
    let mut seen = HashSet::new();
    let known_urls = catalog::known_game_urls()?;
    for candidate in candidates {
        let Some(path) = catalog::canonical_torrent_path(&candidate.url) else {
            continue;
        };
        if known_urls.contains(&path) || !seen.insert(path) {
            continue;
        }
        let Ok(response) = client.get(&candidate.url).send() else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(body) = response.text() else { continue };
        if let Some(game) = parse_detail(body.as_str(), candidate) {
            scraped.push(game);
        }
        thread::sleep(Duration::from_millis(180));
    }
    let added = catalog::insert_live_games(&scraped)?;
    let note = if failed_hosts.iter().any(|host| host == "1337x.to") {
        "Mirror 1337x.to mengembalikan HTTP 403/akses dibatasi Cloudflare; pembaruan memakai 1337x.la.".to_owned()
    } else if !failed_hosts.is_empty() {
        format!(
            "Mirror gagal dibaca: {}.",
            failed_hosts.into_iter().collect::<Vec<_>>().join(", ")
        )
    } else {
        "Semua mirror yang dikonfigurasi berhasil dibaca.".to_owned()
    };
    Ok((added, note))
}

#[derive(Clone)]
struct ListingRow {
    name: String,
    url: String,
    seeders: i64,
    leechers: i64,
    size: String,
    date: String,
}

fn parse_listing(source: &str, host: &str) -> Vec<ListingRow> {
    let document = Html::parse_document(source);
    let Ok(row_selector) = Selector::parse("tbody tr") else {
        return Vec::new();
    };
    let Ok(name_selector) = Selector::parse("td.coll-1.name a[href^='/torrent/']") else {
        return Vec::new();
    };
    let Ok(seeds_selector) = Selector::parse("td.coll-2.seeds") else {
        return Vec::new();
    };
    let Ok(leeches_selector) = Selector::parse("td.coll-3.leeches") else {
        return Vec::new();
    };
    let Ok(date_selector) = Selector::parse("td.coll-date") else {
        return Vec::new();
    };
    let Ok(size_selector) = Selector::parse("td.coll-4.size") else {
        return Vec::new();
    };
    document
        .select(&row_selector)
        .filter_map(|row| {
            let link = row.select(&name_selector).next()?;
            let href = link.value().attr("href")?;
            let name = normalized_text(&link.text().collect::<Vec<_>>().join(" "));
            if !href.starts_with("/torrent/") || name.is_empty() {
                return None;
            }
            let value = |selector: &Selector| {
                row.select(selector)
                    .next()
                    .map(|node| normalized_text(&node.text().collect::<Vec<_>>().join(" ")))
                    .unwrap_or_default()
            };
            Some(ListingRow {
                name,
                url: format!("https://{host}{href}"),
                seeders: value(&seeds_selector).parse().unwrap_or(0),
                leechers: value(&leeches_selector).parse().unwrap_or(0),
                size: value(&size_selector),
                date: value(&date_selector),
            })
        })
        .collect()
}

fn parse_detail(source: &str, listing: ListingRow) -> Option<Game> {
    let document = Html::parse_document(source);
    let magnet_selector = Selector::parse("a[href^='magnet:?xt=urn:btih:']").ok()?;
    let magnet = document
        .select(&magnet_selector)
        .find_map(|link| link.value().attr("href"))
        .unwrap_or_default()
        .to_owned();
    let description_selector = Selector::parse("#description").ok()?;
    let description = document.select(&description_selector).next();
    let mut previews = Vec::new();
    let mut tags = String::new();
    let mut summary = String::new();
    if let Some(description) = description {
        let image_selector =
            Selector::parse("img[src], img[data-src], img[data-original], img[srcset]").ok()?;
        for image in description.select(&image_selector) {
            let attributes = image.value();
            let alt = attributes.attr("alt").unwrap_or_default();
            for attribute in ["data-src", "data-original", "src", "srcset"] {
                if let Some(value) = attributes.attr(attribute) {
                    add_preview(&mut previews, value, alt, &listing.url);
                }
            }
            if let Some(anchor) = image
                .ancestors()
                .filter_map(ElementRef::wrap)
                .find(|element| element.value().name() == "a")
                .and_then(|element| element.value().attr("href"))
            {
                add_preview(&mut previews, anchor, alt, &listing.url);
            }
        }
        let raw_summary = structured_description_text(description);
        summary = normalized_text(&raw_summary);
        if let Some((genres, cleaned_summary)) = catalog::extract_summary_genres(&raw_summary) {
            tags = genres;
            summary = normalized_text(&cleaned_summary);
        }
    }
    if !summary.is_empty() {
        summary = summary.chars().take(480).collect();
    }
    let lower = listing.name.to_ascii_lowercase();
    let platform = if lower.contains("native") {
        "native"
    } else {
        "wine"
    };
    let app_id = listing
        .name
        .split_once("appid=")
        .or_else(|| listing.name.split_once("Appid="))
        .and_then(|(_, tail)| {
            tail.split(|character: char| !character.is_ascii_digit())
                .next()
        })
        .filter(|id| !id.is_empty());
    let cover = app_id
        .map(|id| {
            format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{id}/library_600x900.jpg")
        })
        .unwrap_or_default();
    Some(Game {
        id: 0,
        name: listing.name,
        size: listing.size,
        magnet,
        platform: platform.to_owned(),
        runtime: platform.to_owned(),
        cover,
        cover_local: String::new(),
        summary,
        seeders: listing.seeders,
        leechers: listing.leechers,
        date: listing.date,
        category: "Games".to_owned(),
        url: listing.url,
        tags,
        previews,
    })
}

fn add_preview(previews: &mut Vec<String>, raw: &str, alt: &str, page_url: &str) {
    let candidate = raw
        .split(',')
        .next()
        .unwrap_or(raw)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim();
    if candidate.is_empty() {
        return;
    }
    let normalized = if candidate.starts_with("//") {
        format!("https:{candidate}")
    } else if candidate.starts_with("https://") || candidate.starts_with("http://") {
        candidate.to_owned()
    } else {
        let Ok(base) = reqwest::Url::parse(page_url) else {
            return;
        };
        let Ok(url) = base.join(candidate) else {
            return;
        };
        url.to_string()
    };
    let lower = normalized.to_ascii_lowercase();
    let is_screenshot = lower.contains("/ss_")
        || lower.contains("screenshot")
        || lower.contains("screenshots/")
        || alt.to_ascii_lowercase().contains("screenshot");
    if is_screenshot && !previews.iter().any(|existing| existing == &normalized) {
        previews.push(normalized);
    }
}

pub fn fetch_game_details(game: Game) -> GameDetails {
    let original = game.clone();
    let result = (|| {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(6))
            .user_agent("Gamenuxs/0.1 (+Linux game catalog)")
            .build()
            .map_err(|error| error.to_string())?;
        let mut source_urls = vec![game.url.clone()];
        if let Some(path) = game.url.strip_prefix("https://1337x.to") {
            source_urls.push(format!("https://1337x.la{path}"));
        }
        let mut last_error = "Halaman sumber tidak menyediakan metadata game.".to_owned();
        let parsed = source_urls
            .iter()
            .find_map(|url| {
                let response = match client
                    .get(url)
                    .send()
                    .and_then(reqwest::blocking::Response::error_for_status)
                {
                    Ok(response) => response,
                    Err(error) => {
                        last_error = error.to_string();
                        return None;
                    }
                };
                let body = match response.text() {
                    Ok(body) => body,
                    Err(error) => {
                        last_error = error.to_string();
                        return None;
                    }
                };
                let parsed = parse_detail(
                    &body,
                    ListingRow {
                        name: game.name.clone(),
                        url: url.clone(),
                        seeders: game.seeders,
                        leechers: game.leechers,
                        size: game.size.clone(),
                        date: game.date.clone(),
                    },
                );
                match parsed {
                    Some(parsed)
                        if !parsed.magnet.is_empty()
                            || !parsed.tags.is_empty()
                            || !parsed.previews.is_empty() =>
                    {
                        Some(parsed)
                    }
                    _ => {
                        last_error = "Halaman sumber tidak menyediakan magnet atau metadata game."
                            .to_owned();
                        None
                    }
                }
            })
            .ok_or(last_error)?;
        catalog::persist_missing_magnet(game.id, &parsed.magnet)?;
        catalog::persist_game_details(game.id, &parsed.tags, &parsed.previews, &parsed.summary)?;
        if !parsed.cover.is_empty() {
            catalog::persist_cover_url(game.id, &parsed.cover)?;
        }
        let mut updated = game;
        if !parsed.magnet.trim().is_empty() {
            updated.magnet = parsed.magnet;
        }
        if !parsed.tags.trim().is_empty() {
            updated.tags = parsed.tags;
        }
        if !parsed.previews.is_empty() {
            updated.previews = parsed.previews;
        }
        if !parsed.summary.is_empty() {
            updated.summary = parsed.summary;
        }
        Ok::<Game, String>(updated)
    })();
    match result {
        Ok(game) => GameDetails { game, error: None },
        Err(error) => GameDetails {
            game: original,
            error: Some(error),
        },
    }
}

fn structured_description_text(description: ElementRef<'_>) -> String {
    fn append(element: ElementRef<'_>, output: &mut String) {
        for child in element.children() {
            if let Some(text) = child.value().as_text() {
                output.push_str(&text.text);
                continue;
            }
            let Some(child_element) = ElementRef::wrap(child) else {
                continue;
            };
            let name = child_element.value().name();
            if name == "br" || name == "hr" {
                push_line_break(output);
                continue;
            }
            let block = matches!(
                name,
                "p" | "div"
                    | "li"
                    | "ul"
                    | "ol"
                    | "section"
                    | "article"
                    | "blockquote"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "table"
                    | "tr"
                    | "td"
            );
            if block {
                push_line_break(output);
            }
            append(child_element, output);
            if block {
                push_line_break(output);
            }
        }
    }

    fn push_line_break(output: &mut String) {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
    }

    let mut output = String::new();
    append(description, &mut output);
    output.trim().to_owned()
}

fn normalized_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

fn is_linux_game(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower.contains("linux") || lower.contains("jc141")
}

fn host_for_template(template: &str) -> String {
    let without_scheme = template.strip_prefix("https://").unwrap_or(template);
    without_scheme
        .split('/')
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn refresh_stamp_path() -> PathBuf {
    let data_dir = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    data_dir.join("gamenuxs/live-catalog-refresh")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
