use crate::config::{load_config, modify_config, workbench_home, DbServerProfile};
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use tauri::{AppHandle, Emitter};

#[derive(Debug, Clone, Serialize)]
pub struct DbTransferProgressEvent {
    pub op: String,     // "export" | "import"
    pub target: String, // db name or server name
    pub stage: String,  // "running" | "done" | "error"
    pub bytes_processed: u64,
    pub total_bytes: u64,
    pub percent: u8,
    pub file_path: Option<String>,
    pub message: String,
}

const SYSTEM_SCHEMAS: &[&str] = &["information_schema", "mysql", "performance_schema", "sys"];
const PG_SYSTEM_DBS: &[&str] = &["template0", "template1"];
const PG_PROTECTED_DBS: &[&str] = &["template0", "template1", "postgres"];
const PROTECTED_USERS: &[&str] = &[
    "root",
    "PUBLIC",
    "mariadb.sys",
    "mysql.sys",
    "mysql.session",
    "mysql.infoschema",
];
const PG_PROTECTED_USERS: &[&str] = &["postgres", "PUBLIC"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseInfo {
    pub name: String,
    pub table_count: u64,
    pub size_bytes: u64,
    pub charset: String,
    pub collation: String,
    pub is_system: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbUserGrant {
    pub database: String,
    pub privilege: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbUserInfo {
    pub username: String,
    pub host: String,
    pub is_protected: bool,
    pub grants: Vec<DbUserGrant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbServerInspection {
    pub server: DbServerProfile,
    pub connected: bool,
    pub server_version: Option<String>,
    pub error: Option<String>,
    pub databases: Vec<DatabaseInfo>,
    pub users: Vec<DbUserInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbTableInfo {
    pub name: String,
    pub table_type: String,
    pub engine: String,
    pub row_count: u64,
    pub size_bytes: u64,
    pub collation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbColumnInfo {
    pub name: String,
    pub col_type: String,
    pub nullable: bool,
    pub key: String,
    pub default_value: Option<String>,
    pub extra: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbTablePreview {
    pub table: String,
    pub columns: Vec<DbColumnInfo>,
    pub rows: Vec<Vec<String>>,
    pub total_rows: u64,
    pub limit: u32,
    pub offset: u64,
}

pub fn validate_identifier(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(format!("{} must be between 1 and 64 characters.", label));
    }
    if trimmed.starts_with('-') {
        return Err(format!("{} cannot start with '-'.", label));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '$')
    {
        return Err(format!(
            "{} contains invalid characters (only letters, numbers, _, -, $ allowed).",
            label
        ));
    }
    Ok(trimmed.to_string())
}

pub fn validate_db_host(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 255 {
        return Err("Host must be between 1 and 255 characters.".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '%' | ':' | '/'))
    {
        return Err(
            "Host contains invalid characters (only letters, numbers, ., _, -, %, :, / allowed)."
                .to_string(),
        );
    }
    Ok(trimmed.to_string())
}

pub fn escape_sql_str(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('\'', "''")
}

pub fn escape_pg_sql_str(raw: &str) -> String {
    raw.replace('\'', "''")
}

pub fn quote_pg_ident(raw: &str) -> String {
    format!("\"{}\"", raw.replace('"', "\"\""))
}

fn validate_pg_table_ref(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if let Some((schema, table)) = trimmed.split_once('.') {
        if table.contains('.') {
            return Err("Invalid table reference.".to_string());
        }
        Ok((
            validate_identifier(schema, "Schema name")?,
            validate_identifier(table, "Table name")?,
        ))
    } else {
        Ok((
            "public".to_string(),
            validate_identifier(trimmed, "Table name")?,
        ))
    }
}

fn is_postgres(server: &DbServerProfile) -> bool {
    server.engine == "postgresql"
}

fn is_redis(server: &DbServerProfile) -> bool {
    server.engine == "redis"
}

fn is_mysql_compatible(server: &DbServerProfile) -> bool {
    matches!(server.engine.as_str(), "mariadb" | "mysql")
}

struct TempMysqlDefaultsFile {
    path: PathBuf,
}

impl TempMysqlDefaultsFile {
    fn create(password: &str) -> Result<Self, String> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let dir = workbench_home().join("data");
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed creating data dir for DB client config: {}", e))?;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = dir.join(format!(".my-{}-{}-{}.cnf", pid, nanos, unique));

        let escaped = password
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace(['\n', '\r'], "");
        let content = format!("[client]\npassword=\"{}\"\n", escaped);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| format!("Failed creating temp DB defaults file: {}", e))?;
            f.write_all(content.as_bytes())
                .map_err(|e| format!("Failed writing temp DB defaults file: {}", e))?;
        }
        #[cfg(not(unix))]
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|e| format!("Failed creating temp DB defaults file: {}", e))?;
            f.write_all(content.as_bytes())
                .map_err(|e| format!("Failed writing temp DB defaults file: {}", e))?;
        }

        Ok(Self { path })
    }

    fn arg(&self) -> String {
        format!("--defaults-file={}", self.path.display())
    }
}

impl Drop for TempMysqlDefaultsFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn apply_defaults_arg(cmd: &mut Command, creds: &Option<TempMysqlDefaultsFile>) {
    if let Some(ref cf) = creds {
        cmd.arg(cf.arg());
    } else {
        cmd.arg("--no-defaults");
    }
}

/// Removes leftover temporary `.my-*.cnf` credential files left by crashes or forced exits.
pub fn cleanup_stale_temp_defaults() {
    let dir = workbench_home().join("data");
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".my-") && name.ends_with(".cnf") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn find_cli_binary_for_service(
    service_id: &str,
    managed_names: &[&str],
    host_names: &[&str],
) -> Option<PathBuf> {
    // 1. Check active Workbench-managed service version first, then highest installed version
    let service_root = workbench_home().join("runtimes/services").join(service_id);
    if let Ok(cfg) = load_config() {
        if let Some(active) = cfg.active_service_versions.get(service_id) {
            let active_dir = service_root.join(active);
            for name in managed_names {
                let candidate = active_dir.join("bin").join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(&service_root) {
        let mut dirs: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
            .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
            .collect();
        dirs.sort_by(|a, b| crate::manifests::compare_semver(&b.0, &a.0));
        for (_, dir) in dirs {
            for name in managed_names {
                let candidate = dir.join("bin").join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    // 2. Fallback to expanded host search (PATH + Homebrew + ServBay + standard dirs)
    crate::shell::find_binary_anywhere(host_names)
}

fn find_mysql_client() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let managed = &["mariadb.exe", "mysql.exe"];
    #[cfg(not(target_os = "windows"))]
    let managed = &["mariadb", "mysql"];

    find_cli_binary_for_service("mariadb", managed, &["mariadb", "mysql"]).ok_or_else(|| {
        "No mariadb/mysql CLI client found. Install MariaDB in Services or via Homebrew/apt."
            .to_string()
    })
}

fn find_mysqldump_client() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let managed = &["mariadb-dump.exe", "mysqldump.exe"];
    #[cfg(not(target_os = "windows"))]
    let managed = &["mariadb-dump", "mysqldump"];

    find_cli_binary_for_service("mariadb", managed, &["mariadb-dump", "mysqldump"]).ok_or_else(
        || {
            "No mariadb-dump/mysqldump CLI found. Install MariaDB in Services or via Homebrew/apt."
                .to_string()
        },
    )
}

fn find_psql_client() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let managed = &["psql.exe"];
    #[cfg(not(target_os = "windows"))]
    let managed = &["psql"];

    find_cli_binary_for_service("postgresql", managed, &["psql"]).ok_or_else(|| {
        "No psql CLI client found. Install PostgreSQL in Services or via Homebrew/apt.".to_string()
    })
}

fn find_pg_dump_client() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let managed = &["pg_dump.exe"];
    #[cfg(not(target_os = "windows"))]
    let managed = &["pg_dump"];

    find_cli_binary_for_service("postgresql", managed, &["pg_dump"]).ok_or_else(|| {
        "No pg_dump CLI found. Install PostgreSQL in Services or via Homebrew/apt.".to_string()
    })
}

fn find_pg_dumpall_client() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let managed = &["pg_dumpall.exe"];
    #[cfg(not(target_os = "windows"))]
    let managed = &["pg_dumpall"];

    find_cli_binary_for_service("postgresql", managed, &["pg_dumpall"]).ok_or_else(|| {
        "No pg_dumpall CLI found. Install PostgreSQL in Services or via Homebrew/apt.".to_string()
    })
}

fn apply_pg_env(cmd: &mut Command, server: &DbServerProfile) {
    cmd.env("PGCONNECT_TIMEOUT", "10");
    if !server.password.is_empty() {
        cmd.env("PGPASSWORD", &server.password);
    }
    #[cfg(target_os = "linux")]
    {
        let root = workbench_home().join("runtimes/services/postgresql");
        let active_dir = load_config()
            .ok()
            .and_then(|c| c.active_service_versions.get("postgresql").cloned())
            .map(|v| root.join(v))
            .filter(|d| d.join("lib").is_dir());
        if let Some(dir) = active_dir {
            let lib = dir.join("lib");
            let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            let next = if existing.is_empty() {
                lib.display().to_string()
            } else {
                format!("{}:{}", lib.display(), existing)
            };
            cmd.env("LD_LIBRARY_PATH", next);
        }
    }
}

fn build_pg_conn_args(server: &DbServerProfile, database: &str) -> Vec<String> {
    let mut args = vec![
        format!("--host={}", server.host),
        format!("--port={}", server.port),
        format!("--username={}", server.username),
        format!("--dbname={}", database),
    ];
    if server.password.is_empty() {
        args.push("--no-password".to_string());
    }
    args
}

fn run_pg_query(server: &DbServerProfile, database: &str, sql: &str) -> Result<String, String> {
    let bin = find_psql_client()?;
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    apply_pg_env(&mut cmd, server);
    cmd.arg("--no-psqlrc")
        .args(build_pg_conn_args(server, database))
        .args([
            "--no-align",
            "--tuples-only",
            "--field-separator=\t",
            "--pset=null=NULL",
            "--pset=footer=off",
            "--set=ON_ERROR_STOP=1",
            "--quiet",
            "-c",
            sql,
        ]);

    let out = cmd
        .output()
        .map_err(|e| format!("Failed executing psql client: {}", e))?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("psql command exited with status {}", out.status)
        } else {
            err
        })
    }
}

fn run_pg_stdin(server: &DbServerProfile, database: &str, sql: &str) -> Result<String, String> {
    let bin = find_psql_client()?;
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    apply_pg_env(&mut cmd, server);
    cmd.arg("--no-psqlrc")
        .args(build_pg_conn_args(server, database))
        .args([
            "--no-align",
            "--tuples-only",
            "--field-separator=\t",
            "--set=ON_ERROR_STOP=1",
            "--quiet",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed spawning psql client: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(sql.as_bytes())
            .map_err(|e| format!("Failed writing SQL statement: {}", e))?;
    }

    let out = child
        .wait_with_output()
        .map_err(|e| format!("Failed waiting for psql client: {}", e))?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("psql command exited with status {}", out.status)
        } else {
            err
        })
    }
}

fn build_base_args(server: &DbServerProfile) -> Vec<String> {
    vec![
        format!("--host={}", server.host),
        format!("--port={}", server.port),
        format!("--user={}", server.username),
        "--protocol=TCP".to_string(),
        "--connect-timeout=10".to_string(),
    ]
}

/// Base connection args for `mariadb-dump` / `mysqldump` (which do not accept `--connect-timeout`).
fn build_dump_base_args(server: &DbServerProfile) -> Vec<String> {
    vec![
        format!("--host={}", server.host),
        format!("--port={}", server.port),
        format!("--user={}", server.username),
        "--protocol=TCP".to_string(),
    ]
}

fn run_sql_stdin(server: &DbServerProfile, sql: &str) -> Result<String, String> {
    ensure_mysql_compatible(server)?;
    let bin = find_mysql_client()?;
    let _creds_file = if !server.password.is_empty() {
        Some(TempMysqlDefaultsFile::create(&server.password)?)
    } else {
        None
    };

    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    apply_defaults_arg(&mut cmd, &_creds_file);
    cmd.args(build_base_args(server))
        .args(["--batch", "--skip-column-names"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed spawning SQL client: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(sql.as_bytes()) {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed writing SQL statement: {}", e));
            }
        }
    }

    let out = child
        .wait_with_output()
        .map_err(|e| format!("Failed waiting for SQL client: {}", e))?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("SQL command exited with status {}", out.status)
        } else {
            err
        })
    }
}

fn run_sql_query(server: &DbServerProfile, sql: &str) -> Result<String, String> {
    ensure_mysql_compatible(server)?;
    let bin = find_mysql_client()?;
    let _creds_file = if !server.password.is_empty() {
        Some(TempMysqlDefaultsFile::create(&server.password)?)
    } else {
        None
    };

    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    apply_defaults_arg(&mut cmd, &_creds_file);
    cmd.args(build_base_args(server))
        .args(["--batch", "--skip-column-names", "-e", sql]);

    let out = cmd
        .output()
        .map_err(|e| format!("Failed executing SQL client: {}", e))?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("SQL command exited with status {}", out.status)
        } else {
            err
        })
    }
}

pub fn get_server_by_id(server_id: &str) -> Result<DbServerProfile, String> {
    let cfg = load_config()?;
    cfg.db_servers
        .into_iter()
        .find(|s| s.id == server_id)
        .ok_or_else(|| format!("Database server '{}' not found", server_id))
}

pub fn save_db_server(mut profile: DbServerProfile) -> Result<Vec<DbServerProfile>, String> {
    profile.id = validate_identifier(&profile.id, "Server ID")?;
    profile.host = validate_db_host(&profile.host)?;
    let engine = profile.engine.trim().to_ascii_lowercase();
    if !matches!(engine.as_str(), "mariadb" | "mysql" | "postgresql" | "redis") {
        return Err(format!("Unsupported database engine: {}", profile.engine));
    }
    profile.engine = engine;
    if profile.name.trim().is_empty() || profile.name.len() > 80 {
        return Err("Server name must be between 1 and 80 characters.".to_string());
    }
    profile.name = profile.name.trim().to_string();
    if profile.port == 0 {
        return Err("Port must be between 1 and 65535.".to_string());
    }

    modify_config(|cfg| {
        if let Some(existing) = cfg.db_servers.iter_mut().find(|s| s.id == profile.id) {
            *existing = profile;
        } else {
            cfg.db_servers.push(profile);
        }
        Ok((cfg.db_servers.clone(), true))
    })
}

pub fn remove_db_server(server_id: &str) -> Result<Vec<DbServerProfile>, String> {
    modify_config(|cfg| {
        cfg.db_servers.retain(|s| s.id != server_id);
        Ok((cfg.db_servers.clone(), true))
    })
}

fn ensure_mysql_compatible(server: &DbServerProfile) -> Result<(), String> {
    if is_mysql_compatible(server) {
        Ok(())
    } else {
        Err(format!(
            "Engine '{}' is not compatible with MariaDB/MySQL commands.",
            server.engine
        ))
    }
}

fn ensure_sql_supported(server: &DbServerProfile) -> Result<(), String> {
    if is_mysql_compatible(server) || is_postgres(server) {
        Ok(())
    } else {
        Err(format!(
            "Engine '{}' is not yet supported for SQL inspection/management (supported: MariaDB, MySQL, PostgreSQL; Redis supports read-only key browsing).",
            server.engine
        ))
    }
}

// --- Redis (read-only inspection via redis-cli) ---

const REDIS_MAX_KEYS: usize = 1000;
const REDIS_DEFAULT_DB_COUNT: u32 = 16;

fn find_redis_cli() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let managed = &["redis-cli.exe"];
    #[cfg(not(target_os = "windows"))]
    let managed = &["redis-cli"];

    find_cli_binary_for_service("redis", managed, &["redis-cli"]).ok_or_else(|| {
        "No redis-cli found. Install Redis in Services or via Homebrew/apt.".to_string()
    })
}

fn redis_command(server: &DbServerProfile, db: u32) -> Result<Command, String> {
    let bin = find_redis_cli()?;
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd.arg("-h")
        .arg(&server.host)
        .arg("-p")
        .arg(server.port.to_string())
        .arg("-n")
        .arg(db.to_string());
    if !server.username.is_empty() {
        cmd.arg("--user").arg(&server.username);
    }
    if !server.password.is_empty() {
        cmd.env("REDISCLI_AUTH", &server.password);
    }
    Ok(cmd)
}

fn redis_check_reply(out: String) -> Result<String, String> {
    let first = out.lines().next().unwrap_or("").trim();
    if first.starts_with("(error)") || first.starts_with("ERR ") || first.starts_with("NOAUTH") || first.starts_with("WRONGPASS") {
        return Err(first.trim_start_matches("(error)").trim().to_string());
    }
    Ok(out)
}

fn run_redis_with_flags(
    server: &DbServerProfile,
    db: u32,
    formatted: bool,
    args: &[&str],
) -> Result<String, String> {
    let mut cmd = redis_command(server, db)?;
    if formatted {
        cmd.arg("--no-raw");
    }
    let out = cmd
        .args(args)
        .output()
        .map_err(|e| format!("Failed executing redis-cli: {}", e))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("redis-cli exited with status {}", out.status)
        } else {
            err
        });
    }
    redis_check_reply(stdout)
}

fn run_redis(server: &DbServerProfile, db: u32, args: &[&str]) -> Result<String, String> {
    run_redis_with_flags(server, db, false, args)
}

fn run_redis_formatted(server: &DbServerProfile, db: u32, args: &[&str]) -> Result<String, String> {
    run_redis_with_flags(server, db, true, args)
}

/// Decodes a single-line double-quoted string emitted by `redis-cli --no-raw`.
fn unescape_redis_quoted(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "(nil)" {
        return String::new();
    }
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_string();
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('n') => bytes.push(b'\n'),
            Some('r') => bytes.push(b'\r'),
            Some('t') => bytes.push(b'\t'),
            Some('a') => bytes.push(0x07),
            Some('b') => bytes.push(0x08),
            Some('\\') => bytes.push(b'\\'),
            Some('"') => bytes.push(b'"'),
            Some('x') => {
                let h1 = chars.next();
                let h2 = chars.next();
                if let (Some(a), Some(b)) = (h1, h2) {
                    let mut hex = String::with_capacity(2);
                    hex.push(a);
                    hex.push(b);
                    if let Ok(val) = u8::from_str_radix(&hex, 16) {
                        bytes.push(val);
                        continue;
                    }
                    bytes.extend_from_slice(b"\\x");
                    bytes.extend_from_slice(hex.as_bytes());
                } else {
                    bytes.extend_from_slice(b"\\x");
                    if let Some(a) = h1 {
                        let mut buf = [0u8; 4];
                        bytes.extend_from_slice(a.encode_utf8(&mut buf).as_bytes());
                    }
                }
            }
            Some(other) => {
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Strips one leading `<digits>) ` prefix from a `redis-cli --no-raw` line.
fn strip_redis_index_prefix(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let idx = trimmed.find(") ")?;
    if idx == 0 || !trimmed[..idx].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(&trimmed[idx + 2..])
}

fn parse_redis_flat_array(out: &str) -> Vec<String> {
    let mut items = Vec::new();
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "(empty array)" || trimmed == "(empty list or set)" {
            continue;
        }
        let val = strip_redis_index_prefix(trimmed).unwrap_or(trimmed);
        if val == "(empty array)" || val == "(empty list or set)" {
            continue;
        }
        items.push(unescape_redis_quoted(val));
    }
    items
}

/// Parses `redis-cli --no-raw XRANGE` output into `(entry_id, fields_json)` pairs.
fn parse_redis_stream_entries(out: &str) -> Vec<(String, String)> {
    // redis-cli right-aligns outer array indices (e.g. ` 1) 1) "1-0"` ... `10) 1) "10-0"`),
    // so capture the outer `") "` column from the first non-empty line.
    let Some(top_col) = out
        .lines()
        .find(|l| !l.trim().is_empty())
        .and_then(|l| l.find(") "))
    else {
        return Vec::new();
    };
    let mut entries: Vec<(String, Vec<String>)> = Vec::new();
    for line in out.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line.find(") ") == Some(top_col) {
            let prefix = line[..top_col].trim();
            let after_outer = &line[top_col + 2..];
            if !prefix.is_empty()
                && prefix.chars().all(|c| c.is_ascii_digit())
                && after_outer.starts_with("1) ")
            {
                let id_raw = after_outer[3..].trim();
                entries.push((unescape_redis_quoted(id_raw), Vec::new()));
                continue;
            }
        }
        let mut rest = line.trim_start();
        while let Some(next) = strip_redis_index_prefix(rest) {
            rest = next;
        }
        let rest_trimmed = rest.trim();
        if rest_trimmed == "(empty array)" || rest_trimmed == "(empty list or set)" {
            continue;
        }
        if let Some((_, fields)) = entries.last_mut() {
            fields.push(unescape_redis_quoted(rest_trimmed));
        }
    }
    entries
        .into_iter()
        .map(|(id, fields)| {
            let mut map = serde_json::Map::new();
            for pair in fields.chunks(2) {
                let k = pair[0].clone();
                let v = pair.get(1).cloned().unwrap_or_default();
                map.insert(k, serde_json::Value::String(v));
            }
            let json = serde_json::to_string(&serde_json::Value::Object(map))
                .unwrap_or_else(|_| "{}".to_string());
            (id, json)
        })
        .collect()
}

/// Quote a key for redis-cli's stdin command parser.
fn redis_quote(raw: &str) -> String {
    let mut out = String::from("\"");
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Runs many commands over a single redis-cli process (one command per stdin line).
fn run_redis_batch(server: &DbServerProfile, db: u32, lines: &[String]) -> Result<Vec<String>, String> {
    let mut cmd = redis_command(server, db)?;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed executing redis-cli: {}", e))?;
    let input = lines.join("\n") + "\n";
    let mut stdin = child.stdin.take().ok_or("Failed opening redis-cli stdin")?;
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let out = child
        .wait_with_output()
        .map_err(|e| format!("redis-cli failed: {}", e))?;
    let _ = writer.join();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.to_string())
        .collect())
}

fn parse_redis_db(database: &str) -> Result<u32, String> {
    database
        .strip_prefix("db")
        .and_then(|n| n.parse::<u32>().ok())
        .ok_or_else(|| format!("Invalid Redis database '{}' (expected db0, db1, ...)", database))
}

fn validate_redis_key(raw: &str) -> Result<&str, String> {
    if raw.is_empty() || raw.len() > 512 || raw.chars().any(|c| c.is_control()) {
        return Err("Invalid Redis key.".to_string());
    }
    Ok(raw)
}

fn parse_info_field(info: &str, field: &str) -> Option<String> {
    info.lines().find_map(|l| {
        l.trim()
            .strip_prefix(field)
            .and_then(|r| r.strip_prefix(':'))
            .map(|v| v.trim().to_string())
    })
}

fn inspect_redis_server(server: DbServerProfile) -> Result<DbServerInspection, String> {
    let info = match run_redis(&server, 0, &["INFO", "server"]) {
        Ok(v) => v,
        Err(err) => {
            return Ok(DbServerInspection {
                server,
                connected: false,
                server_version: None,
                error: Some(err),
                databases: vec![],
                users: vec![],
            });
        }
    };
    let version = parse_info_field(&info, "redis_version");

    let db_count = run_redis(&server, 0, &["CONFIG", "GET", "databases"])
        .ok()
        .and_then(|o| o.lines().nth(1).and_then(|l| l.trim().parse::<u32>().ok()))
        .unwrap_or(REDIS_DEFAULT_DB_COUNT);

    let keyspace = run_redis(&server, 0, &["INFO", "keyspace"]).unwrap_or_default();
    let mut counts: HashMap<u32, u64> = HashMap::new();
    for line in keyspace.lines() {
        let line = line.trim();
        if let Some((name, rest)) = line.split_once(':') {
            if let Ok(idx) = parse_redis_db(name) {
                let keys = rest
                    .split(',')
                    .find_map(|kv| kv.strip_prefix("keys="))
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                counts.insert(idx, keys);
            }
        }
    }

    // Always show db0; show other logical DBs only when they hold keys.
    let databases = (0..db_count.max(1))
        .filter(|i| *i == 0 || counts.contains_key(i))
        .map(|i| DatabaseInfo {
            name: format!("db{}", i),
            table_count: counts.get(&i).copied().unwrap_or(0),
            size_bytes: 0,
            charset: String::new(),
            collation: String::new(),
            is_system: false,
        })
        .collect();

    Ok(DbServerInspection {
        server,
        connected: true,
        server_version: version,
        error: None,
        databases,
        users: vec![],
    })
}

fn list_redis_keys(server: &DbServerProfile, database: &str) -> Result<Vec<DbTableInfo>, String> {
    let db = parse_redis_db(database)?;
    let raw = run_redis(server, db, &["--scan", "--count", "500"])?;
    let mut valid_keys = raw
        .lines()
        .filter(|k| !k.is_empty() && !k.chars().any(|c| c.is_control()));
    let mut keys: Vec<String> = valid_keys
        .by_ref()
        .take(REDIS_MAX_KEYS)
        .map(|k| k.to_string())
        .collect();
    let truncated = valid_keys.next().is_some();
    keys.sort();

    let mut lines = Vec::with_capacity(keys.len() * 2);
    for k in &keys {
        lines.push(format!("TYPE {}", redis_quote(k)));
        lines.push(format!("MEMORY USAGE {}", redis_quote(k)));
    }
    let replies = if lines.is_empty() {
        vec![]
    } else {
        run_redis_batch(server, db, &lines)?
    };

    let types: Vec<String> = keys
        .iter()
        .enumerate()
        .map(|(i, _)| replies.get(i * 2).map(|s| s.trim().to_string()).unwrap_or_default())
        .collect();

    // Element counts need a type-specific command.
    let len_lines: Vec<String> = keys
        .iter()
        .zip(types.iter())
        .map(|(k, t)| {
            let cmd = match t.as_str() {
                "list" => "LLEN",
                "set" => "SCARD",
                "zset" => "ZCARD",
                "hash" => "HLEN",
                "stream" => "XLEN",
                _ => "STRLEN",
            };
            format!("{} {}", cmd, redis_quote(k))
        })
        .collect();
    let len_replies = if len_lines.is_empty() {
        vec![]
    } else {
        run_redis_batch(server, db, &len_lines)?
    };

    Ok(keys
        .into_iter()
        .enumerate()
        .map(|(i, name)| DbTableInfo {
            name,
            table_type: types[i].clone(),
            engine: "redis".to_string(),
            row_count: len_replies
                .get(i)
                .and_then(|s| s.trim().trim_start_matches("(integer) ").parse().ok())
                .unwrap_or(0),
            size_bytes: replies
                .get(i * 2 + 1)
                .and_then(|s| s.trim().trim_start_matches("(integer) ").parse().ok())
                .unwrap_or(0),
            collation: String::new(),
            truncated: if truncated && i == 0 {
                Some(true)
            } else {
                None
            },
        })
        .collect())
}

fn inspect_redis_key(
    server: &DbServerProfile,
    database: &str,
    key: &str,
    limit: u32,
    offset: u64,
) -> Result<DbTablePreview, String> {
    let db = parse_redis_db(database)?;
    let key = validate_redis_key(key)?;
    let limit = limit.clamp(1, 200);
    let ktype = run_redis(server, db, &["TYPE", key])?.trim().to_string();
    if ktype == "none" {
        return Err(format!("Key '{}' does not exist.", key));
    }
    let col = |name: &str| DbColumnInfo {
        name: name.to_string(),
        col_type: ktype.clone(),
        nullable: false,
        key: String::new(),
        default_value: None,
        extra: String::new(),
    };
    let page = |items: Vec<String>, per: usize| -> Vec<Vec<String>> {
        items
            .chunks(per)
            .skip(offset as usize)
            .take(limit as usize)
            .map(|c| c.to_vec())
            .collect()
    };
    let lim_end = (offset + limit as u64 - 1).to_string();
    let off = offset.to_string();
    let count = |cmd: &str| -> u64 {
        run_redis(server, db, &[cmd, key])
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    };

    let (columns, rows, total) = match ktype.as_str() {
        "string" => {
            let v = run_redis_formatted(server, db, &["GET", key])?;
            (vec![col("value")], vec![vec![unescape_redis_quoted(&v)]], 1)
        }
        "list" => {
            let out = run_redis_formatted(server, db, &["LRANGE", key, &off, &lim_end])?;
            let rows = parse_redis_flat_array(&out)
                .into_iter()
                .enumerate()
                .map(|(i, v)| vec![(offset + i as u64).to_string(), v])
                .collect();
            (vec![col("index"), col("value")], rows, count("LLEN"))
        }
        "set" => {
            let out = run_redis_formatted(server, db, &["SMEMBERS", key])?;
            let all = parse_redis_flat_array(&out);
            let total = all.len() as u64;
            let rows = all
                .into_iter()
                .skip(offset as usize)
                .take(limit as usize)
                .map(|m| vec![m])
                .collect();
            (vec![col("member")], rows, total)
        }
        "zset" => {
            let out = run_redis_formatted(server, db, &["ZRANGE", key, &off, &lim_end, "WITHSCORES"])?;
            let rows = parse_redis_flat_array(&out)
                .chunks(2)
                .filter(|c| c.len() == 2)
                .map(|c| vec![c[0].clone(), c[1].clone()])
                .collect();
            (vec![col("member"), col("score")], rows, count("ZCARD"))
        }
        "hash" => {
            let out = run_redis_formatted(server, db, &["HGETALL", key])?;
            let all = parse_redis_flat_array(&out);
            let total = (all.len() / 2) as u64;
            (vec![col("field"), col("value")], page(all, 2), total)
        }
        "stream" => {
            let out = run_redis_formatted(
                server,
                db,
                &["XRANGE", key, "-", "+", "COUNT", &(offset + limit as u64).to_string()],
            )?;
            let rows = parse_redis_stream_entries(&out)
                .into_iter()
                .skip(offset as usize)
                .take(limit as usize)
                .map(|(id, fields)| vec![id, fields])
                .collect();
            (vec![col("id"), col("fields")], rows, count("XLEN"))
        }
        other => return Err(format!("Unsupported Redis key type '{}'.", other)),
    };

    let ttl = run_redis(server, db, &["TTL", key])
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok());
    let mut columns = columns;
    if let (Some(t), Some(first)) = (ttl, columns.first_mut()) {
        first.extra = match t {
            -1 => "no expiry".to_string(),
            t if t >= 0 => format!("TTL {}s", t),
            _ => String::new(),
        };
    }

    Ok(DbTablePreview {
        table: key.to_string(),
        columns,
        rows,
        total_rows: total,
        limit,
        offset,
    })
}

fn inspect_pg_server(server: DbServerProfile) -> Result<DbServerInspection, String> {
    let version = match run_pg_query(&server, "postgres", "SHOW server_version;") {
        Ok(v) => v.lines().next().map(|l| l.trim().to_string()),
        Err(err) => {
            return Ok(DbServerInspection {
                server,
                connected: false,
                server_version: None,
                error: Some(err),
                databases: vec![],
                users: vec![],
            });
        }
    };

    let db_sql = "SELECT d.datname, CASE WHEN has_database_privilege(d.datname, 'CONNECT') THEN pg_database_size(d.oid) ELSE 0 END, pg_encoding_to_char(d.encoding), COALESCE(d.datcollate, ''), d.datistemplate FROM pg_database d ORDER BY d.datname;";
    let db_raw = run_pg_query(&server, "postgres", db_sql).unwrap_or_default();
    let mut databases: Vec<DatabaseInfo> = db_raw
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 5 {
                return None;
            }
            let name = parts[0].trim().to_string();
            let is_system =
                PG_SYSTEM_DBS.contains(&name.as_str()) || parts[4].trim().eq_ignore_ascii_case("t");
            Some(DatabaseInfo {
                name,
                table_count: 0,
                size_bytes: parts[1].trim().parse().unwrap_or(0),
                charset: parts[2].trim().to_string(),
                collation: parts[3].trim().to_string(),
                is_system,
            })
        })
        .collect();

    // Populate table counts for up to 20 non-template databases on localhost/remote
    let count_sql = "SELECT COUNT(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r','v','m','p') AND n.nspname NOT IN ('pg_catalog','information_schema','pg_toast');";
    let mut queried = 0usize;
    for db in &mut databases {
        if db.is_system {
            continue;
        }
        if queried >= 20 {
            break;
        }
        queried += 1;
        if let Ok(cnt) = run_pg_query(&server, &db.name, count_sql) {
            db.table_count = cnt.lines().next().and_then(|l| l.trim().parse().ok()).unwrap_or(0);
        }
    }

    let grants_sql = "SELECT d.datname, r.rolname, CASE WHEN bool_or(acl.privilege_type = 'CREATE') THEN 'ALL PRIVILEGES' ELSE 'READ ONLY' END FROM pg_database d, LATERAL aclexplode(COALESCE(d.datacl, acldefault('d', d.datdba))) acl JOIN pg_roles r ON r.oid = acl.grantee WHERE NOT d.datistemplate AND acl.grantee <> 0 AND r.rolname <> 'postgres' GROUP BY d.datname, r.rolname ORDER BY d.datname, r.rolname;";
    let mut grants_map: HashMap<String, Vec<DbUserGrant>> = HashMap::new();
    if let Ok(grants_raw) = run_pg_query(&server, "postgres", grants_sql) {
        for line in grants_raw.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 3 {
                continue;
            }
            let db_name = parts[0].trim().to_string();
            let role_name = parts[1].trim().to_string();
            let privilege = parts[2].trim().to_string();
            grants_map.entry(role_name).or_default().push(DbUserGrant {
                database: db_name,
                privilege,
            });
        }
    }

    let users_sql = "SELECT rolname, rolsuper, rolcanlogin FROM pg_roles ORDER BY rolname;";
    let users_raw = run_pg_query(&server, "postgres", users_sql).unwrap_or_default();
    let users: Vec<DbUserInfo> = users_raw
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 3 {
                return None;
            }
            let username = parts[0].trim().to_string();
            if username.is_empty() {
                return None;
            }
            let is_protected =
                PG_PROTECTED_USERS.contains(&username.as_str()) || username.starts_with("pg_");
            let grants = grants_map.remove(&username).unwrap_or_default();
            Some(DbUserInfo {
                username,
                host: String::new(),
                is_protected,
                grants,
            })
        })
        .collect();

    Ok(DbServerInspection {
        server,
        connected: true,
        server_version: version,
        error: None,
        databases,
        users,
    })
}

pub fn inspect_db_server(server_id: &str) -> Result<DbServerInspection, String> {
    let server = get_server_by_id(server_id)?;
    if is_redis(&server) {
        return inspect_redis_server(server);
    }
    if let Err(err) = ensure_sql_supported(&server) {
        return Ok(DbServerInspection {
            server,
            connected: false,
            server_version: None,
            error: Some(err),
            databases: vec![],
            users: vec![],
        });
    }
    if is_postgres(&server) {
        return inspect_pg_server(server);
    }

    let version = match run_sql_query(&server, "SELECT VERSION();") {
        Ok(v) => v.lines().next().map(|l| l.trim().to_string()),
        Err(err) => {
            return Ok(DbServerInspection {
                server,
                connected: false,
                server_version: None,
                error: Some(err),
                databases: vec![],
                users: vec![],
            });
        }
    };

    let db_sql = "SELECT s.SCHEMA_NAME, COALESCE(COUNT(t.TABLE_NAME), 0), COALESCE(SUM(t.DATA_LENGTH + t.INDEX_LENGTH), 0), s.DEFAULT_CHARACTER_SET_NAME, s.DEFAULT_COLLATION_NAME FROM information_schema.SCHEMATA s LEFT JOIN information_schema.TABLES t ON s.SCHEMA_NAME = t.TABLE_SCHEMA GROUP BY s.SCHEMA_NAME, s.DEFAULT_CHARACTER_SET_NAME, s.DEFAULT_COLLATION_NAME ORDER BY s.SCHEMA_NAME;";
    let db_raw = run_sql_query(&server, db_sql).unwrap_or_default();
    let databases: Vec<DatabaseInfo> = db_raw
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 5 {
                return None;
            }
            let name = parts[0].trim().to_string();
            let is_system = SYSTEM_SCHEMAS.contains(&name.as_str());
            Some(DatabaseInfo {
                name,
                table_count: parts[1].trim().parse().unwrap_or(0),
                size_bytes: parts[2].trim().parse().unwrap_or(0),
                charset: parts[3].trim().to_string(),
                collation: parts[4].trim().to_string(),
                is_system,
            })
        })
        .collect();

    // Fetch users & per-database grants
    let grants_sql = "SELECT User, Host, Db, Select_priv, Insert_priv, Alter_priv FROM mysql.db;";
    let mut grants_map: HashMap<(String, String), Vec<DbUserGrant>> = HashMap::new();
    if let Ok(grants_raw) = run_sql_query(&server, grants_sql) {
        for line in grants_raw.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 6 {
                continue;
            }
            let key = (parts[0].trim().to_string(), parts[1].trim().to_string());
            let db_name = parts[2].trim().to_string();
            let is_full = parts[4].trim() == "Y" || parts[5].trim() == "Y";
            let privilege = if is_full {
                "ALL PRIVILEGES".to_string()
            } else {
                "READ ONLY".to_string()
            };
            grants_map.entry(key).or_default().push(DbUserGrant {
                database: db_name,
                privilege,
            });
        }
    }

    let users_sql = "SELECT User, Host FROM mysql.user ORDER BY User, Host;";
    let users_raw = run_sql_query(&server, users_sql).unwrap_or_default();
    let users: Vec<DbUserInfo> = users_raw
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 2 {
                return None;
            }
            let username = parts[0].trim().to_string();
            if username.is_empty() {
                return None;
            }
            let host = parts[1].trim().to_string();
            let is_protected = PROTECTED_USERS.contains(&username.as_str());
            let grants = grants_map
                .remove(&(username.clone(), host.clone()))
                .unwrap_or_default();
            Some(DbUserInfo {
                username,
                host,
                is_protected,
                grants,
            })
        })
        .collect();

    Ok(DbServerInspection {
        server,
        connected: true,
        server_version: version,
        error: None,
        databases,
        users,
    })
}

pub fn create_database(
    server_id: &str,
    name: &str,
    charset: Option<&str>,
    collation: Option<&str>,
) -> Result<(), String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    let clean_name = validate_identifier(name, "Database name")?;
    if is_postgres(&server) {
        let raw_enc = charset.unwrap_or("UTF8").trim();
        let enc = if raw_enc.is_empty() || raw_enc.eq_ignore_ascii_case("utf8mb4") || raw_enc.eq_ignore_ascii_case("utf8") {
            "UTF8".to_string()
        } else {
            validate_identifier(raw_enc, "Encoding")?.to_ascii_uppercase()
        };
        let sql = format!(
            "CREATE DATABASE {} ENCODING '{}';",
            quote_pg_ident(&clean_name),
            escape_pg_sql_str(&enc)
        );
        run_pg_query(&server, "postgres", &sql)?;
        return Ok(());
    }
    let cs = validate_identifier(charset.unwrap_or("utf8mb4"), "Charset")?;
    let col = validate_identifier(collation.unwrap_or("utf8mb4_unicode_ci"), "Collation")?;
    let sql = format!(
        "CREATE DATABASE `{}` CHARACTER SET {} COLLATE {};",
        clean_name, cs, col
    );
    run_sql_query(&server, &sql)?;
    Ok(())
}

pub fn drop_database(server_id: &str, name: &str) -> Result<(), String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    let clean_name = validate_identifier(name, "Database name")?;
    if is_postgres(&server) {
        if PG_PROTECTED_DBS.contains(&clean_name.as_str()) {
            return Err(format!("Refusing to drop protected database '{}'", clean_name));
        }
        let sql = format!("DROP DATABASE {};", quote_pg_ident(&clean_name));
        run_pg_query(&server, "postgres", &sql)?;
        return Ok(());
    }
    if SYSTEM_SCHEMAS.contains(&clean_name.as_str()) {
        return Err(format!("Refusing to drop system database '{}'", clean_name));
    }
    let sql = format!("DROP DATABASE `{}`;", clean_name);
    run_sql_query(&server, &sql)?;
    Ok(())
}

pub fn create_db_user(
    server_id: &str,
    username: &str,
    host: &str,
    password: &str,
) -> Result<(), String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    let clean_user = validate_identifier(username, "Username")?;
    if is_postgres(&server) {
        let sql = if password.is_empty() {
            format!("CREATE ROLE {} WITH LOGIN;\n", quote_pg_ident(&clean_user))
        } else {
            format!(
                "CREATE ROLE {} WITH LOGIN PASSWORD '{}';\n",
                quote_pg_ident(&clean_user),
                escape_pg_sql_str(password)
            )
        };
        // Pipe via stdin so the new role's password never appears in process argv
        run_pg_stdin(&server, "postgres", &sql)?;
        return Ok(());
    }
    let clean_host = validate_db_host(host)?;
    let sql = format!(
        "CREATE USER '{}'@'{}' IDENTIFIED BY '{}'; FLUSH PRIVILEGES;\n",
        escape_sql_str(&clean_user),
        escape_sql_str(&clean_host),
        escape_sql_str(password)
    );
    // Pipe via stdin so the new user's password never appears in process argv
    run_sql_stdin(&server, &sql)?;
    Ok(())
}

pub fn drop_db_user(server_id: &str, username: &str, host: &str) -> Result<(), String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    let clean_user = validate_identifier(username, "Username")?;
    if is_postgres(&server) {
        if PG_PROTECTED_USERS.contains(&clean_user.as_str()) || clean_user.starts_with("pg_") {
            return Err(format!("Refusing to drop protected role '{}'", clean_user));
        }
        let sql = format!("DROP ROLE {};", quote_pg_ident(&clean_user));
        run_pg_query(&server, "postgres", &sql)?;
        return Ok(());
    }
    let clean_host = validate_db_host(host)?;
    if PROTECTED_USERS.contains(&clean_user.as_str()) {
        return Err(format!("Refusing to drop protected user '{}'", clean_user));
    }
    let sql = format!(
        "DROP USER '{}'@'{}'; FLUSH PRIVILEGES;",
        escape_sql_str(&clean_user),
        escape_sql_str(&clean_host)
    );
    run_sql_query(&server, &sql)?;
    Ok(())
}

pub fn assign_user_to_database(
    server_id: &str,
    username: &str,
    host: &str,
    database: &str,
    read_only: bool,
) -> Result<(), String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    let clean_user = validate_identifier(username, "Username")?;
    let clean_db = validate_identifier(database, "Database name")?;
    if is_postgres(&server) {
        let u = quote_pg_ident(&clean_user);
        let d = quote_pg_ident(&clean_db);
        let sql = if read_only {
            format!(
                "GRANT CONNECT ON DATABASE {d} TO {u};\n\
                 GRANT USAGE ON SCHEMA public TO {u};\n\
                 GRANT SELECT ON ALL TABLES IN SCHEMA public TO {u};\n\
                 ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO {u};\n"
            )
        } else {
            format!(
                "GRANT ALL PRIVILEGES ON DATABASE {d} TO {u};\n\
                 GRANT ALL ON SCHEMA public TO {u};\n\
                 GRANT ALL PRIVILEGES ON ALL TABLES IN SCHEMA public TO {u};\n\
                 GRANT ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public TO {u};\n\
                 ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT ALL ON TABLES TO {u};\n\
                 ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT ALL ON SEQUENCES TO {u};\n"
            )
        };
        run_pg_stdin(&server, &clean_db, &sql)?;
        return Ok(());
    }
    let clean_host = validate_db_host(host)?;
    let privs = if read_only { "SELECT" } else { "ALL PRIVILEGES" };
    let sql = format!(
        "GRANT {} ON `{}`.* TO '{}'@'{}'; FLUSH PRIVILEGES;",
        privs,
        clean_db,
        escape_sql_str(&clean_user),
        escape_sql_str(&clean_host)
    );
    run_sql_query(&server, &sql)?;
    Ok(())
}

pub fn revoke_user_from_database(
    server_id: &str,
    username: &str,
    host: &str,
    database: &str,
) -> Result<(), String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    let clean_user = validate_identifier(username, "Username")?;
    let clean_db = validate_identifier(database, "Database name")?;
    if is_postgres(&server) {
        let u = quote_pg_ident(&clean_user);
        let d = quote_pg_ident(&clean_db);
        let sql = format!(
            "REVOKE ALL PRIVILEGES ON ALL TABLES IN SCHEMA public FROM {u};\n\
             REVOKE ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public FROM {u};\n\
             REVOKE ALL ON SCHEMA public FROM {u};\n\
             REVOKE ALL PRIVILEGES ON DATABASE {d} FROM {u};\n"
        );
        run_pg_stdin(&server, &clean_db, &sql)?;
        return Ok(());
    }
    let clean_host = validate_db_host(host)?;
    let sql = format!(
        "REVOKE ALL PRIVILEGES ON `{}`.* FROM '{}'@'{}'; FLUSH PRIVILEGES;",
        clean_db,
        escape_sql_str(&clean_user),
        escape_sql_str(&clean_host)
    );
    run_sql_query(&server, &sql)?;
    Ok(())
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

/// Strips `DEFINER=` clauses from mysqldump/mariadb-dump SQL lines so backups
/// can be imported cleanly under any local or remote database user.
pub fn strip_sql_definer_line(line: &str) -> String {
    if find_ascii_case_insensitive(line, "DEFINER=").is_none() {
        return line.to_string();
    }
    let mut s = line.to_string();

    // 1. Strip conditional comment wrapper: /*!50013 DEFINER=`user`@`host` SQL SECURITY DEFINER */
    while let Some(start) = find_ascii_case_insensitive(&s, "/*!50013 DEFINER=") {
        if let Some(end_rel) = s[start..].find("*/") {
            let end = start + end_rel + 2;
            s.replace_range(start..end, "");
        } else {
            break;
        }
    }

    // 2. Strip inline `DEFINER=`user`@`host` ` or `DEFINER='user'@'host' `
    while let Some(start) = find_ascii_case_insensitive(&s, "DEFINER=") {
        let rest = &s[start + "DEFINER=".len()..];
        let mut end_offset = 0usize;
        let bytes = rest.as_bytes();
        let mut in_quote: Option<u8> = None;
        for (i, &b) in bytes.iter().enumerate() {
            match in_quote {
                Some(q) => {
                    if b == q {
                        in_quote = None;
                    }
                    end_offset = i + 1;
                }
                None => {
                    if b == b'`' || b == b'\'' || b == b'"' {
                        in_quote = Some(b);
                        end_offset = i + 1;
                    } else if b == b' ' || b == b'\t' {
                        end_offset = i + 1;
                        break;
                    } else if b == b'\r' || b == b'\n' || b == b';' {
                        break;
                    } else if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        break;
                    } else {
                        end_offset = i + 1;
                    }
                }
            }
        }
        s.replace_range(start..start + "DEFINER=".len() + end_offset, "");
    }

    s
}

struct ProgressReader<R> {
    inner: R,
    read_bytes: u64,
    last_emitted: u64,
    total_bytes: u64,
    app: AppHandle,
    target: String,
    file_path: String,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.read_bytes += n as u64;
            if self.read_bytes.saturating_sub(self.last_emitted) >= 262_144
                || self.read_bytes >= self.total_bytes
            {
                self.last_emitted = self.read_bytes;
                let pct = self
                    .read_bytes
                    .saturating_mul(100)
                    .checked_div(self.total_bytes)
                    .map(|p| p.min(99) as u8)
                    .unwrap_or(0);
                let _ = self.app.emit(
                    "db-transfer-progress",
                    DbTransferProgressEvent {
                        op: "import".to_string(),
                        target: self.target.clone(),
                        stage: "running".to_string(),
                        bytes_processed: self.read_bytes,
                        total_bytes: self.total_bytes,
                        percent: pct,
                        file_path: Some(self.file_path.clone()),
                        message: format!("Importing into {}...", self.target),
                    },
                );
            }
        }
        Ok(n)
    }
}

fn run_dump_to_file(
    app: &AppHandle,
    server: &DbServerProfile,
    target_label: &str,
    extra_args: &[String],
    output_path: &str,
) -> Result<u64, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static EXPORT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let emit_err = |msg: &str| {
        let _ = app.emit(
            "db-transfer-progress",
            DbTransferProgressEvent {
                op: "export".to_string(),
                target: target_label.to_string(),
                stage: "error".to_string(),
                bytes_processed: 0,
                total_bytes: 0,
                percent: 0,
                file_path: Some(output_path.to_string()),
                message: msg.to_string(),
            },
        );
    };

    if let Err(e) = ensure_mysql_compatible(server) {
        emit_err(&e);
        return Err(e);
    }

    let _ = app.emit(
        "db-transfer-progress",
        DbTransferProgressEvent {
            op: "export".to_string(),
            target: target_label.to_string(),
            stage: "running".to_string(),
            bytes_processed: 0,
            total_bytes: 0,
            percent: 0,
            file_path: Some(output_path.to_string()),
            message: format!("Exporting {}...", target_label),
        },
    );

    let bin = match find_mysqldump_client() {
        Ok(b) => b,
        Err(e) => {
            emit_err(&e);
            return Err(e);
        }
    };

    let out_path = Path::new(output_path);
    let out_parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let out_name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("export.sql");
    let seq = EXPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = out_parent.join(format!(".{}.{}.{}.tmp", out_name, std::process::id(), seq));

    let tmp_file = match File::create(&tmp_path) {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("Failed creating export file {}: {}", output_path, e);
            emit_err(&msg);
            return Err(msg);
        }
    };

    let _creds_file = if !server.password.is_empty() {
        match TempMysqlDefaultsFile::create(&server.password) {
            Ok(cf) => Some(cf),
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                emit_err(&e);
                return Err(e);
            }
        }
    } else {
        None
    };

    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    apply_defaults_arg(&mut cmd, &_creds_file);
    cmd.args(build_dump_base_args(server))
        .args([
            "--single-transaction",
            "--quick",
            "--force",
            "--dump-date",
            "--routines",
            "--triggers",
            "--events",
            "--add-drop-table",
            "--add-drop-trigger",
            "--hex-blob",
            "--default-character-set=utf8mb4",
        ])
        .args(extra_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            let msg = format!("Failed running dump client: {}", e);
            emit_err(&msg);
            return Err(msg);
        }
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&tmp_path);
        let msg = "Failed capturing dump stdout".to_string();
        emit_err(&msg);
        return Err(msg);
    };
    let stderr = child.stderr.take();

    // Drain stderr concurrently on a background thread so it can never deadlock
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut se) = stderr {
            let _ = se.read_to_string(&mut buf);
        }
        buf
    });

    let use_gzip = output_path.to_ascii_lowercase().ends_with(".gz");
    let mut last_emitted: u64 = 0;

    let write_res: Result<(u64, bool), String> = {
        let mut on_bytes = |streamed_bytes: u64| {
            if streamed_bytes.saturating_sub(last_emitted) >= 262_144 {
                last_emitted = streamed_bytes;
                let _ = app.emit(
                    "db-transfer-progress",
                    DbTransferProgressEvent {
                        op: "export".to_string(),
                        target: target_label.to_string(),
                        stage: "running".to_string(),
                        bytes_processed: streamed_bytes,
                        total_bytes: 0,
                        percent: 0,
                        file_path: Some(output_path.to_string()),
                        message: format!("Exporting {}...", target_label),
                    },
                );
            }
        };
        if use_gzip {
            let mut encoder = GzEncoder::new(BufWriter::new(tmp_file), Compression::default());
            let res = stream_sanitized_export(stdout, &mut encoder, &mut on_bytes);
            match res {
                Ok(pair) => encoder
                    .finish()
                    .map(|_| pair)
                    .map_err(|e| format!("Failed finalizing gzipped dump: {}", e)),
                Err(e) => Err(e),
            }
        } else {
            let mut writer = BufWriter::new(tmp_file);
            stream_sanitized_export(stdout, &mut writer, &mut on_bytes)
        }
    };

    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for dump client: {}", e))?;
    let stderr_text = stderr_handle.join().unwrap_or_default().trim().to_string();

    let (streamed_bytes, saw_dump_completed) = match write_res {
        Ok(pair) => pair,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            emit_err(&e);
            return Err(e);
        }
    };

    let tmp_bytes = tmp_path.metadata().map(|m| m.len()).unwrap_or(0);

    if !status.success() {
        // With --force, mariadb-dump skips broken views/objects, logs them to stderr,
        // finishes the remaining databases, and writes "-- Dump completed".
        if saw_dump_completed && streamed_bytes > 0 && tmp_bytes > 0 {
            if let Err(e) = fs::rename(&tmp_path, out_path) {
                let _ = fs::remove_file(&tmp_path);
                let msg = format!("Failed finalizing export file {}: {}", output_path, e);
                emit_err(&msg);
                return Err(msg);
            }
            let warn_msg = if stderr_text.is_empty() {
                format!(
                    "Exported {} with warnings (exit status {}).",
                    target_label, status
                )
            } else {
                stderr_text
            };
            let _ = app.emit(
                "db-transfer-progress",
                DbTransferProgressEvent {
                    op: "export".to_string(),
                    target: target_label.to_string(),
                    stage: "warning".to_string(),
                    bytes_processed: tmp_bytes,
                    total_bytes: tmp_bytes,
                    percent: 100,
                    file_path: Some(output_path.to_string()),
                    message: warn_msg,
                },
            );
            return Ok(tmp_bytes);
        }

        let _ = fs::remove_file(&tmp_path);
        let msg = if stderr_text.is_empty() {
            format!("Export failed with status {}", status)
        } else {
            stderr_text
        };
        emit_err(&msg);
        return Err(msg);
    }

    if let Err(e) = fs::rename(&tmp_path, out_path) {
        let _ = fs::remove_file(&tmp_path);
        let msg = format!("Failed finalizing export file {}: {}", output_path, e);
        emit_err(&msg);
        return Err(msg);
    }

    let bytes = out_path.metadata().map(|m| m.len()).unwrap_or(tmp_bytes);

    let _ = app.emit(
        "db-transfer-progress",
        DbTransferProgressEvent {
            op: "export".to_string(),
            target: target_label.to_string(),
            stage: "done".to_string(),
            bytes_processed: bytes,
            total_bytes: bytes,
            percent: 100,
            file_path: Some(output_path.to_string()),
            message: format!("Exported {} successfully.", target_label),
        },
    );

    Ok(bytes)
}

fn stream_sanitized_export<R: Read, W: Write>(
    reader: R,
    writer: &mut W,
    mut on_bytes: impl FnMut(u64),
) -> Result<(u64, bool), String> {
    let mut buf_reader = BufReader::with_capacity(256 * 1024, reader);
    let mut raw_line = Vec::with_capacity(8192);
    let mut lex_state = SqlLexState::Normal;
    let mut streamed_bytes: u64 = 0;
    let mut saw_dump_completed = false;

    loop {
        raw_line.clear();
        let n = buf_reader
            .read_until(b'\n', &mut raw_line)
            .map_err(|e| format!("Failed reading dump stream: {}", e))?;
        if n == 0 {
            break;
        }
        if lex_state == SqlLexState::Normal {
            if let Ok(text) = std::str::from_utf8(&raw_line) {
                let trimmed = text.trim_start_matches('\u{feff}').trim_start();
                if trimmed.starts_with("-- Dump completed") {
                    saw_dump_completed = true;
                }
                let is_ddl_definer = starts_with_sql_keyword(trimmed, "CREATE")
                    || starts_with_sql_keyword(trimmed, "ALTER")
                    || trimmed.starts_with("/*!")
                    || starts_with_ignore_ascii_case(trimmed, "DEFINER=");
                if is_ddl_definer && find_ascii_case_insensitive(text, "DEFINER=").is_some() {
                    let cleaned = strip_sql_definer_line(text);
                    advance_sql_lex_state_and_check_end(cleaned.as_bytes(), &mut lex_state, false);
                    writer
                        .write_all(cleaned.as_bytes())
                        .map_err(|e| format!("Failed writing SQL dump: {}", e))?;
                    streamed_bytes += cleaned.len() as u64;
                    on_bytes(streamed_bytes);
                    continue;
                }
            }
        }
        advance_sql_lex_state_and_check_end(&raw_line, &mut lex_state, false);
        writer
            .write_all(&raw_line)
            .map_err(|e| format!("Failed writing SQL dump: {}", e))?;
        streamed_bytes += raw_line.len() as u64;
        on_bytes(streamed_bytes);
    }
    writer
        .flush()
        .map_err(|e| format!("Failed flushing SQL dump: {}", e))?;
    Ok((streamed_bytes, saw_dump_completed))
}

/// Sanitizes a single SQL line during import so MySQL 8, RDS, and MariaDB dumps
/// import cleanly into local MariaDB without collation, GTID, sandbox, or DEFINER errors.
fn sanitize_sql_import_line(line: &str) -> Option<String> {
    let trimmed = line.trim_start_matches('\u{feff}').trim_start();
    // Skip MariaDB dump sandbox pragma (fails when piped to mismatched clients)
    if trimmed.starts_with("/*!999999\\-") || trimmed.starts_with("/*!999999-") {
        return None;
    }
    // Never mutate row payload lines (`INSERT ...`, `REPLACE ...`, or multi-line value rows)
    // so user data containing DEFINER= or _0900_ is preserved verbatim without corrupting quotes.
    if starts_with_sql_keyword(trimmed, "INSERT")
        || starts_with_sql_keyword(trimmed, "REPLACE")
        || trimmed.starts_with('(')
        || trimmed.starts_with(',')
    {
        return Some(line.to_string());
    }
    // Skip RDS / MySQL 8 GTID & binlog directives unsupported on local MariaDB
    if starts_with_ignore_ascii_case(trimmed, "SET @@GLOBAL.GTID_PURGED")
        || starts_with_ignore_ascii_case(trimmed, "SET @@SESSION.SQL_LOG_BIN")
    {
        return None;
    }

    let is_ddl_or_cond = starts_with_sql_keyword(trimmed, "CREATE")
        || starts_with_sql_keyword(trimmed, "ALTER")
        || trimmed.starts_with("/*!")
        || starts_with_ignore_ascii_case(trimmed, "DEFINER=");
    let mut out = if is_ddl_or_cond && find_ascii_case_insensitive(line, "DEFINER=").is_some() {
        strip_sql_definer_line(line)
    } else {
        line.to_string()
    };

    // Rewrite MySQL 8.0 0900 collations to MariaDB-compatible equivalents
    if out.contains("_0900_") {
        out = out
            .replace("utf8mb4_0900_ai_ci", "utf8mb4_unicode_ci")
            .replace("utf8mb4_0900_as_ci", "utf8mb4_unicode_ci")
            .replace("utf8mb4_0900_as_cs", "utf8mb4_bin")
            .replace("utf8mb4_0900_bin", "utf8mb4_bin")
            .replace("utf8mb3_0900_ai_ci", "utf8mb3_unicode_ci");
    }

    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqlLexState {
    Normal,
    SingleQuote,
    DoubleQuote,
    Backtick,
    BlockComment,
}

fn trim_ascii_bom_and_ws_start(mut bytes: &[u8]) -> &[u8] {
    loop {
        if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
            bytes = rest;
        } else if bytes.first().is_some_and(|b| b.is_ascii_whitespace()) {
            bytes = &bytes[1..];
        } else {
            return bytes;
        }
    }
}

/// Advances `state` across a single SQL line and returns `true` when the line completes a
/// top-level SQL statement outside string literals, identifiers, and comments.
fn advance_sql_lex_state_and_check_end(
    bytes: &[u8],
    state: &mut SqlLexState,
    in_cond: bool,
) -> bool {
    let mut i = 0;
    let mut last_non_ws: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        match *state {
            SqlLexState::Normal => match b {
                b'\'' => {
                    *state = SqlLexState::SingleQuote;
                    last_non_ws = Some(i);
                    i += 1;
                }
                b'"' => {
                    *state = SqlLexState::DoubleQuote;
                    last_non_ws = Some(i);
                    i += 1;
                }
                b'`' => {
                    *state = SqlLexState::Backtick;
                    last_non_ws = Some(i);
                    i += 1;
                }
                b'#' => break,
                b'-' if bytes.get(i + 1) == Some(&b'-')
                    && bytes.get(i + 2).is_none_or(|c| c.is_ascii_whitespace()) =>
                {
                    break;
                }
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    if bytes.get(i + 2) == Some(&b'!') {
                        // MySQL conditional comments (`/*!...`) execute SQL tokens inside.
                        last_non_ws = Some(i + 2);
                        i += 3;
                    } else {
                        *state = SqlLexState::BlockComment;
                        i += 2;
                    }
                }
                _ => {
                    if !b.is_ascii_whitespace() {
                        last_non_ws = Some(i);
                    }
                    i += 1;
                }
            },
            SqlLexState::SingleQuote | SqlLexState::DoubleQuote => {
                let quote = if *state == SqlLexState::SingleQuote {
                    b'\''
                } else {
                    b'"'
                };
                if b == b'\\' {
                    last_non_ws = Some((i + 1).min(bytes.len() - 1));
                    i += 2;
                } else {
                    last_non_ws = Some(i);
                    if b == quote {
                        *state = SqlLexState::Normal;
                    }
                    i += 1;
                }
            }
            SqlLexState::Backtick => {
                last_non_ws = Some(i);
                if b == b'`' {
                    *state = SqlLexState::Normal;
                }
                i += 1;
            }
            SqlLexState::BlockComment => {
                if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    *state = SqlLexState::Normal;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        }
    }

    if *state != SqlLexState::Normal {
        return false;
    }
    let Some(idx) = last_non_ws else {
        return false;
    };
    if bytes[idx] == b';' {
        return true;
    }
    // Single- or multi-line conditional directives sometimes place `;` right before `*/` (e.g. `/*!40000 DROP DATABASE foo; */`).
    if idx >= 1
        && bytes[idx] == b'/'
        && bytes[idx - 1] == b'*'
        && (in_cond || trim_ascii_bom_and_ws_start(bytes).starts_with(b"/*!"))
    {
        return bytes[..idx - 1]
            .iter()
            .rev()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|b| *b == b';');
    }
    false
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

fn starts_with_sql_keyword(s: &str, kw: &str) -> bool {
    starts_with_ignore_ascii_case(s, kw)
        && s[kw.len()..]
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_whitespace() || b == b'/')
}

fn strip_mysql_conditional_prefix(s: &str) -> &str {
    let Some(rest) = s.strip_prefix("/*!") else {
        return s;
    };
    let digits_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    rest[digits_end..].trim_start()
}

fn starts_with_two_keywords(s: &str, first: &str, second: &str) -> bool {
    if !starts_with_ignore_ascii_case(s, first) {
        return false;
    }
    let after_first = &s[first.len()..];
    let rest = after_first.trim_start();
    if rest.len() == after_first.len() || !starts_with_ignore_ascii_case(rest, second) {
        return false;
    }
    rest[second.len()..]
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_whitespace() || b == b'`' || b == b'/')
}

fn is_sql_db_ddl_statement(trimmed: &str) -> bool {
    let inner = strip_mysql_conditional_prefix(trimmed);
    starts_with_two_keywords(inner, "CREATE", "DATABASE")
        || starts_with_two_keywords(inner, "CREATE", "SCHEMA")
        || starts_with_two_keywords(inner, "ALTER", "DATABASE")
        || starts_with_two_keywords(inner, "ALTER", "SCHEMA")
        || starts_with_two_keywords(inner, "DROP", "DATABASE")
        || starts_with_two_keywords(inner, "DROP", "SCHEMA")
}

fn is_sql_use_statement(trimmed: &str) -> bool {
    let inner = strip_mysql_conditional_prefix(trimmed);
    let is_cond = inner.len() < trimmed.len();
    if !starts_with_ignore_ascii_case(inner, "USE") {
        return false;
    }
    let after_use = &inner[3..];
    let Some(first_byte) = after_use.bytes().next() else {
        return false;
    };
    if !first_byte.is_ascii_whitespace() && first_byte != b'`' {
        return false;
    }
    let rest = after_use.trim_start();
    let after_ident = if let Some(mut quoted) = rest.strip_prefix('`') {
        let mut saw_char = false;
        loop {
            let Some(pos) = quoted.find('`') else {
                return false;
            };
            if pos > 0 {
                saw_char = true;
            }
            let after_tick = &quoted[pos + 1..];
            if let Some(next_quoted) = after_tick.strip_prefix('`') {
                saw_char = true;
                quoted = next_quoted;
            } else {
                if !saw_char {
                    return false;
                }
                break after_tick;
            }
        }
    } else {
        let ident_len = rest
            .char_indices()
            .take_while(|(_, c)| c.is_alphanumeric() || *c == '_' || *c == '$')
            .last()
            .map_or(0, |(idx, c)| idx + c.len_utf8());
        if ident_len == 0 {
            return false;
        }
        &rest[ident_len..]
    };

    let mut tail = after_ident.trim_start();
    if let Some(after_semi) = tail.strip_prefix(';') {
        tail = after_semi.trim_start();
    }
    tail.is_empty()
        || tail.starts_with("--")
        || tail.starts_with('#')
        || tail.starts_with("/*")
        || (is_cond && tail.starts_with("*/"))
}

fn is_dangerous_mysql_client_command(trimmed: &str) -> bool {
    trimmed.starts_with(r"\!")
        || trimmed.starts_with(r"\.")
        || starts_with_sql_keyword(trimmed, "system")
        || starts_with_sql_keyword(trimmed, "source")
}

fn stream_sanitized_sql<R: Read, W: Write>(
    reader: R,
    writer: &mut W,
    strip_db_switch: bool,
) -> std::io::Result<()> {
    // Session-scoped settings for faster, order-independent imports; automatically reset
    // when the `mariadb` CLI session closes at EOF (no trailing footer needed, avoiding
    // syntax errors if a dump leaves a custom DELIMITER active or omits a final semicolon).
    writer.write_all(
        b"SET FOREIGN_KEY_CHECKS=0;\nSET UNIQUE_CHECKS=0;\nSET SQL_MODE='NO_AUTO_VALUE_ON_ZERO';\n",
    )?;
    let mut buf_reader = BufReader::with_capacity(256 * 1024, reader);
    let mut raw_line = Vec::with_capacity(8192);
    let mut is_first_line = true;
    let mut in_skipped_stmt = false;
    let mut in_skipped_cond = false;
    let mut lex_state = SqlLexState::Normal;
    loop {
        raw_line.clear();
        let n = buf_reader.read_until(b'\n', &mut raw_line)?;
        if n == 0 {
            break;
        }
        if is_first_line {
            is_first_line = false;
            if raw_line.starts_with(&[0xEF, 0xBB, 0xBF]) {
                raw_line.drain(..3);
            }
        }
        if in_skipped_stmt {
            if advance_sql_lex_state_and_check_end(&raw_line, &mut lex_state, in_skipped_cond) {
                in_skipped_stmt = false;
                in_skipped_cond = false;
            }
            continue;
        }
        // Only inspect/sanitize lines starting outside quoted literals or block comments;
        // multi-line string payloads and binary BLOB INSERT lines pass through verbatim.
        if lex_state == SqlLexState::Normal {
            if let Ok(text) = std::str::from_utf8(&raw_line) {
                let trimmed = text.trim_start_matches('\u{feff}').trim_start();
                if is_dangerous_mysql_client_command(trimmed) {
                    continue;
                }
                if strip_db_switch {
                    if is_sql_use_statement(trimmed) {
                        // `USE` is always a single-line directive; leave `lex_state` Normal
                        // and never enter `in_skipped_stmt` even if `;` was omitted.
                        continue;
                    }
                    if is_sql_db_ddl_statement(trimmed) {
                        let is_cond = trimmed.starts_with("/*!");
                        if !advance_sql_lex_state_and_check_end(&raw_line, &mut lex_state, is_cond) {
                            in_skipped_stmt = true;
                            in_skipped_cond = is_cond;
                        }
                        continue;
                    }
                }
                if text.contains("999999")
                    || find_ascii_case_insensitive(text, "GTID_PURGED").is_some()
                    || find_ascii_case_insensitive(text, "SQL_LOG_BIN").is_some()
                    || find_ascii_case_insensitive(text, "DEFINER=").is_some()
                    || text.contains("_0900_")
                {
                    if let Some(cleaned) = sanitize_sql_import_line(text) {
                        advance_sql_lex_state_and_check_end(cleaned.as_bytes(), &mut lex_state, false);
                        writer.write_all(cleaned.as_bytes())?;
                    } else if starts_with_ignore_ascii_case(trimmed, "SET @@GLOBAL.GTID_PURGED")
                        || starts_with_ignore_ascii_case(trimmed, "SET @@SESSION.SQL_LOG_BIN")
                    {
                        let is_cond = trimmed.starts_with("/*!");
                        if !advance_sql_lex_state_and_check_end(&raw_line, &mut lex_state, is_cond) {
                            in_skipped_stmt = true;
                            in_skipped_cond = is_cond;
                        }
                    }
                    continue;
                }
            }
        }
        advance_sql_lex_state_and_check_end(&raw_line, &mut lex_state, false);
        writer.write_all(&raw_line)?;
    }
    writer.flush()
}

fn supports_sandbox_flag(bin: &Path) -> bool {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(&supported) = guard.get(bin) {
            return supported;
        }
    }
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let supported = cmd
        .arg("--help")
        .output()
        .map(|o| {
            let stdout = String::from_utf8_lossy(&o.stdout);
            let stderr = String::from_utf8_lossy(&o.stderr);
            stdout.contains("--sandbox") || stderr.contains("--sandbox")
        })
        .unwrap_or(false);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(bin.to_path_buf(), supported);
    }
    supported
}

/// Extracts actionable SQL error lines from `mariadb` / `mysql` stderr, ignoring
/// case-insensitive `WARNING:` lines and multi-line echoed SQL statements (`--------------`).
fn extract_sql_import_errors(stderr_text: &str) -> Vec<String> {
    let non_warning: Vec<&str> = stderr_text
        .lines()
        .map(str::trim)
        .filter(|t| {
            let lower = t.to_ascii_lowercase();
            !t.is_empty()
                && !lower.starts_with("warning:")
                && !lower.contains(": [warning]")
                && !lower.contains("deprecated program name")
                && !t.contains("Using a password on the command line")
                && !t.chars().all(|c| c == '-')
        })
        .collect();

    // MariaDB echoes the entire failing multi-line SQL statement wrapped in `--------------`
    // before printing `ERROR NNNN (...) at line X: ...`. Prefer those actual error lines.
    let explicit_errors: Vec<String> = non_warning
        .iter()
        .filter(|t| {
            t.starts_with("ERROR ")
                || t.contains("unknown variable")
                || t.contains("unknown option")
                || t.contains("Access denied")
                || t.contains("Can't connect")
        })
        .map(|s| (*s).to_string())
        .collect();

    if !explicit_errors.is_empty() {
        return explicit_errors;
    }

    non_warning.into_iter().map(|s| s.to_string()).collect()
}

fn run_import_from_file(
    app: &AppHandle,
    server: &DbServerProfile,
    target_label: &str,
    target_db: Option<&str>,
    input_path: &str,
) -> Result<(), String> {
    let emit_err = |msg: &str| {
        let _ = app.emit(
            "db-transfer-progress",
            DbTransferProgressEvent {
                op: "import".to_string(),
                target: target_label.to_string(),
                stage: "error".to_string(),
                bytes_processed: 0,
                total_bytes: 0,
                percent: 0,
                file_path: Some(input_path.to_string()),
                message: msg.to_string(),
            },
        );
    };

    if let Err(e) = ensure_mysql_compatible(server) {
        emit_err(&e);
        return Err(e);
    }

    let total_bytes = Path::new(input_path)
        .metadata()
        .map(|m| m.len())
        .unwrap_or(0);

    let _ = app.emit(
        "db-transfer-progress",
        DbTransferProgressEvent {
            op: "import".to_string(),
            target: target_label.to_string(),
            stage: "running".to_string(),
            bytes_processed: 0,
            total_bytes,
            percent: 0,
            file_path: Some(input_path.to_string()),
            message: format!("Importing into {}...", target_label),
        },
    );

    let bin = match find_mysql_client() {
        Ok(b) => b,
        Err(e) => {
            emit_err(&e);
            return Err(e);
        }
    };

    // Best-effort: raise server-side max_allowed_packet to 512M so large extended INSERTs
    // in multi-dozen-MB dumps don't fail with ERROR 1153 / ERROR 2006 (ignored if non-SUPER user).
    let _ = run_sql_query(server, "SET GLOBAL max_allowed_packet = 536870912;");

    let mut in_file = match File::open(input_path) {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("Failed opening SQL file {}: {}", input_path, e);
            emit_err(&msg);
            return Err(msg);
        }
    };
    let mut magic = [0u8; 2];
    let is_gzip = in_file.read_exact(&mut magic).is_ok() && magic == [0x1f, 0x8b];
    if let Err(e) = in_file.seek(SeekFrom::Start(0)) {
        let msg = format!("Failed rewinding SQL file {}: {}", input_path, e);
        emit_err(&msg);
        return Err(msg);
    }

    let _creds_file = if !server.password.is_empty() {
        match TempMysqlDefaultsFile::create(&server.password) {
            Ok(cf) => Some(cf),
            Err(e) => {
                emit_err(&e);
                return Err(e);
            }
        }
    } else {
        None
    };

    let mut cmd = Command::new(&bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    apply_defaults_arg(&mut cmd, &_creds_file);
    cmd.args(build_base_args(server))
        .arg("--default-character-set=utf8mb4")
        .arg("--max-allowed-packet=512M")
        .arg("--force");
    if supports_sandbox_flag(&bin) {
        cmd.arg("--sandbox");
    }
    if let Some(db) = target_db {
        cmd.arg("--").arg(db);
    }

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("Failed running SQL import: {}", e);
            emit_err(&msg);
            return Err(msg);
        }
    };

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Failed opening SQL client stdin".to_string())?;
    let stderr = child.stderr.take();

    let stderr_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut se) = stderr {
            let _ = se.read_to_string(&mut buf);
        }
        buf
    });

    let progress_reader = ProgressReader {
        inner: BufReader::new(in_file),
        read_bytes: 0,
        last_emitted: 0,
        total_bytes,
        app: app.clone(),
        target: target_label.to_string(),
        file_path: input_path.to_string(),
    };

    let strip_db_switch = target_db.is_some();
    let mut buf_stdin = BufWriter::with_capacity(256 * 1024, stdin);
    let copy_res = if is_gzip {
        let decoder = MultiGzDecoder::new(progress_reader);
        stream_sanitized_sql(decoder, &mut buf_stdin, strip_db_switch)
    } else {
        stream_sanitized_sql(progress_reader, &mut buf_stdin, strip_db_switch)
    };
    drop(buf_stdin);

    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for SQL import: {}", e))?;
    let stderr_text = stderr_handle.join().unwrap_or_default().trim().to_string();

    let real_errors = extract_sql_import_errors(&stderr_text);

    // Note: `mariadb --force` often exits with status 0 even when statements fail!
    // Always inspect stderr so partial imports are NEVER silently reported as "success".
    if !status.success() || !real_errors.is_empty() {
        // Any SQL error means the import is incomplete: report it as a failure so the UI never
        // shows "success" for a partial import (`--force` already applied the remaining statements).
        let preview: Vec<&str> = real_errors.iter().take(5).map(String::as_str).collect();
        let msg = if preview.is_empty() {
            format!("Import failed with status {}", status)
        } else if real_errors.len() > 5 {
            format!(
                "{}\n...and {} more error(s)",
                preview.join("\n"),
                real_errors.len() - 5
            )
        } else {
            preview.join("\n")
        };
        let msg = if copy_res.is_ok() && !real_errors.is_empty() {
            format!(
                "Import finished with {} error(s); the database may be incomplete:\n{}",
                real_errors.len(),
                msg
            )
        } else {
            msg
        };
        emit_err(&msg);
        return Err(msg);
    }
    if let Err(e) = copy_res {
        let msg = format!("Failed streaming SQL backup: {}", e);
        emit_err(&msg);
        return Err(msg);
    }

    let _ = app.emit(
        "db-transfer-progress",
        DbTransferProgressEvent {
            op: "import".to_string(),
            target: target_label.to_string(),
            stage: "done".to_string(),
            bytes_processed: total_bytes,
            total_bytes,
            percent: 100,
            file_path: Some(input_path.to_string()),
            message: format!("Imported into {} successfully.", target_label),
        },
    );

    Ok(())
}

fn extract_pg_import_errors(stderr_text: &str) -> Vec<String> {
    stderr_text
        .lines()
        .map(str::trim)
        .filter(|t| {
            !t.is_empty()
                && (t.starts_with("ERROR:")
                    || t.starts_with("FATAL:")
                    || t.contains(": ERROR:")
                    || t.contains(": FATAL:")
                    || t.starts_with("psql: error:"))
        })
        .map(|s| s.to_string())
        .collect()
}

fn run_pg_dump_cmd_to_file(
    app: &AppHandle,
    server: &DbServerProfile,
    target_label: &str,
    bin_res: Result<PathBuf, String>,
    extra_args: &[String],
    output_path: &str,
) -> Result<u64, String> {
    let emit_err = |msg: &str| {
        let _ = app.emit(
            "db-transfer-progress",
            DbTransferProgressEvent {
                op: "export".to_string(),
                target: target_label.to_string(),
                stage: "error".to_string(),
                bytes_processed: 0,
                total_bytes: 0,
                percent: 0,
                file_path: Some(output_path.to_string()),
                message: msg.to_string(),
            },
        );
    };

    let _ = app.emit(
        "db-transfer-progress",
        DbTransferProgressEvent {
            op: "export".to_string(),
            target: target_label.to_string(),
            stage: "running".to_string(),
            bytes_processed: 0,
            total_bytes: 0,
            percent: 0,
            file_path: Some(output_path.to_string()),
            message: format!("Exporting {}...", target_label),
        },
    );

    let bin = match bin_res {
        Ok(b) => b,
        Err(e) => {
            emit_err(&e);
            return Err(e);
        }
    };
    let out_file = match File::create(output_path) {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("Failed creating export file {}: {}", output_path, e);
            emit_err(&msg);
            return Err(msg);
        }
    };

    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    apply_pg_env(&mut cmd, server);
    cmd.arg(format!("--host={}", server.host))
        .arg(format!("--port={}", server.port))
        .arg(format!("--username={}", server.username));
    if server.password.is_empty() {
        cmd.arg("--no-password");
    }
    cmd.args(extra_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("Failed running PostgreSQL dump client: {}", e);
            emit_err(&msg);
            return Err(msg);
        }
    };

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed capturing dump stdout".to_string())?;
    let stderr = child.stderr.take();

    let stderr_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut se) = stderr {
            let _ = se.read_to_string(&mut buf);
        }
        buf
    });

    let use_gzip = output_path.to_ascii_lowercase().ends_with(".gz");
    let mut streamed_bytes: u64 = 0;
    let mut last_emitted: u64 = 0;

    let write_res: Result<(), String> = (|| {
        let mut reader = BufReader::with_capacity(256 * 1024, stdout);
        let mut buf = [0u8; 64 * 1024];
        if use_gzip {
            let mut encoder = GzEncoder::new(BufWriter::new(out_file), Compression::default());
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|e| format!("Failed reading dump stream: {}", e))?;
                if n == 0 {
                    break;
                }
                encoder
                    .write_all(&buf[..n])
                    .map_err(|e| format!("Failed writing gzipped dump: {}", e))?;
                streamed_bytes += n as u64;
                if streamed_bytes.saturating_sub(last_emitted) >= 262_144 {
                    last_emitted = streamed_bytes;
                    let _ = app.emit(
                        "db-transfer-progress",
                        DbTransferProgressEvent {
                            op: "export".to_string(),
                            target: target_label.to_string(),
                            stage: "running".to_string(),
                            bytes_processed: streamed_bytes,
                            total_bytes: 0,
                            percent: 0,
                            file_path: Some(output_path.to_string()),
                            message: format!("Exporting {}...", target_label),
                        },
                    );
                }
            }
            encoder
                .finish()
                .map_err(|e| format!("Failed finalizing gzipped dump: {}", e))?;
        } else {
            let mut writer = BufWriter::new(out_file);
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|e| format!("Failed reading dump stream: {}", e))?;
                if n == 0 {
                    break;
                }
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| format!("Failed writing SQL dump: {}", e))?;
                streamed_bytes += n as u64;
                if streamed_bytes.saturating_sub(last_emitted) >= 262_144 {
                    last_emitted = streamed_bytes;
                    let _ = app.emit(
                        "db-transfer-progress",
                        DbTransferProgressEvent {
                            op: "export".to_string(),
                            target: target_label.to_string(),
                            stage: "running".to_string(),
                            bytes_processed: streamed_bytes,
                            total_bytes: 0,
                            percent: 0,
                            file_path: Some(output_path.to_string()),
                            message: format!("Exporting {}...", target_label),
                        },
                    );
                }
            }
            writer
                .flush()
                .map_err(|e| format!("Failed flushing SQL dump: {}", e))?;
        }
        Ok(())
    })();

    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for PostgreSQL dump client: {}", e))?;
    let stderr_text = stderr_handle.join().unwrap_or_default().trim().to_string();

    if let Err(e) = write_res {
        let _ = fs::remove_file(output_path);
        emit_err(&e);
        return Err(e);
    }

    if !status.success() {
        let _ = fs::remove_file(output_path);
        let msg = if stderr_text.is_empty() {
            format!("Export failed with status {}", status)
        } else {
            stderr_text
        };
        emit_err(&msg);
        return Err(msg);
    }

    let bytes = Path::new(output_path)
        .metadata()
        .map(|m| m.len())
        .unwrap_or(0);

    let _ = app.emit(
        "db-transfer-progress",
        DbTransferProgressEvent {
            op: "export".to_string(),
            target: target_label.to_string(),
            stage: "done".to_string(),
            bytes_processed: bytes,
            total_bytes: bytes,
            percent: 100,
            file_path: Some(output_path.to_string()),
            message: format!("Exported {} successfully.", target_label),
        },
    );

    Ok(bytes)
}

fn run_pg_import_from_file(
    app: &AppHandle,
    server: &DbServerProfile,
    target_label: &str,
    target_db: &str,
    input_path: &str,
) -> Result<(), String> {
    let emit_err = |msg: &str| {
        let _ = app.emit(
            "db-transfer-progress",
            DbTransferProgressEvent {
                op: "import".to_string(),
                target: target_label.to_string(),
                stage: "error".to_string(),
                bytes_processed: 0,
                total_bytes: 0,
                percent: 0,
                file_path: Some(input_path.to_string()),
                message: msg.to_string(),
            },
        );
    };

    let total_bytes = Path::new(input_path)
        .metadata()
        .map(|m| m.len())
        .unwrap_or(0);

    let _ = app.emit(
        "db-transfer-progress",
        DbTransferProgressEvent {
            op: "import".to_string(),
            target: target_label.to_string(),
            stage: "running".to_string(),
            bytes_processed: 0,
            total_bytes,
            percent: 0,
            file_path: Some(input_path.to_string()),
            message: format!("Importing into {}...", target_label),
        },
    );

    let bin = match find_psql_client() {
        Ok(b) => b,
        Err(e) => {
            emit_err(&e);
            return Err(e);
        }
    };

    let mut in_file = match File::open(input_path) {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("Failed opening SQL file {}: {}", input_path, e);
            emit_err(&msg);
            return Err(msg);
        }
    };
    let mut magic = [0u8; 2];
    let is_gzip = in_file.read_exact(&mut magic).is_ok() && magic == [0x1f, 0x8b];
    if let Err(e) = in_file.seek(SeekFrom::Start(0)) {
        let msg = format!("Failed rewinding SQL file {}: {}", input_path, e);
        emit_err(&msg);
        return Err(msg);
    }

    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    apply_pg_env(&mut cmd, server);
    cmd.arg("--no-psqlrc")
        .args(build_pg_conn_args(server, target_db))
        .args(["--set=ON_ERROR_STOP=0", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("Failed running psql import: {}", e);
            emit_err(&msg);
            return Err(msg);
        }
    };

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Failed opening psql stdin".to_string())?;
    let stderr = child.stderr.take();

    let stderr_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut se) = stderr {
            let _ = se.read_to_string(&mut buf);
        }
        buf
    });

    let progress_reader = ProgressReader {
        inner: BufReader::new(in_file),
        read_bytes: 0,
        last_emitted: 0,
        total_bytes,
        app: app.clone(),
        target: target_label.to_string(),
        file_path: input_path.to_string(),
    };

    let mut buf_stdin = BufWriter::with_capacity(256 * 1024, stdin);
    let copy_res = if is_gzip {
        let mut decoder = MultiGzDecoder::new(progress_reader);
        std::io::copy(&mut decoder, &mut buf_stdin)
    } else {
        let mut reader = progress_reader;
        std::io::copy(&mut reader, &mut buf_stdin)
    };
    let _ = buf_stdin.flush();
    drop(buf_stdin);

    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for psql import: {}", e))?;
    let stderr_text = stderr_handle.join().unwrap_or_default().trim().to_string();
    let real_errors = extract_pg_import_errors(&stderr_text);

    if !status.success() || !real_errors.is_empty() {
        let is_fatal = copy_res.is_err()
            || real_errors.iter().any(|l| {
                l.contains("FATAL:")
                    || l.starts_with("psql: error:")
                    || l.contains("connection refused")
                    || l.contains("authentication failed")
            });
        if is_fatal || (!status.success() && real_errors.is_empty()) {
            let preview: Vec<&str> = real_errors.iter().take(5).map(String::as_str).collect();
            let msg = if preview.is_empty() {
                format!("Import failed with status {}", status)
            } else if real_errors.len() > 5 {
                format!(
                    "{}\n...and {} more error(s)",
                    preview.join("\n"),
                    real_errors.len() - 5
                )
            } else {
                preview.join("\n")
            };
            emit_err(&msg);
            return Err(msg);
        }

        let first_warn = real_errors
            .first()
            .map(String::as_str)
            .unwrap_or("Some statements failed.");
        let _ = app.emit(
            "db-transfer-progress",
            DbTransferProgressEvent {
                op: "import".to_string(),
                target: target_label.to_string(),
                stage: "warning".to_string(),
                bytes_processed: total_bytes,
                total_bytes,
                percent: 100,
                file_path: Some(input_path.to_string()),
                message: format!(
                    "Imported into {} with {} error(s) skipped: {}",
                    target_label,
                    real_errors.len(),
                    first_warn
                ),
            },
        );
        return Ok(());
    }
    if let Err(e) = copy_res {
        let msg = format!("Failed streaming SQL backup: {}", e);
        emit_err(&msg);
        return Err(msg);
    }

    let _ = app.emit(
        "db-transfer-progress",
        DbTransferProgressEvent {
            op: "import".to_string(),
            target: target_label.to_string(),
            stage: "done".to_string(),
            bytes_processed: total_bytes,
            total_bytes,
            percent: 100,
            file_path: Some(input_path.to_string()),
            message: format!("Imported into {} successfully.", target_label),
        },
    );

    Ok(())
}

pub fn export_database(
    app: &AppHandle,
    server_id: &str,
    database: &str,
    output_path: &str,
) -> Result<u64, String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    let clean_db = validate_identifier(database, "Database name")?;
    if is_postgres(&server) {
        let args = vec![
            "--no-owner".to_string(),
            "--no-privileges".to_string(),
            "--clean".to_string(),
            "--if-exists".to_string(),
            format!("--dbname={}", clean_db),
        ];
        return run_pg_dump_cmd_to_file(
            app,
            &server,
            &clean_db,
            find_pg_dump_client(),
            &args,
            output_path,
        );
    }
    let args = vec!["--".to_string(), clean_db.clone()];
    run_dump_to_file(app, &server, &clean_db, &args, output_path)
}

pub fn import_database(
    app: &AppHandle,
    server_id: &str,
    database: &str,
    input_path: &str,
) -> Result<(), String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    let clean_db = validate_identifier(database, "Database name")?;
    if is_postgres(&server) {
        return run_pg_import_from_file(app, &server, &clean_db, &clean_db, input_path);
    }
    run_import_from_file(app, &server, &clean_db, Some(&clean_db), input_path)
}

pub fn export_server(
    app: &AppHandle,
    server_id: &str,
    output_path: &str,
) -> Result<(u64, usize), String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    if is_postgres(&server) {
        let dbs_raw = run_pg_query(
            &server,
            "postgres",
            "SELECT datname FROM pg_database WHERE NOT datistemplate ORDER BY datname;",
        )?;
        let count = dbs_raw.lines().filter(|l| !l.trim().is_empty()).count();
        if count == 0 {
            return Err("No user databases found on this server to export.".to_string());
        }
        let args = vec!["--clean".to_string(), "--if-exists".to_string()];
        let bytes = run_pg_dump_cmd_to_file(
            app,
            &server,
            &server.name,
            find_pg_dumpall_client(),
            &args,
            output_path,
        )?;
        return Ok((bytes, count));
    }
    let schemas_raw = run_sql_query(
        &server,
        "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA ORDER BY SCHEMA_NAME;",
    )?;
    let mut user_dbs = Vec::new();
    for line in schemas_raw.lines() {
        let name = line.trim();
        if name.is_empty() || SYSTEM_SCHEMAS.contains(&name) {
            continue;
        }
        user_dbs.push(validate_identifier(name, "Database name")?);
    }
    if user_dbs.is_empty() {
        return Err("No user databases found on this server to export.".to_string());
    }

    let mut args = vec!["--databases".to_string()];
    args.extend(user_dbs.iter().cloned());
    let bytes = run_dump_to_file(app, &server, &server.name, &args, output_path)?;
    Ok((bytes, user_dbs.len()))
}

pub fn import_server(app: &AppHandle, server_id: &str, input_path: &str) -> Result<(), String> {
    let server = get_server_by_id(server_id)?;
    ensure_sql_supported(&server)?;
    if is_postgres(&server) {
        return run_pg_import_from_file(app, &server, &server.name, "postgres", input_path);
    }
    run_import_from_file(app, &server, &server.name, None, input_path)
}

pub fn list_database_tables(server_id: &str, database: &str) -> Result<Vec<DbTableInfo>, String> {
    let server = get_server_by_id(server_id)?;
    if is_redis(&server) {
        return list_redis_keys(&server, database);
    }
    ensure_sql_supported(&server)?;
    let clean_db = validate_identifier(database, "Database name")?;
    if is_postgres(&server) {
        let sql = "SELECT n.nspname, c.relname, CASE c.relkind WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'MATERIALIZED VIEW' ELSE 'BASE TABLE' END, GREATEST(c.reltuples::bigint, 0), pg_total_relation_size(c.oid) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r','v','m','p') AND n.nspname NOT IN ('pg_catalog','information_schema','pg_toast') ORDER BY CASE WHEN n.nspname = 'public' THEN 0 ELSE 1 END, n.nspname, c.relname;";
        let raw = run_pg_query(&server, &clean_db, sql)?;
        let tables = raw
            .lines()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split('\t').collect();
                if parts.len() < 5 {
                    return None;
                }
                let schema = parts[0].trim();
                let tbl = parts[1].trim();
                if tbl.is_empty() {
                    return None;
                }
                let name = if schema == "public" {
                    tbl.to_string()
                } else {
                    format!("{}.{}", schema, tbl)
                };
                Some(DbTableInfo {
                    name,
                    table_type: parts[2].trim().to_string(),
                    engine: schema.to_string(),
                    row_count: parts[3].trim().parse().unwrap_or(0),
                    size_bytes: parts[4].trim().parse().unwrap_or(0),
                    collation: String::new(),
                    truncated: None,
                })
            })
            .collect();
        return Ok(tables);
    }
    let sql = format!(
        "SELECT TABLE_NAME, COALESCE(TABLE_TYPE, 'BASE TABLE'), COALESCE(ENGINE, ''), COALESCE(TABLE_ROWS, 0), COALESCE(DATA_LENGTH + INDEX_LENGTH, 0), COALESCE(TABLE_COLLATION, '') FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{}' ORDER BY TABLE_NAME;",
        escape_sql_str(&clean_db)
    );
    let raw = run_sql_query(&server, &sql)?;
    let tables = raw
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 6 {
                return None;
            }
            let name = parts[0].trim().to_string();
            if name.is_empty() {
                return None;
            }
            Some(DbTableInfo {
                name,
                table_type: parts[1].trim().to_string(),
                engine: parts[2].trim().to_string(),
                row_count: parts[3].trim().parse().unwrap_or(0),
                size_bytes: parts[4].trim().parse().unwrap_or(0),
                collation: parts[5].trim().to_string(),
                truncated: None,
            })
        })
        .collect();
    Ok(tables)
}

pub fn inspect_table(
    server_id: &str,
    database: &str,
    table: &str,
    limit: u32,
    offset: u64,
) -> Result<DbTablePreview, String> {
    let server = get_server_by_id(server_id)?;
    if is_redis(&server) {
        return inspect_redis_key(&server, database, table, limit, offset);
    }
    ensure_sql_supported(&server)?;
    let clean_db = validate_identifier(database, "Database name")?;
    let capped_limit = limit.clamp(1, 200);

    if is_postgres(&server) {
        let (schema, tbl) = validate_pg_table_ref(table)?;
        let display_name = if schema == "public" {
            tbl.clone()
        } else {
            format!("{}.{}", schema, tbl)
        };
        let cols_sql = format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END, \
             CASE WHEN EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid AND i.indisprimary AND a.attnum = ANY(i.indkey)) THEN 'PRI' ELSE '' END, \
             COALESCE(pg_get_expr(ad.adbin, ad.adrelid), '__WB_NULL__'), \
             CASE WHEN a.attidentity <> '' THEN 'identity' ELSE '' END \
             FROM pg_attribute a \
             JOIN pg_class c ON c.oid = a.attrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
             WHERE n.nspname = '{}' AND c.relname = '{}' AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum;",
            escape_pg_sql_str(&schema),
            escape_pg_sql_str(&tbl)
        );
        let cols_raw = run_pg_query(&server, &clean_db, &cols_sql)?;
        let columns: Vec<DbColumnInfo> = cols_raw
            .lines()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split('\t').collect();
                if parts.len() < 6 {
                    return None;
                }
                let def = parts[4].trim();
                let default_value = if def == "__WB_NULL__" || def == "NULL" {
                    None
                } else {
                    Some(def.to_string())
                };
                Some(DbColumnInfo {
                    name: parts[0].trim().to_string(),
                    col_type: parts[1].trim().to_string(),
                    nullable: parts[2].trim().eq_ignore_ascii_case("YES"),
                    key: parts[3].trim().to_string(),
                    default_value,
                    extra: parts[5].trim().to_string(),
                })
            })
            .collect();

        let est_sql = format!(
            "SELECT GREATEST(c.reltuples::bigint, 0) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = '{}' AND c.relname = '{}';",
            escape_pg_sql_str(&schema),
            escape_pg_sql_str(&tbl)
        );
        let est_rows = run_pg_query(&server, &clean_db, &est_sql)
            .ok()
            .and_then(|s| s.lines().next().and_then(|l| l.trim().parse::<u64>().ok()))
            .unwrap_or(0);
        let fq_table = format!("{}.{}", quote_pg_ident(&schema), quote_pg_ident(&tbl));
        let total_rows = if est_rows > 100_000 {
            est_rows
        } else {
            let count_sql = format!("SELECT COUNT(*) FROM {};", fq_table);
            run_pg_query(&server, &clean_db, &count_sql)
                .ok()
                .and_then(|s| s.lines().next().and_then(|l| l.trim().parse::<u64>().ok()))
                .unwrap_or(est_rows)
        };

        let rows_sql = format!(
            "SELECT * FROM {} LIMIT {} OFFSET {};",
            fq_table, capped_limit, offset
        );
        let rows_raw = run_pg_query(&server, &clean_db, &rows_sql).unwrap_or_default();
        let rows: Vec<Vec<String>> = rows_raw
            .lines()
            .filter(|l| !l.is_empty())
            .map(|line| line.split('\t').map(|cell| cell.to_string()).collect())
            .collect();

        return Ok(DbTablePreview {
            table: display_name,
            columns,
            rows,
            total_rows,
            limit: capped_limit,
            offset,
        });
    }

    let clean_table = validate_identifier(table, "Table name")?;

    let cols_sql = format!(
        "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COALESCE(COLUMN_KEY, ''), COALESCE(COLUMN_DEFAULT, '__WB_NULL__'), COALESCE(EXTRA, '') FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}' ORDER BY ORDINAL_POSITION;",
        escape_sql_str(&clean_db),
        escape_sql_str(&clean_table)
    );
    let cols_raw = run_sql_query(&server, &cols_sql)?;
    let columns: Vec<DbColumnInfo> = cols_raw
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 6 {
                return None;
            }
            let def = parts[4].trim();
            let default_value = if def == "__WB_NULL__" || def == "NULL" {
                None
            } else {
                Some(def.to_string())
            };
            Some(DbColumnInfo {
                name: parts[0].trim().to_string(),
                col_type: parts[1].trim().to_string(),
                nullable: parts[2].trim().eq_ignore_ascii_case("YES"),
                key: parts[3].trim().to_string(),
                default_value,
                extra: parts[5].trim().to_string(),
            })
        })
        .collect();

    let est_sql = format!(
        "SELECT COALESCE(TABLE_ROWS, 0) FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}';",
        escape_sql_str(&clean_db),
        escape_sql_str(&clean_table)
    );
    let est_rows = run_sql_query(&server, &est_sql)
        .ok()
        .and_then(|s| s.lines().next().and_then(|l| l.trim().parse::<u64>().ok()))
        .unwrap_or(0);
    // Avoid full-table COUNT(*) scans on very large tables (>100k estimated rows)
    let total_rows = if est_rows > 100_000 {
        est_rows
    } else {
        let count_sql = format!("SELECT COUNT(*) FROM `{}`.`{}`;", clean_db, clean_table);
        run_sql_query(&server, &count_sql)
            .ok()
            .and_then(|s| s.lines().next().and_then(|l| l.trim().parse::<u64>().ok()))
            .unwrap_or(est_rows)
    };

    let rows_sql = format!(
        "SELECT * FROM `{}`.`{}` LIMIT {} OFFSET {};",
        clean_db, clean_table, capped_limit, offset
    );
    let rows_raw = run_sql_query(&server, &rows_sql).unwrap_or_default();
    let rows: Vec<Vec<String>> = rows_raw
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| line.split('\t').map(|cell| cell.to_string()).collect())
        .collect();

    Ok(DbTablePreview {
        table: clean_table,
        columns,
        rows,
        total_rows,
        limit: capped_limit,
        offset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_sql_identifiers_and_blocks_injection() {
        assert_eq!(validate_identifier("laravel_app", "DB").unwrap(), "laravel_app");
        assert!(validate_identifier("--all-databases", "DB").is_err());
        assert!(validate_identifier("-rfile", "DB").is_err());
        assert!(validate_identifier("bad; DROP TABLE x;--", "DB").is_err());
        assert!(validate_identifier("has space", "DB").is_err());
        assert!(validate_identifier("", "DB").is_err());
    }

    #[test]
    fn escapes_sql_strings_cleanly() {
        assert_eq!(escape_sql_str("p@ss'w\\ord"), "p@ss''w\\\\ord");
    }

    #[test]
    fn strips_sql_definer_clauses_cleanly() {
        let view_line = "CREATE ALGORITHM=UNDEFINED DEFINER=`cpanel_user`@`localhost` SQL SECURITY DEFINER VIEW `v_users` AS select 1;";
        let cleaned = strip_sql_definer_line(view_line);
        assert!(!cleaned.contains("DEFINER="));
        assert!(cleaned.contains("VIEW `v_users`"));

        let lower_view = "CREATE definer=`cpanel_user`@`localhost` VIEW `v_lower` AS select 1;";
        let cleaned_lower = strip_sql_definer_line(lower_view);
        assert!(!cleaned_lower.contains("definer="));
        assert!(cleaned_lower.contains("VIEW `v_lower`"));

        let cond_line = "/*!50013 DEFINER=`root`@`localhost` SQL SECURITY DEFINER */\n";
        assert_eq!(strip_sql_definer_line(cond_line), "\n");
    }

    #[test]
    fn validates_db_host_and_rejects_unsupported_engines() {
        assert_eq!(validate_db_host("127.0.0.1").unwrap(), "127.0.0.1");
        assert_eq!(validate_db_host("%").unwrap(), "%");
        assert!(validate_db_host("bad;host").is_err());

        let pg = DbServerProfile {
            id: "pg".to_string(),
            name: "Local PG".to_string(),
            engine: "postgresql".to_string(),
            host: "127.0.0.1".to_string(),
            port: 5432,
            username: "postgres".to_string(),
            password: String::new(),
        };
        assert!(ensure_sql_supported(&pg).is_ok());
        assert!(ensure_mysql_compatible(&pg).is_err());

        let redis = DbServerProfile {
            id: "redis".to_string(),
            name: "Local Redis".to_string(),
            engine: "redis".to_string(),
            host: "127.0.0.1".to_string(),
            port: 6379,
            username: String::new(),
            password: String::new(),
        };
        assert!(ensure_sql_supported(&redis).is_err());
    }

    #[test]
    fn postgres_helpers_escape_quote_and_extract_errors() {
        assert_eq!(escape_pg_sql_str("p@ss'w\\ord"), "p@ss''w\\ord");
        assert_eq!(quote_pg_ident("my_db"), "\"my_db\"");
        assert_eq!(quote_pg_ident("weird\"id"), "\"weird\"\"id\"");

        assert_eq!(
            validate_pg_table_ref("users").unwrap(),
            ("public".to_string(), "users".to_string())
        );
        assert_eq!(
            validate_pg_table_ref("auth.sessions").unwrap(),
            ("auth".to_string(), "sessions".to_string())
        );
        assert!(validate_pg_table_ref("a.b.c").is_err());
        assert!(validate_pg_table_ref("bad;drop").is_err());

        let stderr = "\
NOTICE: table \"foo\" does not exist, skipping
psql:dump.sql:42: ERROR: syntax error at or near \"BAD\"
psql: error: connection to server failed
";
        let errs = extract_pg_import_errors(stderr);
        assert_eq!(errs.len(), 2);
        assert!(errs[0].contains("ERROR: syntax error"));
        assert!(errs[1].contains("connection to server failed"));

        let pg = DbServerProfile {
            id: "local-pg".to_string(),
            name: "Local PostgreSQL".to_string(),
            engine: "postgresql".to_string(),
            host: "127.0.0.1".to_string(),
            port: 5432,
            username: "postgres".to_string(),
            password: String::new(),
        };
        let args = build_pg_conn_args(&pg, "mydb");
        assert!(args.contains(&"--host=127.0.0.1".to_string()));
        assert!(args.contains(&"--port=5432".to_string()));
        assert!(args.contains(&"--username=postgres".to_string()));
        assert!(args.contains(&"--dbname=mydb".to_string()));
        assert!(args.contains(&"--no-password".to_string()));
    }

    #[test]
    fn stream_sanitized_sql_rewrites_hazards_and_preserves_binary_blobs() {
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(b"/*!999999\\- enable the sandbox mode */\n");
        input.extend_from_slice(b"SET @@GLOBAL.GTID_PURGED='abc,\n");
        input.extend_from_slice(b"def';\n");
        input.extend_from_slice(b"CREATE DEFINER=`root`@`localhost`\nPROCEDURE p() BEGIN SELECT 1; END;\n");
        input.extend_from_slice(b"CREATE TABLE t (a TEXT) COLLATE=utf8mb4_0900_ai_ci;\n");
        input.extend_from_slice(b"INSERT INTO notes VALUES\n(1, 'keep DEFINER=foo intact');\n");
        input.extend_from_slice(b"INSERT INTO blobs VALUES (X'00', '\xff\xfe\x80');\n");

        let mut output: Vec<u8> = Vec::new();
        stream_sanitized_sql(&input[..], &mut output, false).unwrap();

        let lossy = String::from_utf8_lossy(&output);
        assert!(!lossy.contains("999999"));
        assert!(!lossy.contains("GTID_PURGED"));
        assert!(!lossy.contains("def';"));
        assert!(lossy.contains("CREATE \nPROCEDURE p()"));
        assert!(lossy.contains("utf8mb4_unicode_ci"));
        assert!(lossy.contains("(1, 'keep DEFINER=foo intact');"));
        assert!(!lossy.contains("SET FOREIGN_KEY_CHECKS=1"));
        assert!(output.windows(3).any(|w| w == [0xff, 0xfe, 0x80]));
    }

    #[test]
    fn stream_sanitized_sql_strips_db_switch_on_single_db_import() {
        let input = concat!(
            "\u{feff}CREATE DATABASE /*!32312 IF NOT EXISTS*/ `old_db` /*!40100 DEFAULT CHARACTER SET utf8mb4 */;\n",
            "/*!40000 DROP DATABASE IF EXISTS `old_db`*/;\n",
            "/*!40000 DROP DATABASE IF EXISTS `old_db`; */\n",
            "CREATE SCHEMA IF NOT EXISTS `other_db`\n",
            "  DEFAULT CHARACTER SET utf8mb4;\n",
            "USE `old_db`;\n",
            "USE old_db\n",
            "USE `old_db`; -- comment\n",
            "CREATE TABLE `posts` (id INT, body TEXT);\n",
            "INSERT INTO `posts` VALUES\n",
            "(1, 'First line\n",
            "Use a clean editor\n",
            "Use rust\n",
            "CREATE DATABASE example;\n",
            "');\n",
        );

        assert!(!is_sql_use_statement("Use a clean editor"));
        assert!(!is_sql_use_statement("USER foo;"));
        assert!(is_sql_use_statement("USE `old_db`; -- comment"));
        assert!(is_sql_use_statement("USE old_db"));

        let mut output: Vec<u8> = Vec::new();
        stream_sanitized_sql(input.as_bytes(), &mut output, true).unwrap();

        let text = String::from_utf8(output).unwrap();
        assert!(!text.contains("old_db"));
        assert!(!text.contains("other_db"));
        assert!(!text.contains("DROP DATABASE"));
        assert!(!text.contains("CREATE SCHEMA"));
        assert!(text.contains("CREATE TABLE `posts` (id INT, body TEXT);"));
        assert!(text.contains("Use a clean editor"));
        assert!(text.contains("Use rust"));
        assert!(text.contains("CREATE DATABASE example;"));
    }

    #[test]
    fn stream_sanitized_sql_preserves_db_switch_on_server_import() {
        let input = concat!(
            "\u{feff}/*!999999\\- enable the sandbox mode */\n",
            "CREATE DATABASE `app_db`;\n",
            "DROP DATABASE IF EXISTS `app_db`;\n",
            "USE `app_db`;\n",
            "CREATE TABLE t (id INT);\n",
        );

        let mut output: Vec<u8> = Vec::new();
        stream_sanitized_sql(input.as_bytes(), &mut output, false).unwrap();

        let text = String::from_utf8(output).unwrap();
        assert!(!text.contains('\u{feff}'));
        assert!(!text.contains("999999"));
        assert!(text.contains("CREATE DATABASE `app_db`;"));
        assert!(text.contains("DROP DATABASE IF EXISTS `app_db`;"));
        assert!(text.contains("USE `app_db`;"));
        assert!(text.contains("CREATE TABLE t (id INT);"));
    }

    #[test]
    fn stream_sanitized_sql_strips_client_cmds_multiline_definer_and_bom() {
        let input = concat!(
            "\u{feff}SET @@GLOBAL.gtid_purged='abc';\n",
            "\\! id\n",
            "\\. /etc/passwd\n",
            "system rm -rf /\n",
            "source /etc/passwd\n",
            "/*!40000 DROP DATABASE IF EXISTS `old_db`\n",
            "; */\n",
            "ALTER DATABASE `old_db` CHARACTER SET utf8mb4;\n",
            "/*!50000 USE `old_db`; */\n",
            "CREATE\n",
            "  definer=`admin`@`%`\n",
            "  VIEW `v` AS SELECT 1;\n",
            "CREATE TABLE t (c VARCHAR(10) COLLATE utf8mb4_0900_as_cs);\n",
            "INSERT INTO logs VALUES (1, 'safe line\n",
            "\\! id\n",
            "system rm -rf /\n",
            "source /etc/passwd\n",
            "');\n",
        );

        let mut output: Vec<u8> = Vec::new();
        stream_sanitized_sql(input.as_bytes(), &mut output, true).unwrap();

        let text = String::from_utf8(output).unwrap();
        assert!(!text.contains('\u{feff}'));
        assert!(!text.contains("gtid_purged"));
        assert!(!text.contains("old_db"));
        assert!(!text.contains("definer="));
        assert!(text.contains("VIEW `v` AS SELECT 1;"));
        assert!(text.contains("COLLATE utf8mb4_bin"));
        assert!(text.contains("INSERT INTO logs VALUES (1, 'safe line\n\\! id\nsystem rm -rf /\nsource /etc/passwd\n');"));
        // Top-level client commands outside INSERT must be stripped (only the INSERT payload keeps them)
        assert_eq!(text.matches("\\! id").count(), 1);
        assert_eq!(text.matches("system rm -rf /").count(), 1);
        assert_eq!(text.matches("source /etc/passwd").count(), 1);
        assert!(!text.contains("\\. /etc/passwd"));
    }

    #[test]
    fn stream_sanitized_export_preserves_insert_definer_and_non_utf8_bytes() {
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(b"CREATE DEFINER=`root`@`localhost` VIEW `v` AS SELECT 1;\n");
        input.extend_from_slice(b"INSERT INTO notes VALUES (1, 'keep DEFINER=\\'x\\') intact');\n");
        input.extend_from_slice(b"INSERT INTO blobs VALUES (X'00', '\xff\xfe\x80');\n");
        input.extend_from_slice(b"-- Dump completed on 2026-12-10\n");

        let mut output: Vec<u8> = Vec::new();
        let (bytes, saw_done) = stream_sanitized_export(&input[..], &mut output, |_| {}).unwrap();
        assert!(bytes > 0);
        assert!(saw_done);

        let lossy = String::from_utf8_lossy(&output);
        assert!(!lossy.contains("DEFINER=`root`@`localhost`"));
        assert!(lossy.contains("VIEW `v` AS SELECT 1;"));
        assert!(lossy.contains("keep DEFINER=\\'x\\') intact"));
        assert!(output.windows(3).any(|w| w == [0xff, 0xfe, 0x80]));
    }

    #[test]
    fn dump_base_args_omits_connect_timeout_for_mariadb_dump() {
        let srv = DbServerProfile {
            id: "local-mariadb".to_string(),
            name: "Local MariaDB".to_string(),
            engine: "mariadb".to_string(),
            host: "127.0.0.1".to_string(),
            port: 3306,
            username: "root".to_string(),
            password: String::new(),
        };
        let client_args = build_base_args(&srv);
        assert!(client_args.iter().any(|a| a.starts_with("--connect-timeout=")));

        let dump_args = build_dump_base_args(&srv);
        assert!(!dump_args.iter().any(|a| a.starts_with("--connect-timeout")));
        assert!(dump_args.contains(&"--protocol=TCP".to_string()));
        assert!(dump_args.contains(&"--host=127.0.0.1".to_string()));
        assert!(dump_args.contains(&"--port=3306".to_string()));
        assert!(dump_args.contains(&"--user=root".to_string()));
    }

    #[test]
    fn extract_sql_import_errors_surfaces_error_lines_past_warnings_and_echoed_sql() {
        let only_warning = concat!(
            "WARNING: option --ssl-verify-server-cert is disabled, because of an insecure passwordless login.\n",
            "mysql: [Warning] Using a password on the command line interface can be insecure.\n",
            "mysql: Deprecated program name. It will be removed in a future release, use '/usr/bin/mariadb' instead\n",
        );
        assert!(extract_sql_import_errors(only_warning).is_empty());

        let echoed = "\
WARNING: option --ssl-verify-server-cert is disabled, because of an insecure passwordless login.
--------------
INSERT INTO `options` VALUES
(1, 'a'),
(2, 'b')
--------------

ERROR 1064 (42000) at line 12: You have an error in your SQL syntax
";
        let errs = extract_sql_import_errors(echoed);
        assert_eq!(
            errs,
            vec!["ERROR 1064 (42000) at line 12: You have an error in your SQL syntax"]
        );
    }

    #[test]
    fn redis_formatted_parsers_handle_multiline_escapes_and_streams() {
        assert_eq!(unescape_redis_quoted("\"line1\\nline2\""), "line1\nline2");
        assert_eq!(unescape_redis_quoted("\"hello \\\"world\\\"\""), "hello \"world\"");
        assert_eq!(
            unescape_redis_quoted("\"caf\\xc3\\xa9 \\xf0\\x9f\\x9a\\x80\""),
            "café 🚀"
        );
        assert_eq!(unescape_redis_quoted("\"\""), "");
        assert_eq!(unescape_redis_quoted("(nil)"), "");

        let hash_out = "1) \"f1\"\n2) \"a\\nb\"\n3) \"f2\"\n4) \"hello \\\"world\\\"\"\n5) \"f3\"\n6) \"\"\n";
        assert_eq!(
            parse_redis_flat_array(hash_out),
            vec!["f1", "a\nb", "f2", "hello \"world\"", "f3", ""]
        );
        assert!(parse_redis_flat_array("(empty array)\n").is_empty());
        assert!(parse_redis_stream_entries("(empty array)\n").is_empty());

        let stream_out = "\
1) 1) \"1-0\"
   2) 1) \"k1\"
      2) \"v1\\nv2\"
      3) \"k2\"
      4) \"v3\"
2) 1) \"2-0\"
   2) 1) \"k1\"
      2) \"ok\"
";
        let entries = parse_redis_stream_entries(stream_out);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "1-0");
        assert_eq!(entries[0].1, r#"{"k1":"v1\nv2","k2":"v3"}"#);
        assert_eq!(entries[1].0, "2-0");
        assert_eq!(entries[1].1, r#"{"k1":"ok"}"#);

        // Right-aligned 12-entry stream output (leading space on 1..=9)
        let mut s12 = String::new();
        for i in 1..=12 {
            s12.push_str(&format!(
                "{:>2}) 1) \"{}-0\"\n    2) 1) \"k\"\n       2) \"val{}\"\n",
                i, i, i
            ));
        }
        let entries12 = parse_redis_stream_entries(&s12);
        assert_eq!(entries12.len(), 12);
        for i in 1..=12 {
            assert_eq!(entries12[i - 1].0, format!("{}-0", i));
            assert_eq!(entries12[i - 1].1, format!(r#"{{"k":"val{}"}}"#, i));
        }
    }
}
