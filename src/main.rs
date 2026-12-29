use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{SecondsFormat, Utc};
use rand::distributions::Alphanumeric;
use rand::{thread_rng, Rng};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpListener;

const SERVICE_NAME: &str = "SuppleCompanionHost";
const SERVICE_DISPLAY: &str = "Supple Companion Host";
const DEFAULT_BIND: &str = "0.0.0.0";
const DEFAULT_PORT: u16 = 47832;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const BACKUP_KEEP: usize = 10;
const LOG_MAX_BYTES: u64 = 1024 * 1024;
const LOG_ROTATED_KEEP: usize = 2;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    bind: String,
    port: u16,
    data_file: String,
    token: String,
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

fn log(line: &str) {
    static LOG_LOCK: Mutex<()> = Mutex::new(());
    let entry = format!("[{}] {}\n", now_iso(), line);
    let _guard = LOG_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    append_log(&log_path(), &entry, LOG_MAX_BYTES, LOG_ROTATED_KEEP);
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
    log(&format!("imported revision {} with {} characters", next.revision, count));
    Json(next).into_response()
}

async fn serve<F>(config: Config, shutdown: F) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    let state = Arc::new(AppState {
        config: config.clone(),
        store_lock: Mutex::new(()),
    });
    let app = Router::new()
        .route("/health", get(health))
        .route("/api/v1/ping", get(ping))
        .route("/api/v1/store", get(get_store).put(put_store))
        .route("/api/v1/import", post(import_store))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state);

    let addr: SocketAddr = format!("{}:{}", config.bind, config.port)
        .parse()
        .map_err(|e| format!("Invalid bind address: {e}"))?;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("Could not listen on {addr}: {e}"))?;
    log(&format!("listening on {addr}"));
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|e| format!("Server stopped: {e}"))?;
    log("stopped listening");
    Ok(())
}

fn print_help() {
    println!("Supple Companion Host");
    println!();
    println!("Commands:");
    println!("  init [--data-dir PATH] [--port PORT] [--bind IP]");
    println!("      Create or update config.json and connection.txt.");
    println!("  show");
    println!("      Print the connection URL and token.");
    println!("  console");
    println!("      Run the HTTP host in this console window.");
    println!("  service");
    println!("      Run under the Windows service control manager.");
}

fn parse_init_args(args: &[String]) -> Result<(Option<PathBuf>, Option<u16>, Option<String>), String> {
    let mut data_dir = None;
    let mut port = None;
    let mut bind = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| "--data-dir needs a path".to_string())?;
                data_dir = Some(PathBuf::from(value));
            }
            "--port" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| "--port needs a number".to_string())?;
                port = Some(value.parse::<u16>().map_err(|_| "Port must be 1 to 65535.".to_string())?);
            }
            "--bind" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| "--bind needs an address".to_string())?;
                bind = Some(value.clone());
            }
            other => return Err(format!("Unknown option: {other}")),
        }
        i += 1;
    }
    Ok((data_dir, port, bind))
}

fn cmd_init(args: &[String]) {
    let (data_dir, port, bind) = match parse_init_args(args) {
        Ok(values) => values,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    };

    let mut config = load_config().unwrap_or_else(|_| default_config());
    if let Some(port) = port {
        config.port = port;
    }
    if let Some(bind) = bind {
        config.bind = bind;
    }
    if let Some(dir) = data_dir {
        config.data_file = dir.join("companion-data.json").to_string_lossy().into_owned();
    }
    if config.token.trim().is_empty() {
        config.token = new_token();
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
}
