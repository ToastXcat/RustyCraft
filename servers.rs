use super::*;
use std::sync::RwLock;

static CURRENT: RwLock<String> = RwLock::new(String::new());
const KINDS: &[&str] = &["steelmc", "pumpkin", "paper", "purpur", "fabric", "vanilla"];

fn current() -> String { CURRENT.read().unwrap().clone() }
pub fn dir() -> PathBuf { PathBuf::from("servers").join(current()) }
pub fn backups() -> PathBuf { PathBuf::from("backups").join(current()) }
fn kind() -> String {
    std::fs::read_to_string(dir().join("type.txt")).unwrap_or_else(|_| "steelmc".into())
}
pub fn is_java() -> bool { !matches!(kind().as_str(), "steelmc" | "pumpkin") }

fn names() -> Vec<String> {
    let mut list: Vec<String> = std::fs::read_dir("servers").into_iter().flatten().flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| valid(n))
        .collect();
    list.sort();
    list
}

fn valid(name: &str) -> bool {
    !name.is_empty() && name.len() <= 32
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

// Also moves an existing single-server setup into the new layout.
pub fn init() {
    std::fs::create_dir_all("servers").unwrap();
    std::fs::create_dir_all("backups").unwrap();
    if std::path::Path::new("steel-server").is_dir() && !std::path::Path::new("servers/steel").exists() {
        std::fs::rename("steel-server", "servers/steel").unwrap();
        if std::path::Path::new("steel-backups").is_dir() {
            std::fs::rename("steel-backups", "backups/steel").unwrap();
        }
    }
    if names().is_empty() {
        std::fs::create_dir_all("servers/steel").unwrap();
    }
    *CURRENT.write().unwrap() = names()[0].clone();
}

pub fn file() -> &'static str {
    match kind().as_str() {
        "steelmc" if cfg!(windows) => "steel.exe",
        "steelmc" => "steel",
        "pumpkin" if cfg!(windows) => "pumpkin.exe",
        "pumpkin" => "pumpkin",
        _ => "server.jar",
    }
}

pub fn asset_names() -> &'static [&'static str] {
    let arm = cfg!(target_arch = "aarch64");
    match kind().as_str() {
        "steelmc" if cfg!(windows) => &["steel-windows.exe"],
        "steelmc" if cfg!(target_os = "macos") => &["steel-macos"],
        "steelmc" => &["steel-linux-musl", "steel-linux"],
        "pumpkin" if cfg!(windows) && arm => &["pumpkin-ARM64-Windows.exe"],
        "pumpkin" if cfg!(windows) => &["pumpkin-X64-Windows.exe"],
        "pumpkin" if cfg!(target_os = "macos") => &["pumpkin-ARM64-macOS"],
        "pumpkin" if arm => &["pumpkin-ARM64-Linux"],
        "pumpkin" => &["pumpkin-X64-Linux"],
        _ => &["server.jar"],
    }
}

pub fn command(binary: &std::path::Path) -> Command {
    if !is_java() {
        return Command::new(binary);
    }
    let mut java = Command::new("java");
    java.args(["-Xms1G", "-Xmx2G", "-jar", "server.jar", "nogui"]);
    java
}

async fn json(url: &str) -> ApiResult<serde_json::Value> {
    http_client()?.get(url).timeout(Duration::from_secs(30)).send().await
        .map_err(server_error)?.error_for_status().map_err(server_error)?
        .json().await.map_err(server_error)
}

fn text(value: &serde_json::Value) -> ApiResult<String> {
    value.as_str().map(str::to_string).ok_or_else(|| internal_error("Unexpected download API reply"))
}

fn jar(url: String, version: String) -> (serde_json::Value, String) {
    (serde_json::json!({"assets": [{"name": "server.jar", "browser_download_url": url}]}), version)
}

// Returns (downloadable files, version) for the selected server type.
pub async fn latest() -> ApiResult<(serde_json::Value, String)> {
    let none = || internal_error("No download found");
    match kind().as_str() {
        "steelmc" => fetch_latest_release("Steel-Foundation/SteelMC").await,
        "pumpkin" => fetch_latest_release("Pumpkin-MC/Pumpkin").await,
        "paper" => {
            let base = "https://fill.papermc.io/v3/projects/paper";
            let project = json(base).await?;
            let mut versions: Vec<&str> = project["versions"].as_object().ok_or_else(none)?
                .values().filter_map(|v| v.as_array()).flatten()
                .filter_map(|v| v.as_str()).filter(|v| !v.contains('-')).collect();
            versions.sort_by_key(|v| v.split('.').map(|n| n.parse().unwrap_or(0)).collect::<Vec<u32>>());
            // Newest version that has a stable build.
            for v in versions.iter().rev().take(6) {
                let builds = json(&format!("{base}/versions/{v}/builds")).await?;
                let stable = builds.as_array().ok_or_else(none)?.iter()
                    .filter(|b| b["channel"] == "STABLE")
                    .max_by_key(|b| b["id"].as_u64());
                if let Some(b) = stable {
                    let url = text(&b["downloads"]["server:default"]["url"])?;
                    return Ok(jar(url, format!("{v} build {}", b["id"])));
                }
            }
            Err(none())
        }
        "purpur" => {
            let base = "https://api.purpurmc.org/v2/purpur";
            let project = json(base).await?;
            let v = text(project["versions"].as_array().and_then(|a| a.last()).ok_or_else(none)?)?;
            let build = text(&json(&format!("{base}/{v}")).await?["builds"]["latest"])?;
            Ok(jar(format!("{base}/{v}/{build}/download"), format!("{v} build {build}")))
        }
        "fabric" => {
            let base = "https://meta.fabricmc.net/v2/versions";
            let mut found = Vec::new();
            for part in ["game", "loader", "installer"] {
                let list = json(&format!("{base}/{part}")).await?;
                let item = list.as_array().and_then(|a| a.iter().find(|x| x["stable"] == true)).ok_or_else(none)?;
                found.push(text(&item["version"])?);
            }
            let (game, loader, installer) = (&found[0], &found[1], &found[2]);
            Ok(jar(format!("{base}/loader/{game}/{loader}/{installer}/server/jar"),
                format!("{game} loader {loader}")))
        }
        _ => {
            let manifest = json("https://piston-meta.mojang.com/mc/game/version_manifest_v2.json").await?;
            let v = text(&manifest["latest"]["release"])?;
            let entry = manifest["versions"].as_array()
                .and_then(|a| a.iter().find(|x| x["id"] == v.as_str())).ok_or_else(none)?;
            let detail = json(&text(&entry["url"])?).await?;
            Ok(jar(text(&detail["downloads"]["server"]["url"])?, v))
        }
    }
}

#[derive(Deserialize)]
pub struct ServerQuery {
    name: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    eula: bool,
}

pub async fn list() -> Json<serde_json::Value> {
    Json(serde_json::json!({"current": current(), "kind": kind(), "servers": names(), "kinds": KINDS}))
}

async fn switch(state: &AppState, name: String) {
    *CURRENT.write().unwrap() = name;
    state.logs.lock().await.clear();
}

async fn ensure_stopped(state: &AppState) -> ApiResult<()> {
    if server_running(state).await {
        return Err((StatusCode::CONFLICT, "Stop the running server first.".into()));
    }
    Ok(())
}

pub async fn select(State(state): State<AppState>, Query(q): Query<ServerQuery>) -> ApiResult<Json<Message>> {
    let _guard = busy(&state)?;
    ensure_stopped(&state).await?;
    if !names().contains(&q.name) {
        return Err((StatusCode::NOT_FOUND, "No such server.".into()));
    }
    switch(&state, q.name).await;
    done("Switched server.".into())
}

pub async fn create(State(state): State<AppState>, Query(q): Query<ServerQuery>) -> ApiResult<Json<Message>> {
    let _guard = busy(&state)?;
    ensure_stopped(&state).await?;
    if !valid(&q.name) || !KINDS.contains(&q.kind.as_str()) {
        return Err((StatusCode::BAD_REQUEST, "Use letters, numbers, - or _ and a listed type.".into()));
    }
    let path = PathBuf::from("servers").join(&q.name);
    tokio::fs::create_dir(&path).await.map_err(server_error)?;
    tokio::fs::write(path.join("type.txt"), &q.kind).await.map_err(server_error)?;
    if q.eula {
        tokio::fs::write(path.join("eula.txt"), "eula=true\n").await.map_err(server_error)?;
    }
    switch(&state, q.name).await;
    done("Server created. Click Download.".into())
}
