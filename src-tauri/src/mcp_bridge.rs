use crate::config::{load_config, shims_dir, workbench_home, DbServerProfile, LocalSite};
use crate::databases;
use crate::git;
use crate::runtimes;
use crate::services::{
    add_or_replace_local_site, get_network_status, get_service_logs, list_services,
    normalize_site_domain, reload_caddy_or_restart, remove_local_site, restart_service,
    start_service, stop_service, try_silent_hosts_sync, SharedSupervisor,
};
use crate::share::ShareManager;
use crate::shell;
use crate::storage;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

pub const DEFAULT_MCP_HTTP_PORT: u16 = 48123;
const MAX_BRIDGE_REQ_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeMetadata {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpSnippets {
    pub claude_code: String,
    pub claude_desktop: String,
    pub gemini_cli: String,
    pub codex: String,
    pub chatgpt_http: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpInfo {
    pub binary_path: String,
    pub binary_installed: bool,
    pub bridge_running: bool,
    pub bridge_port: Option<u16>,
    pub default_http_port: u16,
    pub snippets: McpSnippets,
}

#[derive(Debug, Deserialize)]
struct BridgeRequest {
    token: String,
    method: String,
    #[serde(default)]
    params: Value,
}

pub fn bridge_file_path() -> PathBuf {
    workbench_home().join("data").join(".mcp-bridge.json")
}

fn generate_bridge_token() -> String {
    let mut hasher = Sha256::new();
    #[cfg(unix)]
    {
        if let Ok(mut f) = File::open("/dev/urandom") {
            let mut buf = [0u8; 32];
            if f.read_exact(&mut buf).is_ok() {
                hasher.update(buf);
            }
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(now.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let random_state = std::collections::hash_map::RandomState::new();
    hasher.update(std::hash::BuildHasher::hash_one(&random_state, now).to_le_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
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

fn write_bridge_file(path: &Path, meta: &BridgeMetadata) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed creating bridge dir: {}", e))?;
    }
    let tmp = path.parent().unwrap_or_else(|| Path::new(".")).join(format!(
        ".mcp-bridge.{}.tmp",
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    let content =
        serde_json::to_string(meta).map_err(|e| format!("Failed serializing bridge file: {}", e))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("Failed creating temp bridge file: {}", e))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("Failed writing temp bridge file: {}", e))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, content.as_bytes())
            .map_err(|e| format!("Failed writing temp bridge file: {}", e))?;
    }
    crate::runtimes::atomic_replace_file(&tmp, path)
}

pub fn cleanup_bridge_file(token: &str) {
    let path = bridge_file_path();
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(meta) = serde_json::from_str::<BridgeMetadata>(&raw) {
            if meta.token == token {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn redact_db_servers(servers: &[DbServerProfile]) -> Value {
    let list: Vec<Value> = servers
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "name": s.name,
                "engine": s.engine,
                "host": s.host,
                "port": s.port,
                "username": s.username,
                "password": "***",
                "has_password": !s.password.is_empty()
            })
        })
        .collect();
    Value::Array(list)
}

async fn dispatch_method(
    app: &AppHandle,
    sup: &SharedSupervisor,
    shares: &ShareManager,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    match method {
        "workbench_status" => {
            let cfg = load_config()?;
            let services = list_services(sup).await?;
            let running_services: Vec<String> = services
                .iter()
                .filter(|s| s.status == "running" || s.status == "external_running")
                .map(|s| s.id.clone())
                .collect();
            let active_shares = shares.list();
            Ok(json!({
                "app_running": true,
                "version": env!("CARGO_PKG_VERSION"),
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "workbench_home": workbench_home().to_string_lossy(),
                "scan_roots": cfg.scan_roots,
                "running_services": running_services,
                "sites_count": cfg.sites.len(),
                "active_shares_count": active_shares.len(),
                "db_servers_count": cfg.db_servers.len(),
            }))
        }
        "network_status" => {
            let res = tokio::task::spawn_blocking(get_network_status)
                .await
                .map_err(|e| format!("Network status task failed: {}", e))??;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "system_tools_detect" => {
            let res = tokio::task::spawn_blocking(shell::detect_system_tools)
                .await
                .map_err(|e| format!("Tool detection failed: {}", e))?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "git_status" => {
            let res = tokio::task::spawn_blocking(git::get_git_status)
                .await
                .map_err(|e| format!("Git status failed: {}", e))??;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "services_list" => {
            let res = list_services(sup).await?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "service_start" => {
            let service_id = params
                .get("service_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing service_id".to_string())?;
            let port = params.get("port").and_then(Value::as_u64).map(|p| p as u16);
            let res = start_service(app, sup, service_id, port).await?;
            let _ = app.emit("services-changed", ());
            crate::tray::refresh_tray_menu(app, sup).await;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "service_stop" => {
            let service_id = params
                .get("service_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing service_id".to_string())?;
            stop_service(sup, service_id).await?;
            let _ = app.emit("services-changed", ());
            crate::tray::refresh_tray_menu(app, sup).await;
            Ok(json!({ "stopped": service_id }))
        }
        "service_restart" => {
            let service_id = params
                .get("service_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing service_id".to_string())?;
            let port = params.get("port").and_then(Value::as_u64).map(|p| p as u16);
            let res = restart_service(app, sup, service_id, port).await?;
            let _ = app.emit("services-changed", ());
            crate::tray::refresh_tray_menu(app, sup).await;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "service_logs" => {
            let service_id = params
                .get("service_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing service_id".to_string())?;
            let tail = params
                .get("tail")
                .and_then(Value::as_u64)
                .map(|t| t.clamp(1, 1000) as usize)
                .unwrap_or(100);
            let mut res = get_service_logs(sup, service_id).await?;
            if res.lines.len() > tail {
                let start = res.lines.len() - tail;
                res.lines = res.lines.split_off(start);
            }
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "sites_list" => {
            let cfg = load_config()?;
            Ok(json!({ "sites": cfg.sites }))
        }
        "site_add" => {
            let domain = params
                .get("domain")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing domain".to_string())?;
            let project_path = params
                .get("project_path")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing project_path".to_string())?;
            let server = params
                .get("server")
                .and_then(Value::as_str)
                .unwrap_or("caddy")
                .to_string();
            let mode = params
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("php")
                .to_string();
            let proxy_port = params
                .get("proxy_port")
                .and_then(Value::as_u64)
                .map(|p| p as u16);
            let docroot_subpath = params
                .get("docroot_subpath")
                .and_then(Value::as_str)
                .map(str::to_string);
            let https = params.get("https").and_then(Value::as_bool).unwrap_or(true);
            let expose_lan = params
                .get("expose_lan")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let site = LocalSite {
                domain: normalize_site_domain(domain),
                project_path: project_path.to_string(),
                server: server.clone(),
                mode,
                proxy_port,
                docroot_subpath,
                https,
                expose_lan,
            };
            let sites = add_or_replace_local_site(site, None)?;
            let _ = tokio::task::spawn_blocking(try_silent_hosts_sync).await;
            let (caddy_running, apache_running) = {
                let guard = sup.lock().await;
                (
                    guard.running.contains_key("caddy"),
                    guard.running.contains_key("apache"),
                )
            };
            if caddy_running {
                let _ = reload_caddy_or_restart(app, sup).await;
            }
            if server == "apache" && apache_running {
                let _ = restart_service(app, sup, "apache", None).await;
            }
            if caddy_running || apache_running {
                let _ = app.emit("services-changed", ());
            }
            crate::tray::refresh_tray_menu(app, sup).await;
            Ok(json!({ "sites": sites }))
        }
        "site_remove" => {
            let domain = params
                .get("domain")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing domain".to_string())?;
            shares.stop(app, domain);
            let sites = remove_local_site(domain)?;
            let (caddy_running, apache_running) = {
                let guard = sup.lock().await;
                (
                    guard.running.contains_key("caddy"),
                    guard.running.contains_key("apache"),
                )
            };
            if caddy_running {
                let _ = reload_caddy_or_restart(app, sup).await;
            }
            if apache_running {
                let _ = restart_service(app, sup, "apache", None).await;
            }
            let _ = app.emit("services-changed", ());
            crate::tray::refresh_tray_menu(app, sup).await;
            Ok(json!({ "sites": sites }))
        }
        "vite_hot_status" => {
            let res = tokio::task::spawn_blocking(crate::services::inspect_all_vite_hot_statuses)
                .await
                .map_err(|e| format!("Vite hot check failed: {}", e))?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "shares_list" => serde_json::to_value(shares.list()).map_err(|e| e.to_string()),
        "share_start" => {
            let domain = params
                .get("domain")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing domain".to_string())?;
            let allow: Vec<String> = params
                .get("allow")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            shares.start(app, sup, domain, allow).await?;
            serde_json::to_value(shares.list()).map_err(|e| e.to_string())
        }
        "share_stop" => {
            let domain = params
                .get("domain")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing domain".to_string())?;
            shares.stop(app, domain);
            serde_json::to_value(shares.list()).map_err(|e| e.to_string())
        }
        "runtimes_list" => {
            let res = tokio::task::spawn_blocking(runtimes::list_runtime_catalog)
                .await
                .map_err(|e| format!("Failed listing runtimes: {}", e))??;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "project_pins_get" => {
            let project_path = params
                .get("project_path")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing project_path".to_string())?;
            let pins = runtimes::get_project_pins(project_path)?;
            Ok(json!({ "project_path": project_path, "pins": pins }))
        }
        "project_pin_set" => {
            let project_path = params
                .get("project_path")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing project_path".to_string())?;
            let tool = params
                .get("tool")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing tool".to_string())?;
            let version = params.get("version").and_then(Value::as_str);
            let pins = runtimes::set_project_pin(project_path, tool, version)?;
            if tool == "php" {
                let (caddy_running, apache_running) = {
                    let guard = sup.lock().await;
                    (
                        guard.running.contains_key("caddy"),
                        guard.running.contains_key("apache"),
                    )
                };
                if caddy_running {
                    let _ = reload_caddy_or_restart(app, sup).await;
                } else if apache_running {
                    let _ = restart_service(app, sup, "apache", None).await;
                }
            }
            Ok(json!({ "project_path": project_path, "pins": pins }))
        }
        "projects_scan" => {
            let cfg = load_config()?;
            let res = tokio::task::spawn_blocking(move || storage::scan_workspaces(&cfg.scan_roots))
                .await
                .map_err(|e| format!("Project scan failed: {}", e))?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "global_caches_scan" => {
            let res = tokio::task::spawn_blocking(storage::scan_global_caches)
                .await
                .map_err(|e| format!("Cache scan failed: {}", e))?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "db_servers_list" => {
            let cfg = load_config()?;
            Ok(json!({ "db_servers": redact_db_servers(&cfg.db_servers) }))
        }
        "db_inspect_server" => {
            let server_id = params
                .get("server_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing server_id".to_string())?
                .to_string();
            let mut res = tokio::task::spawn_blocking(move || databases::inspect_db_server(&server_id))
                .await
                .map_err(|e| format!("DB inspect failed: {}", e))??;
            res.server.password = if res.server.password.is_empty() {
                String::new()
            } else {
                "***".to_string()
            };
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "db_list_tables" => {
            let server_id = params
                .get("server_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing server_id".to_string())?
                .to_string();
            let database = params
                .get("database")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing database".to_string())?
                .to_string();
            let res = tokio::task::spawn_blocking(move || {
                databases::list_database_tables(&server_id, &database)
            })
            .await
            .map_err(|e| format!("List tables failed: {}", e))??;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "db_inspect_table" => {
            let server_id = params
                .get("server_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing server_id".to_string())?
                .to_string();
            let database = params
                .get("database")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing database".to_string())?
                .to_string();
            let table = params
                .get("table")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing table".to_string())?
                .to_string();
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|l| l.clamp(1, 200) as u32)
                .unwrap_or(50);
            let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
            let res = tokio::task::spawn_blocking(move || {
                databases::inspect_table(&server_id, &database, &table, limit, offset)
            })
            .await
            .map_err(|e| format!("Inspect table failed: {}", e))??;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "db_create_database" => {
            let server_id = params
                .get("server_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing server_id".to_string())?
                .to_string();
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing name".to_string())?
                .to_string();
            let charset = params
                .get("charset")
                .and_then(Value::as_str)
                .map(str::to_string);
            let collation = params
                .get("collation")
                .and_then(Value::as_str)
                .map(str::to_string);
            tokio::task::spawn_blocking(move || {
                databases::create_database(
                    &server_id,
                    &name,
                    charset.as_deref(),
                    collation.as_deref(),
                )
            })
            .await
            .map_err(|e| format!("Create database failed: {}", e))??;
            Ok(json!({ "created": true }))
        }
        "db_drop_database" => {
            let server_id = params
                .get("server_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing server_id".to_string())?
                .to_string();
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing name".to_string())?
                .to_string();
            tokio::task::spawn_blocking(move || databases::drop_database(&server_id, &name))
                .await
                .map_err(|e| format!("Drop database failed: {}", e))??;
            Ok(json!({ "dropped": true }))
        }
        other => Err(format!("Unknown bridge method: {}", other)),
    }
}

pub fn spawn_mcp_bridge(
    app: AppHandle,
    sup: SharedSupervisor,
    shares: ShareManager,
) -> Option<String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
    let port = listener.local_addr().ok()?.port();
    let token = generate_bridge_token();
    let meta = BridgeMetadata {
        port,
        token: token.clone(),
        pid: std::process::id(),
    };
    if write_bridge_file(&bridge_file_path(), &meta).is_err() {
        return None;
    }

    let expected_token = token.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let ah = app.clone();
            let sup_c = std::sync::Arc::clone(&sup);
            let shares_c = shares.clone();
            let tok = expected_token.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
                let Ok(mut writer) = stream.try_clone() else {
                    return;
                };
                let mut reader = BufReader::new(stream.take(MAX_BRIDGE_REQ_BYTES));
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    return;
                }
                let req: BridgeRequest = match serde_json::from_str(&line) {
                    Ok(r) => r,
                    Err(e) => {
                        let resp = json!({ "ok": false, "error": format!("Invalid request: {}", e) });
                        let _ = writeln!(writer, "{}", resp);
                        return;
                    }
                };
                if !constant_time_eq(req.token.as_bytes(), tok.as_bytes()) {
                    let resp = json!({ "ok": false, "error": "Unauthorized" });
                    let _ = writeln!(writer, "{}", resp);
                    return;
                }

                let res = tauri::async_runtime::block_on(dispatch_method(
                    &ah,
                    &sup_c,
                    &shares_c,
                    &req.method,
                    req.params,
                ));
                let resp = match res {
                    Ok(val) => json!({ "ok": true, "result": val }),
                    Err(err) => json!({ "ok": false, "error": err }),
                };
                let _ = writeln!(writer, "{}", resp);
                let _ = writer.flush();
            });
        }
    });

    Some(token)
}

fn is_bridge_alive(meta: &BridgeMetadata) -> bool {
    if meta.port == 0 || meta.pid == 0 {
        return false;
    }
    if meta.pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        let alive = std::process::Command::new("kill")
            .args(["-0", &meta.pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !alive {
            return false;
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let pid_str = meta.pid.to_string();
        let alive = std::process::Command::new("tasklist")
            .creation_flags(0x08000000)
            .args(["/FI", &format!("PID eq {}", pid_str), "/NH"])
            .output()
            .map(|out| {
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout).contains(&pid_str)
            })
            .unwrap_or(false);
        if !alive {
            return false;
        }
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], meta.port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok()
}

pub fn get_mcp_info() -> McpInfo {
    let bin_name = if cfg!(target_os = "windows") {
        "workbench-mcp.exe"
    } else {
        "workbench-mcp"
    };
    let installed_path = shims_dir().join(bin_name);
    let binary_installed = installed_path.is_file()
        && fs::metadata(&installed_path)
            .map(|m| m.len() > 0)
            .unwrap_or(false);
    let binary_path = if binary_installed {
        installed_path.to_string_lossy().to_string()
    } else {
        bin_name.to_string()
    };

    let (bridge_running, bridge_port) = fs::read_to_string(bridge_file_path())
        .ok()
        .and_then(|raw| serde_json::from_str::<BridgeMetadata>(&raw).ok())
        .filter(is_bridge_alive)
        .map(|m| (true, Some(m.port)))
        .unwrap_or((false, None));

    let claude_code = format!(
        "claude mcp add --transport stdio workbench -- \"{}\"",
        binary_path
    );
    let claude_desktop = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "workbench": {
                "command": binary_path,
                "args": []
            }
        }
    }))
    .unwrap_or_default();
    let gemini_cli = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "workbench": {
                "command": binary_path,
                "args": []
            }
        }
    }))
    .unwrap_or_default();
    let codex = format!(
        "[mcp_servers.workbench]\ncommand = \"{}\"\nargs = []",
        binary_path.replace('\\', "\\\\")
    );
    let chatgpt_http = format!(
        "\"{}\" --http --port {} --token \"<YOUR_SECRET_TOKEN>\"\n\n# Endpoint: http://127.0.0.1:{}/mcp\n# Header:   Authorization: Bearer <YOUR_SECRET_TOKEN>",
        binary_path, DEFAULT_MCP_HTTP_PORT, DEFAULT_MCP_HTTP_PORT
    );

    McpInfo {
        binary_path,
        binary_installed,
        bridge_running,
        bridge_port,
        default_http_port: DEFAULT_MCP_HTTP_PORT,
        snippets: McpSnippets {
            claude_code,
            claude_desktop,
            gemini_cli,
            codex,
            chatgpt_http,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_token_and_constant_time_eq_work() {
        let t1 = generate_bridge_token();
        let t2 = generate_bridge_token();
        assert_eq!(t1.len(), 64);
        assert_ne!(t1, t2);
        assert!(constant_time_eq(t1.as_bytes(), t1.as_bytes()));
        assert!(!constant_time_eq(t1.as_bytes(), t2.as_bytes()));
    }

    #[test]
    fn redact_db_servers_masks_passwords() {
        let servers = vec![DbServerProfile {
            id: "local-pg".to_string(),
            name: "Local PG".to_string(),
            engine: "postgresql".to_string(),
            host: "127.0.0.1".to_string(),
            port: 5432,
            username: "postgres".to_string(),
            password: "my-secret-password".to_string(),
        }];
        let redacted = redact_db_servers(&servers);
        assert_eq!(redacted[0]["password"], "***");
        assert_eq!(redacted[0]["has_password"], true);
        assert!(!redacted.to_string().contains("my-secret-password"));
    }
}
