use crate::config::{load_config, modify_config, shims_dir, McpServerEntry};
use crate::mcp_bridge::{self, DEFAULT_MCP_HTTP_PORT};
use crate::shell;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;

static MCP_INSTALL_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();

fn mcp_install_lock() -> &'static std::sync::Mutex<()> {
    MCP_INSTALL_LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

#[cfg(windows)]
use std::os::windows::process::CommandExt;

pub type SharedMcpHttp = Arc<Mutex<McpHttpState>>;

#[derive(Default)]
pub struct McpHttpState {
    running: Option<RunningMcpHttp>,
    last_port: Option<u16>,
    last_token: Option<String>,
}

struct RunningMcpHttp {
    child: Child,
    pid: Option<u32>,
    host: String,
    port: u16,
    token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpHttpStatus {
    pub running: bool,
    pub pid: Option<u32>,
    pub host: String,
    pub port: u16,
    pub endpoint_url: String,
    pub token: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpClientStatus {
    pub id: String,
    pub name: String,
    pub format: String, // "json" | "toml"
    pub config_path: String,
    pub config_exists: bool,
    pub cli_installed: bool,
    pub supports_http: bool,
    pub workbench_connected: bool,
    pub connected_server_ids: Vec<String>,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpOverview {
    pub binary_path: String,
    pub binary_installed: bool,
    pub bridge_running: bool,
    pub bridge_port: Option<u16>,
    pub http: McpHttpStatus,
    pub clients: Vec<McpClientStatus>,
    pub servers: Vec<McpServerEntry>,
}

struct ClientSpec {
    id: &'static str,
    name: &'static str,
    format: &'static str,
    cli_bin: Option<&'static str>,
    supports_http: bool,
}

const CLIENT_SPECS: &[ClientSpec] = &[
    ClientSpec {
        id: "claude_code",
        name: "Claude Code",
        format: "json",
        cli_bin: Some("claude"),
        supports_http: true,
    },
    ClientSpec {
        id: "claude_desktop",
        name: "Claude Desktop",
        format: "json",
        cli_bin: None,
        supports_http: false,
    },
    ClientSpec {
        id: "gemini_cli",
        name: "Gemini CLI",
        format: "json",
        cli_bin: Some("gemini"),
        supports_http: true,
    },
    ClientSpec {
        id: "antigravity",
        name: "Antigravity",
        format: "json",
        cli_bin: Some("agy"),
        supports_http: true,
    },
    ClientSpec {
        id: "codex",
        name: "Codex CLI",
        format: "toml",
        cli_bin: Some("codex"),
        supports_http: true,
    },
    ClientSpec {
        id: "cursor",
        name: "Cursor",
        format: "json",
        cli_bin: Some("cursor"),
        supports_http: true,
    },
];

pub fn validate_server_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 48 {
        return Err("MCP server ID must be between 1 and 48 characters.".to_string());
    }
    if trimmed == "workbench" {
        return Err("ID 'workbench' is reserved for Workbench's built-in MCP server.".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("MCP server ID may only contain letters, numbers, '-' and '_'.".to_string());
    }
    Ok(trimmed)
}

fn validate_entry(mut entry: McpServerEntry) -> Result<McpServerEntry, String> {
    entry.id = validate_server_id(&entry.id)?;
    entry.name = entry.name.trim().to_string();
    if entry.name.is_empty() || entry.name.len() > 64 {
        return Err("MCP server name must be between 1 and 64 characters.".to_string());
    }
    entry.transport = entry.transport.trim().to_ascii_lowercase();
    match entry.transport.as_str() {
        "stdio" => {
            let cmd = entry
                .command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Command is required for stdio MCP servers.".to_string())?
                .to_string();
            if cmd.contains('\n') || cmd.contains('\r') || cmd.contains('\0') {
                return Err("Invalid characters in command.".to_string());
            }
            entry.command = Some(cmd);
            entry.url = None;
            entry.headers.clear();
        }
        "http" => {
            let url = entry
                .url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "URL is required for HTTP MCP servers.".to_string())?
                .to_string();
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err("HTTP MCP URL must start with http:// or https://".to_string());
            }
            entry.url = Some(url);
            entry.command = None;
            entry.args.clear();
            entry.env.clear();
        }
        other => return Err(format!("Unsupported transport '{}'. Use 'stdio' or 'http'.", other)),
    }
    entry.clients.retain(|c| CLIENT_SPECS.iter().any(|s| s.id == c));
    entry.clients.sort();
    entry.clients.dedup();
    Ok(entry)
}

pub fn mcp_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "workbench-mcp.exe"
    } else {
        "workbench-mcp"
    }
}

pub fn installed_mcp_binary_path() -> PathBuf {
    shims_dir().join(mcp_binary_name())
}

pub fn is_mcp_binary_installed() -> bool {
    let p = installed_mcp_binary_path();
    p.is_file() && fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false)
}

pub fn resolve_mcp_binary_path() -> PathBuf {
    let installed = installed_mcp_binary_path();
    if is_mcp_binary_installed() {
        return installed;
    }
    let bin_name = mcp_binary_name();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join(bin_name);
            if beside.is_file() && fs::metadata(&beside).map(|m| m.len() > 0).unwrap_or(false) {
                return beside;
            }
            if let Some(parent) = dir.parent() {
                let candidate = parent.join(bin_name);
                if candidate.is_file()
                    && fs::metadata(&candidate).map(|m| m.len() > 0).unwrap_or(false)
                {
                    return candidate;
                }
            }
        }
    }
    installed
}

fn bundled_mcp_binary_path() -> Option<PathBuf> {
    let bin_name = mcp_binary_name();
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    for cand in [
        dir.join(bin_name),
        dir.parent().map(|p| p.join(bin_name)).unwrap_or_default(),
    ] {
        if cand.is_file() && fs::metadata(&cand).map(|m| m.len() > 0).unwrap_or(false) {
            return Some(cand);
        }
    }
    None
}

fn file_sha256(path: &Path) -> Option<[u8; 32]> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().into())
}

fn files_differ(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) else {
        return true;
    };
    if ma.len() != mb.len() {
        return true;
    }
    match (file_sha256(a), file_sha256(b)) {
        (Some(ha), Some(hb)) => ha != hb,
        _ => true,
    }
}

/// Refreshes `~/.workbench/shims/workbench-mcp` when a newer bundled copy sits beside Workbench.
/// If `only_if_installed` is true, machines that have never installed the shim are left untouched.
pub fn sync_mcp_binary_if_needed(only_if_installed: bool) -> Result<bool, String> {
    let _guard = mcp_install_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dest = installed_mcp_binary_path();
    let installed = is_mcp_binary_installed();
    if only_if_installed && !installed {
        return Ok(false);
    }
    let Some(src) = bundled_mcp_binary_path() else {
        return Ok(false);
    };
    if installed && !files_differ(&src, &dest) {
        return Ok(false);
    }
    install_mcp_binary_locked()?;
    Ok(true)
}

pub fn install_mcp_binary() -> Result<String, String> {
    let _guard = mcp_install_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    install_mcp_binary_locked()
}

fn install_mcp_binary_locked() -> Result<String, String> {
    let dest = installed_mcp_binary_path();
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed creating shims dir: {}", e))?;
    }

    let Some(src) = bundled_mcp_binary_path() else {
        if is_mcp_binary_installed() {
            return Ok(dest.to_string_lossy().to_string());
        }
        return Err(
            "workbench-mcp binary was not found alongside Workbench. Build it with `cargo build -p workbench-mcp` (or reinstall Workbench)."
                .to_string(),
        );
    };

    let tmp = dest
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{}.{}.wb-tmp", mcp_binary_name(), std::process::id()));
    let _ = fs::remove_file(&tmp);
    if let Err(e) = fs::copy(&src, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed copying workbench-mcp: {}", e));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    crate::runtimes::atomic_replace_file(&tmp, &dest)?;

    Ok(dest.to_string_lossy().to_string())
}

fn client_config_path(client_id: &str) -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or_else(|| "Unable to determine home directory.".to_string())?;
    match client_id {
        "claude_code" => Ok(home.join(".claude.json")),
        "claude_desktop" => {
            #[cfg(target_os = "macos")]
            {
                Ok(home
                    .join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("claude_desktop_config.json"))
            }
            #[cfg(target_os = "windows")]
            {
                let base = dirs::config_dir().unwrap_or_else(|| home.join("AppData/Roaming"));
                Ok(base.join("Claude").join("claude_desktop_config.json"))
            }
            #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
            {
                let base = dirs::config_dir().unwrap_or_else(|| home.join(".config"));
                Ok(base.join("Claude").join("claude_desktop_config.json"))
            }
        }
        "gemini_cli" => Ok(home.join(".gemini").join("settings.json")),
        "antigravity" => Ok(home.join(".gemini").join("config").join("mcp_config.json")),
        "codex" => Ok(home.join(".codex").join("config.toml")),
        "cursor" => Ok(home.join(".cursor").join("mcp.json")),
        _ => Err(format!("Unknown MCP client '{}'.", client_id)),
    }
}

fn find_spec(client_id: &str) -> Result<&'static ClientSpec, String> {
    CLIENT_SPECS
        .iter()
        .find(|s| s.id == client_id)
        .ok_or_else(|| format!("Unknown MCP client '{}'.", client_id))
}

fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating {}: {}", parent.display(), e))?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let tmp = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{}.{}.wb-tmp", name, std::process::id()));
    let _ = fs::remove_file(&tmp);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("Failed creating temp config {}: {}", tmp.display(), e))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("Failed writing temp config {}: {}", tmp.display(), e))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, content.as_bytes())
            .map_err(|e| format!("Failed writing temp config {}: {}", tmp.display(), e))?;
    }

    crate::runtimes::atomic_replace_file(&tmp, path)
}

fn json_entry_for_client(client_id: &str, entry: &McpServerEntry) -> Result<Value, String> {
    if entry.transport == "http" {
        if client_id == "claude_desktop" {
            return Err("Claude Desktop config only supports stdio MCP servers.".to_string());
        }
        let url = entry
            .url
            .as_deref()
            .ok_or_else(|| "Missing HTTP URL.".to_string())?;
        let mut obj = serde_json::Map::new();
        if client_id == "gemini_cli" {
            obj.insert("httpUrl".to_string(), json!(url));
        } else if client_id == "claude_code" {
            obj.insert("type".to_string(), json!("http"));
            obj.insert("url".to_string(), json!(url));
        } else {
            obj.insert("url".to_string(), json!(url));
        }
        if !entry.headers.is_empty() {
            obj.insert("headers".to_string(), json!(entry.headers));
        }
        Ok(Value::Object(obj))
    } else {
        let cmd = entry
            .command
            .as_deref()
            .ok_or_else(|| "Missing stdio command.".to_string())?;
        let mut obj = serde_json::Map::new();
        if client_id == "claude_code" {
            obj.insert("type".to_string(), json!("stdio"));
        }
        obj.insert("command".to_string(), json!(cmd));
        obj.insert("args".to_string(), json!(entry.args));
        if !entry.env.is_empty() {
            obj.insert("env".to_string(), json!(entry.env));
        }
        Ok(Value::Object(obj))
    }
}

fn toml_entry_for_codex(entry: &McpServerEntry) -> Result<toml::Value, String> {
    let mut table = toml::map::Map::new();
    if entry.transport == "http" {
        let url = entry
            .url
            .as_deref()
            .ok_or_else(|| "Missing HTTP URL.".to_string())?;
        table.insert("url".to_string(), toml::Value::String(url.to_string()));
        if !entry.headers.is_empty() {
            let mut h = toml::map::Map::new();
            for (k, v) in &entry.headers {
                h.insert(k.clone(), toml::Value::String(v.clone()));
            }
            table.insert("http_headers".to_string(), toml::Value::Table(h));
        }
    } else {
        let cmd = entry
            .command
            .as_deref()
            .ok_or_else(|| "Missing stdio command.".to_string())?;
        table.insert("command".to_string(), toml::Value::String(cmd.to_string()));
        let args_vals: Vec<toml::Value> = entry
            .args
            .iter()
            .map(|a| toml::Value::String(a.clone()))
            .collect();
        table.insert("args".to_string(), toml::Value::Array(args_vals));
        if !entry.env.is_empty() {
            let mut e = toml::map::Map::new();
            for (k, v) in &entry.env {
                e.insert(k.clone(), toml::Value::String(v.clone()));
            }
            table.insert("env".to_string(), toml::Value::Table(e));
        }
    }
    Ok(toml::Value::Table(table))
}

fn upsert_json_mcp_entry(path: &Path, id: &str, value: Value) -> Result<(), String> {
    let mut root: Value = if path.is_file() {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw).map_err(|e| {
                format!(
                    "Refusing to overwrite invalid JSON in {}: {}",
                    path.display(),
                    e
                )
            })?
        }
    } else {
        json!({})
    };

    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| format!("Expected JSON object at root of {}", path.display()))?;
    let servers_val = root_obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| json!({}));
    let servers_obj = servers_val
        .as_object_mut()
        .ok_or_else(|| format!("Expected 'mcpServers' to be an object in {}", path.display()))?;
    servers_obj.insert(id.to_string(), value);

    let serialized = serde_json::to_string_pretty(&root)
        .map_err(|e| format!("Failed serializing JSON config: {}", e))?;
    atomic_write(path, &(serialized + "\n"))
}

fn remove_json_mcp_entry(path: &Path, id: &str) -> Result<(), String> {
    if !path.is_file() {
        return Ok(());
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
    if raw.trim().is_empty() {
        return Ok(());
    }
    let mut root: Value = serde_json::from_str(&raw).map_err(|e| {
        format!(
            "Refusing to overwrite invalid JSON in {}: {}",
            path.display(),
            e
        )
    })?;
    if let Some(servers_obj) = root.get_mut("mcpServers").and_then(Value::as_object_mut) {
        if servers_obj.remove(id).is_some() {
            let serialized = serde_json::to_string_pretty(&root)
                .map_err(|e| format!("Failed serializing JSON config: {}", e))?;
            atomic_write(path, &(serialized + "\n"))?;
        }
    }
    Ok(())
}

fn upsert_toml_mcp_entry(path: &Path, id: &str, value: toml::Value) -> Result<(), String> {
    let mut root: toml::Value = if path.is_file() {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
        if raw.trim().is_empty() {
            toml::Value::Table(toml::map::Map::new())
        } else {
            toml::from_str(&raw).map_err(|e| {
                format!(
                    "Refusing to overwrite invalid TOML in {}: {}",
                    path.display(),
                    e
                )
            })?
        }
    } else {
        toml::Value::Table(toml::map::Map::new())
    };

    let root_tbl = root
        .as_table_mut()
        .ok_or_else(|| format!("Expected TOML table at root of {}", path.display()))?;
    let servers_val = root_tbl
        .entry("mcp_servers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let servers_tbl = servers_val
        .as_table_mut()
        .ok_or_else(|| format!("Expected [mcp_servers] table in {}", path.display()))?;
    servers_tbl.insert(id.to_string(), value);

    let serialized = toml::to_string_pretty(&root)
        .map_err(|e| format!("Failed serializing TOML config: {}", e))?;
    atomic_write(path, &serialized)
}

fn remove_toml_mcp_entry(path: &Path, id: &str) -> Result<(), String> {
    if !path.is_file() {
        return Ok(());
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
    if raw.trim().is_empty() {
        return Ok(());
    }
    let mut root: toml::Value = toml::from_str(&raw).map_err(|e| {
        format!(
            "Refusing to overwrite invalid TOML in {}: {}",
            path.display(),
            e
        )
    })?;
    if let Some(servers_tbl) = root
        .get_mut("mcp_servers")
        .and_then(toml::Value::as_table_mut)
    {
        if servers_tbl.remove(id).is_some() {
            let serialized = toml::to_string_pretty(&root)
                .map_err(|e| format!("Failed serializing TOML config: {}", e))?;
            atomic_write(path, &serialized)?;
        }
    }
    Ok(())
}

fn read_connected_ids(spec: &ClientSpec, path: &Path) -> Vec<String> {
    if !path.is_file() {
        return Vec::new();
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let mut ids: Vec<String> = if spec.format == "toml" {
        toml::from_str::<toml::Value>(&raw)
            .ok()
            .and_then(|v| v.get("mcp_servers").and_then(toml::Value::as_table).cloned())
            .map(|t| t.keys().cloned().collect())
            .unwrap_or_default()
    } else {
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("mcpServers").and_then(Value::as_object).cloned())
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default()
    };
    ids.sort();
    ids
}

fn workbench_builtin_entry(bin_path: &str) -> McpServerEntry {
    McpServerEntry {
        id: "workbench".to_string(),
        name: "Workbench".to_string(),
        transport: "stdio".to_string(),
        command: Some(bin_path.to_string()),
        args: Vec::new(),
        env: HashMap::new(),
        url: None,
        headers: HashMap::new(),
        enabled: true,
        clients: Vec::new(),
    }
}

fn write_server_to_client(client_id: &str, entry: &McpServerEntry) -> Result<(), String> {
    let spec = find_spec(client_id)?;
    let path = client_config_path(client_id)?;
    if spec.format == "toml" {
        let val = toml_entry_for_codex(entry)?;
        upsert_toml_mcp_entry(&path, &entry.id, val)
    } else {
        let val = json_entry_for_client(client_id, entry)?;
        upsert_json_mcp_entry(&path, &entry.id, val)
    }
}

fn remove_server_from_client(client_id: &str, server_id: &str) -> Result<(), String> {
    let spec = find_spec(client_id)?;
    let path = client_config_path(client_id)?;
    if spec.format == "toml" {
        remove_toml_mcp_entry(&path, server_id)
    } else {
        remove_json_mcp_entry(&path, server_id)
    }
}

pub fn connect_workbench_to_client(client_id: &str) -> Result<(), String> {
    let _ = find_spec(client_id)?;
    // Ensure workbench-mcp binary is installed and matches the bundled version alongside the app
    let _ = sync_mcp_binary_if_needed(false);
    let bin = if is_mcp_binary_installed() {
        installed_mcp_binary_path().to_string_lossy().to_string()
    } else {
        resolve_mcp_binary_path().to_string_lossy().to_string()
    };
    let entry = workbench_builtin_entry(&bin);
    write_server_to_client(client_id, &entry)
}

pub fn disconnect_workbench_from_client(client_id: &str) -> Result<(), String> {
    remove_server_from_client(client_id, "workbench")
}

pub fn save_custom_mcp_server(entry: McpServerEntry) -> Result<Vec<McpServerEntry>, String> {
    let clean = validate_entry(entry)?;
    let old_clients = load_config()?
        .mcp_servers
        .into_iter()
        .find(|s| s.id == clean.id)
        .map(|s| s.clients)
        .unwrap_or_default();

    // Sync enabled/selected clients & remove from deselected ones
    for spec in CLIENT_SPECS {
        let should_have = clean.enabled && clean.clients.iter().any(|c| c == spec.id);
        let previously_had = old_clients.iter().any(|c| c == spec.id);
        if should_have {
            if let Err(e) = write_server_to_client(spec.id, &clean) {
                if spec.id == "claude_desktop" && clean.transport == "http" {
                    continue;
                }
                return Err(format!("Failed syncing to {}: {}", spec.name, e));
            }
        } else if previously_had {
            let _ = remove_server_from_client(spec.id, &clean.id);
        }
    }

    modify_config(|cfg| {
        if let Some(existing) = cfg.mcp_servers.iter_mut().find(|s| s.id == clean.id) {
            *existing = clean;
        } else {
            cfg.mcp_servers.push(clean);
        }
        Ok((cfg.mcp_servers.clone(), true))
    })
}

pub fn remove_custom_mcp_server(server_id: &str) -> Result<Vec<McpServerEntry>, String> {
    let id = validate_server_id(server_id)?;
    for spec in CLIENT_SPECS {
        let _ = remove_server_from_client(spec.id, &id);
    }
    modify_config(|cfg| {
        let before = cfg.mcp_servers.len();
        cfg.mcp_servers.retain(|s| s.id != id);
        Ok((cfg.mcp_servers.clone(), cfg.mcp_servers.len() != before))
    })
}

pub fn toggle_custom_mcp_client(
    server_id: &str,
    client_id: &str,
    connect: bool,
) -> Result<Vec<McpServerEntry>, String> {
    let id = validate_server_id(server_id)?;
    let _ = find_spec(client_id)?;
    let entry = load_config()?
        .mcp_servers
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("MCP server '{}' not found.", id))?;

    if connect {
        write_server_to_client(client_id, &entry)?;
    } else {
        remove_server_from_client(client_id, &id)?;
    }

    modify_config(|cfg| {
        if let Some(srv) = cfg.mcp_servers.iter_mut().find(|s| s.id == id) {
            if connect {
                if !srv.clients.iter().any(|c| c == client_id) {
                    srv.clients.push(client_id.to_string());
                    srv.clients.sort();
                }
            } else {
                srv.clients.retain(|c| c != client_id);
            }
        }
        Ok((cfg.mcp_servers.clone(), true))
    })
}

fn generate_http_token() -> String {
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
    let rs = std::collections::hash_map::RandomState::new();
    hasher.update(std::hash::BuildHasher::hash_one(&rs, now).to_le_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

pub async fn get_mcp_http_status(state: &SharedMcpHttp) -> McpHttpStatus {
    let mut guard = state.lock().await;
    if let Some(ref mut proc_info) = guard.running {
        if let Ok(Some(_)) = proc_info.child.try_wait() {
            guard.running = None;
        }
    }
    if let Some(ref proc_info) = guard.running {
        McpHttpStatus {
            running: true,
            pid: proc_info.pid,
            host: proc_info.host.clone(),
            port: proc_info.port,
            endpoint_url: format!("http://{}:{}/mcp", proc_info.host, proc_info.port),
            token: Some(proc_info.token.clone()),
        }
    } else {
        let port = guard.last_port.unwrap_or(DEFAULT_MCP_HTTP_PORT);
        McpHttpStatus {
            running: false,
            pid: None,
            host: "127.0.0.1".to_string(),
            port,
            endpoint_url: format!("http://127.0.0.1:{}/mcp", port),
            token: guard.last_token.clone(),
        }
    }
}

pub async fn start_mcp_http(
    state: &SharedMcpHttp,
    port: Option<u16>,
    regenerate_token: bool,
) -> Result<McpHttpStatus, String> {
    stop_mcp_http(state).await;

    let _ = sync_mcp_binary_if_needed(false);
    let bin = if is_mcp_binary_installed() {
        installed_mcp_binary_path()
    } else {
        let p = resolve_mcp_binary_path();
        if !p.is_file() {
            PathBuf::from(install_mcp_binary()?)
        } else {
            p
        }
    };

    let mut guard = state.lock().await;
    let bind_port = port.unwrap_or(guard.last_port.unwrap_or(DEFAULT_MCP_HTTP_PORT));
    if bind_port == 0 {
        return Err("Port must be between 1 and 65535.".to_string());
    }
    let token = if regenerate_token || guard.last_token.is_none() {
        generate_http_token()
    } else {
        guard.last_token.clone().unwrap_or_else(generate_http_token)
    };

    let mut cmd = Command::new(&bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    // Pass Bearer token via env var so it never appears in process argv
    cmd.env("WORKBENCH_MCP_TOKEN", &token)
        .args(["--http", "--host", "127.0.0.1", "--port", &bind_port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed starting workbench-mcp HTTP server: {}", e))?;
    let pid = child.id();

    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    if let Ok(Some(status)) = child.try_wait() {
        return Err(format!(
            "workbench-mcp HTTP server exited immediately ({}). Port {} may already be in use.",
            status, bind_port
        ));
    }

    guard.last_port = Some(bind_port);
    guard.last_token = Some(token.clone());
    guard.running = Some(RunningMcpHttp {
        child,
        pid: Some(pid),
        host: "127.0.0.1".to_string(),
        port: bind_port,
        token: token.clone(),
    });

    Ok(McpHttpStatus {
        running: true,
        pid: Some(pid),
        host: "127.0.0.1".to_string(),
        port: bind_port,
        endpoint_url: format!("http://127.0.0.1:{}/mcp", bind_port),
        token: Some(token),
    })
}

pub async fn stop_mcp_http(state: &SharedMcpHttp) -> McpHttpStatus {
    let mut guard = state.lock().await;
    if let Some(mut proc_info) = guard.running.take() {
        let _ = proc_info.child.kill();
        let _ = proc_info.child.wait();
    }
    let port = guard.last_port.unwrap_or(DEFAULT_MCP_HTTP_PORT);
    McpHttpStatus {
        running: false,
        pid: None,
        host: "127.0.0.1".to_string(),
        port,
        endpoint_url: format!("http://127.0.0.1:{}/mcp", port),
        token: guard.last_token.clone(),
    }
}

pub async fn get_mcp_overview(http_state: &SharedMcpHttp) -> Result<McpOverview, String> {
    let info = mcp_bridge::get_mcp_info();
    let http = get_mcp_http_status(http_state).await;
    let servers = load_config()?.mcp_servers;

    let bin_for_snippets = info.binary_path.clone();
    let clients = tokio::task::spawn_blocking(move || {
        CLIENT_SPECS
            .iter()
            .map(|spec| {
                let path = client_config_path(spec.id).unwrap_or_default();
                let connected_server_ids = read_connected_ids(spec, &path);
                let workbench_connected =
                    connected_server_ids.iter().any(|id| id == "workbench");
                let cli_installed = spec
                    .cli_bin
                    .map(|b| shell::find_binary_anywhere(&[b]).is_some())
                    .unwrap_or(false);
                let snippet = match spec.id {
                    "claude_code" => info.snippets.claude_code.clone(),
                    "claude_desktop" => info.snippets.claude_desktop.clone(),
                    "gemini_cli" => info.snippets.gemini_cli.clone(),
                    "antigravity" => serde_json::to_string_pretty(&json!({
                        "mcpServers": {
                            "workbench": {
                                "command": bin_for_snippets,
                                "args": []
                            }
                        }
                    }))
                    .unwrap_or_default(),
                    "codex" => info.snippets.codex.clone(),
                    "cursor" => serde_json::to_string_pretty(&json!({
                        "mcpServers": {
                            "workbench": {
                                "command": bin_for_snippets,
                                "args": []
                            }
                        }
                    }))
                    .unwrap_or_default(),
                    _ => String::new(),
                };
                McpClientStatus {
                    id: spec.id.to_string(),
                    name: spec.name.to_string(),
                    format: spec.format.to_string(),
                    config_path: path.to_string_lossy().to_string(),
                    config_exists: path.is_file(),
                    cli_installed,
                    supports_http: spec.supports_http,
                    workbench_connected,
                    connected_server_ids,
                    snippet,
                }
            })
            .collect()
    })
    .await
    .map_err(|e| format!("Failed inspecting MCP clients: {}", e))?;

    Ok(McpOverview {
        binary_path: info.binary_path,
        binary_installed: info.binary_installed,
        bridge_running: info.bridge_running,
        bridge_port: info.bridge_port,
        http,
        clients,
        servers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn json_upsert_and_remove_preserves_other_keys_and_servers() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        fs::write(
            &path,
            r#"{"theme":"dark","mcpServers":{"other":{"command":"foo","args":[]}}}"#,
        )
        .unwrap();

        upsert_json_mcp_entry(&path, "workbench", json!({"command": "wb-mcp", "args": []})).unwrap();
        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["theme"], "dark");
        assert_eq!(raw["mcpServers"]["other"]["command"], "foo");
        assert_eq!(raw["mcpServers"]["workbench"]["command"], "wb-mcp");

        remove_json_mcp_entry(&path, "workbench").unwrap();
        let raw2: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw2["theme"], "dark");
        assert_eq!(raw2["mcpServers"]["other"]["command"], "foo");
        assert!(raw2["mcpServers"].get("workbench").is_none());
    }

    #[test]
    fn toml_upsert_and_remove_preserves_other_tables() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(
            &path,
            "model = \"gpt-5\"\n\n[mcp_servers.existing]\ncommand = \"bar\"\n",
        )
        .unwrap();

        let entry = workbench_builtin_entry("/usr/local/bin/workbench-mcp");
        upsert_toml_mcp_entry(&path, "workbench", toml_entry_for_codex(&entry).unwrap()).unwrap();
        let parsed: toml::Value = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed["model"].as_str(), Some("gpt-5"));
        assert_eq!(
            parsed["mcp_servers"]["existing"]["command"].as_str(),
            Some("bar")
        );
        assert_eq!(
            parsed["mcp_servers"]["workbench"]["command"].as_str(),
            Some("/usr/local/bin/workbench-mcp")
        );

        remove_toml_mcp_entry(&path, "workbench").unwrap();
        let parsed2: toml::Value = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(parsed2["mcp_servers"].get("workbench").is_none());
        assert_eq!(
            parsed2["mcp_servers"]["existing"]["command"].as_str(),
            Some("bar")
        );
    }

    #[test]
    fn refuses_reserved_id_and_corrupt_json() {
        assert!(validate_server_id("workbench").is_err());
        assert!(validate_server_id("bad id!").is_err());
        assert_eq!(validate_server_id("Postgres_17").unwrap(), "postgres_17");

        let tmp = tempdir().unwrap();
        let path = tmp.path().join("broken.json");
        fs::write(&path, "{not json").unwrap();
        assert!(upsert_json_mcp_entry(&path, "fs", json!({"command": "npx"})).is_err());
    }

    #[test]
    fn antigravity_uses_gemini_config_mcp_config_json_and_url_key() {
        let path = client_config_path("antigravity").unwrap();
        assert!(path.ends_with(".gemini/config/mcp_config.json"));

        let stdio = workbench_builtin_entry("/usr/local/bin/workbench-mcp");
        let stdio_val = json_entry_for_client("antigravity", &stdio).unwrap();
        assert_eq!(stdio_val["command"], "/usr/local/bin/workbench-mcp");
        assert_eq!(stdio_val["args"], json!([]));
        assert!(stdio_val.get("type").is_none());

        let http = McpServerEntry {
            id: "remote".to_string(),
            name: "Remote".to_string(),
            transport: "http".to_string(),
            command: None,
            args: Vec::new(),
            env: HashMap::new(),
            url: Some("https://mcp.example.com/mcp".to_string()),
            headers: HashMap::new(),
            enabled: true,
            clients: vec!["antigravity".to_string()],
        };
        let http_val = json_entry_for_client("antigravity", &http).unwrap();
        assert_eq!(http_val["url"], "https://mcp.example.com/mcp");
        assert!(http_val.get("httpUrl").is_none());
    }
}
