use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Clone, Debug)]
pub struct InstalledGame {
    pub name: String,
    pub cover: String,
    pub script: PathBuf,
    pub cover_local: String,
    pub platform: String,
    pub proton_path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub download_dir: PathBuf,
    pub library_csv: PathBuf,
    pub settings_file: PathBuf,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadEngine {
    #[default]
    Aria2,
    Qbittorrent,
}

impl DownloadEngine {
    pub fn label(self) -> &'static str {
        match self {
            Self::Aria2 => "aria2",
            Self::Qbittorrent => "qBittorrent",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AppPreferences {
    pub download_dir: PathBuf,
    #[serde(default)]
    pub download_engine: DownloadEngine,
    #[serde(default = "default_qbittorrent_username")]
    pub qbittorrent_username: String,
    #[serde(default)]
    pub qbittorrent_password: String,
}

fn default_qbittorrent_username() -> String {
    "gamenuxs".to_owned()
}

impl AppPreferences {
    pub fn load(default_download_dir: PathBuf) -> Self {
        let path = preferences_path();
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .unwrap_or(Self {
                download_dir: default_download_dir,
                download_engine: DownloadEngine::Aria2,
                qbittorrent_username: default_qbittorrent_username(),
                qbittorrent_password: String::new(),
            })
    }

    pub fn save(&self) -> Result<(), String> {
        let path = preferences_path();
        let parent = path
            .parent()
            .ok_or_else(|| "Lokasi pengaturan Gamenuxs tidak valid.".to_owned())?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("Tidak bisa menyiapkan pengaturan Gamenuxs: {error}"))?;
        let contents = serde_json::to_vec_pretty(self)
            .map_err(|error| format!("Tidak bisa menyiapkan pengaturan Gamenuxs: {error}"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| format!("Tidak bisa menyimpan pengaturan Gamenuxs: {error}"))?;
        file.write_all(&contents)
            .map_err(|error| format!("Tidak bisa menyimpan pengaturan Gamenuxs: {error}"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("Tidak bisa melindungi pengaturan Gamenuxs: {error}"))
    }
}

pub fn app_paths() -> AppPaths {
    let config_dir = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("gamenuxs");
    let download_dir = env::var_os("GAMENUXS_DOWNLOAD_DIR")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join("Games/Gamenuxs")))
        .unwrap_or_else(|| PathBuf::from("Games/Gamenuxs"));

    AppPaths {
        library_csv: config_dir.join("library.csv"),
        settings_file: config_dir.join("settings.json"),
        download_dir,
    }
}

fn preferences_path() -> PathBuf {
    app_paths().settings_file
}

fn expand_home(value: &str) -> PathBuf {
    if value == "~" {
        return env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(value));
    }
    PathBuf::from(value)
}

pub fn load_library(csv_path: &Path) -> Vec<InstalledGame> {
    let Ok(mut reader) = csv::ReaderBuilder::new().flexible(true).from_path(csv_path) else {
        return Vec::new();
    };

    reader
        .records()
        .filter_map(Result::ok)
        .filter_map(|record| {
            let name = record.get(0)?.trim();
            let cover = record.get(1).unwrap_or_default().trim();
            let script = record.get(2).unwrap_or_default().trim();
            let cover_local = record.get(3).unwrap_or_default().trim();
            let platform = record.get(4).unwrap_or_default().trim();
            let proton_path = record.get(5).unwrap_or_default().trim();
            if name.is_empty() || script.is_empty() {
                return None;
            }
            let script_path = expand_home(script);
            if !script_path.is_file() {
                return None;
            }
            Some(InstalledGame {
                name: name.to_owned(),
                cover: cover.to_owned(),
                script: script_path,
                cover_local: cover_local.to_owned(),
                platform: platform.to_owned(),
                proton_path: expand_home(proton_path),
            })
        })
        .collect()
}

pub fn save_installed(csv_path: &Path, game: &InstalledGame) -> Result<(), String> {
    if load_library(csv_path)
        .iter()
        .any(|existing| existing.name.eq_ignore_ascii_case(&game.name))
    {
        let mut records = read_library_records(csv_path)?;
        for record in &mut records {
            if record
                .first()
                .is_some_and(|name| name.eq_ignore_ascii_case(&game.name))
            {
                while record.len() < 6 {
                    record.push(String::new());
                }
                record[1] = game.cover.clone();
                record[2] = game.script.to_string_lossy().into_owned();
                record[3] = game.cover_local.clone();
                record[4] = game.platform.clone();
                if record[5].is_empty() {
                    record[5] = game.proton_path.to_string_lossy().into_owned();
                }
            }
        }
        return write_library_records(csv_path, &records);
    }
    if let Some(parent) = csv_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Tidak bisa membuat folder library: {e}"))?;
    }
    let needs_header =
        !csv_path.exists() || fs::metadata(csv_path).map(|m| m.len() == 0).unwrap_or(true);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(csv_path)
        .map_err(|e| format!("Tidak bisa menyimpan library Gamenuxs: {e}"))?;
    let mut writer = csv::WriterBuilder::new()
        .has_headers(false)
        .from_writer(file);
    if needs_header {
        writer
            .write_record([
                "name",
                "cover",
                "script",
                "cover_local",
                "platform",
                "proton_path",
            ])
            .map_err(|e| format!("Tidak bisa menulis header library: {e}"))?;
    }
    writer
        .write_record([
            game.name.as_str(),
            game.cover.as_str(),
            game.script.to_string_lossy().as_ref(),
            game.cover_local.as_str(),
            game.platform.as_str(),
            game.proton_path.to_string_lossy().as_ref(),
        ])
        .map_err(|e| format!("Tidak bisa menambah game ke library: {e}"))?;
    writer
        .flush()
        .map_err(|e| format!("Tidak bisa menyelesaikan file library: {e}"))
}

pub fn launch(game: &InstalledGame) -> Result<(), String> {
    if !game.script.is_file() {
        return Err(format!(
            "Skrip game tidak ditemukan: {}",
            game.script.display()
        ));
    }
    let working_dir = game.script.parent().unwrap_or_else(|| Path::new("."));
    if !game.proton_path.as_os_str().is_empty() {
        if let Some(executable) = find_game_executable(working_dir, &game.name) {
            let proton = validate_proton_path(&game.proton_path)?;
            let data_home = env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
                })
                .unwrap_or_else(|| PathBuf::from("."));
            let prefix = data_home
                .join("gamenuxs/prefixes")
                .join(stable_game_key(&game.name));
            fs::create_dir_all(&prefix)
                .map_err(|error| format!("Tidak bisa menyiapkan prefix Proton: {error}"))?;
            let proton_dir = proton.parent().unwrap_or(&game.proton_path);
            let game_id = steam_app_id(&game.name)
                .map(|id| format!("umu-{id}"))
                .unwrap_or_else(|| format!("umu-{}", stable_game_key(&game.name)));
            let mut umu = Command::new("umu-run");
            umu.arg(&executable)
                .current_dir(working_dir)
                .env("GAMEID", game_id)
                .env("PROTONPATH", proton_dir)
                .env("WINEPREFIX", &prefix)
                .env("PROTON_VERB", "waitforexitandrun")
                .env("PROTON_LOG", "1");
            if let Some(steam_root) = find_steam_root() {
                umu.env("STEAM_COMPAT_CLIENT_INSTALL_PATH", steam_root);
            }
            match umu.spawn() {
                Ok(_) => return Ok(()),
                Err(umu_error) if umu_error.kind() == std::io::ErrorKind::NotFound => {
                    let mut direct = Command::new(proton);
                    direct
                        .arg("run")
                        .arg(&executable)
                        .current_dir(working_dir)
                        .env("STEAM_COMPAT_DATA_PATH", &prefix)
                        .env("WINEPREFIX", &prefix)
                        .env("PROTON_LOG", "1");
                    return direct
                        .spawn()
                        .map(|_| ())
                        .map_err(|error| format!("Gagal membuka game lewat Proton: {error}"));
                }
                Err(error) => {
                    return Err(format!("Gagal menjalankan umu-run dengan Proton: {error}"));
                }
            }
        } else {
            return launch_shell_script(&game.script, working_dir);
        }
    }
    launch_shell_script(&game.script, working_dir)
}

fn launch_shell_script(script: &Path, working_dir: &Path) -> Result<(), String> {
    Command::new("bash")
        .arg(script)
        .current_dir(working_dir)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Gagal menjalankan skrip game dengan Bash: {error}"))
}

pub fn set_game_proton(csv_path: &Path, game_name: &str, proton: &Path) -> Result<(), String> {
    let validated = if proton.as_os_str().is_empty() {
        PathBuf::new()
    } else {
        validate_proton_path(proton)?
            .parent()
            .unwrap_or(proton)
            .to_path_buf()
    };
    let mut entries = read_library_records(csv_path)?;
    let mut found = false;
    for record in &mut entries {
        if record
            .first()
            .is_some_and(|name| name.eq_ignore_ascii_case(game_name))
        {
            while record.len() < 6 {
                record.push(String::new());
            }
            record[5] = validated.to_string_lossy().into_owned();
            found = true;
        }
    }
    if !found {
        return Err("Game tidak ditemukan di berkas library Gamenuxs.".to_owned());
    }
    write_library_records(csv_path, &entries)
}

pub fn remove_library_game(csv_path: &Path, game_name: &str) -> Result<(), String> {
    let mut entries = read_library_records(csv_path)?;
    entries.retain(|record| {
        !record
            .first()
            .is_some_and(|name| name.eq_ignore_ascii_case(game_name))
    });
    write_library_records(csv_path, &entries)
}

pub fn delete_game_files(game: &InstalledGame) -> Result<(), String> {
    let directory = game
        .script
        .parent()
        .ok_or_else(|| "Folder game tidak valid.".to_owned())?;
    if !directory.is_dir() {
        return Ok(());
    }

    let default_download_dir = app_paths().download_dir;
    let download_dir = AppPreferences::load(default_download_dir).download_dir;
    let managed_root = fs::canonicalize(&download_dir).map_err(|error| {
        format!(
            "Tidak bisa memverifikasi folder unduhan Gamenuxs {}: {error}",
            download_dir.display()
        )
    })?;
    let game_directory = fs::canonicalize(directory).map_err(|error| {
        format!(
            "Tidak bisa memverifikasi folder game {}: {error}",
            directory.display()
        )
    })?;
    let script = fs::canonicalize(&game.script).map_err(|error| {
        format!(
            "Tidak bisa memverifikasi skrip game {}: {error}",
            game.script.display()
        )
    })?;

    if game_directory == managed_root
        || game_directory.parent() != Some(managed_root.as_path())
        || !script.starts_with(&game_directory)
    {
        return Err(format!(
            "Penghapusan dibatalkan karena folder game berada di luar folder unduhan Gamenuxs: {}",
            game_directory.display()
        ));
    }

    fs::remove_dir_all(&game_directory)
        .map_err(|error| format!("Tidak bisa menghapus folder game: {error}"))
}

pub fn discover_protons() -> Vec<(String, PathBuf)> {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let roots = [
        home.join(".local/share/Steam/compatibilitytools.d"),
        home.join(".steam/root/compatibilitytools.d"),
        home.join(".local/share/Steam/steamapps/common"),
        home.join(".steam/steam/steamapps/common"),
        home.join(".local/share/twintaillauncher/compatibility/runners"),
        home.join("Games/prefix"),
    ];
    let mut runners = Vec::new();
    for root in roots {
        let Ok(directories) = fs::read_dir(root) else {
            continue;
        };
        for entry in directories.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Ok(proton) = validate_proton_path(&path) {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("Proton")
                    .to_owned();
                runners.push((name, proton));
            }
            if let Ok(children) = fs::read_dir(&path) {
                for child in children.flatten() {
                    let child_path = child.path();
                    if !child_path.is_dir() {
                        continue;
                    }
                    if let Ok(proton) = validate_proton_path(&child_path) {
                        let name = child_path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("Proton")
                            .to_owned();
                        runners.push((name, proton));
                    }
                }
            }
        }
    }
    runners.sort_by_key(|runner| runner.0.to_lowercase());
    runners.dedup_by(|left, right| left.1 == right.1);
    runners
}

pub fn validate_proton_path(path: &Path) -> Result<PathBuf, String> {
    let candidate = if path.is_file() {
        path.to_path_buf()
    } else {
        path.join("proton")
    };
    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(format!(
            "Folder Proton tidak memiliki skrip proton: {}",
            path.display()
        ))
    }
}

pub fn install_latest_proton_ge() -> Result<PathBuf, String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("Gamenuxs/0.1 Proton installer")
        .timeout(std::time::Duration::from_secs(1800))
        .build()
        .map_err(|error| format!("Tidak bisa menyiapkan pengunduh Proton: {error}"))?;
    let release_body = client
        .get("https://api.github.com/repos/GloriousEggroll/proton-ge-custom/releases/latest")
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(reqwest::blocking::Response::text)
        .map_err(|error| format!("Tidak bisa membaca rilis GE-Proton terbaru: {error}"))?;
    let release: serde_json::Value = serde_json::from_str(&release_body)
        .map_err(|error| format!("Data rilis GE-Proton tidak valid: {error}"))?;
    let tag = release
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .filter(|tag| {
            tag.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.')
        })
        .ok_or_else(|| "GitHub tidak mengirim versi GE-Proton yang valid.".to_owned())?;
    let download_url = release
        .get("assets")
        .and_then(serde_json::Value::as_array)
        .and_then(|assets| {
            assets.iter().find_map(|asset| {
                let name = asset.get("name")?.as_str()?;
                let url = asset.get("browser_download_url")?.as_str()?;
                (name.contains("x86_64")
                    && name.ends_with(".tar.gz")
                    && url.starts_with("https://github.com/GloriousEggroll/proton-ge-custom/"))
                .then(|| url.to_owned())
            })
        })
        .ok_or_else(|| "Rilis GE-Proton tidak memiliki arsip x86_64.".to_owned())?;
    let data_dir = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    let runner_dir = data_dir.join("gamenuxs/runners");
    let target = runner_dir.join(tag);
    if target.join("proton").is_file() {
        return Ok(target);
    }
    fs::create_dir_all(&runner_dir)
        .map_err(|error| format!("Tidak bisa membuat folder Proton: {error}"))?;
    let temporary_archive = runner_dir.join(format!(".{tag}.tar.gz"));
    let response = client
        .get(download_url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| format!("Unduhan GE-Proton gagal: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > 2_000_000_000)
    {
        return Err("Arsip Proton lebih besar dari batas 2 GB.".to_owned());
    }
    let mut archive = File::create(&temporary_archive)
        .map_err(|error| format!("Tidak bisa membuat arsip sementara Proton: {error}"))?;
    let mut limited_response = response.take(2_000_000_001);
    std::io::copy(&mut limited_response, &mut archive)
        .map_err(|error| format!("Arsip Proton tidak selesai diunduh: {error}"))?;
    archive
        .flush()
        .map_err(|error| format!("Tidak bisa menyimpan arsip Proton: {error}"))?;
    let staging = runner_dir.join(format!(".{tag}.install-{}", std::process::id()));
    fs::create_dir_all(&staging)
        .map_err(|error| format!("Tidak bisa menyiapkan instalasi Proton: {error}"))?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&temporary_archive)
        .arg("-C")
        .arg(&staging)
        .arg("--strip-components=1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| {
            format!("Tidak bisa mengekstrak Proton (pastikan tar terpasang): {error}")
        })?;
    let _ = fs::remove_file(&temporary_archive);
    if !status.success() || !staging.join("proton").is_file() {
        let _ = fs::remove_dir_all(&staging);
        return Err("Arsip GE-Proton gagal diverifikasi setelah diekstrak.".to_owned());
    }
    fs::rename(&staging, &target)
        .map_err(|error| format!("Tidak bisa memasang GE-Proton: {error}"))?;
    Ok(target)
}

fn find_game_executable(directory: &Path, game_name: &str) -> Option<PathBuf> {
    let mut pending = vec![(directory.to_path_buf(), 0usize)];
    let mut candidates = Vec::new();
    let game_key = game_name
        .to_ascii_lowercase()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>();
    let mut visited = 0usize;
    while let Some((current, depth)) = pending.pop() {
        if depth > 7 || visited > 30_000 {
            continue;
        }
        visited += 1;
        let Ok(entries) = fs::read_dir(current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                if !name.starts_with('.')
                    && !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "prefix" | "redist" | "setup" | "support" | "__pycache__"
                    )
                {
                    pending.push((path, depth + 1));
                }
                continue;
            }
            if !path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
            {
                continue;
            }
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if ["setup", "unins", "redist", "vcredist", "crash", "launcher"]
                .iter()
                .any(|skip| filename.contains(skip))
            {
                continue;
            }
            let normalized = filename
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .collect::<String>();
            let score = if !game_key.is_empty()
                && (normalized.contains(&game_key) || game_key.starts_with(&normalized))
            {
                100
            } else {
                1
            };
            if score > 1 {
                candidates.push((score, path));
            }
        }
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    candidates.into_iter().next().map(|(_, path)| path)
}

fn stable_game_key(name: &str) -> String {
    let hash = name.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    format!("{hash:016x}")
}

fn steam_app_id(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let start = lower.find("appid=")? + "appid=".len();
    let digits = lower[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    (!digits.is_empty()).then_some(digits)
}

fn find_steam_root() -> Option<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from)?;
    [home.join(".local/share/Steam"), home.join(".steam/root")]
        .into_iter()
        .find(|path| path.is_dir())
}

fn read_library_records(path: &Path) -> Result<Vec<Vec<String>>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_path(path)
        .map_err(|error| format!("Tidak bisa membaca library: {error}"))?;
    reader
        .records()
        .map(|record| {
            record
                .map(|record| record.iter().map(str::to_owned).collect())
                .map_err(|error| format!("Baris library tidak valid: {error}"))
        })
        .collect()
}

fn write_library_records(path: &Path, records: &[Vec<String>]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Folder library tidak valid.".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Tidak bisa membuat folder library: {error}"))?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut writer = csv::Writer::from_path(&temporary)
        .map_err(|error| format!("Tidak bisa menulis library sementara: {error}"))?;
    writer
        .write_record([
            "name",
            "cover",
            "script",
            "cover_local",
            "platform",
            "proton_path",
        ])
        .map_err(|error| format!("Tidak bisa menulis header library: {error}"))?;
    for record in records {
        writer
            .write_record(record)
            .map_err(|error| format!("Tidak bisa menyimpan perubahan library: {error}"))?;
    }
    writer
        .flush()
        .map_err(|error| format!("Tidak bisa menyelesaikan library: {error}"))?;
    fs::rename(&temporary, path)
        .map_err(|error| format!("Tidak bisa memperbarui file library: {error}"))
}
