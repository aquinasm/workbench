use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
pub const SERVER_NAME: &str = "workbench";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_BRIDGE_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
struct BridgeFile {
    port: u16,
    token: String,
    #[serde(default)]
    pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BridgeResponse {
    ok: bool,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<String>,
}

pub fn workbench_home() -> PathBuf {
    if let Ok(custom) = std::env::var("WORKBENCH_HOME") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = dirs::data_local_dir() {
            return local.join("Workbench");
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".workbench")
}

fn bridge_file_path() -> PathBuf {
    workbench_home().join("data").join(".mcp-bridge.json")
}

fn load_bridge_file() -> Option<BridgeFile> {
    let raw = std::fs::read_to_string(bridge_file_path()).ok()?;
    let info: BridgeFile = serde_json::from_str(&raw).ok()?;
    if info.port == 0 || info.token.is_empty() {
        return None;
    }
    Some(info)
}

fn call_bridge(method: &str, params: Value) -> Result<Value, String> {
    let info = load_bridge_file().ok_or_else(|| {
        "Workbench desktop app is not running. Launch Workbench to use live service, site, share, runtime, or database tools.".to_string()
    })?;

    let addr = SocketAddr::from(([127, 0, 0, 1], info.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(800)).map_err(|e| {
        format!(
            "Unable to reach running Workbench app on 127.0.0.1:{} ({}). Launch Workbench and try again.",
            info.port, e
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let req = json!({
        "token": info.token,
        "method": method,
        "params": params,
    });
    let mut line = serde_json::to_string(&req)
        .map_err(|e| format!("Failed serializing bridge request: {}", e))?;
    line.push('\n');

    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("Failed sending request to Workbench: {}", e))?;
    stream
        .flush()
        .map_err(|e| format!("Failed flushing request to Workbench: {}", e))?;

    let mut resp_line = String::new();
    let mut reader = BufReader::new(stream.take(MAX_BRIDGE_RESPONSE_BYTES));
    reader
        .read_line(&mut resp_line)
        .map_err(|e| format!("Failed reading response from Workbench: {}", e))?;

    if resp_line.trim().is_empty() {
        return Err("Empty response from Workbench bridge.".to_string());
    }

    let resp: BridgeResponse = serde_json::from_str(&resp_line)
        .map_err(|e| format!("Invalid response from Workbench bridge: {}", e))?;

    if resp.ok {
        Ok(resp.result.unwrap_or(Value::Null))
    } else {
        Err(resp
            .error
            .unwrap_or_else(|| "Unknown Workbench bridge error.".to_string()))
    }
}

fn read_offline_config() -> Option<toml::Value> {
    let raw = std::fs::read_to_string(workbench_home().join("config.toml")).ok()?;
    toml::from_str(&raw).ok()
}

fn offline_status() -> Value {
    let bridge_info = load_bridge_file();
    let cfg = read_offline_config();
    let sites_count = cfg
        .as_ref()
        .and_then(|c| c.get("sites"))
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let db_servers_count = cfg
        .as_ref()
        .and_then(|c| c.get("db_servers"))
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let scan_roots = cfg
        .as_ref()
        .and_then(|c| c.get("scan_roots"))
        .cloned()
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or_else(|| json!([]));

    json!({
        "app_running": false,
        "bridge_file_present": bridge_info.is_some(),
        "bridge_pid": bridge_info.and_then(|b| b.pid),
        "workbench_home": workbench_home().to_string_lossy(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "scan_roots": scan_roots,
        "sites_count": sites_count,
        "db_servers_count": db_servers_count,
        "note": "Workbench desktop app is not running. Start Workbench for live services, shares, and database operations."
    })
}

fn offline_sites() -> Result<Value, String> {
    let cfg = read_offline_config()
        .ok_or_else(|| "No Workbench config.toml found yet.".to_string())?;
    let sites = cfg
        .get("sites")
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or_else(|| json!([]));
    Ok(json!({ "app_running": false, "sites": sites }))
}

fn offline_db_servers() -> Result<Value, String> {
    let cfg = read_offline_config()
        .ok_or_else(|| "No Workbench config.toml found yet.".to_string())?;
    let mut servers = cfg
        .get("db_servers")
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or_else(|| json!([]));
    if let Some(arr) = servers.as_array_mut() {
        for s in arr {
            if let Some(obj) = s.as_object_mut() {
                obj.insert("password".to_string(), json!("***"));
            }
        }
    }
    Ok(json!({ "app_running": false, "db_servers": servers }))
}

fn offline_project_pins(project_path: &str) -> Result<Value, String> {
    let path = PathBuf::from(project_path).join(".workbench.toml");
    if !path.is_file() {
        return Ok(json!({ "project_path": project_path, "pins": {} }));
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
    let parsed: toml::Value = toml::from_str(&raw)
        .map_err(|e| format!("Failed parsing {}: {}", path.display(), e))?;
    let pins = parsed
        .get("runtimes")
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or_else(|| json!({}));
    Ok(json!({ "project_path": project_path, "pins": pins }))
}

pub fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "workbench_status",
                "description": "Get an overview of Workbench: whether the desktop app is running, OS/platform, workspace roots, running services, local sites, and configured database servers.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "network_status",
                "description": "Check local networking status: LAN IP, hosts file sync state, Caddy HTTP/HTTPS ports, wildcard *.test DNS, and local CA trust status.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "system_tools_detect",
                "description": "Detect installed host developer runtimes and services (PHP, Composer, Node, npm, pnpm, Flutter, Rust, MariaDB, PostgreSQL, Redis, Caddy, Apache).",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "git_status",
                "description": "Inspect the resolved Git binary and global Git configuration managed by Workbench.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "services_list",
                "description": "List all Workbench services (Caddy, Apache, MariaDB, PostgreSQL, Redis, phpMyAdmin) with live status, PID, port, version, URL, and install state.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "service_start",
                "description": "Start a Workbench service (caddy, apache, mariadb, postgresql, redis, or phpmyadmin).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "service_id": {
                            "type": "string",
                            "description": "Service ID: caddy, apache, mariadb, postgresql, redis, or phpmyadmin"
                        },
                        "port": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 65535,
                            "description": "Optional port override"
                        }
                    },
                    "required": ["service_id"],
                    "additionalProperties": false
                }
            },
            {
                "name": "service_stop",
                "description": "Gracefully stop a running Workbench service.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "service_id": {
                            "type": "string",
                            "description": "Service ID to stop"
                        }
                    },
                    "required": ["service_id"],
                    "additionalProperties": false
                }
            },
            {
                "name": "service_restart",
                "description": "Restart a Workbench service, optionally binding a new port.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "service_id": { "type": "string" },
                        "port": { "type": "integer", "minimum": 1, "maximum": 65535 }
                    },
                    "required": ["service_id"],
                    "additionalProperties": false
                }
            },
            {
                "name": "service_logs",
                "description": "Read recent log lines for a Workbench service.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "service_id": { "type": "string" },
                        "tail": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 1000,
                            "description": "Maximum trailing lines to return (default: 100)"
                        }
                    },
                    "required": ["service_id"],
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "sites_list",
                "description": "List configured local .test domains/sites with paths, server (caddy/apache), mode (php/proxy/static), and HTTPS settings.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "site_add",
                "description": "Add or update a local .test site in Workbench and reload Caddy/Apache if running.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "domain": { "type": "string", "description": "Domain name, e.g. myapp.test" },
                        "project_path": { "type": "string", "description": "Absolute path to project directory" },
                        "server": { "type": "string", "enum": ["caddy", "apache"], "default": "caddy" },
                        "mode": { "type": "string", "enum": ["php", "proxy", "static"], "default": "php" },
                        "proxy_port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                        "docroot_subpath": { "type": "string", "description": "Optional docroot subfolder, e.g. public" },
                        "https": { "type": "boolean", "default": true },
                        "expose_lan": { "type": "boolean", "default": false }
                    },
                    "required": ["domain", "project_path"],
                    "additionalProperties": false
                }
            },
            {
                "name": "site_remove",
                "description": "Remove a configured local .test site and reload Caddy/Apache.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "domain": { "type": "string" }
                    },
                    "required": ["domain"],
                    "additionalProperties": false
                },
                "annotations": { "destructiveHint": true }
            },
            {
                "name": "vite_hot_status",
                "description": "Inspect Vite dev server public/hot file status across all local sites.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "shares_list",
                "description": "List active public Cloudflare quick tunnel shares for local sites.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "share_start",
                "description": "Expose a local .test site publicly via a temporary Cloudflare quick tunnel.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "domain": { "type": "string" },
                        "allow": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional email/IP/CIDR allow-list"
                        }
                    },
                    "required": ["domain"],
                    "additionalProperties": false
                }
            },
            {
                "name": "share_stop",
                "description": "Stop an active public Cloudflare tunnel share for a local site.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "domain": { "type": "string" }
                    },
                    "required": ["domain"],
                    "additionalProperties": false
                }
            },
            {
                "name": "runtimes_list",
                "description": "List installed and available PHP, Node.js, pnpm, Composer, Flutter, and Git runtimes with default status.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "project_pins_get",
                "description": "Read .workbench.toml runtime version pins for a project directory.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "project_path": { "type": "string" }
                    },
                    "required": ["project_path"],
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "project_pin_set",
                "description": "Pin or unpin a runtime tool version (e.g. php, node, pnpm, composer, flutter) in a project's .workbench.toml. Pass null/omit version to unpin.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "project_path": { "type": "string" },
                        "tool": { "type": "string" },
                        "version": { "type": ["string", "null"] }
                    },
                    "required": ["project_path", "tool"],
                    "additionalProperties": false
                }
            },
            {
                "name": "projects_scan",
                "description": "Scan configured workspace roots to discover local projects, frameworks, idle days, reclaimable artifact sizes, and wake commands.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "global_caches_scan",
                "description": "Scan global developer caches (npm, Composer, Cargo, Flutter, etc.) and report sizes.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "db_servers_list",
                "description": "List configured database server profiles (MariaDB, MySQL, PostgreSQL, Redis). Passwords are redacted.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "db_inspect_server",
                "description": "Connect to a configured database server (MariaDB, MySQL, or PostgreSQL) and inspect version, databases, sizes, table counts, and users/roles.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "server_id": { "type": "string", "description": "e.g. local-mariadb or local-postgresql" }
                    },
                    "required": ["server_id"],
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "db_list_tables",
                "description": "List tables and views inside a database on a configured MariaDB, MySQL, or PostgreSQL server.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "server_id": { "type": "string" },
                        "database": { "type": "string" }
                    },
                    "required": ["server_id", "database"],
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "db_inspect_table",
                "description": "Inspect column schema and paginated rows of a table in MariaDB, MySQL, or PostgreSQL.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "server_id": { "type": "string" },
                        "database": { "type": "string" },
                        "table": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50 },
                        "offset": { "type": "integer", "minimum": 0, "default": 0 }
                    },
                    "required": ["server_id", "database", "table"],
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true }
            },
            {
                "name": "db_create_database",
                "description": "Create a new database on a MariaDB, MySQL, or PostgreSQL server.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "server_id": { "type": "string" },
                        "name": { "type": "string" },
                        "charset": { "type": "string", "description": "e.g. utf8mb4 for MariaDB/MySQL, UTF8 for PostgreSQL" },
                        "collation": { "type": "string", "description": "Optional collation (MariaDB/MySQL only)" }
                    },
                    "required": ["server_id", "name"],
                    "additionalProperties": false
                }
            },
            {
                "name": "db_drop_database",
                "description": "Drop a non-system database. Requires confirm=true to guard against accidental deletion.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "server_id": { "type": "string" },
                        "name": { "type": "string" },
                        "confirm": { "type": "boolean", "description": "Must be true to execute deletion" }
                    },
                    "required": ["server_id", "name", "confirm"],
                    "additionalProperties": false
                },
                "annotations": { "destructiveHint": true }
            }
        ]
    })
}

pub fn resources_list() -> Value {
    json!({
        "resources": [
            {
                "uri": "workbench://status",
                "name": "Workbench Status",
                "description": "Overall Workbench status, platform, workspace roots, and summary counts",
                "mimeType": "application/json"
            },
            {
                "uri": "workbench://services",
                "name": "Services",
                "description": "Live status, ports, PIDs, and versions for all Workbench services",
                "mimeType": "application/json"
            },
            {
                "uri": "workbench://sites",
                "name": "Local Sites",
                "description": "Configured local .test sites and routing settings",
                "mimeType": "application/json"
            },
            {
                "uri": "workbench://databases",
                "name": "Database Servers",
                "description": "Configured MariaDB, MySQL, PostgreSQL, and Redis profiles (redacted)",
                "mimeType": "application/json"
            },
            {
                "uri": "workbench://runtimes",
                "name": "Runtimes",
                "description": "Installed and available PHP, Node.js, pnpm, Composer, Flutter, and Git runtimes",
                "mimeType": "application/json"
            }
        ]
    })
}

fn read_resource(uri: &str) -> Result<Value, (i64, String)> {
    let data = match uri {
        "workbench://status" => call_bridge("workbench_status", json!({})).unwrap_or_else(|_| offline_status()),
        "workbench://services" => call_bridge("services_list", json!({})).map_err(|e| (-32000, e))?,
        "workbench://sites" => call_bridge("sites_list", json!({})).or_else(|_| offline_sites()).map_err(|e| (-32000, e))?,
        "workbench://databases" => call_bridge("db_servers_list", json!({})).or_else(|_| offline_db_servers()).map_err(|e| (-32000, e))?,
        "workbench://runtimes" => call_bridge("runtimes_list", json!({})).map_err(|e| (-32000, e))?,
        _ => return Err((-32002, format!("Resource not found: {}", uri))),
    };

    let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".to_string());
    Ok(json!({
        "contents": [
            {
                "uri": uri,
                "mimeType": "application/json",
                "text": text
            }
        ]
    }))
}

fn execute_tool(name: &str, args: Value) -> Result<Value, String> {
    match name {
        "workbench_status" => Ok(call_bridge("workbench_status", json!({})).unwrap_or_else(|_| offline_status())),
        "sites_list" => call_bridge("sites_list", json!({})).or_else(|_| offline_sites()),
        "db_servers_list" => call_bridge("db_servers_list", json!({})).or_else(|_| offline_db_servers()),
        "project_pins_get" => {
            let project_path = args
                .get("project_path")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing required argument: project_path".to_string())?;
            call_bridge("project_pins_get", args.clone())
                .or_else(|_| offline_project_pins(project_path))
        }
        "db_drop_database" => {
            if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                return Err("Refusing to drop database without confirm=true.".to_string());
            }
            call_bridge(name, args)
        }
        "network_status"
        | "system_tools_detect"
        | "git_status"
        | "services_list"
        | "service_start"
        | "service_stop"
        | "service_restart"
        | "service_logs"
        | "site_add"
        | "site_remove"
        | "vite_hot_status"
        | "shares_list"
        | "share_start"
        | "share_stop"
        | "runtimes_list"
        | "project_pin_set"
        | "projects_scan"
        | "global_caches_scan"
        | "db_inspect_server"
        | "db_list_tables"
        | "db_inspect_table"
        | "db_create_database" => call_bridge(name, args),
        _ => Err(format!("Unknown tool: {}", name)),
    }
}

fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested {
        for &v in SUPPORTED_PROTOCOL_VERSIONS {
            if v == req {
                return v;
            }
        }
    }
    DEFAULT_PROTOCOL_VERSION
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_err(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn format_tool_call_ok(data: Value) -> Value {
    let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
    let mut result = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    });
    // MCP requires structuredContent to be a JSON object; array results are text-only.
    if data.is_object() {
        result["structuredContent"] = data;
    }
    result
}

/// Handles a single MCP JSON-RPC 2.0 message.
/// Returns `None` for notifications (messages without an `id`).
pub fn handle_message(msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = match msg.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            return id.map(|req_id| jsonrpc_err(req_id, -32600, "Invalid JSON-RPC request: missing method".to_string()));
        }
    };
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no id) must not receive a response
    let req_id = id?;

    match method {
        "initialize" => {
            let negotiated = negotiate_protocol_version(
                params.get("protocolVersion").and_then(Value::as_str),
            );
            Some(jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "resources": { "subscribe": false, "listChanged": false }
                    },
                    "serverInfo": {
                        "name": SERVER_NAME,
                        "version": SERVER_VERSION
                    },
                    "instructions": "Control and inspect Workbench local dev environment: services (Caddy, Apache, MariaDB, PostgreSQL, Redis, phpMyAdmin), .test domains, Cloudflare shares, PHP/Node/pnpm/Composer/Flutter/Git runtimes, project pins, workspace scans, and database schemas/tables."
                }),
            ))
        }
        "ping" => Some(jsonrpc_ok(req_id, json!({}))),
        "tools/list" => Some(jsonrpc_ok(req_id, tools_list())),
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return Some(jsonrpc_err(
                    req_id,
                    -32602,
                    "Missing required param: name".to_string(),
                ));
            };
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match execute_tool(tool_name, args) {
                Ok(data) => Some(jsonrpc_ok(req_id, format_tool_call_ok(data))),
                Err(err) => Some(jsonrpc_ok(
                    req_id,
                    json!({
                        "content": [{ "type": "text", "text": err }],
                        "isError": true
                    }),
                )),
            }
        }
        "resources/list" => Some(jsonrpc_ok(req_id, resources_list())),
        "resources/read" => {
            let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                return Some(jsonrpc_err(
                    req_id,
                    -32602,
                    "Missing required param: uri".to_string(),
                ));
            };
            match read_resource(uri) {
                Ok(res) => Some(jsonrpc_ok(req_id, res)),
                Err((code, err)) => Some(jsonrpc_err(req_id, code, err)),
            }
        }
        other => Some(jsonrpc_err(
            req_id,
            -32601,
            format!("Method not found: {}", other),
        )),
    }
}

pub fn config_snippets(bin_path: &str, http_port: u16) -> Value {
    let claude_code = format!(
        "claude mcp add --transport stdio workbench -- \"{}\"",
        bin_path
    );
    let claude_desktop = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "workbench": {
                "command": bin_path,
                "args": []
            }
        }
    }))
    .unwrap_or_default();
    let gemini_cli = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "workbench": {
                "command": bin_path,
                "args": []
            }
        }
    }))
    .unwrap_or_default();
    let antigravity = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "workbench": {
                "command": bin_path,
                "args": []
            }
        }
    }))
    .unwrap_or_default();
    let cursor = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "workbench": {
                "command": bin_path,
                "args": []
            }
        }
    }))
    .unwrap_or_default();
    let codex = format!(
        "[mcp_servers.workbench]\ncommand = \"{}\"\nargs = []",
        bin_path.replace('\\', "\\\\")
    );
    let chatgpt_http = format!(
        "# 1. Start Streamable HTTP mode with a strong bearer token:\n\"{}\"\n  --http --port {} --token \"<YOUR_SECRET_TOKEN>\"\n\n# 2. Point ChatGPT / OpenAI MCP client to:\n#    http://127.0.0.1:{}/mcp (or your HTTPS tunnel URL)\n#    Authorization: Bearer <YOUR_SECRET_TOKEN>",
        bin_path, http_port, http_port
    );

    json!({
        "claude_code": claude_code,
        "claude_desktop": claude_desktop,
        "gemini_cli": gemini_cli,
        "antigravity": antigravity,
        "cursor": cursor,
        "codex": codex,
        "chatgpt_http": chatgpt_http
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_and_negotiates_protocol_version() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        });
        let resp = handle_message(&req).expect("initialize must respond");
        assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(resp["result"]["serverInfo"]["name"], "workbench");

        let fallback = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": { "protocolVersion": "2099-01-01" }
        });
        let resp2 = handle_message(&fallback).unwrap();
        assert_eq!(resp2["result"]["protocolVersion"], DEFAULT_PROTOCOL_VERSION);
    }

    #[test]
    fn ignores_notifications_and_handles_ping_and_lists() {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        assert!(handle_message(&notif).is_none());

        let ping = json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" });
        assert_eq!(handle_message(&ping).unwrap()["result"], json!({}));

        let tools_req = json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" });
        let tools_resp = handle_message(&tools_req).unwrap();
        let tools = tools_resp["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "services_list"));
        assert!(tools.iter().any(|t| t["name"] == "db_inspect_server"));
        assert!(tools.iter().any(|t| t["name"] == "share_start"));

        let res_req = json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/list" });
        let res_resp = handle_message(&res_req).unwrap();
        let resources = res_resp["result"]["resources"].as_array().unwrap();
        assert!(resources.iter().any(|r| r["uri"] == "workbench://status"));
    }

    #[test]
    fn blocks_db_drop_without_confirm_and_rejects_unknown_tool() {
        let drop_req = json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "db_drop_database",
                "arguments": { "server_id": "local-mariadb", "name": "app", "confirm": false }
            }
        });
        let drop_resp = handle_message(&drop_req).unwrap();
        assert_eq!(drop_resp["result"]["isError"], true);

        let unknown = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "does_not_exist", "arguments": {} }
        });
        assert_eq!(handle_message(&unknown).unwrap()["result"]["isError"], true);
    }

    #[test]
    fn offline_tools_redact_passwords() {
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("WORKBENCH_HOME", tmp.path());
        std::fs::write(
            tmp.path().join("config.toml"),
            r#"
scan_roots = ["/work"]
[[db_servers]]
id = "local-pg"
name = "Local PG"
engine = "postgresql"
host = "127.0.0.1"
port = 5432
username = "postgres"
password = "super-secret-password"
"#,
        )
        .unwrap();

        let res = offline_db_servers().unwrap();
        let pw = res["db_servers"][0]["password"].as_str().unwrap();
        assert_eq!(pw, "***");
        assert!(!res.to_string().contains("super-secret-password"));
        std::env::remove_var("WORKBENCH_HOME");
    }

    #[test]
    fn formats_structured_content_only_for_object_results() {
        let obj = format_tool_call_ok(json!({ "ok": true }));
        assert_eq!(obj["isError"], false);
        assert_eq!(obj["structuredContent"], json!({ "ok": true }));
        assert!(obj["content"][0]["text"].as_str().unwrap().contains("\"ok\": true"));

        let arr = format_tool_call_ok(json!([{ "id": "caddy" }]));
        assert_eq!(arr["isError"], false);
        assert!(arr.get("structuredContent").is_none());
        assert!(arr["content"][0]["text"].as_str().unwrap().contains("caddy"));
    }
}
