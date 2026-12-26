
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::Html,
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
    sync::Mutex,
    time::{sleep, Duration},
};

const SERVER_DIR: &str = "steel-server";
const SERVER_BINARY: &str = "steel";
const BACKUP_DIR: &str = "steel-backups";

#[derive(Clone)]
struct AppState {
    child: Arc<Mutex<Option<Child>>>,
    logs: Arc<Mutex<Vec<String>>>,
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
    };

    tokio::fs::create_dir_all(SERVER_DIR)
        .await
        .unwrap();

    let app = Router::new()
        .route("/", get(homepage))
        .route("/api/status", get(status))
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
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000")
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
    let installed = PathBuf::from(SERVER_DIR)
        .join(SERVER_BINARY)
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

    if !running {
        *child = None;
    }

    Json(Status {
        installed,
        running,
    })
}

// STEELMC RELEASE HELPERS

async fn fetch_latest_release() -> Result<(serde_json::Value, String), (StatusCode, String)> {
    let client = reqwest::Client::builder()
        .user_agent("RustyCraft")
        .build()
        .map_err(server_error)?;

    let release: serde_json::Value = client
        .get("https://api.github.com/repos/Steel-Foundation/SteelMC/releases/latest")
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

async fn installed_version() -> String {
    let version_file = PathBuf::from(SERVER_DIR).join("version.txt");

    match tokio::fs::read_to_string(version_file).await {
        Ok(version) if !version.trim().is_empty() => version.trim().to_string(),
        _ if PathBuf::from(SERVER_DIR).join(SERVER_BINARY).is_file() => "Unknown".into(),
        _ => "Not installed".into(),
    }
}

async fn version_info() -> Result<Json<VersionInfo>, (StatusCode, String)> {
    let current = installed_version().await;
    let (_, latest) = fetch_latest_release().await?;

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
    let directory = PathBuf::from(SERVER_DIR);
    let binary = directory.join(SERVER_BINARY);

    let assets = release["assets"]
        .as_array()
        .ok_or_else(|| internal_error("No release assets found"))?;

    // Prefer the musl Linux build. Fall back to the standard Linux build.
    let asset = assets
        .iter()
        .find(|asset| asset["name"] == "steel-linux-musl")
        .or_else(|| assets.iter().find(|asset| asset["name"] == "steel-linux"))
        .ok_or_else(|| internal_error("No compatible Linux release asset found"))?;

    let url = asset["browser_download_url"]
        .as_str()
        .ok_or_else(|| internal_error("Invalid release download URL"))?;

    add_log(state, format!("[System] Downloading SteelMC {}...", version)).await;

    let client = reqwest::Client::builder()
        .user_agent("RustyCraft")
        .build()
        .map_err(server_error)?;

    let response = client
        .get(url)
        .send()
        .await
        .map_err(server_error)?
        .error_for_status()
        .map_err(server_error)?;

    let bytes = response.bytes().await.map_err(server_error)?;

    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(server_error)?;

    let temporary = directory.join("steel.download");
    let backup = directory.join("steel.backup");

    tokio::fs::write(&temporary, &bytes)
        .await
        .map_err(server_error)?;

    // Unix executable permission. This block is excluded when building on Windows.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        tokio::fs::set_permissions(
            &temporary,
            std::fs::Permissions::from_mode(0o755),
        )
        .await
        .map_err(server_error)?;
    }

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

    add_log(state, format!("[System] SteelMC {} installed.", version)).await;
    Ok(())
}

// DOWNLOAD STEELMC

async fn download(
    State(state): State<AppState>,
) -> Result<Json<Message>, (StatusCode, String)> {
    let binary = PathBuf::from(SERVER_DIR).join(SERVER_BINARY);

    if binary.is_file() {
        return Ok(Json(Message {
            message: format!("SteelMC is already installed ({}).", installed_version().await),
        }));
    }

    add_log(&state, "[System] Checking SteelMC releases...".into()).await;
    let (release, version) = fetch_latest_release().await?;
    install_release(&state, release, &version).await?;

    Ok(Json(Message {
        message: format!("SteelMC {} installed successfully!", version),
    }))
}

// UPDATE STEELMC

async fn update(
    State(state): State<AppState>,
) -> Result<Json<Message>, (StatusCode, String)> {
    let binary = PathBuf::from(SERVER_DIR).join(SERVER_BINARY);

    if !binary.is_file() {
        return Err((StatusCode::NOT_FOUND, "SteelMC is not installed yet.".into()));
    }

    add_log(&state, "[System] Checking for SteelMC updates...".into()).await;
    let (release, latest) = fetch_latest_release().await?;
    let current = installed_version().await;

    if current == latest {
        return Ok(Json(Message {
            message: format!("SteelMC is already up to date ({})!", latest),
        }));
    }

    // Stop the server before replacing its executable.
    let _ = stop(State(state.clone())).await?;

    install_release(&state, release, &latest).await?;

    Ok(Json(Message {
        message: format!("SteelMC updated from {} to {}. Your world and config were kept.", current, latest),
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
    let source = PathBuf::from(SERVER_DIR);
    if !source.is_dir() {
        return Err((StatusCode::NOT_FOUND, "Server directory does not exist.".into()));
    }
    let destination = PathBuf::from(BACKUP_DIR).join(&id);
    let source_for_task = source.clone();
    let destination_for_task = destination.clone();

    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(BACKUP_DIR)?;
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
    let root = PathBuf::from(BACKUP_DIR);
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
    let valid_id = id.chars().all(|c| c.is_ascii_digit())
        || id.strip_prefix("pre-revert-")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()));
    if !valid_id {
        return Err((StatusCode::BAD_REQUEST, "Invalid backup ID.".into()));
    }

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

    let backup = PathBuf::from(BACKUP_DIR).join(&id);
    if !backup.is_dir() {
        return Err((StatusCode::NOT_FOUND, "Backup not found.".into()));
    }

    let current = PathBuf::from(SERVER_DIR);
    if !current.is_dir() {
        return Err((StatusCode::NOT_FOUND, "Current server directory not found.".into()));
    }

    let snapshot_id = format!("pre-revert-{}", timestamp_id());
    let snapshot = PathBuf::from(BACKUP_DIR).join(&snapshot_id);
    let staging = PathBuf::from(format!("{}.restore-{}", SERVER_DIR, timestamp_id()));
    let backup_for_task = backup.clone();
    let current_for_task = current.clone();
    let snapshot_for_task = snapshot.clone();
    let staging_for_task = staging.clone();

    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::create_dir_all(BACKUP_DIR)?;
        // Preserve the current server before changing anything.
        copy_directory(&current_for_task, &snapshot_for_task)?;
        // Prepare the restored server separately, then swap directories.
        copy_directory(&backup_for_task, &staging_for_task)?;

        let old_server = PathBuf::from(format!("{}.old-{}", SERVER_DIR, timestamp_id()));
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

// START SERVER

async fn start(
    State(state): State<AppState>,
) -> Result<Json<Message>, (StatusCode, String)> {

    #[cfg(windows)]
    {
        let _ = state;
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            "SteelMC's Linux server build must be started on a Linux host. Windows can run the RustyCraft dashboard, but not this Linux executable.".into(),
        ));
    }

    let binary = std::env::current_dir()
        .map_err(server_error)?
        .join(SERVER_DIR)
        .join(SERVER_BINARY);

    if !binary.is_file() {
        return Err((
            StatusCode::NOT_FOUND,
            "SteelMC is not installed.".into(),
        ));
    }

    let mut child = state.child.lock().await;

    if let Some(process) = child.as_mut() {
        if matches!(process.try_wait(), Ok(None)) {
            return Ok(Json(Message {
                message: "Server is already running.".into(),
            }));
        }
    }

    let mut process = Command::new(&binary)
        .current_dir(SERVER_DIR)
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
            logs.push(line);

            if logs.len() > 500 {
                logs.remove(0);
            }
        }
    });

    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();

        while let Ok(Some(line)) = reader.next_line().await {
            let mut logs = error_logs.lock().await;
            logs.push(format!("[Error] {}", line));

            if logs.len() > 500 {
                logs.remove(0);
            }
        }
    });

    *child = Some(process);

    add_log(&state, "[System] Starting SteelMC...".into()).await;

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

    add_log(&state, "[System] Stopping SteelMC...".into()).await;

    // Wait up to 10 seconds for a graceful shutdown.
    for _ in 0..20 {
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
* {
    box-sizing: border-box;
}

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

header h1 {
    margin: 0;
    font-size: 26px;
}

main {
    min-height: 100vh;
    display: flex;
    justify-content: center;
    align-items: center;
    padding: 90px 20px 20px;
}

.dashboard {
    width: 850px;
    max-width: 100%;
}

.server-info {
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin-bottom: 15px;
    gap: 10px;
}

.status {
    color: #aaa;
    font-size: 14px;
}

.status span {
    color: #ff3100;
}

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

.console-output div {
    white-space: pre-wrap;
}

.input-area {
    display: flex;
    gap: 10px;
    padding: 12px;
    background: #252525;
    border-top: 1px solid #383838;
}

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

input:focus {
    border-color: #ff3100;
}

button {
    border: none;
    border-radius: 6px;
    padding: 11px 18px;
    font-weight: bold;
    cursor: pointer;
    color: white;
    transition: 0.2s;
}

button:disabled {
    opacity: 0.4;
    cursor: not-allowed;
}

button:hover:not(:disabled) {
    filter: brightness(1.2);
}

.send {
    background: #ff3100;
}

.controls {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    margin-top: 15px;
}

.download {
    background: #ff3100;
}

.start {
    background: #248b45;
}

.stop {
    background: #bd3434;
}

.restart {
    background: #bd7625;
}

.system {
    color: #ff663f;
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
.backup-list {
    display: grid;
    gap: 8px;
}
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
.backup-meta {
    min-width: 0;
    overflow-wrap: anywhere;
}
.backup-meta small {
    display: block;
    margin-top: 4px;
    color: #999;
}
.backup-actions {
    display: flex;
    gap: 8px;
    flex-shrink: 0;
}
.backup-btn { background: #555; padding: 8px 12px; }
.revert-btn { background: #bd7625; padding: 8px 12px; }
@media(max-width: 600px) {
    .backup-item { align-items: flex-start; flex-direction: column; }
    .backup-actions { width: 100%; }
    .backup-actions button { flex: 1; }
    .controls button {
        flex: 1;
    }

    .console {
        height: 400px;
    }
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
        <strong>SteelMC Server</strong>
        <div class="status">
            Status: <span id="status">Checking...</span>
            <br>
            Installed: <span id="installedVersion">Checking...</span>
            &nbsp;|&nbsp;
            Latest: <span id="latestVersion">Checking...</span>
        </div>
    </div>

    <div class="console">

        <div class="console-header">
            Console
        </div>

        <div class="console-output" id="output">
            <div class="system">[System] RustyCraft initialized.</div>
            <div class="system">[System] Checking SteelMC installation...</div>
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

        <button class="download" id="downloadBtn"
            onclick="action('download')">
            Download SteelMC
        </button>

        <button class="restart" id="updateBtn"
            onclick="action('update')" style="display:none">
            Update SteelMC
        </button>

        <button class="start"
            onclick="action('start')">
            Start
        </button>

        <button class="stop"
            onclick="action('stop')">
            Stop
        </button>

        <button class="restart"
            onclick="action('restart')">
            Restart
        </button>

    </div>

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

function addMessage(message) {
    const line = document.createElement("div");
    line.textContent = message;
    output.appendChild(line);
    output.scrollTop = output.scrollHeight;
}

async function action(name) {
    try {
        addMessage("[System] " + name + "...");

        const response = await fetch("/api/" + name, {
            method: "POST"
        });

        const data = await response.json();

        if (!response.ok) {
            throw new Error(data.message || "Request failed");
        }

        addMessage("[System] " + data.message);
        await updateStatus();
        await updateVersions();

    } catch (error) {
        addMessage("[Error] " + error.message);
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
        const response = await fetch("/api/backups");
        const data = await response.json();
        if (!response.ok) throw new Error(data.message || "Could not load backups");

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
        const response = await fetch("/api/backup", { method: "POST" });
        const data = await response.json();
        if (!response.ok) throw new Error(data.message || "Backup failed");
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
        const response = await fetch("/api/backups/" + encodeURIComponent(id) + "/revert", {
            method: "POST"
        });
        const data = await response.json();
        if (!response.ok) throw new Error(data.message || "Restore failed");
        addMessage("[System] " + data.message);
        await loadBackups();
        await updateVersions();
    } catch (error) {
        addMessage("[Error] " + error.message);
        alert(error.message);
    }
}

async function updateStatus() {
    try {
        const response = await fetch("/api/status");
        const data = await response.json();

        statusText.textContent = data.running
            ? "Running"
            : "Stopped";

        statusText.style.color = data.running
            ? "#39c96b"
            : "#ff5555";

        if (data.installed) {
            downloadBtn.style.display = "none";
        } else {
            downloadBtn.style.display = "inline-block";
        }

    } catch (error) {
        statusText.textContent = "Offline";
    }
}

async function updateVersions() {
    try {
        const response = await fetch("/api/version");
        const data = await response.json();

        if (!response.ok) {
            throw new Error(data.message || "Could not check version");
        }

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
        const response = await fetch("/api/logs");
        const data = await response.json();

        const currentLogs = data.logs.join("\n");

        if (currentLogs !== previousLogs) {
            output.replaceChildren();

            data.logs.forEach(line => {
                const element = document.createElement("div");
                element.textContent = line;
                output.appendChild(element);
            });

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

    try {
        const response = await fetch("/api/command", {
            method: "POST",
            headers: {
                "Content-Type": "application/json"
            },
            body: JSON.stringify({ command })
        });

        const data = await response.json();

        if (!response.ok) {
            throw new Error(data.message || "Command failed");
        }

    } catch (error) {
        addMessage("[Error] " + error.message);
    }
});

updateStatus();
updateVersions();
updateLogs();
loadBackups();

setInterval(updateStatus, 2000);
setInterval(updateVersions, 60000);
setInterval(updateLogs, 1500);
setInterval(loadBackups, 30000);
</script>

</body>
</html>
    "##)
}
