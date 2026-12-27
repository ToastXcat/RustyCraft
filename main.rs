mod servers;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path as AxumPath, Query, Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};

use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{Mutex, MutexGuard},
    task::JoinHandle,
    time::{sleep, Duration},
};

const PLAYIT_DIR: &str = "playit";
const AUTO_UPDATE_OFF: &str = "auto-update-off";
const PLAYIT_REPO: &str = "playit-cloud/playit-agent";

#[cfg(windows)]
const PLAYIT_CLI: &str = "playit-cli.exe";
#[cfg(windows)]
const PLAYITD: &str = "playitd.exe";
#[cfg(not(windows))]
const PLAYIT_CLI: &str = "playit-cli";
#[cfg(not(windows))]
const PLAYITD: &str = "playitd";



#[derive(Clone)]
struct AppState {
    child: Arc<Mutex<Option<Child>>>,
    logs: Arc<Mutex<Vec<String>>>,
    // Held while something is being installed, so two jobs can't collide.
    install: Arc<Mutex<()>>,
    progress: Arc<Mutex<Option<Progress>>>,
    playit: Arc<Mutex<Option<JoinHandle<()>>>>,
    claim_url: Arc<Mutex<Option<String>>>,
}

#[derive(Clone, Serialize)]
struct Progress {
    label: String,
    done: u64,
    total: u64,
}

#[derive(Serialize)]
struct PlayitStatus {
    installed: bool,
    running: bool,
    version: String,
    claim_url: Option<String>,
    auto_update: bool,
}

#[derive(Deserialize)]
struct AutoUpdate {
    on: bool,
}

#[derive(Serialize)]
struct Message {
    message: String,
}

#[derive(Serialize)]
struct Status {
    installed: bool,
    running: bool,
}

#[derive(Serialize)]
struct VersionInfo {
    installed_version: String,
    latest_version: String,
    update_available: bool,
}

#[derive(Serialize)]
struct BackupInfo {
    id: String,
    created: String,
    size_bytes: u64,
}

#[derive(Serialize)]
struct BackupsResponse {
    backups: Vec<BackupInfo>,
}

#[derive(Serialize)]
struct LogResponse {
    logs: Vec<String>,
}

#[derive(Deserialize)]
struct CommandRequest {
    command: String,
}

async fn add_log(state: &AppState, message: String) {
    let mut logs = state.logs.lock().await;

    logs.push(message);

    if logs.len() > 500 {
        logs.remove(0);
    }
}

#[tokio::main]
async fn main() {
    let state = AppState {
        child: Arc::new(Mutex::new(None)),
        logs: Arc::new(Mutex::new(Vec::new())),
        install: Arc::new(Mutex::new(())),
        progress: Arc::new(Mutex::new(None)),
        playit: Arc::new(Mutex::new(None)),
        claim_url: Arc::new(Mutex::new(None)),
    };

    servers::init();

    tokio::spawn(auto_update_loop(state.clone()));

    let app = Router::new()
        .route("/", get(homepage))
        .route("/api/status", get(status))
        .route("/api/servers", get(servers::list).post(servers::create))
        .route("/api/servers/select", post(servers::select))
        .route("/api/version", get(version_info))
        .route("/api/logs", get(get_logs))
        .route("/api/download", post(download))
        .route("/api/update", post(update))
        .route("/api/start", post(start))
        .route("/api/stop", post(stop))
        .route("/api/restart", post(restart))
        .route("/api/command", post(send_command))
        .route("/api/backup", post(create_backup))
        .route("/api/backups", get(list_backups))
        .route("/api/backups/{id}/revert", post(revert_backup))
        .route("/api/progress", get(get_progress))
        .route("/api/auto-update", post(set_auto_update))
        .route("/api/playit", get(playit_status))
        .route("/api/playit/download", post(playit_download))
        .route("/api/playit/start", post(playit_start))
        .route("/api/playit/stop", post(playit_stop))
        .route("/api/files", get(list_files))
        .route("/api/file", get(read_file).post(save_file))
        .route("/api/file/download", get(download_file))
        .route(
            "/api/file/upload",
            post(upload_file).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/api/file/folder", post(create_folder))
        .route("/api/file/rename", post(rename_file))
        .route("/api/file/delete", post(delete_file))
        .layer(middleware::from_fn(local_only))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000")
        .await
        .unwrap();

    println!("RustyCraft running at http://localhost:3000");

    axum::serve(listener, app)
        .await
        .unwrap();
}

// STATUS

async fn status(
    State(state): State<AppState>,
) -> Json<Status> {
    let installed = servers::dir()
        .join(servers::file())
        .is_file();

    let mut child = state.child.lock().await;

    let result = match child.as_mut() {
        Some(process) => process.try_wait(),
        None => return Json(Status {
            installed,
            running: false,
        }),
    };

    let running = matches!(result, Ok(None));

    // Report a server that exited on its own.
    if let Ok(Some(exit)) = &result {
        add_log(&state, format!("[System] Server exited: {}", exit)).await;
    }

    if !running {
        *child = None;
    }

    Json(Status {
        installed,
        running,
    })
}

// STEELMC RELEASE HELPERS

fn http_client() -> ApiResult<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("RustyCraft/1.0 (local dashboard)")
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(server_error)
}

async fn fetch_latest_release(repo: &str) -> ApiResult<(serde_json::Value, String)> {
    let release: serde_json::Value = http_client()?
        .get(format!("https://api.github.com/repos/{}/releases/latest", repo))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(server_error)?
        .error_for_status()
        .map_err(server_error)?
        .json()
        .await
        .map_err(server_error)?;

    let version = release["tag_name"]
        .as_str()
        .ok_or_else(|| internal_error("The latest release has no version tag"))?
        .to_string();

    Ok((release, version))
}

fn busy(state: &AppState) -> ApiResult<MutexGuard<'_, ()>> {
    state.install.try_lock().map_err(|_| {
        (StatusCode::CONFLICT, "Another download or update is running. Try again shortly.".into())
    })
}

// Downloads one release file to "<destination>.download", updating the progress bar.
async fn download_asset(
    state: &AppState,
    release: &serde_json::Value,
    names: &[&str],
    destination: &std::path::Path,
    label: &str,
) -> ApiResult<PathBuf> {
    let assets = release["assets"]
        .as_array()
        .ok_or_else(|| internal_error("No release assets found"))?;
    let asset = names
        .iter()
        .find_map(|name| assets.iter().find(|a| a["name"] == *name))
        .ok_or_else(|| internal_error("No release file for this operating system"))?;
    let url = asset["browser_download_url"]
        .as_str()
        .ok_or_else(|| internal_error("Invalid release download URL"))?;

    let temporary = destination.with_extension("download");
    add_log(state, format!("[System] Downloading {}...", label)).await;

    let result = stream_to_file(state, url, &temporary, label, asset["size"].as_u64().unwrap_or(0)).await;
    *state.progress.lock().await = None;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result?;

    // Unix executable permission. This block is excluded when building on Windows.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        tokio::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))
            .await
            .map_err(server_error)?;
    }

    Ok(temporary)
}

async fn stream_to_file(
    state: &AppState,
    url: &str,
    path: &std::path::Path,
    label: &str,
    total: u64,
) -> ApiResult<()> {
    let mut response = http_client()?
        .get(url)
        .send()
        .await
        .map_err(server_error)?
        .error_for_status()
        .map_err(server_error)?;
    let mut file = tokio::fs::File::create(path).await.map_err(server_error)?;
    let mut done = 0u64;

    loop {
        *state.progress.lock().await = Some(Progress { label: label.to_string(), done, total });

        // Give up if the connection stalls for a minute.
        let chunk = tokio::time::timeout(Duration::from_secs(60), response.chunk())
            .await
            .map_err(server_error)?
            .map_err(server_error)?;
        let Some(chunk) = chunk else { break };
        file.write_all(&chunk).await.map_err(server_error)?;
        done += chunk.len() as u64;
    }
    file.flush().await.map_err(server_error)?;

    if total > 0 && done != total {
        return Err(internal_error("The download was incomplete. Please try again."));
    }
    Ok(())
}

async fn get_progress(State(state): State<AppState>) -> Json<Option<Progress>> {
    Json(state.progress.lock().await.clone())
}

async fn installed_version() -> String {
    // Without the executable, a leftover version.txt means nothing.
    if !servers::dir().join(servers::file()).is_file() {
        return "Not installed".into();
    }

    let version_file = servers::dir().join("version.txt");

    match tokio::fs::read_to_string(version_file).await {
        Ok(version) if !version.trim().is_empty() => version.trim().to_string(),
        _ => "Unknown".into(),
    }
}

async fn version_info() -> Result<Json<VersionInfo>, (StatusCode, String)> {
    let current = installed_version().await;
    let (_, latest) = servers::latest().await?;

    let update_available = current != "Not installed"
        && current != latest;

    Ok(Json(VersionInfo {
        installed_version: current,
        latest_version: latest,
        update_available,
    }))
}

async fn install_release(
    state: &AppState,
    release: serde_json::Value,
    version: &str,
) -> Result<(), (StatusCode, String)> {
    let directory = servers::dir();
    let binary = directory.join(servers::file());

    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(server_error)?;

    let label = format!("server {}", version);
    let temporary = download_asset(state, &release, servers::asset_names(), &binary, &label).await?;
    let backup = directory.join("previous.backup");

    // Keep a copy of the previous executable so an update can be rolled back.
    if binary.is_file() {
        tokio::fs::copy(&binary, &backup)
            .await
            .map_err(server_error)?;
        tokio::fs::remove_file(&binary)
            .await
            .map_err(server_error)?;
    }

    if let Err(error) = tokio::fs::rename(&temporary, &binary).await {
        // Restore the previous executable if replacing it failed.
        if backup.is_file() {
            let _ = tokio::fs::copy(&backup, &binary).await;
        }
        return Err(server_error(error));
    }

    tokio::fs::write(directory.join("version.txt"), version)
        .await
        .map_err(server_error)?;

    add_log(state, format!("[System] server {} installed.", version)).await;
    Ok(())
}

// DOWNLOAD STEELMC

async fn download(
    State(state): State<AppState>,
) -> Result<Json<Message>, (StatusCode, String)> {
    let binary = servers::dir().join(servers::file());

    if binary.is_file() {
        return Ok(Json(Message {
            message: format!("server is already installed ({}).", installed_version().await),
        }));
    }

    let _guard = busy(&state)?;
    add_log(&state, "[System] Checking server releases...".into()).await;
    let (release, version) = servers::latest().await?;
    install_release(&state, release, &version).await?;

    Ok(Json(Message {
        message: format!("server {} installed successfully!", version),
    }))
}

// UPDATE STEELMC

async fn update(
    State(state): State<AppState>,
) -> Result<Json<Message>, (StatusCode, String)> {
    let binary = servers::dir().join(servers::file());

    if !binary.is_file() {
        return Err((StatusCode::NOT_FOUND, "server is not installed yet.".into()));
    }

    let _guard = busy(&state)?;
    add_log(&state, "[System] Checking for server updates...".into()).await;
    let (release, latest) = servers::latest().await?;
    let current = installed_version().await;

    if current == latest {
        return Ok(Json(Message {
            message: format!("server is already up to date ({})!", latest),
        }));
    }

    // Stop the server before replacing its executable.
    let _ = stop(State(state.clone())).await?;

    install_release(&state, release, &latest).await?;

    Ok(Json(Message {
        message: format!("server updated from {} to {}. Your world and config were kept.", current, latest),
    }))
}


// BACKUPS

fn timestamp_id() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

fn copy_directory(source: &std::path::Path, destination: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_directory(&source_path, &destination_path)?;
        } else if file_type.is_file() {
            std::fs::copy(&source_path, &destination_path)?;
        }
    }
    Ok(())
}

fn directory_size(path: &std::path::Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            total = total.saturating_add(directory_size(&entry.path())?);
        } else if kind.is_file() {
            total = total.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(total)
}

async fn create_backup(
    State(state): State<AppState>,
) -> Result<Json<Message>, (StatusCode, String)> {
    let _guard = busy(&state)?;
    {
        let mut child = state.child.lock().await;
        if let Some(process) = child.as_mut() {
            if matches!(process.try_wait(), Ok(None)) {
                return Err((
                    StatusCode::CONFLICT,
                    "Stop the server before creating a backup so world data is consistent.".into(),
                ));
            }
            *child = None;
        }
    }

    let id = timestamp_id();
    let source = servers::dir();
    if !source.is_dir() {
        return Err((StatusCode::NOT_FOUND, "Server directory does not exist.".into()));
    }
    let destination = servers::backups().join(&id);
    let source_for_task = source.clone();
    let destination_for_task = destination.clone();

    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(servers::backups())?;
        copy_directory(&source_for_task, &destination_for_task)
    })
    .await
    .map_err(server_error)?
    .map_err(server_error)?;

    add_log(&state, format!("[System] Backup {} created.", id)).await;
    Ok(Json(Message {
        message: format!("Backup {} created successfully.", id),
    }))
}

async fn list_backups() -> Result<Json<BackupsResponse>, (StatusCode, String)> {
    let root = servers::backups();
    let root_for_task = root.clone();

    let backups = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<BackupInfo>> {
        if !root_for_task.exists() {
            return Ok(Vec::new());
        }

        let mut items = Vec::new();
        for entry in std::fs::read_dir(&root_for_task)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }

            let id = entry.file_name().to_string_lossy().to_string();
            let metadata = entry.metadata()?;
            let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
            let created = modified
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .to_string();

            items.push(BackupInfo {
                size_bytes: directory_size(&entry.path())?,
                id,
                created,
            });
        }

        items.sort_by(|a, b| b.id.cmp(&a.id));
        Ok(items)
    })
    .await
    .map_err(server_error)?
    .map_err(server_error)?;

    Ok(Json(BackupsResponse { backups }))
}

async fn revert_backup(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Message>, (StatusCode, String)> {
    let is_number = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let valid_id = is_number(&id)
        || id.strip_prefix("pre-revert-").is_some_and(is_number);
    if !valid_id {
        return Err((StatusCode::BAD_REQUEST, "Invalid backup ID.".into()));
    }
    let _guard = busy(&state)?;

    {
        let mut child = state.child.lock().await;
        if let Some(process) = child.as_mut() {
            if matches!(process.try_wait(), Ok(None)) {
                return Err((
                    StatusCode::CONFLICT,
                    "Stop the server before reverting a backup.".into(),
                ));
            }
            *child = None;
        }
    }

    let backup = servers::backups().join(&id);
    if !backup.is_dir() {
        return Err((StatusCode::NOT_FOUND, "Backup not found.".into()));
    }

    let current = servers::dir();
    if !current.is_dir() {
        return Err((StatusCode::NOT_FOUND, "Current server directory not found.".into()));
    }

    let snapshot_id = format!("pre-revert-{}", timestamp_id());
    let snapshot = servers::backups().join(&snapshot_id);
    let staging = PathBuf::from(format!("{}.restore-{}", servers::dir().display(), timestamp_id()));
    let backup_for_task = backup.clone();
    let current_for_task = current.clone();
    let snapshot_for_task = snapshot.clone();
    let staging_for_task = staging.clone();

    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::create_dir_all(servers::backups())?;
        // Preserve the current server before changing anything.
        copy_directory(&current_for_task, &snapshot_for_task)?;
        // Prepare the restored server separately, then swap directories.
        copy_directory(&backup_for_task, &staging_for_task)?;

        let old_server = PathBuf::from(format!("{}.old-{}", servers::dir().display(), timestamp_id()));
        std::fs::rename(&current_for_task, &old_server)?;
        if let Err(error) = std::fs::rename(&staging_for_task, &current_for_task) {
            let _ = std::fs::rename(&old_server, &current_for_task);
            let _ = std::fs::remove_dir_all(&staging_for_task);
            return Err(error);
        }
        let _ = std::fs::remove_dir_all(old_server);
        Ok(())
    })
    .await
    .map_err(server_error)?
    .map_err(server_error)?;

    add_log(
        &state,
        format!("[System] Reverted to backup {}. Previous server state saved as {}.", id, snapshot_id),
    )
    .await;

    Ok(Json(Message {
        message: format!(
            "Restored backup {}. Your previous server state was saved as backup {}.",
            id, snapshot_id
        ),
    }))
}

// PLAYIT.GG (optional)

// (command line tool, background agent)
fn playit_assets() -> ApiResult<(&'static str, &'static str)> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Ok(("playit-windows-x86_64-signed.exe", "playitd-windows-x86_64-signed.exe"))
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Ok(("playit-cli-linux-amd64", "playit-linux-amd64"))
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Ok(("playit-cli-linux-aarch64", "playit-linux-aarch64"))
    } else {
        Err(internal_error("Automatic playit.gg setup isn't supported here. Install it from playit.gg/download."))
    }
}

fn playit_installed() -> bool {
    let directory = PathBuf::from(PLAYIT_DIR);
    directory.join(PLAYIT_CLI).is_file() && directory.join(PLAYITD).is_file()
}

async fn playit_version() -> String {
    if !playit_installed() {
        return "Not installed".into();
    }
    tokio::fs::read_to_string(PathBuf::from(PLAYIT_DIR).join("version.txt"))
        .await
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|_| "Unknown".into())
}

async fn playit_running(state: &AppState) -> bool {
    state.playit.lock().await.as_ref().is_some_and(|task| !task.is_finished())
}

async fn install_playit(state: &AppState, release: serde_json::Value, version: &str) -> ApiResult<()> {
    let (cli_asset, daemon_asset) = playit_assets()?;
    let directory = PathBuf::from(PLAYIT_DIR);
    tokio::fs::create_dir_all(&directory).await.map_err(server_error)?;

    // Download both before replacing either one.
    let cli = directory.join(PLAYIT_CLI);
    let daemon = directory.join(PLAYITD);
    let new_cli = download_asset(state, &release, &[cli_asset], &cli, "playit.gg (1 of 2)").await?;
    let new_daemon = download_asset(state, &release, &[daemon_asset], &daemon, "playit.gg (2 of 2)").await?;

    tokio::fs::rename(new_cli, cli).await.map_err(server_error)?;
    tokio::fs::rename(new_daemon, daemon).await.map_err(server_error)?;
    tokio::fs::write(directory.join("version.txt"), version)
        .await
        .map_err(server_error)?;

    add_log(state, format!("[System] playit.gg {} installed.", version)).await;
    Ok(())
}

async fn playit_download(State(state): State<AppState>) -> ApiResult<Json<Message>> {
    let _guard = busy(&state)?;
    if playit_installed() {
        return done("playit.gg is already installed.".into());
    }
    let (release, version) = fetch_latest_release(PLAYIT_REPO).await?;
    install_playit(&state, release, &version).await?;
    done(format!("playit.gg {} installed.", version))
}

fn playit_command(name: &str) -> std::io::Result<Command> {
    let directory = std::env::current_dir()?.join(PLAYIT_DIR);
    let mut command = Command::new(directory.join(name));
    command.current_dir(directory).kill_on_drop(true);
    Ok(command)
}

// Removes terminal color codes.
fn plain_text(line: &str) -> String {
    let mut text = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for end in chars.by_ref() {
                if end.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            text.push(c);
        }
    }
    text
}

// First run: the player approves this computer in the browser, which gives us a secret key.
async fn claim_playit(state: &AppState) -> Result<(), String> {
    let run_error = |e: std::io::Error| e.to_string();
    let output = playit_command(PLAYIT_CLI)
        .map_err(run_error)?
        .args(["claim", "generate"])
        .output()
        .await
        .map_err(run_error)?;
    let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if code.is_empty() || !code.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("Could not create a claim code.".into());
    }

    let url = format!("https://playit.gg/claim/{}", code);
    add_log(state, format!("[playit] Approve this computer: {}", url)).await;
    *state.claim_url.lock().await = Some(url);

    let output = playit_command(PLAYIT_CLI)
        .map_err(run_error)?
        .args(["claim", "exchange", &code, "--wait", "600"])
        .output()
        .await
        .map_err(run_error)?;
    *state.claim_url.lock().await = None;

    let text = String::from_utf8_lossy(&output.stdout);
    let secret = text
        .lines()
        .map(|line| plain_text(line).trim().to_string())
        .rfind(|line| line.len() >= 32 && line.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or("Setup wasn't approved in time. Click Start playit to try again.")?;

    let path = PathBuf::from(PLAYIT_DIR).join("playit.toml");
    tokio::fs::write(&path, format!("secret_key = \"{}\"\n", secret))
        .await
        .map_err(run_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(run_error)?;
    }
    Ok(())
}

async fn run_playit(state: &AppState) -> Result<(), String> {
    if !PathBuf::from(PLAYIT_DIR).join("playit.toml").is_file() {
        claim_playit(state).await?;
    }

    // In stdio mode the agent stays up while its input is open.
    let mut process = playit_command(PLAYITD)
        .map_err(|e| e.to_string())?
        .args(["--ipc", "stdio", "--secret-path", "playit.toml"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;

    add_log(state, "[playit] Agent started.".into()).await;

    if let Some(stderr) = process.stderr.take() {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            add_log(state, format!("[playit] {}", plain_text(&line))).await;
        }
    }

    let exit = process.wait().await.map_err(|e| e.to_string())?;
    Err(format!("Agent exited: {}", exit))
}

async fn playit_start(State(state): State<AppState>) -> ApiResult<Json<Message>> {
    let _guard = busy(&state)?;
    if !playit_installed() {
        return Err((StatusCode::NOT_FOUND, "Download playit.gg first.".into()));
    }

    let mut task = state.playit.lock().await;
    if task.as_ref().is_some_and(|t| !t.is_finished()) {
        return done("playit.gg is already running.".into());
    }

    let job_state = state.clone();
    *task = Some(tokio::spawn(async move {
        if let Err(error) = run_playit(&job_state).await {
            add_log(&job_state, format!("[playit] {}", error)).await;
        }
        *job_state.claim_url.lock().await = None;
    }));

    done("playit.gg starting.".into())
}

async fn playit_stop(State(state): State<AppState>) -> ApiResult<Json<Message>> {
    // Cancelling the task also closes the playit program.
    let Some(task) = state.playit.lock().await.take() else {
        return done("playit.gg is not running.".into());
    };
    task.abort();
    let _ = task.await;
    *state.claim_url.lock().await = None;
    done("playit.gg stopped.".into())
}

async fn playit_status(State(state): State<AppState>) -> Json<PlayitStatus> {
    Json(PlayitStatus {
        installed: playit_installed(),
        running: playit_running(&state).await,
        version: playit_version().await,
        claim_url: state.claim_url.lock().await.clone(),
        auto_update: auto_update_enabled(),
    })
}

// AUTO UPDATE

fn auto_update_enabled() -> bool {
    !PathBuf::from(AUTO_UPDATE_OFF).exists()
}

async fn set_auto_update(Query(setting): Query<AutoUpdate>) -> ApiResult<Json<Message>> {
    if setting.on {
        if !auto_update_enabled() {
            tokio::fs::remove_file(AUTO_UPDATE_OFF).await.map_err(server_error)?;
        }
    } else {
        tokio::fs::write(AUTO_UPDATE_OFF, "").await.map_err(server_error)?;
    }
    done(format!("Auto update {}.", if setting.on { "on" } else { "off" }))
}

// Checks at launch and then every hour. Running programs are never interrupted.
async fn auto_update_loop(state: AppState) {
    loop {
        if auto_update_enabled() {
            if let Err((_, error)) = auto_update_steel(&state).await {
                add_log(&state, format!("[Error] server auto update: {}", error)).await;
            }
            if let Err((_, error)) = auto_update_playit(&state).await {
                add_log(&state, format!("[Error] playit auto update: {}", error)).await;
            }
        }
        sleep(Duration::from_secs(3600)).await;
    }
}

async fn server_running(state: &AppState) -> bool {
    let mut child = state.child.lock().await;
    child.as_mut().is_some_and(|p| matches!(p.try_wait(), Ok(None)))
}

async fn auto_update_steel(state: &AppState) -> ApiResult<()> {
    if servers::is_java() || !servers::dir().join(servers::file()).is_file() {
        return Ok(());
    }
    let _guard = busy(state)?;
    if server_running(state).await {
        return Ok(());
    }
    let (release, latest) = servers::latest().await?;
    if installed_version().await == latest {
        return Ok(());
    }

    // A new version may change the world format, so back up first.
    let destination = servers::backups().join(timestamp_id());
    add_log(state, "[System] Backing up before auto update...".into()).await;
    tokio::task::spawn_blocking(move || copy_directory(&servers::dir(), &destination))
        .await
        .map_err(server_error)?
        .map_err(server_error)?;

    install_release(state, release, &latest).await
}

async fn auto_update_playit(state: &AppState) -> ApiResult<()> {
    if !playit_installed() {
        return Ok(());
    }
    let _guard = busy(state)?;
    if playit_running(state).await {
        return Ok(());
    }
    let (release, latest) = fetch_latest_release(PLAYIT_REPO).await?;
    if playit_version().await == latest {
        return Ok(());
    }
    install_playit(state, release, &latest).await
}

// FILE MANAGER

const MAX_EDIT_BYTES: u64 = 1024 * 1024;
const MAX_UPLOAD_BYTES: usize = 512 * 1024 * 1024;

type ApiResult<T> = Result<T, (StatusCode, String)>;

// Stops other websites open in your browser from controlling the dashboard.
async fn local_only(request: Request, next: Next) -> Response {
    if is_allowed(&request) {
        next.run(request).await
    } else {
        (StatusCode::FORBIDDEN, "Request blocked.").into_response()
    }
}

fn is_allowed(request: &Request) -> bool {
    let headers = request.headers();
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let local = host == "localhost:3000" || host == "127.0.0.1:3000";
    let same_origin = request.method() == Method::GET
        || headers
            .get(header::ORIGIN)
            .map_or(true, |origin| origin.to_str().is_ok_and(|o| o == format!("http://{}", host)));

    local && same_origin
}

#[derive(Deserialize)]
struct FileQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    to: String,
}

#[derive(Serialize, Deserialize)]
struct FileContent {
    path: String,
    content: String,
}

#[derive(Serialize)]
struct FileEntry {
    name: String,
    is_dir: bool,
    size: u64,
}

// Only plain names are allowed: no "..", absolute paths or symlinks.
fn resolve(relative: &str) -> ApiResult<PathBuf> {
    let mut full = servers::dir();
    for part in std::path::Path::new(relative).components() {
        let std::path::Component::Normal(name) = part else {
            return Err((StatusCode::BAD_REQUEST, "Invalid path.".into()));
        };
        full.push(name);
        if std::fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err((StatusCode::FORBIDDEN, "Links aren't supported.".into()));
        }
    }
    Ok(full)
}

// For changes: the server folder itself can't be replaced, renamed or deleted.
fn resolve_inside(relative: &str) -> ApiResult<PathBuf> {
    if relative.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Choose a name.".into()));
    }
    resolve(relative)
}

fn done(message: String) -> ApiResult<Json<Message>> {
    Ok(Json(Message { message }))
}

async fn list_files(Query(query): Query<FileQuery>) -> ApiResult<Json<Vec<FileEntry>>> {
    let mut reader = tokio::fs::read_dir(resolve(&query.path)?)
        .await
        .map_err(server_error)?;
    let mut entries = Vec::new();

    while let Some(entry) = reader.next_entry().await.map_err(server_error)? {
        let meta = entry.metadata().await.map_err(server_error)?;
        if meta.is_dir() || meta.is_file() {
            entries.push(FileEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_dir: meta.is_dir(),
                size: meta.len(),
            });
        }
    }

    // Folders first, then by name.
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(Json(entries))
}

async fn read_file(Query(query): Query<FileQuery>) -> ApiResult<Json<FileContent>> {
    let path = resolve_inside(&query.path)?;

    if tokio::fs::metadata(&path).await.map_err(server_error)?.len() > MAX_EDIT_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "Over 1 MB. Download it instead.".into()));
    }

    let content = tokio::fs::read_to_string(&path).await.map_err(|_| {
        (StatusCode::BAD_REQUEST, "Not a text file. Download it instead.".to_string())
    })?;
    Ok(Json(FileContent { path: query.path, content }))
}

async fn save_file(Json(file): Json<FileContent>) -> ApiResult<Json<Message>> {
    let path = resolve_inside(&file.path)?;

    // Keep the previous version next to the file.
    if path.is_file() {
        let mut previous = path.clone().into_os_string();
        previous.push(".bak");
        tokio::fs::copy(&path, previous).await.map_err(server_error)?;
    }
    tokio::fs::write(&path, file.content).await.map_err(server_error)?;
    done(format!("Saved {}.", file.path))
}

async fn download_file(Query(query): Query<FileQuery>) -> ApiResult<Response> {
    let bytes = tokio::fs::read(resolve_inside(&query.path)?)
        .await
        .map_err(server_error)?;
    Ok(([(header::CONTENT_DISPOSITION, "attachment")], bytes).into_response())
}

async fn upload_file(Query(query): Query<FileQuery>, body: Bytes) -> ApiResult<Json<Message>> {
    tokio::fs::write(resolve_inside(&query.path)?, body)
        .await
        .map_err(server_error)?;
    done(format!("Uploaded {}.", query.path))
}

async fn create_folder(Query(query): Query<FileQuery>) -> ApiResult<Json<Message>> {
    tokio::fs::create_dir(resolve_inside(&query.path)?)
        .await
        .map_err(server_error)?;
    done(format!("Created folder {}.", query.path))
}

async fn rename_file(Query(query): Query<FileQuery>) -> ApiResult<Json<Message>> {
    let from = resolve_inside(&query.path)?;
    let to = resolve_inside(&query.to)?;
    if to.exists() {
        return Err((StatusCode::CONFLICT, "That name already exists.".into()));
    }
    tokio::fs::rename(from, to).await.map_err(server_error)?;
    done(format!("Renamed {} to {}.", query.path, query.to))
}

async fn delete_file(Query(query): Query<FileQuery>) -> ApiResult<Json<Message>> {
    let path = resolve_inside(&query.path)?;
    if path.is_dir() {
        tokio::fs::remove_dir_all(path).await.map_err(server_error)?;
    } else {
        tokio::fs::remove_file(path).await.map_err(server_error)?;
    }
    done(format!("Deleted {}.", query.path))
}

// START SERVER

async fn start(
    State(state): State<AppState>,
) -> Result<Json<Message>, (StatusCode, String)> {
    let binary = std::env::current_dir()
        .map_err(server_error)?
        .join(servers::dir())
        .join(servers::file());

    if !binary.is_file() {
        return Err((
            StatusCode::NOT_FOUND,
            "server is not installed.".into(),
        ));
    }

    let _guard = busy(&state)?;
    let mut child = state.child.lock().await;

    if let Some(process) = child.as_mut() {
        if matches!(process.try_wait(), Ok(None)) {
            return Ok(Json(Message {
                message: "Server is already running.".into(),
            }));
        }
    }

    let mut process = servers::command(&binary)
        .current_dir(servers::dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(server_error)?;

    let stdout = process.stdout.take().unwrap();
    let stderr = process.stderr.take().unwrap();

    let output_logs = state.logs.clone();
    let error_logs = state.logs.clone();

    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout).lines();

        while let Ok(Some(line)) = reader.next_line().await {
            let mut logs = output_logs.lock().await;
            logs.push(plain_text(&line));

            if logs.len() > 500 {
                logs.remove(0);
            }
        }
    });

    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();

        while let Ok(Some(line)) = reader.next_line().await {
            let mut logs = error_logs.lock().await;
            logs.push(format!("[Error] {}", plain_text(&line)));

            if logs.len() > 500 {
                logs.remove(0);
            }
        }
    });

    *child = Some(process);

    add_log(&state, "[System] Starting server...".into()).await;

    Ok(Json(Message {
        message: "Server starting.".into(),
    }))
}

// STOP SERVER

async fn stop(
    State(state): State<AppState>,
) -> Result<Json<Message>, (StatusCode, String)> {

    let mut child = state.child.lock().await;

    let process = match child.as_mut() {
        Some(process) => process,
        None => {
            return Ok(Json(Message {
                message: "Server is not running.".into(),
            }));
        }
    };

    if process.try_wait().map_err(server_error)?.is_some() {
        *child = None;

        return Ok(Json(Message {
            message: "Server already stopped.".into(),
        }));
    }

    // Ask the server to stop normally first.
    if let Some(stdin) = process.stdin.as_mut() {
        let _ = stdin.write_all(b"stop\n").await;
        let _ = stdin.flush().await;
    }

    add_log(&state, "[System] Stopping server...".into()).await;

    // Wait up to 10 seconds for a graceful shutdown.
    for _ in 0..120 {
        sleep(Duration::from_millis(500)).await;

        if process.try_wait().map_err(server_error)?.is_some() {
            *child = None;

            return Ok(Json(Message {
                message: "Server stopped.".into(),
            }));
        }
    }

    // Last resort if the server did not stop.
    process.start_kill().map_err(server_error)?;
    let _ = process.wait().await;

    *child = None;

    add_log(&state, "[System] Server process terminated.".into()).await;

    Ok(Json(Message {
        message: "Server stopped.".into(),
    }))
}

// RESTART SERVER

async fn restart(
    State(state): State<AppState>,
) -> Result<Json<Message>, (StatusCode, String)> {

    let _ = stop(State(state.clone())).await?;

    sleep(Duration::from_secs(1)).await;

    start(State(state)).await
}

// SEND CONSOLE COMMAND

async fn send_command(
    State(state): State<AppState>,
    Json(request): Json<CommandRequest>,
) -> Result<Json<Message>, (StatusCode, String)> {

    let command = request.command.trim();

    if command.is_empty() || command.len() > 256
        || command.contains('\n')
        || command.contains('\r')
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid command.".into(),
        ));
    }

    let mut child = state.child.lock().await;

    let process = child.as_mut().ok_or_else(|| {
        internal_error("Server is not running.")
    })?;

    let stdin = process.stdin.as_mut().ok_or_else(|| {
        internal_error("Server console is unavailable.")
    })?;

    stdin.write_all(format!("{}\n", command).as_bytes())
        .await
        .map_err(server_error)?;

    stdin.flush().await.map_err(server_error)?;

    add_log(&state, format!("> {}", command)).await;

    Ok(Json(Message {
        message: "Command sent.".into(),
    }))
}

// GET CONSOLE LOGS

async fn get_logs(
    State(state): State<AppState>,
) -> Json<LogResponse> {

    let logs = state.logs.lock().await;

    Json(LogResponse {
        logs: logs.clone(),
    })
}

fn server_error<E: std::fmt::Display>(
    error: E,
) -> (StatusCode, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        error.to_string(),
    )
}

fn internal_error(
    message: &str,
) -> (StatusCode, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        message.to_string(),
    )
}

// WEBSITE

async fn homepage() -> Html<&'static str> {
    Html(r##"
<!DOCTYPE html>
<html lang="en">

<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>RustyCraft</title>

<style>
* { box-sizing: border-box; }

body {
    background: #151515;
    color: #ff3100;
    font-family: Arial, sans-serif;
    margin: 0;
    min-height: 100vh;
}

header {
    position: absolute;
    top: 0;
    left: 0;
    padding: 22px 30px;
}

header h1 { margin: 0; font-size: 26px; }

main {
    min-height: 100vh;
    display: flex;
    justify-content: center;
    align-items: center;
    padding: 90px 20px 20px;
}

.dashboard { width: 850px; max-width: 100%; }

.server-info {
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin-bottom: 15px;
    gap: 10px;
}

.status { color: #aaa; font-size: 14px; }
.status span { color: #ff3100; }

.console {
    height: 430px;
    background: #1e1e1e;
    border: 1px solid #383838;
    border-radius: 10px;
    overflow: hidden;
    display: flex;
    flex-direction: column;
}

.console-header {
    padding: 15px 20px;
    background: #252525;
    border-bottom: 1px solid #383838;
    font-weight: bold;
}

.console-output {
    flex: 1;
    padding: 18px;
    overflow-y: auto;
    color: #ccc;
    font-family: monospace;
    font-size: 13px;
    line-height: 1.6;
    overflow-wrap: anywhere;
}

.console-output div { white-space: pre-wrap; }

.input-area {
    display: flex;
    gap: 10px;
    padding: 12px;
    background: #252525;
    border-top: 1px solid #383838;
}

input[type="checkbox"] { flex: none; }

input {
    flex: 1;
    min-width: 0;
    padding: 12px;
    background: #151515;
    border: 1px solid #444;
    border-radius: 6px;
    color: white;
    outline: none;
}

input:focus { border-color: #ff3100; }

button {
    border: none;
    border-radius: 6px;
    padding: 11px 18px;
    font-weight: bold;
    cursor: pointer;
    color: white;
    transition: 0.2s;
}

button:disabled { opacity: 0.4; cursor: not-allowed; }
button:hover:not(:disabled) { filter: brightness(1.2); }

.send { background: #ff3100; }

.controls {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    margin-top: 15px;
}

.download { background: #ff3100; }
.start { background: #248b45; }
.stop { background: #bd3434; }
.restart { background: #bd7625; }
.system { color: #ff663f; }

#fileEditor {
    width: 100%;
    padding: 10px;
    margin-bottom: 8px;
    background: #151515;
    border: 1px solid #444;
    border-radius: 6px;
    color: #ddd;
}
.file-row { display: flex; gap: 6px; align-items: center; padding: 6px 0; color: #ddd; font-size: 13px; border-bottom: 1px solid #333; }
.file-row span { flex: 1; min-width: 0; overflow-wrap: anywhere; cursor: pointer; }
#fileList { max-height: 300px; overflow-y: auto; margin-bottom: 10px; }
#fileEditor {
    height: 320px;
    resize: vertical;
    font-family: monospace;
    white-space: pre;
}

.backups {
    margin-top: 22px;
    padding: 16px;
    background: #1e1e1e;
    border: 1px solid #383838;
    border-radius: 10px;
}
.backups-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 12px;
}
.backup-list { display: grid; gap: 8px; }
.backup-item {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 10px;
    background: #252525;
    border-radius: 6px;
    color: #ddd;
    font-size: 13px;
}
.backup-meta { min-width: 0; overflow-wrap: anywhere; }
.backup-meta small { display: block; margin-top: 4px; color: #999; }
.backup-actions { display: flex; gap: 8px; flex-shrink: 0; }
.backup-btn { background: #555; padding: 8px 12px; }
.revert-btn { background: #bd7625; padding: 8px 12px; }

@media(max-width: 600px) {
    .backup-item { align-items: flex-start; flex-direction: column; }
    .backup-actions { width: 100%; }
    .backup-actions button { flex: 1; }
    .controls button { flex: 1; }
    .console { height: 400px; }
}
</style>
</head>

<body>

<header>
    <h1>RustyCraft</h1>
</header>

<main>
<div class="dashboard">

    <div class="server-info">
        <strong><select id="serverPick" onchange="pickServer(this.value)"></select>
            <button class="backup-btn" onclick="addServer()">New server</button></strong>
        <div class="status">
            Status: <span id="status">Checking...</span>
            <br>
            Installed: <span id="installedVersion">Checking...</span>
            &nbsp;|&nbsp;
            Latest: <span id="latestVersion">Checking...</span>
        </div>
    </div>

    <div class="console">

        <div class="console-header">Console</div>

        <div class="console-output" id="output">
            <div class="system">[System] RustyCraft initialized.</div>
            <div class="system">[System] Checking server installation...</div>
        </div>

        <form class="input-area" id="commandForm">
            <input
                id="commandInput"
                placeholder="Enter server command..."
                autocomplete="off"
            >
            <button class="send" type="submit">Send</button>
        </form>

    </div>

    <div class="controls">
        <button class="download" id="downloadBtn" onclick="action('download')">
            Download server
        </button>
        <button class="restart" id="updateBtn" onclick="action('update')" style="display:none">
            Update server
        </button>
        <button class="start" onclick="action('start')">Start</button>
        <button class="stop" onclick="action('stop')">Stop</button>
        <button class="restart" onclick="action('restart')">Restart</button>
    </div>

    <div id="progressBox" style="display:none; margin-top:15px; color:#ddd; font-size:13px">
        <div id="progressText"></div>
        <progress id="progressBar" max="100" style="width:100%; accent-color:#ff3100"></progress>
    </div>

    <label class="status" style="display:block; margin-top:12px">
        <input type="checkbox" id="autoUpdate" onchange="setAutoUpdate(this.checked)">
        Auto update server and playit.gg (only while stopped)
    </label>

    <section class="backups">
        <div class="backups-header">
            <strong>playit.gg (optional)</strong>
            <span class="status" id="playitStatus">Checking...</span>
        </div>
        <div class="controls">
            <button class="download" id="playitDownload" onclick="action('playit/download')">Download playit.gg</button>
            <button class="start" onclick="action('playit/start')">Start playit</button>
            <button class="stop" onclick="action('playit/stop')">Stop playit</button>
        </div>
        <p id="claimBox" style="display:none">
            <a id="claimLink" target="_blank" rel="noopener" style="color:#ff663f">Click here to approve playit.gg</a>
        </p>
    </section>

    <section class="backups">
        <div class="backups-header">
            <strong>Files: <span id="folderName"></span></strong>
        </div>
        <div class="controls">
            <button class="backup-btn" onclick="goUp()">Up</button>
            <button class="backup-btn" onclick="newItem(false)">New File</button>
            <button class="backup-btn" onclick="newItem(true)">New Folder</button>
            <button class="backup-btn" onclick="document.getElementById('uploadInput').click()">Upload</button>
            <button class="backup-btn" onclick="loadFiles()">Refresh</button>
            <input type="file" id="uploadInput" multiple hidden onchange="uploadFiles(this)">
        </div>
        <div id="fileList"></div>
        <div class="status" id="editorName">No file open</div>
        <textarea id="fileEditor" spellcheck="false" disabled></textarea>
        <button class="download" id="saveBtn" onclick="saveFile()" disabled>Save File</button>
    </section>

    <section class="backups">
        <div class="backups-header">
            <strong>Backups</strong>
            <button class="download" onclick="createBackup()">Create Backup</button>
        </div>
        <div id="backupList" class="backup-list">
            <div class="status">Loading backups...</div>
        </div>
    </section>

</div>
</main>

<script>
const output = document.getElementById("output");
const statusText = document.getElementById("status");
const downloadBtn = document.getElementById("downloadBtn");
const updateBtn = document.getElementById("updateBtn");
const installedVersionText = document.getElementById("installedVersion");
const latestVersionText = document.getElementById("latestVersion");

let previousLogs = "";
let lastError = "";

function addMessage(message) {
    if (message.startsWith("[Error]")) lastError = message;
    const line = document.createElement("div");
    line.textContent = message;
    output.appendChild(line);
    output.scrollTop = output.scrollHeight;
}

// Rust errors arrive as plain text, successes as JSON.
async function readResponse(response) {
    const text = await response.text();
    let data;
    try { data = JSON.parse(text); } catch { data = { message: text }; }
    if (!response.ok) throw new Error(data.message || "Request failed");
    return data;
}

async function action(name) {
    const buttons = document.querySelectorAll(".controls button");
    buttons.forEach(b => b.disabled = true);
    lastError = "";
    try {
        addMessage("[System] " + name + "...");
        const data = await readResponse(
            await fetch("/api/" + name, { method: "POST" })
        );
        addMessage("[System] " + data.message);
        await updateStatus();
        await updateVersions();
        await updatePlayit();
    } catch (error) {
        addMessage("[Error] " + error.message);
    } finally {
        buttons.forEach(b => b.disabled = false);
    }
}

function formatBytes(bytes) {
    if (!bytes) return "0 B";
    const units = ["B", "KB", "MB", "GB", "TB"];
    let value = bytes;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
        value /= 1024;
        unit++;
    }
    return value.toFixed(unit === 0 ? 0 : 1) + " " + units[unit];
}

async function loadBackups() {
    const list = document.getElementById("backupList");
    try {
        const data = await readResponse(await fetch("/api/backups"));

        list.replaceChildren();
        if (!data.backups.length) {
            const empty = document.createElement("div");
            empty.className = "status";
            empty.textContent = "No backups yet.";
            list.appendChild(empty);
            return;
        }

        data.backups.forEach(backup => {
            const item = document.createElement("div");
            item.className = "backup-item";

            const meta = document.createElement("div");
            meta.className = "backup-meta";
            const name = document.createElement("strong");
            name.textContent = backup.id;
            const details = document.createElement("small");
            details.textContent = "Created: " +
                new Date(Number(backup.created) * 1000).toLocaleString() +
                " · Size: " + formatBytes(backup.size_bytes);
            meta.append(name, details);

            const actions = document.createElement("div");
            actions.className = "backup-actions";
            const revert = document.createElement("button");
            revert.className = "revert-btn";
            revert.textContent = "Revert";
            revert.addEventListener("click", () => revertBackup(backup.id));
            actions.appendChild(revert);

            item.append(meta, actions);
            list.appendChild(item);
        });
    } catch (error) {
        list.textContent = "Error: " + error.message;
    }
}

async function createBackup() {
    if (!confirm("Create a full backup? Stop the server first for a consistent backup.")) return;
    try {
        const data = await readResponse(
            await fetch("/api/backup", { method: "POST" })
        );
        addMessage("[System] " + data.message);
        await loadBackups();
    } catch (error) {
        addMessage("[Error] " + error.message);
        alert(error.message);
    }
}

async function revertBackup(id) {
    if (!confirm("Restore backup " + id + "? The current server files will first be saved as a separate backup.")) return;
    try {
        const data = await readResponse(
            await fetch("/api/backups/" + encodeURIComponent(id) + "/revert", {
                method: "POST"
            })
        );
        addMessage("[System] " + data.message);
        await loadBackups();
        await updateVersions();
    } catch (error) {
        addMessage("[Error] " + error.message);
        alert(error.message);
    }
}

const fileEditor = document.getElementById("fileEditor");
const saveBtn = document.getElementById("saveBtn");
let folder = "";
let openPath = "";
let savedContent = "";

const join = name => folder ? folder + "/" + name : name;
const query = path => "?path=" + encodeURIComponent(path);

function canDiscard() {
    return fileEditor.value === savedContent || confirm("Discard unsaved changes?");
}

function showFile(path, content) {
    openPath = path;
    fileEditor.value = content;
    savedContent = fileEditor.value;
    fileEditor.disabled = saveBtn.disabled = !path;
    document.getElementById("editorName").textContent = path || "No file open";
}

// Runs a file request, then refreshes the list.
async function fileRequest(url, options = { method: "POST" }) {
    try {
        const data = await readResponse(await fetch("/api/file" + url, options));
        addMessage("[System] " + data.message);
        return true;
    } catch (error) {
        addMessage("[Error] " + error.message);
        alert(error.message);
        return false;
    } finally {
        await loadFiles();
    }
}

function smallButton(text, color, run) {
    const button = document.createElement("button");
    button.className = color;
    button.textContent = text;
    button.onclick = run;
    return button;
}

async function loadFiles() {
    const list = document.getElementById("fileList");
    document.getElementById("folderName").textContent = "servers/" + serverName + "/" + folder;
    try {
        const entries = await readResponse(await fetch("/api/files" + query(folder)));
        list.replaceChildren();
        entries.forEach(entry => {
            const path = join(entry.name);
            const row = document.createElement("div");
            row.className = "file-row";
            const label = document.createElement("span");
            label.textContent = entry.is_dir
                ? "📁 " + entry.name
                : "📄 " + entry.name + " (" + formatBytes(entry.size) + ")";
            label.onclick = () => entry.is_dir ? openFolder(path) : openFile(path);
            row.appendChild(label);

            if (!entry.is_dir) {
                const link = document.createElement("a");
                link.href = "/api/file/download" + query(path);
                link.download = entry.name;
                link.textContent = "Download";
                link.style.color = "#ff663f";
                row.appendChild(link);
            }
            row.append(
                smallButton("Rename", "backup-btn", () => renameItem(entry.name)),
                smallButton("Delete", "stop", () => deleteItem(entry.name))
            );
            list.appendChild(row);
        });
        if (!entries.length) list.textContent = "This folder is empty.";
    } catch (error) {
        list.textContent = "Error: " + error.message;
    }
}

function openFolder(path) {
    folder = path;
    loadFiles();
}

function goUp() {
    openFolder(folder.split("/").slice(0, -1).join("/"));
}

async function openFile(path) {
    if (!canDiscard()) return;
    try {
        const data = await readResponse(await fetch("/api/file" + query(path)));
        showFile(path, data.content);
    } catch (error) {
        addMessage("[Error] " + error.message);
        alert(error.message);
    }
}

function saveRequest(path, content) {
    return fileRequest("", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ path, content })
    });
}

async function saveFile() {
    const content = fileEditor.value;
    if (await saveRequest(openPath, content)) savedContent = content;
}

async function newItem(isFolder) {
    const name = prompt(isFolder ? "Folder name:" : "File name:");
    if (!name) return;
    if (isFolder) return fileRequest("/folder" + query(join(name)));

    const entries = await readResponse(await fetch("/api/files" + query(folder)));
    if (entries.some(e => e.name === name)) return alert("That name already exists.");
    if (canDiscard() && await saveRequest(join(name), "")) showFile(join(name), "");
}

async function renameItem(name) {
    const next = prompt("New name:", name);
    if (!next || next === name || !canDiscard()) return;
    const url = "/rename" + query(join(name)) + "&to=" + encodeURIComponent(join(next));
    if (await fileRequest(url)) showFile("", "");
}

async function deleteItem(name) {
    if (!confirm("Permanently delete " + name + "? Folders are deleted with everything inside.")) return;
    const path = join(name);
    if (await fileRequest("/delete" + query(path))) {
        if (openPath === path || openPath.startsWith(path + "/")) showFile("", "");
    }
}

async function uploadFiles(input) {
    const entries = await readResponse(await fetch("/api/files" + query(folder)));
    for (const file of input.files) {
        if (entries.some(e => e.name === file.name) && !confirm("Replace " + file.name + "?")) continue;
        await fileRequest("/upload" + query(join(file.name)), { method: "POST", body: file });
    }
    input.value = "";
}

window.addEventListener("beforeunload", event => {
    if (fileEditor.value !== savedContent) event.preventDefault();
});

async function updatePlayit() {
    try {
        const data = await readResponse(await fetch("/api/playit"));
        document.getElementById("playitStatus").textContent =
            (data.running ? "Running" : "Stopped") + " | " + data.version;
        document.getElementById("playitDownload").style.display = data.installed ? "none" : "inline-block";
        document.getElementById("autoUpdate").checked = data.auto_update;
        document.getElementById("claimBox").style.display = data.claim_url ? "block" : "none";
        if (data.claim_url) document.getElementById("claimLink").href = data.claim_url;
    } catch (error) {
        document.getElementById("playitStatus").textContent = "Offline";
    }
}

async function setAutoUpdate(on) {
    try {
        await readResponse(await fetch("/api/auto-update?on=" + on, { method: "POST" }));
    } catch (error) {
        addMessage("[Error] " + error.message);
    }
    await updatePlayit();
}

let wasDownloading = false;

async function updateProgress() {
    try {
        const data = await readResponse(await fetch("/api/progress"));
        document.getElementById("progressBox").style.display = data ? "block" : "none";
        if (data) {
            const percent = data.total ? Math.floor(data.done * 100 / data.total) : 0;
            document.getElementById("progressBar").value = percent;
            document.getElementById("progressText").textContent =
                "Downloading " + data.label + ": " + percent + "% (" +
                formatBytes(data.done) + " of " + formatBytes(data.total) + ")";
        } else if (wasDownloading) {
            updateVersions();
        }
        wasDownloading = !!data;
    } catch (error) {
        // Retry on next update.
    }
}

async function updateStatus() {
    try {
        const data = await readResponse(await fetch("/api/status"));

        statusText.textContent = data.running ? "Running" : "Stopped";
        statusText.style.color = data.running ? "#39c96b" : "#ff5555";
        downloadBtn.style.display = data.installed ? "none" : "inline-block";
    } catch (error) {
        statusText.textContent = "Offline";
    }
}

async function updateVersions() {
    try {
        const data = await readResponse(await fetch("/api/version"));

        installedVersionText.textContent = data.installed_version;
        latestVersionText.textContent = data.latest_version;

        updateBtn.style.display = data.update_available ? "inline-block" : "none";
        downloadBtn.style.display =
            data.installed_version === "Not installed" ? "inline-block" : "none";
    } catch (error) {
        installedVersionText.textContent = "Unavailable";
        latestVersionText.textContent = "Unavailable";
    }
}

async function updateLogs() {
    try {
        const data = await readResponse(await fetch("/api/logs"));
        const currentLogs = data.logs.join("\n");

        if (currentLogs !== previousLogs) {
            output.replaceChildren();

            data.logs.forEach(line => {
                const element = document.createElement("div");
                element.textContent = line;
                output.appendChild(element);
            });

            // Keep the last error visible after the refresh.
            if (lastError) addMessage(lastError);

            output.scrollTop = output.scrollHeight;
            previousLogs = currentLogs;
        }
    } catch (error) {
        // Retry on next update.
    }
}

document.getElementById("commandForm")
.addEventListener("submit", async function(event) {
    event.preventDefault();

    const input = document.getElementById("commandInput");
    const command = input.value.trim();

    if (!command) return;

    input.value = "";
    lastError = "";

    try {
        await readResponse(await fetch("/api/command", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ command })
        }));
    } catch (error) {
        addMessage("[Error] " + error.message);
    }
});

let serverName = "";
async function loadServers() {
    const data = await readResponse(await fetch("/api/servers"));
    serverName = data.current;
    const pick = document.getElementById("serverPick");
    pick.replaceChildren(...data.servers.map(n => new Option(n, n, false, n === data.current)));
    downloadBtn.textContent = "Download " + data.kind;
    updateBtn.textContent = "Update " + data.kind;
    loadFiles();
}
async function serverRequest(url) {
    try {
        await readResponse(await fetch(url, { method: "POST" }));
        location.reload();
    } catch (error) {
        alert(error.message);
        loadServers();
    }
}
function pickServer(name) {
    if (!canDiscard()) return loadServers();
    serverRequest("/api/servers/select?name=" + encodeURIComponent(name));
}
function addServer() {
    const name = prompt("Server name (letters, numbers, - or _):");
    if (!name) return;
    const kind = prompt("Type: steelmc, pumpkin, paper, purpur, fabric or vanilla", "paper");
    if (!kind) return;
    const type = kind.trim().toLowerCase();
    const eula = !["steelmc", "pumpkin"].includes(type) &&
        confirm("Do you accept the Minecraft EULA (https://aka.ms/MinecraftEULA)?");
    serverRequest("/api/servers?" + new URLSearchParams({ name, kind: type, eula }));
}
loadServers();

updateStatus();
updateVersions();
updateLogs();
loadBackups();
loadFiles();
updatePlayit();
setInterval(updatePlayit, 2000);
setInterval(updateProgress, 500);

setInterval(updateStatus, 2000);
// GitHub limits anonymous API calls to 60 per hour.
setInterval(updateVersions, 300000);
setInterval(updateLogs, 1500);
setInterval(loadBackups, 30000);
</script>

</body>
</html>
    "##)
}