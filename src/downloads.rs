use crate::catalog::Game;
use crate::library::{self, DownloadEngine, InstalledGame};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    ffi::CString,
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock, RwLock, mpsc::Sender},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const ARIA2_PORT: u16 = 6800;
const QBITTORRENT_WEBUI_PORT: u16 = 8080;
const MINIMUM_FREE_SPACE: u64 = 512 * 1024 * 1024;
const METADATA_PEER_WAIT_LIMIT: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Default)]
struct QbCredentials {
    username: String,
    password: String,
}

struct CachedQbSession {
    username: String,
    cookie: String,
    expires_at: Instant,
}

struct QbHttpResponse {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

static QB_CREDENTIALS: OnceLock<RwLock<QbCredentials>> = OnceLock::new();
static QB_SESSION: OnceLock<Mutex<Option<CachedQbSession>>> = OnceLock::new();

pub fn configure_qbittorrent(username: &str, password: &str) {
    let credentials = QB_CREDENTIALS.get_or_init(|| RwLock::new(QbCredentials::default()));
    *credentials
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = QbCredentials {
        username: username.to_owned(),
        password: password.to_owned(),
    };
    *QB_SESSION
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

#[derive(Clone, Debug)]
pub struct DownloadItem {
    pub id: u128,
    pub gid: String,
    pub port: u16,
    pub name: String,
    pub game: Game,
    pub engine: DownloadEngine,
    pub download_dir: PathBuf,
    pub status: String,
    pub percent: f64,
    pub detail: String,
}

#[derive(Debug)]
pub enum DownloadEvent {
    Progress {
        id: u128,
        gid: String,
        status: String,
        percent: f64,
        detail: String,
    },
    Finished {
        id: u128,
        success: bool,
        cancelled: bool,
        detail: String,
        installed: Option<InstalledGame>,
    },
}

pub fn start(
    game: Game,
    download_dir: PathBuf,
    library_csv: PathBuf,
    engine: DownloadEngine,
    sender: Sender<DownloadEvent>,
) -> Result<DownloadItem, String> {
    match engine {
        DownloadEngine::Aria2 => {
            start_with_progress(game, download_dir, library_csv, sender, 0.0, false)
        }
        DownloadEngine::Qbittorrent => {
            start_qbittorrent(game, download_dir, library_csv, sender, false)
        }
    }
}

pub fn retry(
    item: &DownloadItem,
    download_dir: PathBuf,
    library_csv: PathBuf,
    sender: Sender<DownloadEvent>,
) -> Result<DownloadItem, String> {
    if item.engine == DownloadEngine::Qbittorrent {
        check_free_space(&item.game, &download_dir, item.percent)?;
        return retry_qbittorrent(item, download_dir, library_csv, sender);
    }
    check_free_space(&item.game, &download_dir, item.percent)?;
    ensure_aria2(item.port)?;
    remove_failed_results(item.port, &item.game.magnet)?;
    start_with_progress(
        item.game.clone(),
        download_dir,
        library_csv,
        sender,
        item.percent,
        true,
    )
}

pub fn restore_interrupted_downloads(
    games: &[Game],
    download_dir: &Path,
    library_csv: &Path,
    sender: Sender<DownloadEvent>,
) -> Vec<DownloadItem> {
    let keys = json!([
        "gid",
        "status",
        "completedLength",
        "totalLength",
        "downloadSpeed",
        "numSeeders",
        "infoHash",
        "files"
    ]);
    let mut entries = Vec::new();
    if let Ok(active) = rpc(ARIA2_PORT, "aria2.tellActive", json!([keys.clone()])) {
        if let Some(active) = active.as_array() {
            entries.extend(active.iter().cloned());
        }
    }
    if let Ok(waiting) = rpc(
        ARIA2_PORT,
        "aria2.tellWaiting",
        json!([0, 100, keys.clone()]),
    ) {
        if let Some(waiting) = waiting.as_array() {
            entries.extend(waiting.iter().cloned());
        }
    }

    let mut restored = Vec::new();
    let mut seen_gids = HashSet::new();
    let mut seen_hashes = HashSet::new();
    for entry in entries {
        let state = entry
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(files) = entry.get("files") else {
            continue;
        };
        if !matches!(state, "active" | "waiting" | "paused") || is_metadata_only(Some(files)) {
            continue;
        }
        let Some(gid) = entry.get("gid").and_then(Value::as_str) else {
            continue;
        };
        let Some(info_hash) = entry
            .get("infoHash")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        if !seen_gids.insert(gid.to_owned()) || !seen_hashes.insert(info_hash.clone()) {
            continue;
        }
        let total = json_u64(entry.get("totalLength"));
        let game = games
            .iter()
            .filter(|game| game.magnet.to_ascii_lowercase().contains(&info_hash))
            .min_by_key(|game| {
                parse_size_bytes(&game.size)
                    .map(|size| size.abs_diff(total))
                    .unwrap_or(u64::MAX)
            })
            .cloned();
        let Some(game) = game else {
            continue;
        };
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let completed = json_u64(entry.get("completedLength"));
        let percent = if total > 0 {
            (completed as f64 * 100.0 / total as f64).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let speed = json_u64(entry.get("downloadSpeed"));
        let seeders = entry
            .get("numSeeders")
            .and_then(Value::as_str)
            .unwrap_or("0");
        let status = match state {
            "waiting" => "Menunggu",
            "paused" => "Dijeda",
            _ => "Mengunduh",
        }
        .to_owned();
        let detail = progress_detail(completed, total, speed, seeders);
        let gid = gid.to_owned();
        let item = DownloadItem {
            id,
            gid: gid.clone(),
            port: ARIA2_PORT,
            name: game.name.clone(),
            game: game.clone(),
            engine: DownloadEngine::Aria2,
            download_dir: download_dir.to_path_buf(),
            status,
            percent,
            detail,
        };
        let monitor_dir = download_dir.to_path_buf();
        let monitor_library = library_csv.to_path_buf();
        let monitor_sender = sender.clone();
        thread::spawn(move || {
            monitor_download(
                id,
                ARIA2_PORT,
                &gid,
                game,
                monitor_dir,
                monitor_library,
                monitor_sender,
            );
        });
        restored.push(item);
    }

    let qb_items =
        restore_interrupted_qbittorrent_downloads(games, download_dir, library_csv, sender.clone());
    for item in qb_items {
        if !restored
            .iter()
            .any(|existing| existing.game.magnet.eq_ignore_ascii_case(&item.game.magnet))
        {
            restored.push(item);
        }
    }

    restored
}

fn restore_interrupted_qbittorrent_downloads(
    games: &[Game],
    default_download_dir: &Path,
    library_csv: &Path,
    sender: Sender<DownloadEvent>,
) -> Vec<DownloadItem> {
    let Ok(body) = qb_request("GET", "/api/v2/torrents/info", None) else {
        return Vec::new();
    };
    let Ok(entries) = serde_json::from_slice::<Value>(&body) else {
        return Vec::new();
    };
    let Some(entries) = entries.as_array() else {
        return Vec::new();
    };
    let mut restored = Vec::new();
    for entry in entries {
        let Some(hash) = entry.get("hash").and_then(Value::as_str) else {
            continue;
        };
        let size = json_u64(entry.get("size"));
        let Some(game) = games
            .iter()
            .filter(|game| {
                magnet_info_hash(&game.magnet)
                    .map(|game_hash| game_hash.eq_ignore_ascii_case(hash))
                    .unwrap_or(false)
            })
            .min_by_key(|game| {
                parse_size_bytes(&game.size)
                    .map(|game_size| game_size.abs_diff(size))
                    .unwrap_or(u64::MAX)
            })
            .cloned()
        else {
            continue;
        };
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let percent = entry
            .get("progress")
            .and_then(Value::as_f64)
            .unwrap_or_default()
            * 100.0;
        if matches!(state, "error" | "missingFiles")
            || percent >= 100.0
            || matches!(state, "uploading" | "stalledUP" | "forcedUP" | "queuedUP")
        {
            continue;
        }
        let download_dir = entry
            .get("save_path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_download_dir.to_path_buf());
        let status = if state.starts_with("paused") {
            "Dijeda"
        } else if state.starts_with("queued") || state.starts_with("checking") {
            "Menunggu"
        } else {
            "Mengunduh"
        }
        .to_owned();
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let speed = json_u64(entry.get("dlspeed"));
        let seeds = entry.get("num_seeds").map(value_string).unwrap_or_default();
        let completed = size.saturating_sub(json_u64(entry.get("amount_left")));
        let detail = format!(
            "{} / {} · {} · {seeds} seeder",
            format_bytes(completed),
            format_bytes(size),
            if speed > 0 {
                format!("{}/s", format_bytes(speed))
            } else {
                "menunggu data".to_owned()
            }
        );
        let monitor_game = game.clone();
        let monitor_hash = hash.to_owned();
        let monitor_dir = download_dir.clone();
        let monitor_library = library_csv.to_path_buf();
        let monitor_sender = sender.clone();
        thread::spawn(move || {
            monitor_qbittorrent(
                id,
                &monitor_hash,
                monitor_game,
                monitor_dir,
                monitor_library,
                monitor_sender,
            );
        });
        restored.push(DownloadItem {
            id,
            gid: hash.to_owned(),
            port: QBITTORRENT_WEBUI_PORT,
            name: game.name.clone(),
            game,
            engine: DownloadEngine::Qbittorrent,
            download_dir,
            status,
            percent: percent.clamp(0.0, 100.0),
            detail,
        });
    }
    restored
}

fn remove_failed_results(port: u16, magnet: &str) -> Result<(), String> {
    let info_hash = magnet_info_hash(magnet).ok_or_else(|| {
        "Magnet tidak menyertakan identitas torrent yang bisa dilanjutkan.".to_owned()
    })?;
    let stopped = rpc(
        port,
        "aria2.tellStopped",
        json!([-1, 100, ["gid", "status", "infoHash"]]),
    )?;
    let entries = stopped
        .as_array()
        .ok_or_else(|| "aria2c tidak mengembalikan daftar unduhan gagal yang valid.".to_owned())?;
    for entry in entries {
        if entry.get("status").and_then(Value::as_str) != Some("error")
            || entry
                .get("infoHash")
                .and_then(Value::as_str)
                .map(|hash| !hash.eq_ignore_ascii_case(&info_hash))
                .unwrap_or(true)
        {
            continue;
        }
        if let Some(gid) = entry.get("gid").and_then(Value::as_str) {
            rpc(port, "aria2.removeDownloadResult", json!([gid]))?;
        }
    }
    Ok(())
}

fn magnet_info_hash(magnet: &str) -> Option<String> {
    let lower = magnet.to_ascii_lowercase();
    let start = lower.find("urn:btih:")? + "urn:btih:".len();
    let hash = lower[start..].split(['&', '?']).next()?;
    if hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(hash.to_owned());
    }
    if hash.len() == 32 {
        return decode_base32_info_hash(hash);
    }
    None
}

fn decode_base32_info_hash(input: &str) -> Option<String> {
    let mut buffer = 0_u32;
    let mut bits = 0_u8;
    let mut bytes = Vec::with_capacity(20);
    for character in input.bytes() {
        let upper = character.to_ascii_uppercase();
        let value = match upper {
            b'A'..=b'Z' => upper - b'A',
            b'2'..=b'7' => upper - b'2' + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | u32::from(value);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
            buffer &= (1_u32 << bits).saturating_sub(1);
        }
    }
    if bytes.len() != 20 {
        return None;
    }
    Some(
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>(),
    )
}

fn start_with_progress(
    game: Game,
    download_dir: PathBuf,
    library_csv: PathBuf,
    sender: Sender<DownloadEvent>,
    completed_percent: f64,
    resume_existing: bool,
) -> Result<DownloadItem, String> {
    if !(game.magnet.starts_with("magnet:")
        || game.magnet.starts_with("https://")
        || game.magnet.starts_with("http://"))
    {
        return Err("Katalog tidak menyediakan magnet atau URL torrent yang valid.".to_owned());
    }

    fs::create_dir_all(&download_dir)
        .map_err(|e| format!("Tidak bisa menyiapkan folder game: {e}"))?;
    check_free_space(&game, &download_dir, completed_percent)?;
    ensure_aria2(ARIA2_PORT)?;

    let options = json!({
        "dir": download_dir.to_string_lossy(),
        "continue": "true",
        "bt-save-metadata": "true",
        "bt-load-saved-metadata": "true",
        "bt-metadata-only": "false",
        "bt-stop-timeout": "3600",
        "bt-max-peers": "200",
        "seed-time": "0",
        "max-upload-limit": "0",
        "bt-request-peer-speed-limit": "100K",
        "allow-overwrite": "false",
        "auto-file-renaming": if resume_existing { "false" } else { "true" },
        "file-allocation": "none",
        "follow-torrent": "true",
        "enable-dht": "true",
        "enable-peer-exchange": "true",
        "bt-enable-lpd": "true"
    });
    let result = rpc(ARIA2_PORT, "aria2.addUri", json!([[game.magnet], options]))?;
    let gid = result
        .as_str()
        .ok_or_else(|| "aria2c tidak mengembalikan ID unduhan.".to_owned())?
        .to_owned();
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let game_name = game.name.clone();
    let tx = sender;
    let monitor_game = game.clone();
    let monitor_gid = gid.clone();
    let monitor_dir = download_dir.clone();
    thread::spawn(move || {
        monitor_download(
            id,
            ARIA2_PORT,
            &monitor_gid,
            monitor_game,
            monitor_dir,
            library_csv,
            tx,
        );
    });

    Ok(DownloadItem {
        id,
        gid,
        port: ARIA2_PORT,
        name: game_name,
        game,
        engine: DownloadEngine::Aria2,
        download_dir,
        status: "Mengunduh".to_owned(),
        percent: 0.0,
        detail: "Terhubung ke aria2c; menunggu metadata dan peer…".to_owned(),
    })
}

fn start_qbittorrent(
    game: Game,
    download_dir: PathBuf,
    library_csv: PathBuf,
    sender: Sender<DownloadEvent>,
    resume_existing: bool,
) -> Result<DownloadItem, String> {
    if !(game.magnet.starts_with("magnet:")
        || game.magnet.starts_with("https://")
        || game.magnet.starts_with("http://"))
    {
        return Err("Katalog tidak menyediakan magnet atau URL torrent yang valid.".to_owned());
    }
    let info_hash = magnet_info_hash(&game.magnet).ok_or_else(|| {
        "qBittorrent perlu magnet berisi info hash untuk memantau progres game.".to_owned()
    })?;
    qbittorrent_version()?;

    let existing = qb_torrent_info(&info_hash)?;
    let download_dir = existing
        .as_ref()
        .and_then(|torrent| torrent.get("save_path"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or(download_dir);
    fs::create_dir_all(&download_dir)
        .map_err(|error| format!("Tidak bisa menyiapkan folder game: {error}"))?;
    let completed_percent = existing
        .as_ref()
        .and_then(|torrent| torrent.get("progress"))
        .and_then(Value::as_f64)
        .map(|progress| progress * 100.0)
        .unwrap_or_default();
    check_free_space(
        &game,
        &download_dir,
        if resume_existing {
            completed_percent
        } else {
            0.0
        },
    )?;

    if existing.is_none() {
        let save_path = download_dir.to_string_lossy().into_owned();
        let fields = [
            ("urls", game.magnet.as_str()),
            ("savepath", save_path.as_str()),
            ("paused", "false"),
            ("autoTMM", "false"),
        ];
        qb_post("/api/v2/torrents/add", &fields)?;
    } else {
        qb_post("/api/v2/torrents/start", &[("hashes", info_hash.as_str())])?;
    }

    let mut found = false;
    for _ in 0..30 {
        if qb_torrent_info(&info_hash)?.is_some() {
            found = true;
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
    if !found {
        return Err(
            "qBittorrent menerima torrent, tetapi belum menampilkannya di antrean.".to_owned(),
        );
    }

    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let monitor_game = game.clone();
    let monitor_hash = info_hash.clone();
    let monitor_dir = download_dir.clone();
    let monitor_library = library_csv;
    let monitor_sender = sender;
    thread::spawn(move || {
        monitor_qbittorrent(
            id,
            &monitor_hash,
            monitor_game,
            monitor_dir,
            monitor_library,
            monitor_sender,
        );
    });

    Ok(DownloadItem {
        id,
        gid: info_hash,
        port: QBITTORRENT_WEBUI_PORT,
        name: game.name.clone(),
        game,
        engine: DownloadEngine::Qbittorrent,
        download_dir,
        status: if resume_existing {
            "Melanjutkan"
        } else {
            "Mengunduh"
        }
        .to_owned(),
        percent: 0.0,
        detail: "Terhubung ke qBittorrent; mengambil status torrent…".to_owned(),
    })
}

fn retry_qbittorrent(
    item: &DownloadItem,
    download_dir: PathBuf,
    library_csv: PathBuf,
    sender: Sender<DownloadEvent>,
) -> Result<DownloadItem, String> {
    let Some(info) = qb_torrent_info(&item.gid)? else {
        return start_qbittorrent(item.game.clone(), download_dir, library_csv, sender, true);
    };
    if matches!(
        info.get("state").and_then(Value::as_str),
        Some("error" | "missingFiles")
    ) {
        qb_post("/api/v2/torrents/recheck", &[("hashes", item.gid.as_str())])?;
    }
    start_qbittorrent(item.game.clone(), download_dir, library_csv, sender, true)
}

fn qbittorrent_version() -> Result<String, String> {
    let body = qb_request("GET", "/api/v2/app/version", None)?;
    let version = String::from_utf8_lossy(&body).trim().to_owned();
    if version.is_empty() {
        Err("WebUI qBittorrent aktif tetapi tidak mengembalikan versi.".to_owned())
    } else {
        Ok(version)
    }
}

fn qb_torrent_info(hash: &str) -> Result<Option<Value>, String> {
    let body = qb_request("GET", &format!("/api/v2/torrents/info?hashes={hash}"), None)?;
    let entries: Value = serde_json::from_slice(&body)
        .map_err(|error| format!("Jawaban daftar torrent qBittorrent tidak valid: {error}"))?;
    let Some(entries) = entries.as_array() else {
        return Ok(None);
    };
    Ok(entries.first().cloned())
}

fn qb_post(path: &str, fields: &[(&str, &str)]) -> Result<(), String> {
    let body = qb_request("POST", path, Some(fields))?;
    if String::from_utf8_lossy(&body)
        .trim()
        .eq_ignore_ascii_case("fails.")
    {
        return Err(format!("qBittorrent menolak perintah pada {path}."));
    }
    Ok(())
}

fn qb_request(
    method: &str,
    path: &str,
    fields: Option<&[(&str, &str)]>,
) -> Result<Vec<u8>, String> {
    let credentials = QB_CREDENTIALS
        .get_or_init(|| RwLock::new(QbCredentials::default()))
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if credentials.password.is_empty() {
        let response = qb_http_request(method, path, fields, None)?;
        return check_qb_response(response, path);
    }

    let cookie = qb_session_cookie(&credentials)?;
    let response = qb_http_request(method, path, fields, Some(&cookie))?;
    if matches!(response.status, 401 | 403) {
        clear_qb_session();
        let refreshed_cookie = qb_session_cookie(&credentials)?;
        return check_qb_response(
            qb_http_request(method, path, fields, Some(&refreshed_cookie))?,
            path,
        );
    }
    check_qb_response(response, path)
}

fn qb_session_cookie(credentials: &QbCredentials) -> Result<String, String> {
    let session = QB_SESSION.get_or_init(|| Mutex::new(None));
    let mut cached = session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cached_session) = cached.as_ref()
        && cached_session.username == credentials.username
        && cached_session.expires_at > Instant::now()
    {
        return Ok(cached_session.cookie.clone());
    }

    let fields = [
        ("username", credentials.username.as_str()),
        ("password", credentials.password.as_str()),
    ];
    let response = qb_http_request("POST", "/api/v2/auth/login", Some(&fields), None)?;
    let response_body = String::from_utf8_lossy(&response.body);
    if !(200..300).contains(&response.status) || !response_body.trim().eq_ignore_ascii_case("Ok.") {
        return Err(format!(
            "Login WebUI qBittorrent gagal (HTTP {}). Periksa nama pengguna dan kata sandi.",
            response.status
        ));
    }
    let cookie = response
        .headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("set-cookie").then(|| {
                value
                    .trim()
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            })
        })
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "WebUI qBittorrent tidak mengirim cookie sesi.".to_owned())?;
    *cached = Some(CachedQbSession {
        username: credentials.username.clone(),
        cookie: cookie.clone(),
        expires_at: Instant::now() + Duration::from_secs(25 * 60),
    });
    Ok(cookie)
}

fn clear_qb_session() {
    *QB_SESSION
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn check_qb_response(response: QbHttpResponse, path: &str) -> Result<Vec<u8>, String> {
    if !(200..300).contains(&response.status) {
        let hint = if matches!(response.status, 401 | 403) {
            " Periksa akun WebUI dan alamat tepercaya qBittorrent."
        } else {
            ""
        };
        return Err(format!(
            "qBittorrent WebUI membalas HTTP {} pada {path}.{hint} {}",
            response.status,
            String::from_utf8_lossy(&response.body).trim()
        ));
    }
    Ok(response.body)
}

fn qb_http_request(
    method: &str,
    path: &str,
    fields: Option<&[(&str, &str)]>,
    cookie: Option<&str>,
) -> Result<QbHttpResponse, String> {
    let address = SocketAddr::from(([127, 0, 0, 1], QBITTORRENT_WEBUI_PORT));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).map_err(|_| {
        "qBittorrent WebUI belum merespons di 127.0.0.1:8080. Aktifkan WebUI qBittorrent lalu coba lagi.".to_owned()
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .map_err(|error| format!("Tidak bisa mengatur koneksi qBittorrent: {error}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(4)))
        .map_err(|error| format!("Tidak bisa mengatur koneksi qBittorrent: {error}"))?;

    let body = fields.map(encode_form).unwrap_or_default();
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{QBITTORRENT_WEBUI_PORT}\r\nConnection: close\r\nAccept: */*\r\nUser-Agent: Gamenuxs\r\nReferer: http://127.0.0.1:{QBITTORRENT_WEBUI_PORT}/\r\n"
    );
    if method != "GET" {
        request.push_str(&format!(
            "Origin: http://127.0.0.1:{QBITTORRENT_WEBUI_PORT}\r\n"
        ));
    }
    if let Some(cookie) = cookie {
        request.push_str(&format!("Cookie: {cookie}\r\n"));
    }
    if fields.is_some() {
        request.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
    }
    request.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.write_all(&body))
        .map_err(|error| format!("Gagal mengirim permintaan ke qBittorrent: {error}"))?;

    let response = read_http_response(&mut stream)?;
    let split_at = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "Jawaban WebUI qBittorrent bukan HTTP yang valid.".to_owned())?;
    let headers = String::from_utf8_lossy(&response[..split_at]).to_string();
    let status_line = headers.lines().next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or_default();
    let body_start = split_at + 4;
    let response_body = if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(&response[body_start..])?
    } else {
        response[body_start..].to_vec()
    };
    Ok(QbHttpResponse {
        status,
        headers,
        body: response_body,
    })
}

fn read_http_response(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut response = Vec::new();
    let mut buffer = [0_u8; 8192];
    let split_at = loop {
        if let Some(split_at) = response.windows(4).position(|window| window == b"\r\n\r\n") {
            break split_at;
        }
        let read = stream
            .read(&mut buffer)
            .map_err(|error| format!("Tidak bisa membaca jawaban qBittorrent: {error}"))?;
        if read == 0 {
            return Err(
                "Jawaban WebUI qBittorrent berhenti sebelum header HTTP lengkap.".to_owned(),
            );
        }
        response.extend_from_slice(&buffer[..read]);
    };

    let headers = String::from_utf8_lossy(&response[..split_at]);
    let body_start = split_at + 4;
    if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        while !chunked_body_is_complete(&response[body_start..]) {
            let read = stream
                .read(&mut buffer)
                .map_err(|error| format!("Tidak bisa membaca jawaban qBittorrent: {error}"))?;
            if read == 0 {
                return Err("Isi jawaban chunked qBittorrent terpotong.".to_owned());
            }
            response.extend_from_slice(&buffer[..read]);
        }
    } else if let Some(content_length) = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())
            .flatten()
    }) {
        let expected_length = body_start.saturating_add(content_length);
        while response.len() < expected_length {
            let remaining = (expected_length - response.len()).min(buffer.len());
            let read = stream
                .read(&mut buffer[..remaining])
                .map_err(|error| format!("Tidak bisa membaca jawaban qBittorrent: {error}"))?;
            if read == 0 {
                return Err("Isi jawaban qBittorrent lebih pendek dari Content-Length.".to_owned());
            }
            response.extend_from_slice(&buffer[..read]);
        }
        response.truncate(expected_length);
    } else {
        stream
            .read_to_end(&mut response)
            .map_err(|error| format!("Tidak bisa membaca jawaban qBittorrent: {error}"))?;
    }

    Ok(response)
}

fn chunked_body_is_complete(mut body: &[u8]) -> bool {
    loop {
        let Some(line_end) = body.windows(2).position(|window| window == b"\r\n") else {
            return false;
        };
        let Ok(size_text) = std::str::from_utf8(&body[..line_end]) else {
            return false;
        };
        let Ok(size) = usize::from_str_radix(size_text.split(';').next().unwrap_or("0"), 16) else {
            return false;
        };
        body = &body[line_end + 2..];
        if size == 0 {
            return body.starts_with(b"\r\n")
                || body.windows(4).any(|window| window == b"\r\n\r\n");
        }
        if body.len() < size + 2 || &body[size..size + 2] != b"\r\n" {
            return false;
        }
        body = &body[size + 2..];
    }
}

fn encode_form(fields: &[(&str, &str)]) -> Vec<u8> {
    let mut output = String::new();
    for (index, (key, value)) in fields.iter().enumerate() {
        if index != 0 {
            output.push('&');
        }
        encode_form_part(key, &mut output);
        output.push('=');
        encode_form_part(value, &mut output);
    }
    output.into_bytes()
}

fn encode_form_part(input: &str, output: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'*') {
            output.push(byte as char);
        } else if byte == b' ' {
            output.push('+');
        } else {
            output.push('%');
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
}

fn monitor_qbittorrent(
    id: u128,
    hash: &str,
    game: Game,
    download_dir: PathBuf,
    library_csv: PathBuf,
    sender: Sender<DownloadEvent>,
) {
    let mut missing_polls = 0;
    loop {
        match qb_torrent_info(hash) {
            Ok(Some(info)) => {
                missing_polls = 0;
                let state = info
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let progress = info.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
                let percent = (progress * 100.0).clamp(0.0, 100.0);
                let speed = json_u64(info.get("dlspeed"));
                let seeds = info.get("num_seeds").map(value_string).unwrap_or_default();
                let completed =
                    json_u64(info.get("size")).saturating_sub(json_u64(info.get("amount_left")));
                let total = json_u64(info.get("size"));
                let detail = if total == 0 {
                    format!("Mengambil metadata torrent… · {seeds} seeder")
                } else {
                    format!(
                        "{} / {} · {} · {seeds} seeder",
                        format_bytes(completed),
                        format_bytes(total),
                        if speed > 0 {
                            format!("{}/s", format_bytes(speed))
                        } else {
                            "menunggu data".to_owned()
                        }
                    )
                };
                if state == "error" || state == "missingFiles" {
                    let error = info
                        .get("stateMessage")
                        .and_then(Value::as_str)
                        .unwrap_or(state);
                    let _ = sender.send(DownloadEvent::Finished {
                        id,
                        success: false,
                        cancelled: false,
                        detail: format!("Unduhan qBittorrent gagal: {error}"),
                        installed: None,
                    });
                    return;
                }
                if progress >= 1.0 {
                    let (detail, installed) = match install_download(
                        &game,
                        &download_dir,
                        &library_csv,
                    ) {
                        Ok(installed) => (
                            "Game selesai diunduh, diekstrak, dan ditambahkan ke Library Gamenuxs."
                                .to_owned(),
                            Some(installed),
                        ),
                        Err(error) => (
                            format!(
                                "Unduhan selesai, tetapi pemasangan otomatis belum berhasil: {error}"
                            ),
                            None,
                        ),
                    };
                    let _ = sender.send(DownloadEvent::Finished {
                        id,
                        success: true,
                        cancelled: false,
                        detail,
                        installed,
                    });
                    return;
                }
                let display_status = if state.starts_with("paused") {
                    "Dijeda"
                } else if state.starts_with("queued")
                    || state.starts_with("checking")
                    || state == "metaDL"
                {
                    "Menunggu"
                } else {
                    "Mengunduh"
                };
                let _ = sender.send(DownloadEvent::Progress {
                    id,
                    gid: hash.to_owned(),
                    status: display_status.to_owned(),
                    percent,
                    detail,
                });
            }
            Ok(None) => {
                missing_polls += 1;
                if missing_polls >= 8 {
                    let _ = sender.send(DownloadEvent::Finished {
                        id,
                        success: false,
                        cancelled: true,
                        detail: "Torrent tidak lagi ada di daftar qBittorrent.".to_owned(),
                        installed: None,
                    });
                    return;
                }
            }
            Err(error) => {
                missing_polls += 1;
                if missing_polls >= 6 {
                    let _ = sender.send(DownloadEvent::Finished {
                        id,
                        success: false,
                        cancelled: false,
                        detail: error,
                        installed: None,
                    });
                    return;
                }
            }
        }
        thread::sleep(Duration::from_secs(2));
    }
}

pub fn check_qbittorrent() -> Result<String, String> {
    qbittorrent_version()
}

fn value_string(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_i64().map(|number| number.to_string()))
        .unwrap_or_else(|| "0".to_owned())
}

pub fn pause(item: &DownloadItem) -> Result<(), String> {
    if item.engine == DownloadEngine::Qbittorrent {
        return qb_post("/api/v2/torrents/stop", &[("hashes", item.gid.as_str())]);
    }
    let gid = download_control_gid(item);
    rpc(item.port, "aria2.pause", json!([gid]))?;
    Ok(())
}

pub fn resume(item: &DownloadItem) -> Result<(), String> {
    if item.engine == DownloadEngine::Qbittorrent {
        return qb_post("/api/v2/torrents/start", &[("hashes", item.gid.as_str())]);
    }
    let gid = download_control_gid(item);
    rpc(item.port, "aria2.unpause", json!([gid]))?;
    Ok(())
}

pub fn cancel(item: &DownloadItem) -> Result<(), String> {
    if item.engine == DownloadEngine::Qbittorrent {
        return qb_post(
            "/api/v2/torrents/delete",
            &[("hashes", item.gid.as_str()), ("deleteFiles", "false")],
        );
    }
    let payload_gid = download_control_gid(item);
    let mut gids = vec![payload_gid];
    if !gids.iter().any(|gid| gid == &item.gid) {
        gids.push(item.gid.clone());
    }
    let mut errors = Vec::new();
    for gid in gids {
        if let Err(error) = remove_gid(item.port, &gid) {
            errors.push(error);
        }
    }
    if let Some(info_hash) = magnet_info_hash(&item.game.magnet)
        && let Err(error) = remove_stopped_results_for_hash(item.port, &info_hash)
    {
        errors.push(error);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Tidak bisa membatalkan unduhan: {}",
            errors.join("; ")
        ))
    }
}

fn remove_stopped_results_for_hash(port: u16, info_hash: &str) -> Result<(), String> {
    let stopped = rpc(
        port,
        "aria2.tellStopped",
        json!([-1, 100, ["gid", "infoHash"]]),
    )?;
    let entries = stopped
        .as_array()
        .ok_or_else(|| "aria2c tidak mengembalikan riwayat unduhan yang valid.".to_owned())?;
    for entry in entries {
        if !entry
            .get("infoHash")
            .and_then(Value::as_str)
            .map(|hash| hash.eq_ignore_ascii_case(info_hash))
            .unwrap_or(false)
        {
            continue;
        }
        if let Some(gid) = entry.get("gid").and_then(Value::as_str) {
            match rpc(port, "aria2.removeDownloadResult", json!([gid])) {
                Ok(_) => {}
                Err(error) if is_missing_download(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn remove_gid(port: u16, gid: &str) -> Result<(), String> {
    match rpc(port, "aria2.remove", json!([gid])) {
        Ok(_) => Ok(()),
        Err(remove_error) => match rpc(port, "aria2.removeDownloadResult", json!([gid])) {
            Ok(_) => Ok(()),
            Err(result_error) if is_missing_download(&result_error) => Ok(()),
            Err(result_error) => Err(format!("{remove_error}; {result_error}")),
        },
    }
}

fn is_missing_download(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("not found") || error.contains("not in the download list")
}

fn check_free_space(game: &Game, directory: &Path, completed_percent: f64) -> Result<(), String> {
    let available = available_bytes(directory)?;
    let total = parse_size_bytes(&game.size);
    let needed = total.map(|total| {
        let remaining =
            (total as f64 * (1.0 - completed_percent.clamp(0.0, 100.0) / 100.0)).ceil() as u64;
        remaining.saturating_add((remaining / 10).max(MINIMUM_FREE_SPACE))
    });
    let required = needed.unwrap_or(MINIMUM_FREE_SPACE);

    if available < required {
        let estimate = total
            .map(|bytes| format!("Perkiraan ukuran game: {}. ", format_bytes(bytes)))
            .unwrap_or_default();
        return Err(format!(
            "Ruang disk belum cukup untuk mengunduh {}. {estimate}Ruang yang tersedia: {}; diperlukan sekitar {} termasuk cadangan 10% (minimal 512 MiB). Bebaskan ruang di perangkat, lalu tekan Lanjutkan.",
            game.name,
            format_bytes(available),
            format_bytes(required),
        ));
    }
    Ok(())
}

fn available_bytes(directory: &Path) -> Result<u64, String> {
    let path = CString::new(directory.as_os_str().as_bytes())
        .map_err(|_| "Lokasi unduhan mengandung karakter jalur yang tidak valid.".to_owned())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stats` points to writable storage for statvfs.
    let result = unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(format!(
            "Tidak bisa memeriksa ruang kosong di {}: {}",
            directory.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: statvfs initialized `stats` after returning success.
    let stats = unsafe { stats.assume_init() };
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

fn parse_size_bytes(size: &str) -> Option<u64> {
    let normalized = size.trim().replace(',', ".");
    let number_end = normalized
        .char_indices()
        .find(|(_, character)| !character.is_ascii_digit() && *character != '.')
        .map(|(index, _)| index)
        .unwrap_or(normalized.len());
    let value = normalized[..number_end].trim().parse::<f64>().ok()?;
    let unit = normalized[number_end..].trim().to_ascii_lowercase();
    if !value.is_finite() || value <= 0.0 {
        return None;
    }

    let power = match unit.as_str() {
        "b" | "byte" | "bytes" => return Some(value.round() as u64),
        "kb" | "k" | "kib" => 1,
        "mb" | "m" | "mib" => 2,
        "gb" | "g" | "gib" => 3,
        "tb" | "t" | "tib" => 4,
        "" => return None,
        _ => return None,
    };
    // Catalog GB estimates follow aria2's binary torrent-size convention.
    let base: f64 = 1024.0;
    Some((value * base.powi(power)).ceil() as u64)
}

fn ensure_aria2(port: u16) -> Result<(), String> {
    if rpc(port, "aria2.getVersion", json!([])).is_ok() {
        return Ok(());
    }

    let address = SocketAddr::from(([127, 0, 0, 1], port));
    if TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_ok() {
        return Err(format!(
            "Port {port} sudah dipakai layanan lain. Hentikan layanan itu atau ubah port aria2 Gamenuxs."
        ));
    }

    Command::new("aria2c")
        .args([
            "--no-conf=true",
            "--enable-rpc=true",
            "--rpc-listen-all=false",
            "--rpc-allow-origin-all=false",
            "--rpc-listen-port=6800",
            "--daemon=true",
            "--enable-dht=true",
            "--enable-peer-exchange=true",
            "--bt-enable-lpd=true",
            "--bt-max-peers=200",
            "--seed-time=0",
            "--max-upload-limit=0",
            "--console-log-level=warn",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Gagal menjalankan daemon aria2c: {e}"))?
        .success()
        .then_some(())
        .ok_or_else(|| "aria2c gagal memulai daemon RPC.".to_owned())?;

    for _ in 0..40 {
        thread::sleep(Duration::from_millis(150));
        if rpc(port, "aria2.getVersion", json!([])).is_ok() {
            return Ok(());
        }
    }
    Err("Daemon aria2c tidak merespons di 127.0.0.1:6800.".to_owned())
}

fn rpc(port: u16, method: &str, params: Value) -> Result<Value, String> {
    let request_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "gamenuxs",
        "method": method,
        "params": params,
    }))
    .map_err(|e| format!("Tidak bisa menyiapkan permintaan aria2c: {e}"))?;

    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
        .map_err(|e| format!("Tidak bisa terhubung ke aria2c RPC: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| format!("Tidak bisa mengatur timeout aria2c: {e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| format!("Tidak bisa mengatur timeout aria2c: {e}"))?;

    let header = format!(
        "POST /jsonrpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        request_body.len()
    );
    stream
        .write_all(header.as_bytes())
        .and_then(|_| stream.write_all(&request_body))
        .map_err(|e| format!("Gagal mengirim perintah aria2c: {e}"))?;

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|e| format!("Tidak bisa membaca jawaban aria2c: {e}"))?;
    let split_at = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "Jawaban aria2c bukan HTTP yang valid.".to_owned())?;
    let headers = String::from_utf8_lossy(&response[..split_at]);
    if !headers.lines().next().unwrap_or_default().contains(" 200 ") {
        return Err(format!(
            "aria2c RPC mengembalikan status HTTP yang gagal: {}",
            headers.lines().next().unwrap_or_default()
        ));
    }
    let body_start = split_at + 4;
    let body = if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(&response[body_start..])?
    } else {
        response[body_start..].to_vec()
    };
    let value: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("Jawaban JSON aria2c tidak bisa dibaca: {e}"))?;
    if let Some(error) = value.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Kesalahan aria2c yang tidak diketahui");
        return Err(format!("aria2c RPC {code}: {message}"));
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| "Jawaban aria2c tidak memiliki hasil.".to_owned())
}

fn decode_chunked(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    let mut remaining = input;
    loop {
        let line_end = remaining
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| "Format HTTP chunk aria2c terpotong.".to_owned())?;
        let size_text = std::str::from_utf8(&remaining[..line_end])
            .map_err(|e| format!("Ukuran chunk HTTP tidak valid: {e}"))?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("0"), 16)
            .map_err(|e| format!("Ukuran chunk HTTP tidak valid: {e}"))?;
        remaining = &remaining[line_end + 2..];
        if size == 0 {
            return Ok(output);
        }
        if remaining.len() < size + 2 {
            return Err("Isi chunk HTTP aria2c terpotong.".to_owned());
        }
        output.extend_from_slice(&remaining[..size]);
        remaining = &remaining[size + 2..];
    }
}

fn download_control_gid(item: &DownloadItem) -> String {
    if is_active_payload_gid(item.port, &item.gid) {
        return item.gid.clone();
    }
    magnet_info_hash(&item.game.magnet)
        .and_then(|info_hash| find_payload_gid(item.port, &item.gid, &info_hash, false))
        .unwrap_or_else(|| item.gid.clone())
}

fn is_active_payload_gid(port: u16, gid: &str) -> bool {
    let Ok(status) = rpc(port, "aria2.tellStatus", json!([gid, ["status", "files"]])) else {
        return false;
    };
    matches!(
        status.get("status").and_then(Value::as_str),
        Some("active" | "waiting" | "paused")
    ) && !is_metadata_only(status.get("files"))
}

fn find_payload_gid(
    port: u16,
    excluded_gid: &str,
    info_hash: &str,
    include_stopped: bool,
) -> Option<String> {
    let keys = json!(["gid", "status", "infoHash", "files"]);
    let mut entries = Vec::new();
    if let Ok(active) = rpc(port, "aria2.tellActive", json!([keys.clone()])) {
        if let Some(active) = active.as_array() {
            entries.extend(active.iter().cloned());
        }
    }
    if let Ok(waiting) = rpc(port, "aria2.tellWaiting", json!([0, 100, keys.clone()])) {
        if let Some(waiting) = waiting.as_array() {
            entries.extend(waiting.iter().cloned());
        }
    }
    if include_stopped {
        if let Ok(stopped) = rpc(port, "aria2.tellStopped", json!([-1, 100, keys])) {
            if let Some(stopped) = stopped.as_array() {
                entries.extend(stopped.iter().cloned());
            }
        }
    }

    entries
        .into_iter()
        .filter_map(|entry| {
            let gid = entry.get("gid").and_then(Value::as_str)?;
            let state = entry.get("status").and_then(Value::as_str)?;
            let found_hash = entry.get("infoHash").and_then(Value::as_str)?;
            let files = entry.get("files")?;
            if gid == excluded_gid
                || !found_hash.eq_ignore_ascii_case(info_hash)
                || is_metadata_only(Some(files))
            {
                return None;
            }
            let priority = match state {
                "active" => 0,
                "waiting" => 1,
                "paused" => 2,
                "complete" if include_stopped => 3,
                "error" if include_stopped => 4,
                _ => return None,
            };
            Some((priority, gid.to_owned()))
        })
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, gid)| gid)
}

fn progress_detail(completed: u64, total: u64, speed: u64, peers: &str) -> String {
    if total == 0 {
        format!("Mengambil metadata torrent… · {peers} seeder")
    } else {
        format!(
            "{} / {} · {} · {peers} seeder",
            format_bytes(completed),
            format_bytes(total),
            if speed > 0 {
                format!("{}/s", format_bytes(speed))
            } else {
                "menunggu data".to_owned()
            }
        )
    }
}

fn monitor_download(
    id: u128,
    port: u16,
    gid: &str,
    game: Game,
    download_dir: PathBuf,
    library_csv: PathBuf,
    sender: Sender<DownloadEvent>,
) {
    let mut gid = gid.to_owned();
    let keys = json!([
        "status",
        "infoHash",
        "completedLength",
        "totalLength",
        "downloadSpeed",
        "numSeeders",
        "errorMessage",
        "files"
    ]);
    let mut transient_errors = 0;
    let mut metadata_wait_started = None;
    loop {
        match rpc(port, "aria2.tellStatus", json!([gid, keys.clone()])) {
            Ok(status) => {
                transient_errors = 0;
                let state = status
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("active");
                let completed = json_u64(status.get("completedLength"));
                let total = json_u64(status.get("totalLength"));
                let speed = json_u64(status.get("downloadSpeed"));
                let peers = status
                    .get("numSeeders")
                    .and_then(Value::as_str)
                    .unwrap_or("0");
                let percent = if total > 0 {
                    (completed as f64 * 100.0 / total as f64).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                let display_status = match state {
                    "waiting" => "Menunggu",
                    "paused" => "Dijeda",
                    _ => "Mengunduh",
                };
                let detail = progress_detail(completed, total, speed, peers);

                match state {
                    "active" | "waiting" | "paused" => {
                        let _ = sender.send(DownloadEvent::Progress {
                            id,
                            gid: gid.clone(),
                            status: display_status.to_owned(),
                            percent,
                            detail,
                        });
                    }
                    "complete" => {
                        if is_metadata_only(status.get("files")) {
                            let info_hash = status
                                .get("infoHash")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if let Some(payload_gid) = find_payload_gid(port, &gid, info_hash, true)
                            {
                                gid = payload_gid;
                                metadata_wait_started = None;
                                let _ = sender.send(DownloadEvent::Progress {
                                    id,
                                    gid: gid.clone(),
                                    status: "Mengunduh".to_owned(),
                                    percent: 0.0,
                                    detail: "Metadata diterima; mengikuti unduhan file game."
                                        .to_owned(),
                                });
                                continue;
                            }
                            let waiting_since =
                                metadata_wait_started.get_or_insert_with(Instant::now);
                            if waiting_since.elapsed() >= METADATA_PEER_WAIT_LIMIT {
                                let _ = rpc(port, "aria2.remove", json!([gid]));
                                let _ = sender.send(DownloadEvent::Finished {
                                    id,
                                    success: false,
                                    cancelled: false,
                                    detail: "aria2 menerima metadata, tetapi tidak menemukan peer yang menyediakan file setelah 15 menit. Coba lanjutkan lagi atau gunakan qBittorrent.".to_owned(),
                                    installed: None,
                                });
                                return;
                            }
                            let _ = sender.send(DownloadEvent::Progress {
                                id,
                                gid: gid.clone(),
                                status: "Menunggu peer".to_owned(),
                                percent: 0.0,
                                detail:
                                    "Metadata diterima; aria2 sedang mencari unduhan file dan peer."
                                        .to_owned(),
                            });
                        } else {
                            let (detail, installed) = match install_download(
                                &game,
                                &download_dir,
                                &library_csv,
                            ) {
                                Ok(installed) => (
                                    "Game selesai diunduh, diekstrak, dan ditambahkan ke Library Gamenuxs.".to_owned(),
                                    Some(installed),
                                ),
                                Err(error) => (
                                    format!("Unduhan selesai, tetapi pemasangan otomatis belum berhasil: {error}"),
                                    None,
                                ),
                            };
                            let _ = sender.send(DownloadEvent::Finished {
                                id,
                                success: true,
                                cancelled: false,
                                detail,
                                installed,
                            });
                            return;
                        }
                    }
                    "error" => {
                        let message = status
                            .get("errorMessage")
                            .and_then(Value::as_str)
                            .unwrap_or("aria2c melaporkan kegagalan yang tidak diketahui");
                        let _ = sender.send(DownloadEvent::Finished {
                            id,
                            success: false,
                            cancelled: false,
                            detail: format!("Unduhan gagal: {message}"),
                            installed: None,
                        });
                        return;
                    }
                    "removed" => {
                        let _ = sender.send(DownloadEvent::Finished {
                            id,
                            success: false,
                            cancelled: true,
                            detail: "Unduhan dibatalkan. Data parsial dipertahankan agar tidak menghapus file lain.".to_owned(),
                            installed: None,
                        });
                        return;
                    }
                    _ => {}
                }
            }
            Err(error) if error.to_ascii_lowercase().contains("not found") => {
                let _ = sender.send(DownloadEvent::Finished {
                    id,
                    success: false,
                    cancelled: true,
                    detail: "Unduhan sudah tidak ada di antrean aria2c.".to_owned(),
                    installed: None,
                });
                return;
            }
            Err(error) => {
                transient_errors += 1;
                if transient_errors >= 5 {
                    let _ = sender.send(DownloadEvent::Finished {
                        id,
                        success: false,
                        cancelled: false,
                        detail: format!("Koneksi ke aria2c terputus: {error}"),
                        installed: None,
                    });
                    return;
                }
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn json_u64(value: Option<&Value>) -> u64 {
    value
        .and_then(|value| {
            value
                .as_str()
                .and_then(|text| text.parse().ok())
                .or_else(|| value.as_u64())
        })
        .unwrap_or_default()
}

fn is_metadata_only(files: Option<&Value>) -> bool {
    let Some(files) = files.and_then(Value::as_array) else {
        return false;
    };
    !files.is_empty()
        && files.iter().all(|file| {
            file.get("path")
                .and_then(Value::as_str)
                .map(|path| path.starts_with("[METADATA]"))
                .unwrap_or(false)
        })
}

fn format_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if value < 1024.0 {
            return if unit == "B" {
                format!("{} B", value as u64)
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1} TiB")
}

fn install_download(
    game: &Game,
    download_dir: &Path,
    library_csv: &Path,
) -> Result<InstalledGame, String> {
    let tokens = game.name.split_whitespace().take(2).collect::<Vec<_>>();
    let token = normalize(&tokens.join(" "));
    let first_token = normalize(game.name.split_whitespace().next().unwrap_or_default());
    let first_token_fallback = (first_token.len() >= 5).then_some(first_token.as_str());
    if token.is_empty() {
        return Err(
            "Nama game tidak bisa dipakai untuk menemukan folder hasil unduhan.".to_owned(),
        );
    }

    let mut archive = None;
    let entries = fs::read_dir(download_dir)
        .map_err(|e| format!("Tidak bisa membaca folder unduhan: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let normalized = normalize(filename);
        if !normalized.contains(&token)
            && !first_token_fallback
                .map(|fallback| normalized.contains(fallback))
                .unwrap_or(false)
        {
            continue;
        }
        if filename.ends_with(".zpaq") {
            archive = Some((path, "zpaq"));
            break;
        }
        if filename.ends_with(".tar.zst") || filename.ends_with(".zst") {
            archive = Some((path, "tar"));
            break;
        }
    }

    if let Some((archive, kind)) = archive {
        let status = if kind == "zpaq" {
            let filename = archive
                .file_name()
                .ok_or_else(|| "Nama arsip ZPAQ tidak valid.".to_owned())?;
            Command::new("zpaq")
                .arg("x")
                .arg(filename)
                .current_dir(download_dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("Tidak bisa menjalankan zpaq: {e}"))?
        } else {
            Command::new("tar")
                .arg("--extract")
                .arg("--file")
                .arg(&archive)
                .arg("--directory")
                .arg(download_dir)
                .arg("--no-same-owner")
                .arg("--no-same-permissions")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("Tidak bisa menjalankan tar: {e}"))?
        };
        if !status.success() {
            return Err(format!("Ekstraksi {kind} berhenti dengan status {status}."));
        }
    }

    let game_dir = find_game_dir(download_dir, &token, first_token_fallback)
        .ok_or_else(|| "Folder game hasil ekstraksi tidak ditemukan.".to_owned())?;
    let script = find_start_script(&game_dir)
        .ok_or_else(|| "Skrip start*.sh tidak ditemukan di folder game.".to_owned())?;
    let installed = InstalledGame {
        name: game.name.clone(),
        cover: game.cover.clone(),
        script,
        cover_local: game.cover_local.clone(),
        platform: game.platform.clone(),
        proton_path: PathBuf::new(),
    };
    library::save_installed(library_csv, &installed)?;
    Ok(installed)
}

fn find_game_dir(root: &Path, token: &str, first_token: Option<&str>) -> Option<PathBuf> {
    let mut candidates = fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| {
                    let candidate = normalize(name);
                    candidate.contains(token)
                        || first_token
                            .map(|fallback| candidate.contains(fallback))
                            .unwrap_or(false)
                })
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(|name| std::cmp::Reverse(normalize(name).len()))
            .unwrap_or(std::cmp::Reverse(0))
    });
    candidates.into_iter().next()
}

fn find_start_script(game_dir: &Path) -> Option<PathBuf> {
    const MAX_DEPTH: usize = 7;
    const MAX_ENTRIES: usize = 30_000;

    let mut pending = vec![(game_dir.to_path_buf(), 0usize)];
    let mut scripts = Vec::new();
    let mut visited = 0usize;
    while let Some((directory, depth)) = pending.pop() {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES {
                break;
            }
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("start") && name.ends_with(".sh"))
            {
                scripts.push((depth, path));
            } else if metadata.file_type().is_dir() && depth < MAX_DEPTH {
                pending.push((path, depth + 1));
            }
        }
        if visited > MAX_ENTRIES {
            break;
        }
    }
    scripts.sort_by(|(left_depth, left_path), (right_depth, right_path)| {
        left_depth
            .cmp(right_depth)
            .then_with(|| left_path.cmp(right_path))
    });
    scripts.into_iter().next().map(|(_, path)| path)
}

fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
