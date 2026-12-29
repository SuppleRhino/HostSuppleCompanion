mod history;
mod telemetry;

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{SecondsFormat, Utc};
use opentelemetry::logs::Severity;
use rand::distributions::Alphanumeric;
use rand::{thread_rng, Rng};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use history::{CapturePolicy, LastSnapshot};
use telemetry::{Telemetry, TelemetryData};

const SERVICE_NAME: &str = "SuppleCompanionHost";
const SERVICE_DISPLAY: &str = "Supple Companion Host";
const DEFAULT_BIND: &str = "0.0.0.0";
const DEFAULT_PORT: u16 = 47832;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const BACKUP_KEEP: usize = 10;
const LOG_MAX_BYTES: u64 = 1024 * 1024;
const LOG_ROTATED_KEEP: usize = 2;
const CAPTURE_TICK_SECONDS: u64 = 15;
const DEFAULT_CHANGE_INTERVAL_MINUTES: u64 = 60;
const DEFAULT_HEARTBEAT_HOURS: u64 = 12;
const DEFAULT_METRICS_INTERVAL_SECONDS: u64 = 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    pub change_interval_minutes: u64,
    pub heartbeat_hours: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_token: Option<String>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: None,
            change_interval_minutes: DEFAULT_CHANGE_INTERVAL_MINUTES,
            heartbeat_hours: DEFAULT_HEARTBEAT_HOURS,
            history_token: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OtlpConfig {
    pub enabled: bool,
    pub endpoint: String,
    pub instance_id: String,
    pub token: String,
    pub metrics_enabled: bool,
    pub logs_enabled: bool,
    pub metrics_interval_seconds: u64,
    pub environment: String,
}

impl Default for OtlpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: String::new(),
            instance_id: String::new(),
            token: String::new(),
            metrics_enabled: true,
            logs_enabled: true,
            metrics_interval_seconds: DEFAULT_METRICS_INTERVAL_SECONDS,
            environment: "home".to_string(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    bind: String,
    port: u16,
    data_file: String,
    token: String,
    #[serde(default)]
    history: HistoryConfig,
    #[serde(default)]
    otlp: OtlpConfig,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoreFile {
    revision: u64,
    updated_at: Option<String>,
    document: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PutBody {
    base_revision: u64,
    document: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportBody {
    base_revision: u64,
    data: Value,
}

struct AppState {
    config: Config,
    store_lock: Mutex<()>,
    telemetry: Arc<Telemetry>,
    capture_notify: Notify,
    shutdown: Notify,
}

fn history_dir(config: &Config) -> PathBuf {
    config
        .history
        .dir
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| host_dir().join("history"))
}

fn host_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SUPPLE_HOST_DIR") {
        return PathBuf::from(dir);
    }
    let root = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    root.join("SuppleCompanionHost")
}

fn config_path() -> PathBuf {
    host_dir().join("config.json")
}

fn connection_path() -> PathBuf {
    host_dir().join("connection.txt")
}

fn log_path() -> PathBuf {
    host_dir().join("host.log")
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn rotated_log_path(path: &Path, index: usize) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("host.log");
    path.with_file_name(format!("{name}.{index}"))
}

fn rotate_log(path: &Path, keep: usize) {
    if keep == 0 {
        let _ = fs::remove_file(path);
        return;
    }
    let _ = fs::remove_file(rotated_log_path(path, keep));
    for index in (1..keep).rev() {
        let from = rotated_log_path(path, index);
        let to = rotated_log_path(path, index + 1);
        if from.exists() {
            let _ = fs::rename(&from, &to);
        }
    }
    if path.exists() {
        let _ = fs::rename(path, rotated_log_path(path, 1));
    }
}

fn append_log(path: &Path, entry: &str, max_bytes: u64, keep: usize) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(metadata) = fs::metadata(path) {
        if metadata.len() > 0 && metadata.len() + entry.len() as u64 > max_bytes {
            rotate_log(path, keep);
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(entry.as_bytes());
    }
}

fn log_with_level(severity: Severity, line: &str) {
    static LOG_LOCK: Mutex<()> = Mutex::new(());
    let entry = format!("[{}] {}\n", now_iso(), line);
    {
        let _guard = LOG_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        append_log(&log_path(), &entry, LOG_MAX_BYTES, LOG_ROTATED_KEEP);
    }
    telemetry::host_log(severity, "host", line);
}

fn log(line: &str) {
    log_with_level(Severity::Info, line);
}

fn log_error(line: &str) {
    log_with_level(Severity::Error, line);
}

fn new_token() -> String {
    thread_rng()
        .sample_iter(&Alphanumeric)
        .take(40)
        .map(char::from)
        .collect()
}

fn default_config() -> Config {
    Config {
        bind: DEFAULT_BIND.to_string(),
        port: DEFAULT_PORT,
        data_file: host_dir()
            .join("companion-data.json")
            .to_string_lossy()
            .into_owned(),
        token: new_token(),
        history: HistoryConfig {
            dir: Some(host_dir().join("history").to_string_lossy().into_owned()),
            history_token: Some(new_token()),
            ..HistoryConfig::default()
        },
        otlp: OtlpConfig::default(),
    }
}

fn load_config() -> Result<Config, String> {
    let path = config_path();
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("Invalid config {}: {e}", path.display()))
}

fn save_config(config: &Config) -> Result<(), String> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    fs::write(&path, text).map_err(|e| format!("Could not write {}: {e}", path.display()))
}

fn interface_penalty(name: &str) -> u8 {
    let lower = name.to_ascii_lowercase();
    for keyword in [
        "vethernet",
        "wsl",
        "hyper-v",
        "vmware",
        "virtualbox",
        "virtual",
        "loopback",
        "tailscale",
        "zerotier",
        "docker",
        "wireguard",
        "tap",
        "tun",
        "bluetooth",
        "npcap",
    ] {
        if lower.contains(keyword) {
            return 1;
        }
    }
    0
}

fn lan_ipv4s() -> Vec<Ipv4Addr> {
    let mut found: Vec<(u8, String, Ipv4Addr)> = Vec::new();
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for iface in interfaces {
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                let ip = v4.ip;
                if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() {
                    continue;
                }
                let private = ip.is_private();
                let rank = if private { 0 } else { 2 } + interface_penalty(&iface.name);
                found.push((rank, iface.name, ip));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    let has_private = found.iter().any(|(_, _, ip)| ip.is_private());
    let mut result = Vec::new();
    for (_, _, ip) in found {
        if has_private && !ip.is_private() {
            continue;
        }
        if !result.contains(&ip) {
            result.push(ip);
        }
    }
    result
}

fn connection_text(config: &Config) -> String {
    let computer = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "this-pc".to_string());
    let mut url_lines: Vec<String> = Vec::new();
    if config.bind == "0.0.0.0" {
        let ips = lan_ipv4s();
        for ip in ips {
            url_lines.push(format!("http://{}:{}", ip, config.port));
        }
        if url_lines.is_empty() {
            url_lines.push(format!("http://{}:{}", computer, config.port));
        }
    } else {
        url_lines.push(format!("http://{}:{}", config.bind, config.port));
    }

    let mut lines = vec!["Supple Companion Host".to_string()];
    for url in &url_lines {
        lines.push(format!("URL: {url}"));
    }
    lines.push(format!("Local URL: http://127.0.0.1:{}", config.port));
    lines.push(format!("Token: {}", config.token));
    lines.push(format!("Config: {}", config_path().display()));
    lines.push(format!("Data file: {}", config.data_file));
    lines.push(format!("Log file: {}", log_path().display()));
    lines.push(format!("Host folder: {}", host_dir().display()));
    if config.history.enabled {
        lines.push(format!("History folder: {}", history_dir(config).display()));
        let history_base = url_lines
            .first()
            .cloned()
            .unwrap_or_else(|| format!("http://127.0.0.1:{}", config.port));
        lines.push(format!("History URL: {history_base}/api/v1/history"));
        if let Some(token) = config
            .history
            .history_token
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            lines.push(format!("History token (read-only): {token}"));
        }
    } else {
        lines.push("History: disabled".to_string());
    }
    if config.otlp.enabled {
        lines.push(format!("OTLP: enabled -> {}", config.otlp.endpoint.trim()));
    } else {
        lines.push("OTLP: disabled".to_string());
    }
    lines.join("\r\n")
}

fn write_connection_file(config: &Config) -> Result<(), String> {
    let path = connection_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let mut text = connection_text(config);
    text.push_str("\r\n");
    fs::write(&path, text).map_err(|e| format!("Could not write {}: {e}", path.display()))
}

fn read_store(path: &Path) -> Result<StoreFile, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("Stored data file {} is not valid JSON: {e}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(StoreFile {
            revision: 0,
            updated_at: None,
            document: None,
        }),
        Err(err) => Err(format!("Could not read {}: {err}", path.display())),
    }
}

fn backups_dir(path: &Path) -> PathBuf {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("backups")
}

fn prune_backups(dir: &Path, prefix: &str, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|kind| kind.is_file()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(prefix) && name.ends_with(".json"))
        .collect();
    names.sort();
    let remove = names.len().saturating_sub(keep);
    for name in names.into_iter().take(remove) {
        let _ = fs::remove_file(dir.join(name));
    }
}

fn backup_store_file(path: &Path) -> Result<(), String> {
    let current = read_store(path)?;
    let dir = backups_dir(path);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Could not create backup folder {}: {e}", dir.display()))?;
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("companion-data");
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let base = format!("{stem}-{stamp}-r{:010}", current.revision);
    let mut backup_path = dir.join(format!("{base}.json"));
    let mut suffix = 1;
    while backup_path.exists() {
        backup_path = dir.join(format!("{base}-{suffix}.json"));
        suffix += 1;
    }
    fs::copy(path, &backup_path).map_err(|e| {
        format!(
            "Could not back up {} to {}: {e}",
            path.display(),
            backup_path.display()
        )
    })?;
    prune_backups(&dir, &format!("{stem}-"), BACKUP_KEEP);
    Ok(())
}

fn write_store_atomic(path: &Path, store: &StoreFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Data file path has no file name.".to_string())?;
    let temp_path = path.with_file_name(format!("{file_name}.tmp"));
    let bytes = serde_json::to_vec(store).map_err(|e| e.to_string())?;

    let mut file = File::create(&temp_path)
        .map_err(|e| format!("Could not create {}: {e}", temp_path.display()))?;
    file.write_all(&bytes)
        .map_err(|e| format!("Could not write {}: {e}", temp_path.display()))?;
    file.sync_all()
        .map_err(|e| format!("Could not flush {}: {e}", temp_path.display()))?;
    drop(file);

    if path.exists() {
        if let Err(err) = backup_store_file(path) {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
    }
    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("Could not replace {}: {err}", path.display()));
    }
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(given) = value.strip_prefix("Bearer ").or_else(|| value.strip_prefix("bearer ")) else {
        return false;
    };
    constant_time_eq(given.trim().as_bytes(), token.as_bytes())
}

fn history_authorized(headers: &HeaderMap, config: &Config) -> bool {
    if authorized(headers, &config.token) {
        return true;
    }
    match config
        .history
        .history_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        Some(token) => authorized(headers, token),
        None => false,
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response()
}

fn internal_error(message: String) -> Response {
    log(&format!("error: {message}"));
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": message })),
    )
        .into_response()
}

fn ping_payload() -> Value {
    json!({
        "ok": true,
        "service": SERVICE_DISPLAY,
        "version": env!("CARGO_PKG_VERSION")
    })
}

async fn health() -> Json<Value> {
    Json(ping_payload())
}

async fn ping(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.config.token) {
        return unauthorized();
    }
    Json(ping_payload()).into_response()
}

async fn get_store(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.config.token) {
        return unauthorized();
    }
    let _guard = state.store_lock.lock().unwrap();
    match read_store(Path::new(&state.config.data_file)) {
        Ok(store) => Json(store).into_response(),
        Err(err) => internal_error(err),
    }
}

async fn put_store(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<PutBody>,
) -> Response {
    if !authorized(&headers, &state.config.token) {
        return unauthorized();
    }
    if !body.document.is_object() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "document_must_be_object" })),
        )
            .into_response();
    }

    let _guard = state.store_lock.lock().unwrap();
    let path = Path::new(&state.config.data_file);
    let current = match read_store(path) {
        Ok(store) => store,
        Err(err) => return internal_error(err),
    };
    if body.base_revision != current.revision {
        log(&format!(
            "rejected write: base revision {} but current is {}",
            body.base_revision, current.revision
        ));
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "revision_mismatch", "current": current })),
        )
            .into_response();
    }

    let next = StoreFile {
        revision: current.revision + 1,
        updated_at: Some(now_iso()),
        document: Some(body.document),
    };
    if let Err(err) = write_store_atomic(path, &next) {
        return internal_error(err);
    }
    state.telemetry.set_store_revision(next.revision);
    state.capture_notify.notify_one();
    log(&format!("saved revision {}", next.revision));
    Json(next).into_response()
}

fn extract_import_document(data: &Value) -> Result<Value, String> {
    let document = match data.get("document") {
        Some(doc) => doc.clone(),
        None => data.clone(),
    };
    let Some(obj) = document.as_object() else {
        return Err("Imported data must be a JSON object.".to_string());
    };
    let Some(characters) = obj.get("characters") else {
        return Err("Imported data does not contain a characters list.".to_string());
    };
    if !characters.is_array() {
        return Err("Imported characters value must be an array.".to_string());
    }
    let tombstones = match obj.get("tombstones") {
        Some(items) if items.is_array() => items.clone(),
        _ => json!([]),
    };
    let schema = obj.get("schema").and_then(Value::as_u64).unwrap_or(1);
    Ok(json!({
        "schema": schema,
        "characters": characters.clone(),
        "tombstones": tombstones
    }))
}

async fn import_store(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<ImportBody>,
) -> Response {
    if !authorized(&headers, &state.config.token) {
        return unauthorized();
    }
    let document = match extract_import_document(&body.data) {
        Ok(doc) => doc,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid_import", "message": message })),
            )
                .into_response();
        }
    };

    let _guard = state.store_lock.lock().unwrap();
    let path = Path::new(&state.config.data_file);
    let current = match read_store(path) {
        Ok(store) => store,
        Err(err) => return internal_error(err),
    };
    if body.base_revision != current.revision {
        log(&format!(
            "rejected import: base revision {} but current is {}",
            body.base_revision, current.revision
        ));
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "revision_mismatch", "current": current })),
        )
            .into_response();
    }

    let count = document
        .get("characters")
        .and_then(Value::as_array)
        .map(|items| items.len())
        .unwrap_or(0);
    let next = StoreFile {
        revision: current.revision + 1,
        updated_at: Some(now_iso()),
        document: Some(document),
    };
    if let Err(err) = write_store_atomic(path, &next) {
        return internal_error(err);
    }
    state.telemetry.set_store_revision(next.revision);
    state.capture_notify.notify_one();
    log(&format!("imported revision {} with {} characters", next.revision, count));
    Json(next).into_response()
}

async fn get_history_index(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !history_authorized(&headers, &state.config) {
        return unauthorized();
    }
    Json(history::read_index(&history_dir(&state.config))).into_response()
}

async fn get_history_latest(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !history_authorized(&headers, &state.config) {
        return unauthorized();
    }
    match history::read_latest(&history_dir(&state.config)) {
        Some(snapshot) => Json(snapshot).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "no_snapshots" }))).into_response(),
    }
}

async fn get_history_month(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(month): AxumPath<String>,
) -> Response {
    if !history_authorized(&headers, &state.config) {
        return unauthorized();
    }
    match history::read_month(&history_dir(&state.config), &month) {
        Ok(Some(items)) => Json(items).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "month_not_found" }))).into_response(),
        Err(err) => internal_error(err),
    }
}

fn app_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/v1/ping", get(ping))
        .route("/api/v1/store", get(get_store).put(put_store))
        .route("/api/v1/import", post(import_store))
        .route("/api/v1/history/index", get(get_history_index))
        .route("/api/v1/history/latest", get(get_history_latest))
        .route("/api/v1/history/months/{month}", get(get_history_month))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

fn load_store_locked(state: &AppState) -> Result<StoreFile, String> {
    read_store(Path::new(&state.config.data_file))
}

fn capture_tick(state: &AppState, startup: bool) -> Result<Option<PathBuf>, String> {
    let config = &state.config;
    if !config.history.enabled && !config.otlp.enabled {
        return Ok(None);
    }
    let dir = history_dir(config);
    let _store_guard = state.store_lock.lock().unwrap_or_else(|p| p.into_inner());
    let store = load_store_locked(state)?;

    let last_meta: Option<LastSnapshot> = if config.history.enabled {
        history::read_latest(&dir)
            .as_ref()
            .and_then(history::parse_last_snapshot)
    } else {
        let data = state.telemetry.data();
        let guard = data.lock().unwrap_or_else(|p| p.into_inner());
        guard.snapshot.as_ref().and_then(history::parse_last_snapshot)
    };

    let policy = CapturePolicy {
        change_interval_minutes: config.history.change_interval_minutes,
        heartbeat_hours: config.history.heartbeat_hours,
    };
    let now = Utc::now();
    let Some(decision) = history::decide_capture(
        store.revision,
        store.document.is_some(),
        last_meta.as_ref(),
        now,
        &policy,
        startup,
    ) else {
        state.telemetry.set_store_revision(store.revision);
        return Ok(None);
    };

    let snapshot = history::build_snapshot(
        store.document.as_ref(),
        store.revision,
        decision.reason,
        decision.changed,
        now,
    );

    let (snapshot_count, written_path) = if config.history.enabled {
        let _capture_lock = history::acquire_lock(&dir)?;
        let path = history::write_snapshot(&dir, &snapshot)?;
        let index = history::read_index(&dir);
        let count = index
            .get("snapshotCount")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        (count, Some(path))
    } else {
        let data = state.telemetry.data();
        let count = {
            let guard = data.lock().unwrap_or_else(|p| p.into_inner());
            guard.snapshot_count.saturating_add(1)
        };
        (count, None)
    };

    state.telemetry.update_snapshot(&snapshot, snapshot_count);
    state.telemetry.emit_snapshot_log(&snapshot);
    log(&format!(
        "saved snapshot ({}, revision {}, {} characters{})",
        decision.reason,
        store.revision,
        snapshot
            .pointer("/roster/characters")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        written_path
            .as_ref()
            .map(|path| format!(", {}", path.display()))
            .unwrap_or_default()
    ));
    Ok(written_path)
}

async fn capture_worker(state: Arc<AppState>) {
    let mut startup = true;
    loop {
        match capture_tick(&state, startup) {
            Ok(_) => {}
            Err(err) => log_error(&format!("snapshot capture failed: {err}")),
        }
        startup = false;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(CAPTURE_TICK_SECONDS)) => {}
            _ = state.capture_notify.notified() => {}
            _ = state.shutdown.notified() => break,
        }
    }
}

async fn serve<F>(config: Config, shutdown: F) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    let data: Arc<Mutex<TelemetryData>> = Arc::new(Mutex::new(TelemetryData::default()));
    let history_enabled = config.history.enabled;
    let dir = history_dir(&config);
    if history_enabled {
        if let Some(latest) = history::read_latest(&dir) {
            let index = history::read_index(&dir);
            let count = index.get("snapshotCount").and_then(Value::as_u64).unwrap_or(0);
            let mut guard = data.lock().unwrap_or_else(|p| p.into_inner());
            let ts = latest
                .get("capturedAt")
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.timestamp());
            let revision = latest.get("revision").and_then(Value::as_u64);
            guard.snapshot = Some(latest);
            guard.snapshot_count = count;
            guard.last_snapshot_ts = ts;
            guard.store_revision = revision;
        }
    }
    if let Ok(store) = read_store(Path::new(&config.data_file)) {
        data.lock().unwrap_or_else(|p| p.into_inner()).store_revision = Some(store.revision);
    }

    let telemetry = match telemetry::init(&config, data.clone()) {
        Ok(telemetry) => telemetry,
        Err(err) => {
            log_error(&format!("OTLP disabled: {err}"));
            let mut disabled_config = config.clone();
            disabled_config.otlp.enabled = false;
            telemetry::init(&disabled_config, data.clone()).unwrap_or_else(|_| unreachable!("disabled telemetry cannot fail"))
        }
    };
    telemetry::set_global(telemetry.clone());
    let worker_enabled = history_enabled || config.otlp.enabled;
    let state = Arc::new(AppState {
        config: config.clone(),
        store_lock: Mutex::new(()),
        telemetry: telemetry.clone(),
        capture_notify: Notify::new(),
        shutdown: Notify::new(),
    });
    let worker = if worker_enabled {
        Some(tokio::spawn(capture_worker(state.clone())))
    } else {
        None
    };
    let app = app_router(state.clone());

    let addr: SocketAddr = format!("{}:{}", config.bind, config.port)
        .parse()
        .map_err(|e| format!("Invalid bind address: {e}"))?;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("Could not listen on {addr}: {e}"))?;
    log(&format!("listening on {addr}"));
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|e| format!("Server stopped: {e}"));
    state.shutdown.notify_one();
    if let Some(worker) = worker {
        let _ = worker.await;
    }
    if result.is_ok() {
        log("stopped listening");
    }
    telemetry.shutdown();
    result
}

fn print_help() {
    println!("Supple Companion Host");
    println!();
    println!("Commands:");
    println!("  init [--data-dir PATH] [--port PORT] [--bind IP]");
    println!("       [--otlp-endpoint URL --otlp-instance-id ID --otlp-token-file PATH]");
    println!("       [--otlp-disable]");
    println!("      Create or update config.json and connection.txt.");
    println!("      OTLP options enable Grafana Cloud export; without them existing OTLP");
    println!("      settings are kept. The token can also come from SUPPLE_OTLP_TOKEN.");
    println!("  show");
    println!("      Print connection details, history URL/token and OTLP status.");
    println!("  snapshot");
    println!("      Capture a history snapshot now.");
    println!("  otlp-check --endpoint URL --instance-id ID [--token-file PATH]");
    println!("             [--metrics-only | --logs-only]");
    println!("      Test Grafana Cloud OTLP connectivity and auth without saving anything.");
    println!("      The token comes from --token-file, SUPPLE_OTLP_TOKEN or stdin.");
    println!("  otlp-test");
    println!("      Test OTLP using the saved config.json.");
    println!("  otlp-info --field enabled|endpoint|instance");
    println!("      Print one OTLP setting for the installer.");
    println!("  console");
    println!("      Run the HTTP host in this console window.");
    println!("  service");
    println!("      Run under the Windows service control manager.");
}

#[derive(Default)]
struct InitArgs {
    data_dir: Option<PathBuf>,
    port: Option<u16>,
    bind: Option<String>,
    otlp_endpoint: Option<String>,
    otlp_instance_id: Option<String>,
    otlp_token_file: Option<PathBuf>,
    otlp_disable: bool,
}

fn parse_init_args(args: &[String]) -> Result<InitArgs, String> {
    let mut parsed = InitArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| "--data-dir needs a path".to_string())?;
                parsed.data_dir = Some(PathBuf::from(value));
            }
            "--port" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| "--port needs a number".to_string())?;
                parsed.port = Some(value.parse::<u16>().map_err(|_| "Port must be 1 to 65535.".to_string())?);
            }
            "--bind" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| "--bind needs an address".to_string())?;
                parsed.bind = Some(value.clone());
            }
            "--otlp-endpoint" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| "--otlp-endpoint needs a URL".to_string())?;
                parsed.otlp_endpoint = Some(value.trim().to_string());
            }
            "--otlp-instance-id" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| "--otlp-instance-id needs a value".to_string())?;
                parsed.otlp_instance_id = Some(value.trim().to_string());
            }
            "--otlp-token-file" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| "--otlp-token-file needs a path".to_string())?;
                parsed.otlp_token_file = Some(PathBuf::from(value));
            }
            "--otlp-disable" => parsed.otlp_disable = true,
            other => return Err(format!("Unknown option: {other}")),
        }
        i += 1;
    }
    Ok(parsed)
}

fn read_token_file(path: &Path) -> Result<String, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("Could not read token file {}: {e}", path.display()))?;
    let token = text.trim().to_string();
    if token.is_empty() {
        return Err(format!("Token file {} is empty.", path.display()));
    }
    Ok(token)
}

fn resolve_otlp_token(token_file: Option<&Path>) -> Result<String, String> {
    if let Some(path) = token_file {
        return read_token_file(path);
    }
    match std::env::var("SUPPLE_OTLP_TOKEN") {
        Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        _ => Err("OTLP token is required: pass --otlp-token-file PATH or set SUPPLE_OTLP_TOKEN.".to_string()),
    }
}

fn cmd_init(args: &[String]) {
    let parsed = match parse_init_args(args) {
        Ok(values) => values,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    };

    let mut config = load_config().unwrap_or_else(|_| default_config());
    if let Some(port) = parsed.port {
        config.port = port;
    }
    if let Some(bind) = parsed.bind {
        config.bind = bind;
    }
    if let Some(dir) = parsed.data_dir {
        config.data_file = dir.join("companion-data.json").to_string_lossy().into_owned();
    }
    if config.token.trim().is_empty() {
        config.token = new_token();
    }
    if config.history.history_token.as_deref().map(str::trim).unwrap_or("").is_empty() {
        config.history.history_token = Some(new_token());
    }

    let has_otlp_args = parsed.otlp_endpoint.is_some() || parsed.otlp_instance_id.is_some() || parsed.otlp_token_file.is_some();
    if parsed.otlp_disable && has_otlp_args {
        eprintln!("--otlp-disable cannot be combined with OTLP endpoint, instance ID or token options.");
        std::process::exit(2);
    }
    if parsed.otlp_disable {
        config.otlp.enabled = false;
    }
    if has_otlp_args {
        let endpoint = parsed
            .otlp_endpoint
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "--otlp-endpoint is required when setting OTLP options.".to_string());
        let instance_id = parsed
            .otlp_instance_id
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "--otlp-instance-id is required when setting OTLP options.".to_string());
        let token = resolve_otlp_token(parsed.otlp_token_file.as_deref());
        match (endpoint, instance_id, token) {
            (Ok(endpoint), Ok(instance_id), Ok(token)) => {
                if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
                    eprintln!("--otlp-endpoint must start with https:// or http://.");
                    std::process::exit(2);
                }
                config.otlp.endpoint = endpoint;
                config.otlp.instance_id = instance_id;
                config.otlp.token = token;
                config.otlp.enabled = true;
                if config.otlp.metrics_interval_seconds == 0 {
                    config.otlp.metrics_interval_seconds = DEFAULT_METRICS_INTERVAL_SECONDS;
                }
            }
            (Err(err), _, _) | (_, Err(err), _) | (_, _, Err(err)) => {
                eprintln!("{err}");
                std::process::exit(2);
            }
        }
    }

    if let Err(err) = save_config(&config) {
        eprintln!("{err}");
        std::process::exit(1);
    }
    if let Some(parent) = Path::new(&config.data_file).parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            eprintln!("Could not create data folder {}: {err}", parent.display());
            std::process::exit(1);
        }
    }
    if let Err(err) = write_connection_file(&config) {
        eprintln!("{err}");
        std::process::exit(1);
    }
    println!("{}", connection_text(&config));
}

fn cmd_show() {
    match load_config() {
        Ok(config) => println!("{}", connection_text(&config)),
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    }
}

fn cmd_snapshot() {
    let config = match load_config() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };
    if !config.history.enabled {
        eprintln!("History is disabled in config.json.");
        std::process::exit(1);
    }
    let dir = history_dir(&config);
    let store = match read_store(Path::new(&config.data_file)) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };
    let last = history::read_latest(&dir).as_ref().and_then(history::parse_last_snapshot);
    let changed = last
        .as_ref()
        .map(|previous| previous.revision != store.revision)
        .unwrap_or(store.document.is_some() || store.revision > 0);
    let snapshot = history::build_snapshot(store.document.as_ref(), store.revision, "manual", changed, Utc::now());
    let _lock = match history::acquire_lock(&dir) {
        Ok(lock) => lock,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };
    match history::write_snapshot(&dir, &snapshot) {
        Ok(path) => println!(
            "Snapshot saved: {} ({}, revision {})",
            path.display(),
            snapshot["capturedAt"].as_str().unwrap_or(""),
            store.revision
        ),
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    }
}

fn cmd_otlp_check(args: &[String]) {
    let mut endpoint: Option<String> = None;
    let mut instance_id: Option<String> = None;
    let mut token_file: Option<PathBuf> = None;
    let mut metrics_only = false;
    let mut logs_only = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--endpoint" => {
                i += 1;
                endpoint = args.get(i).cloned();
            }
            "--instance-id" => {
                i += 1;
                instance_id = args.get(i).cloned();
            }
            "--token-file" => {
                i += 1;
                token_file = args.get(i).map(PathBuf::from);
            }
            "--metrics-only" => metrics_only = true,
            "--logs-only" => logs_only = true,
            other => {
                eprintln!("Unknown option: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if metrics_only && logs_only {
        eprintln!("--metrics-only and --logs-only cannot be combined.");
        std::process::exit(2);
    }
    let (Some(endpoint), Some(instance_id)) = (endpoint, instance_id) else {
        eprintln!("Usage: supple-companion-host.exe otlp-check --endpoint URL --instance-id ID [--token-file PATH] [--metrics-only | --logs-only]");
        std::process::exit(2);
    };
    let token = match token_file.as_deref() {
        Some(path) => read_token_file(path),
        None => match std::env::var("SUPPLE_OTLP_TOKEN") {
            Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
            _ => {
                let mut buffer = String::new();
                match std::io::stdin().read_to_string(&mut buffer) {
                    Ok(_) if !buffer.trim().is_empty() => Ok(buffer.trim().to_string()),
                    _ => Err("No token provided (use --token-file, SUPPLE_OTLP_TOKEN or stdin).".to_string()),
                }
            }
        },
    };
    let token = match token {
        Ok(token) => token,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    };
    let outcomes = telemetry::probe(
        endpoint.trim(),
        instance_id.trim(),
        &token,
        !logs_only,
        !metrics_only,
    );
    for outcome in &outcomes {
        println!("{}", outcome.line());
    }
    if outcomes.iter().all(|outcome| outcome.ok) {
        std::process::exit(0);
    }
    std::process::exit(1);
}

fn cmd_otlp_test() {
    let config = match load_config() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };
    if !config.otlp.enabled {
        eprintln!("OTLP is not enabled in config.json.");
        std::process::exit(1);
    }
    if !config.otlp.metrics_enabled && !config.otlp.logs_enabled {
        eprintln!("Both metricsEnabled and logsEnabled are false; nothing to test.");
        std::process::exit(1);
    }
    if config.otlp.endpoint.trim().is_empty()
        || config.otlp.instance_id.trim().is_empty()
        || config.otlp.token.trim().is_empty()
    {
        eprintln!("OTLP config is incomplete (endpoint, instanceId and token are required).");
        std::process::exit(1);
    }
    let outcomes = telemetry::probe(
        config.otlp.endpoint.trim(),
        config.otlp.instance_id.trim(),
        config.otlp.token.trim(),
        config.otlp.metrics_enabled,
        config.otlp.logs_enabled,
    );
    for outcome in &outcomes {
        println!("{}", outcome.line());
    }
    if outcomes.iter().all(|outcome| outcome.ok) {
        std::process::exit(0);
    }
    std::process::exit(1);
}

fn cmd_otlp_info(args: &[String]) {
    let mut field = "enabled".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--field" => {
                i += 1;
                field = args.get(i).cloned().unwrap_or_default();
            }
            other => {
                eprintln!("Unknown option: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let config = load_config().ok();
    match field.as_str() {
        "enabled" => println!(
            "{}",
            if config.as_ref().map(|c| c.otlp.enabled).unwrap_or(false) {
                "1"
            } else {
                "0"
            }
        ),
        "endpoint" => println!(
            "{}",
            config
                .as_ref()
                .map(|c| c.otlp.endpoint.trim().to_string())
                .unwrap_or_default()
        ),
        "instance" => println!(
            "{}",
            config
                .as_ref()
                .map(|c| c.otlp.instance_id.trim().to_string())
                .unwrap_or_default()
        ),
        other => {
            eprintln!("Unknown field: {other}");
            std::process::exit(2);
        }
    }
}

fn cmd_console() {
    let config = match load_config() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("{err}");
            eprintln!("Run supple-companion-host.exe init first.");
            std::process::exit(1);
        }
    };
    if let Err(err) = write_connection_file(&config) {
        eprintln!("{err}");
    }
    println!("{}", connection_text(&config));
    println!();
    println!("Press Ctrl+C to stop.");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    if let Err(err) = runtime.block_on(serve(config, async {
        let _ = tokio::signal::ctrl_c().await;
    })) {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod service {
    use super::*;

    use std::sync::mpsc;
    use std::time::Duration;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle};
    use windows_service::{define_windows_service, service_dispatcher};

    define_windows_service!(ffi_service_main, service_main);

    pub fn run() {
        if let Err(err) = service_dispatcher::start(SERVICE_NAME, ffi_service_main) {
            log(&format!("service dispatcher failed: {err}"));
            eprintln!("Service dispatcher failed: {err}");
            std::process::exit(1);
        }
    }

    fn service_main(_arguments: Vec<OsString>) {
        if let Err(err) = run_service() {
            log(&format!("service stopped with error: {err}"));
        }
    }

    fn run_service() -> windows_service::Result<()> {
        let config = match load_config() {
            Ok(config) => config,
            Err(err) => {
                log(&format!("could not load config: {err}"));
                return Ok(());
            }
        };

        let (shutdown_tx, shutdown_rx) = mpsc::channel();
        let event_handler = move |control_event| -> ServiceControlHandlerResult {
            match control_event {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    let _ = shutdown_tx.send(());
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        };

        let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)?;
        status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::StartPending,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::from_secs(5),
            process_id: None,
        })?;

        if let Err(err) = write_connection_file(&config) {
            log(&format!("could not write connection file: {err}"));
        }

        status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::from_secs(5),
            process_id: None,
        })?;

        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(err) => {
                log(&format!("could not start runtime: {err}"));
                set_stopped(&status_handle);
                return Ok(());
            }
        };

        let result = runtime.block_on(async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = shutdown_rx.recv();
                let _ = tx.send(());
            });
            serve(config, async {
                let _ = rx.await;
            })
            .await
        });
        if let Err(err) = result {
            log(&format!("server error: {err}"));
        }
        set_stopped(&status_handle);
        Ok(())
    }

    fn set_stopped(status_handle: &ServiceStatusHandle) {
        let _ = status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::from_secs(5),
            process_id: None,
        });
    }
}

#[cfg(not(windows))]
mod service {
    pub fn run() {
        eprintln!("The service command is only available on Windows.");
        std::process::exit(1);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("service") => service::run(),
        Some("init") => cmd_init(&args[1..]),
        Some("show") => cmd_show(),
        Some("snapshot") => cmd_snapshot(),
        Some("otlp-check") => cmd_otlp_check(&args[1..]),
        Some("otlp-test") => cmd_otlp_test(),
        Some("otlp-info") => cmd_otlp_info(&args[1..]),
        Some("console") | Some("run") => cmd_console(),
        Some("help") | Some("-h") | Some("--help") => print_help(),
        None => print_help(),
        Some(other) => {
            eprintln!("Unknown command: {other}");
            print_help();
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_long_enough() {
        let token = new_token();
        assert_eq!(token.len(), 40);
        assert!(token.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn bearer_check_is_exact() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer abc123".parse().unwrap());
        assert!(authorized(&headers, "abc123"));
        assert!(!authorized(&headers, "abc124"));
        assert!(!authorized(&headers, "abc"));
    }

    #[test]
    fn import_accepts_wrapper_and_document() {
        let wrapper = json!({
            "revision": 2,
            "updatedAt": "2026-12-24T03:00:00.000Z",
            "document": {
                "schema": 1,
                "characters": [{ "id": "chr_1" }],
                "tombstones": []
            }
        });
        let from_wrapper = extract_import_document(&wrapper).unwrap();
        assert_eq!(from_wrapper["characters"].as_array().unwrap().len(), 1);

        let direct = json!({ "characters": [{ "id": "chr_2" }] });
        let from_direct = extract_import_document(&direct).unwrap();
        assert_eq!(from_direct["characters"][0]["id"], "chr_2");

        assert!(extract_import_document(&json!({ "hello": "world" })).is_err());
    }

    #[test]
    fn store_round_trip() {
        let dir = std::env::temp_dir().join(format!("supple-host-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("companion-data.json");
        let store = StoreFile {
            revision: 3,
            updated_at: Some(now_iso()),
            document: Some(json!({ "characters": [] })),
        };
        write_store_atomic(&path, &store).unwrap();
        let loaded = read_store(&path).unwrap();
        assert_eq!(loaded.revision, 3);
        assert_eq!(loaded.document.unwrap()["characters"], json!([]));
        let _ = fs::remove_dir_all(&dir);
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("supple-host-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn store_writes_keep_recent_backups() {
        let dir = test_dir("backup-test");
        let path = dir.join("companion-data.json");
        for revision in 1..=14 {
            let store = StoreFile {
                revision,
                updated_at: Some(now_iso()),
                document: Some(json!({
                    "characters": [{ "id": format!("chr_{revision}") }],
                    "tombstones": []
                })),
            };
            write_store_atomic(&path, &store).unwrap();
        }

        let backups = dir.join("backups");
        let mut names: Vec<String> = fs::read_dir(&backups)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.len(), BACKUP_KEEP);

        let mut revisions: Vec<u64> = names
            .iter()
            .map(|name| {
                let text = fs::read_to_string(backups.join(name)).unwrap();
                let backup: StoreFile = serde_json::from_str(&text).unwrap();
                backup.revision
            })
            .collect();
        revisions.sort();
        assert_eq!(revisions, (4..=13).collect::<Vec<_>>());

        let newest = fs::read_to_string(backups.join(names.last().unwrap())).unwrap();
        let newest: StoreFile = serde_json::from_str(&newest).unwrap();
        assert_eq!(newest.document.unwrap()["characters"][0]["id"], "chr_13");
        assert_eq!(read_store(&path).unwrap().revision, 14);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_rotates_and_keeps_recent_files() {
        let dir = test_dir("log-test");
        let path = dir.join("host.log");
        for index in 0..40 {
            let entry = format!("entry-{index:02}-padpadpadpadpadpadpadpadpadpadpadpad\n");
            append_log(&path, &entry, 200, 2);
        }

        let active = fs::read_to_string(&path).unwrap();
        let rotated_one = fs::read_to_string(dir.join("host.log.1")).unwrap();
        let rotated_two = fs::read_to_string(dir.join("host.log.2")).unwrap();

        assert!(fs::metadata(&path).unwrap().len() <= 200);
        assert!(active.contains("entry-36"));
        assert!(active.contains("entry-39"));
        assert!(rotated_one.contains("entry-32"));
        assert!(rotated_one.contains("entry-35"));
        assert!(rotated_two.contains("entry-28"));
        assert!(rotated_two.contains("entry-31"));
        assert!(!dir.join("host.log.3").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    fn test_config(dir: &Path) -> Config {
        Config {
            bind: "127.0.0.1".to_string(),
            port: 0,
            data_file: dir.join("companion-data.json").to_string_lossy().into_owned(),
            token: "main-token".to_string(),
            history: HistoryConfig {
                enabled: true,
                dir: Some(dir.join("history").to_string_lossy().into_owned()),
                change_interval_minutes: 60,
                heartbeat_hours: 12,
                history_token: Some("history-read-token".to_string()),
            },
            otlp: OtlpConfig::default(),
        }
    }

    fn test_state(config: Config) -> Arc<AppState> {
        let data = Arc::new(Mutex::new(TelemetryData::default()));
        let telemetry = telemetry::init(&config, data).unwrap();
        Arc::new(AppState {
            config,
            store_lock: Mutex::new(()),
            telemetry,
            capture_notify: Notify::new(),
            shutdown: Notify::new(),
        })
    }

    #[tokio::test]
    async fn history_routes_enforce_tokens_and_serve_files() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = test_dir("history-routes");
        let state = test_state(test_config(&dir));
        let app = app_router(state.clone());
        let get = |uri: &str, token: Option<&str>| {
            let mut builder = Request::builder().uri(uri).method("GET");
            if let Some(token) = token {
                builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            let request = builder.body(Body::empty()).unwrap();
            app.clone().oneshot(request)
        };

        assert_eq!(get("/api/v1/history/index", None).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(get("/api/v1/history/index", Some("wrong")).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        let index = get("/api/v1/history/index", Some("main-token")).await.unwrap();
        assert_eq!(index.status(), StatusCode::OK);
        let body = axum::body::to_bytes(index.into_body(), 1_000_000).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["snapshotCount"], 0);
        assert_eq!(get("/api/v1/history/latest", Some("history-read-token")).await.unwrap().status(), StatusCode::NOT_FOUND);

        let store = StoreFile {
            revision: 4,
            updated_at: Some(now_iso()),
            document: Some(json!({ "characters": [{ "id": "chr_1", "name": "A", "status": "created", "level": 12 }] })),
        };
        write_store_atomic(Path::new(&state.config.data_file), &store).unwrap();
        let snapshot = history::build_snapshot(store.document.as_ref(), 4, "manual", true, Utc::now());
        history::write_snapshot(&history_dir(&state.config), &snapshot).unwrap();
        let month = &snapshot["capturedAt"].as_str().unwrap()[..7];

        let latest = get("/api/v1/history/latest", Some("history-read-token")).await.unwrap();
        assert_eq!(latest.status(), StatusCode::OK);
        let latest_body = axum::body::to_bytes(latest.into_body(), 1_000_000).await.unwrap();
        let latest_json: Value = serde_json::from_slice(&latest_body).unwrap();
        assert_eq!(latest_json["revision"], 4);

        let month_response = get(&format!("/api/v1/history/months/{month}"), Some("history-read-token")).await.unwrap();
        assert_eq!(month_response.status(), StatusCode::OK);
        let month_body = axum::body::to_bytes(month_response.into_body(), 1_000_000).await.unwrap();
        let month_json: Value = serde_json::from_slice(&month_body).unwrap();
        assert_eq!(month_json.as_array().unwrap().len(), 1);
        assert_eq!(get("/api/v1/history/months/1999-01", Some("main-token")).await.unwrap().status(), StatusCode::NOT_FOUND);
        assert_eq!(get("/api/v1/history/months/not-a-month", Some("main-token")).await.unwrap().status(), StatusCode::NOT_FOUND);

        // The read-only history token must not be able to write the store.
        let put_request = Request::builder()
            .uri("/api/v1/store")
            .method("PUT")
            .header(header::AUTHORIZATION, "Bearer history-read-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "baseRevision": 4, "document": { "characters": [] } }).to_string()))
            .unwrap();
        let put_response = app.clone().oneshot(put_request).await.unwrap();
        assert_eq!(put_response.status(), StatusCode::UNAUTHORIZED);

        let put_ok = Request::builder()
            .uri("/api/v1/store")
            .method("PUT")
            .header(header::AUTHORIZATION, "Bearer main-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "baseRevision": 4, "document": { "characters": [] } }).to_string()))
            .unwrap();
        let put_ok_response = app.clone().oneshot(put_ok).await.unwrap();
        assert_eq!(put_ok_response.status(), StatusCode::OK);
        let put_body = axum::body::to_bytes(put_ok_response.into_body(), 1_000_000).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&put_body).unwrap()["revision"], 5);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_tick_writes_history_and_respects_intervals() {
        let dir = test_dir("capture-tick");
        std::env::set_var("SUPPLE_HOST_DIR", &dir);
        let config = test_config(&dir);
        let state = test_state(config.clone());
        let store_path = Path::new(&config.data_file);
        let snap_dir = history_dir(&config);

        write_store_atomic(
            store_path,
            &StoreFile {
                revision: 1,
                updated_at: Some(now_iso()),
                document: Some(json!({ "characters": [{ "id": "chr_1", "name": "A", "status": "created", "level": 10, "faction": "horde" }] })),
            },
        )
        .unwrap();

        // Startup with no history: captures immediately.
        let first = capture_tick(&state, true).unwrap().expect("startup snapshot");
        assert!(first.exists());
        let latest = history::read_latest(&snap_dir).unwrap();
        assert_eq!(latest["reason"], "startup");
        assert_eq!(latest["revision"], 1);
        assert_eq!(latest["changed"], true);
        assert_eq!(latest["roster"]["created"], 1);
        assert_eq!(history::read_index(&snap_dir)["snapshotCount"], 1);

        // Unchanged shortly after: nothing.
        assert!(capture_tick(&state, false).unwrap().is_none());

        // Changed shortly after: wait for the hourly interval.
        write_store_atomic(
            store_path,
            &StoreFile {
                revision: 2,
                updated_at: Some(now_iso()),
                document: Some(json!({ "characters": [{ "id": "chr_1", "name": "A", "status": "created", "level": 11, "faction": "horde" }] })),
            },
        )
        .unwrap();
        assert!(capture_tick(&state, false).unwrap().is_none());

        // Restart with a changed revision catches up immediately.
        let catchup = capture_tick(&state, true).unwrap().expect("startup catch-up snapshot");
        assert!(catchup.exists());
        let latest = history::read_latest(&snap_dir).unwrap();
        assert_eq!(latest["revision"], 2);
        assert_eq!(latest["reason"], "startup");
        assert_eq!(latest["roster"]["maxLevel"], 11);
        assert_eq!(history::read_index(&snap_dir)["snapshotCount"], 2);

        let _ = std::env::remove_var("SUPPLE_HOST_DIR");
        let _ = fs::remove_dir_all(&dir);
    }
}
