use crate::config::{
    load_config, modify_config, shims_dir, workbench_home, DbServerProfile, LocalSite,
    WorkbenchConfig,
};
use crate::manifests::{
    compare_semver, load_cached_services_manifest, series_of, ManifestService, ServicesManifestFile,
    BUILTIN_SERVICES,
};
use crate::runtimes::{current_platform_key, validate_runtime_version};
use crate::storage::dir_size_bytes;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::net::TcpListener;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tar::Archive;
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

const MAX_LOG_LINES: usize = 250;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceAvailableVersion {
    pub version: String,
    pub series: String,
    pub size_hint_mb: u64,
    pub installed: bool,
    pub active: bool,
    pub downloadable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatusInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub port: u16,
    pub status: String, // "running" | "stopped" | "external_running"
    pub pid: Option<u32>,
    pub disabled: bool,
    pub installed_managed: bool,
    pub installed_versions: Vec<String>,
    pub available_versions: Vec<ServiceAvailableVersion>,
    pub active_version: Option<String>,
    pub available_version: Option<String>,
    pub update_available: bool,
    pub host_binary: Option<String>,
    pub host_source: Option<String>,
    pub downloadable: bool,
    pub size_hint_mb: u64,
    pub disk_bytes: u64,
    pub url: Option<String>,
    pub logs: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceLogEvent {
    pub service_id: String,
    pub line: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceProgressEvent {
    pub service_id: String,
    pub stage: String,
    pub percent: u8,
}

pub struct RunningProcess {
    pub child: Child,
    pub pid: Option<u32>,
    pub port: u16,
}

#[derive(Default)]
pub struct ServiceSupervisor {
    pub running: HashMap<String, RunningProcess>,
    pub site_workers: HashMap<String, RunningProcess>,
    pub logs: HashMap<String, VecDeque<String>>,
}

impl ServiceSupervisor {
    pub fn push_log(&mut self, service_id: &str, line: String) {
        let entry = self
            .logs
            .entry(service_id.to_string())
            .or_insert_with(|| VecDeque::with_capacity(MAX_LOG_LINES));
        if entry.len() >= MAX_LOG_LINES {
            entry.pop_front();
        }
        entry.push_back(line);
    }

    pub fn get_logs(&self, service_id: &str) -> Vec<String> {
        self.logs
            .get(service_id)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }
}

pub type SharedSupervisor = Arc<Mutex<ServiceSupervisor>>;

static SERVICE_OP_LOCKS: OnceLock<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    OnceLock::new();
static PHP_WORKERS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static SERVICE_INSTALLS_IN_FLIGHT: OnceLock<std::sync::Mutex<HashSet<String>>> = OnceLock::new();

fn service_op_lock(service_id: &str) -> Arc<Mutex<()>> {
    let map = SERVICE_OP_LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|p| p.into_inner());
    Arc::clone(
        guard
            .entry(service_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn php_workers_lock() -> &'static Mutex<()> {
    PHP_WORKERS_LOCK.get_or_init(|| Mutex::new(()))
}

struct InFlightGuard {
    key: String,
    set: &'static std::sync::Mutex<HashSet<String>>,
}

impl InFlightGuard {
    fn try_acquire(
        cell: &'static OnceLock<std::sync::Mutex<HashSet<String>>>,
        key: String,
    ) -> Option<Self> {
        let set = cell.get_or_init(|| std::sync::Mutex::new(HashSet::new()));
        let mut guard = set.lock().unwrap_or_else(|p| p.into_inner());
        if guard.insert(key.clone()) {
            Some(Self { key, set })
        } else {
            None
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.set.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove(&self.key);
    }
}

struct StagingDirGuard {
    path: PathBuf,
    active: bool,
}

impl StagingDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.active && self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn hosts_sync_lock() -> &'static std::sync::Mutex<()> {
    HOSTS_SYNC_LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

static HOSTS_SYNC_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();

fn write_caddyfile_atomic(caddyfile: &Path, content: &str) -> Result<(), String> {
    let Some(parent) = caddyfile.parent() else {
        return Err("Invalid Caddyfile path".to_string());
    };
    fs::create_dir_all(parent).map_err(|e| format!("Failed creating data dir: {}", e))?;
    let tmp = parent.join(format!(".Caddyfile.{}.tmp", std::process::id()));
    fs::write(&tmp, content).map_err(|e| format!("Failed writing Caddyfile: {}", e))?;
    fs::rename(&tmp, caddyfile).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed replacing Caddyfile: {}", e)
    })
}

fn load_services_manifest() -> ServicesManifestFile {
    load_cached_services_manifest()
}

pub fn service_install_dir(id: &str, version: &str) -> PathBuf {
    workbench_home()
        .join("runtimes")
        .join("services")
        .join(id)
        .join(version)
}

/// Returns the data directory for a service:
/// - Stateful services (`mariadb`, `postgresql`) are keyed by release series (`12.3`, `17`) so patch upgrades
///   (`12.3.4` -> `12.3.5`, `17.11` -> `17.12`) share databases seamlessly while incompatible lines stay isolated.
///   If a legacy exact-version datadir (`data/mariadb/12.3.4/mysql`) already exists, it is reused.
/// - Stateless services (`caddy`, `apache`, `redis`, `phpmyadmin`) use a stable `data/<id>/` dir.
pub fn service_data_dir(id: &str, version: &str) -> PathBuf {
    let base = workbench_home().join("data").join(id);
    if id == "mariadb" || id == "postgresql" {
        if !version.is_empty() {
            let legacy = base.join(version);
            let marker = if id == "postgresql" { "PG_VERSION" } else { "mysql" };
            if legacy.join(marker).exists() {
                return legacy;
            }
            return base.join(series_of(id, version));
        }
        return base.join("default");
    }
    base
}

/// Discovers all managed versions of `service_id` currently installed on disk, sorted descending.
pub fn list_installed_service_versions(id: &str) -> Vec<String> {
    let root = workbench_home().join("runtimes").join("services").join(id);
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut versions: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|v| !v.starts_with('.') && managed_binary_for_service(id, v).is_some())
        .collect();
    versions.sort_by(|a, b| compare_semver(b, a));
    versions
}

fn resolve_active_service_version(
    id: &str,
    cfg: &WorkbenchConfig,
    installed: &[String],
) -> Option<String> {
    if let Some(active) = cfg.active_service_versions.get(id) {
        if installed.iter().any(|v| v == active) {
            return Some(active.clone());
        }
    }
    installed.first().cloned()
}

fn find_manifest_service_entry(
    manifest: &ServicesManifestFile,
    service_id: &str,
    requested_version: Option<&str>,
) -> Option<ManifestService> {
    let mut matches: Vec<ManifestService> = manifest
        .services
        .iter()
        .filter(|s| s.id == service_id)
        .cloned()
        .collect();
    if let Some(ver) = requested_version {
        return matches.into_iter().find(|s| s.version == ver);
    }
    matches.sort_by(|a, b| compare_semver(&b.version, &a.version));
    matches.into_iter().next()
}

fn find_host_binary(names: &[&str]) -> Option<String> {
    crate::shell::find_binary_anywhere(names).map(|p| p.to_string_lossy().to_string())
}

fn host_binary_for_service_in_dirs(id: &str, search_dirs: &[PathBuf]) -> Option<String> {
    let names: &[&str] = match id {
        "caddy" => &["caddy"],
        "mariadb" => &["mariadbd", "mysqld"],
        "postgresql" => &["postgres"],
        "redis" => &["redis-server"],
        "apache" => &["httpd", "apache2"],
        _ => return None,
    };
    crate::shell::find_binary_in_dirs(names, search_dirs)
        .map(|p| p.to_string_lossy().to_string())
}

fn host_binary_for_service(id: &str) -> Option<String> {
    match id {
        "caddy" => find_host_binary(&["caddy"]),
        "mariadb" => find_host_binary(&["mariadbd", "mysqld"]),
        "postgresql" => find_host_binary(&["postgres"]),
        "redis" => find_host_binary(&["redis-server"]),
        "apache" => find_host_binary(&["httpd", "apache2"]),
        _ => None,
    }
}

fn probe_service_version(id: &str, bin: &str) -> Option<String> {
    let args: &[&str] = match id {
        "caddy" => &["version"],
        "mariadb" | "postgresql" | "redis" => &["--version"],
        "apache" => &["-v"],
        _ => return None,
    };
    let mut cmd = std::process::Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd.args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Extract first semver-like token (e.g. 11.8.6, 7.4.8, 2.8.4, 2.4.66)
    for token in combined.split(|c: char| c.is_whitespace() || c == '/' || c == '=' || c == '-' || c == ',') {
        let cleaned = token
            .trim_start_matches('v')
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.');
        let parts: Vec<&str> = cleaned.split('.').collect();
        if parts.len() >= 2
            && !parts[0].is_empty()
            && parts[0].chars().all(|c| c.is_ascii_digit())
            && !parts[1].is_empty()
            && parts[1].chars().all(|c| c.is_ascii_digit())
        {
            return Some(cleaned.to_string());
        }
    }
    None
}

#[cfg(unix)]
fn find_pids_listening_on_port(port: u16) -> Vec<u32> {
    let Ok(out) = std::process::Command::new("lsof")
        .args(["-ti", &format!("tcp:{}", port), "-sTCP:LISTEN"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut pids: Vec<u32> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter(|&p| p > 0)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(not(unix))]
fn find_pids_listening_on_port(_port: u16) -> Vec<u32> {
    Vec::new()
}

fn find_pid_listening_on_port(port: u16) -> Option<u32> {
    find_pids_listening_on_port(port).into_iter().next()
}

fn service_process_names(service_id: &str) -> &'static [&'static str] {
    match service_id {
        "mariadb" => &["mariadbd", "mysqld"],
        "postgresql" => &["postgres", "postmaster"],
        "redis" => &["redis-server"],
        "caddy" => &["caddy"],
        "apache" => &["httpd", "apache2"],
        _ => &[],
    }
}

#[cfg(unix)]
fn match_managed_process_line(line: &str, names: &[&str], home_prefix: &str) -> Option<u32> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || home_prefix.is_empty() {
        return None;
    }
    let (pid_str, rest) = trimmed.split_once(char::is_whitespace)?;
    let pid = pid_str.parse::<u32>().ok()?;
    if pid == 0 {
        return None;
    }
    let args = rest.trim();
    if !args.contains(home_prefix) {
        return None;
    }
    let exe_token = if args.starts_with(home_prefix) {
        let tail = &args[home_prefix.len()..];
        let end = tail
            .find(char::is_whitespace)
            .map(|i| home_prefix.len() + i)
            .unwrap_or(args.len());
        &args[..end]
    } else {
        args.split_whitespace().next().unwrap_or("")
    };
    let exe_name = Path::new(exe_token)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(exe_token);
    if names.iter().any(|n| *n == exe_name) {
        Some(pid)
    } else {
        None
    }
}

#[cfg(unix)]
fn find_managed_pid_by_process_names(names: &[&str]) -> Option<u32> {
    if names.is_empty() {
        return None;
    }
    let home_prefix = workbench_home().to_string_lossy().to_string();
    let current_user = std::env::var("USER").ok().filter(|u| !u.trim().is_empty());
    let mut cmd = std::process::Command::new("ps");
    if let Some(ref user) = current_user {
        cmd.args(["-u", user]);
    }
    let out = cmd.args(["-o", "pid=,args="]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| match_managed_process_line(line, names, &home_prefix))
}

#[cfg(not(unix))]
fn find_managed_pid_by_process_names(_names: &[&str]) -> Option<u32> {
    None
}

fn find_external_service_pid(service_id: &str, port: u16) -> Option<u32> {
    // 1. Check the service's configured port first (covers IPv4 and IPv6 listeners without
    //    mistaking unrelated instances running on other ports for this service).
    if let Some(pid) = find_pid_listening_on_port(port) {
        return Some(pid);
    }
    if !check_port_available(port) {
        return Some(0);
    }
    // 2. Fallback: only match orphaned daemons owned by Workbench's own data/runtime directory
    //    (e.g. a managed Unix-socket instance), never bare process names on arbitrary ports.
    find_managed_pid_by_process_names(service_process_names(service_id))
}

fn managed_binary_for_service(id: &str, version: &str) -> Option<PathBuf> {
    let base = service_install_dir(id, version);
    if !base.is_dir() {
        return None;
    }
    let candidates: Vec<PathBuf> = match id {
        "caddy" => vec![
            base.join("caddy"),
            base.join("caddy.exe"),
            base.join("bin/caddy"),
        ],
        "mariadb" => vec![
            base.join("bin/mariadbd"),
            base.join("sbin/mariadbd"),
            base.join("bin/mariadbd.exe"),
            base.join("bin/mysqld"),
            base.join("sbin/mysqld"),
            base.join("bin/mysqld.exe"),
        ],
        "postgresql" => vec![
            base.join("bin/postgres"),
            base.join("bin/postgres.exe"),
        ],
        "redis" => vec![
            base.join("redis-server"),
            base.join("redis-server.exe"),
            base.join("bin/redis-server"),
        ],
        "apache" => vec![
            base.join("bin/httpd"),
            base.join("sbin/httpd"),
            base.join("bin/httpd.exe"),
        ],
        "phpmyadmin" => vec![base.join("index.php")],
        _ => vec![],
    };
    candidates.into_iter().find(|p| p.is_file())
}

pub fn check_port_available(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

pub async fn list_services(sup: &SharedSupervisor) -> Result<Vec<ServiceStatusInfo>, String> {
    let manifest = load_services_manifest();
    let cfg = load_config()?;
    let platform = current_platform_key();

    // Prune exited processes and snapshot running PIDs & logs, then drop lock before any I/O
    let (running_pids, logs_snapshot): (HashMap<String, Option<u32>>, HashMap<String, Vec<String>>) = {
        let mut guard = sup.lock().await;
        let mut exited = Vec::new();
        for (id, proc_info) in guard.running.iter_mut() {
            if let Ok(Some(_)) = proc_info.child.try_wait() {
                exited.push(id.clone());
            }
        }
        for id in exited {
            guard.running.remove(&id);
        }

        let pids = guard
            .running
            .iter()
            .map(|(k, v)| (k.clone(), v.pid))
            .collect();
        let logs = BUILTIN_SERVICES
            .iter()
            .map(|s| (s.id.to_string(), guard.get_logs(s.id)))
            .collect();
        (pids, logs)
    };

    let supervised_pid_set: std::collections::HashSet<u32> = running_pids
        .values()
        .filter_map(|p| *p)
        .collect();

    tokio::task::spawn_blocking(move || {
        use rayon::prelude::*;
        let search_dirs = crate::shell::extra_search_dirs();
        BUILTIN_SERVICES
            .par_iter()
            .map(|meta| {
                let id = meta.id;
                let disabled = cfg.disabled_services.iter().any(|d| d == id);
                let manifest_entry = find_manifest_service_entry(&manifest, id, None);
                let installed_versions = list_installed_service_versions(id);
                let active_version = resolve_active_service_version(id, &cfg, &installed_versions);
                let installed_managed = active_version.is_some();

                let mut versions_map: HashMap<String, ServiceAvailableVersion> = HashMap::new();
                for m in manifest.services.iter().filter(|s| s.id == id) {
                    let dl = m.targets.contains_key(platform);
                    let is_inst = installed_versions.iter().any(|v| v == &m.version);
                    if !dl && !is_inst {
                        continue;
                    }
                    versions_map.insert(
                        m.version.clone(),
                        ServiceAvailableVersion {
                            version: m.version.clone(),
                            series: m
                                .series
                                .clone()
                                .unwrap_or_else(|| series_of(id, &m.version)),
                            size_hint_mb: m.size_hint_mb,
                            installed: is_inst,
                            active: active_version.as_deref() == Some(m.version.as_str()),
                            downloadable: dl,
                        },
                    );
                }
                for ver in &installed_versions {
                    versions_map
                        .entry(ver.clone())
                        .or_insert_with(|| ServiceAvailableVersion {
                            version: ver.clone(),
                            series: series_of(id, ver),
                            size_hint_mb: 0,
                            installed: true,
                            active: active_version.as_deref() == Some(ver.as_str()),
                            downloadable: false,
                        });
                }
                let mut available_versions: Vec<ServiceAvailableVersion> =
                    versions_map.into_values().collect();
                available_versions.sort_by(|a, b| compare_semver(&b.version, &a.version));

                let disk_bytes: u64 = installed_versions
                    .iter()
                    .map(|v| dir_size_bytes(&service_install_dir(id, v)))
                    .sum();

                let default_port = manifest_entry
                    .as_ref()
                    .map(|m| m.default_port)
                    .unwrap_or(meta.default_port);
                let port = cfg.service_ports.get(id).copied().unwrap_or(default_port);

                let (status, pid) = match running_pids.get(id) {
                    Some(&r_pid) => ("running".to_string(), r_pid),
                    None if disabled => ("stopped".to_string(), None),
                    None => match find_external_service_pid(id, port)
                        .filter(|p| *p == 0 || !supervised_pid_set.contains(p))
                    {
                        Some(ext_pid) => (
                            "external_running".to_string(),
                            if ext_pid > 0 { Some(ext_pid) } else { None },
                        ),
                        None => ("stopped".to_string(), None),
                    },
                };

                let url = match id {
                    "phpmyadmin" => {
                        let caddy_port = cfg.service_ports.get("caddy").copied().unwrap_or(8080);
                        if is_portless_routing_active(caddy_port)
                            && running_pids.contains_key("caddy")
                        {
                            Some("https://phpmyadmin.test".to_string())
                        } else {
                            Some(format!("http://127.0.0.1:{}", port))
                        }
                    }
                    "caddy" | "apache" => Some(format!("http://127.0.0.1:{}", port)),
                    _ => None,
                };

                let host_binary = host_binary_for_service_in_dirs(id, &search_dirs);
                let host_source = host_binary
                    .as_ref()
                    .map(|p| crate::shell::classify_source(Path::new(p)));

                let available_version = manifest_entry
                    .as_ref()
                    .filter(|m| m.targets.contains_key(platform))
                    .map(|m| m.version.clone());

                let update_available = match (&active_version, &available_version) {
                    (Some(inst), Some(avail)) => {
                        compare_semver(avail, inst) == std::cmp::Ordering::Greater
                    }
                    _ => false,
                };

                let display_version = if let Some(ref active) = active_version {
                    active.clone()
                } else if let Some(host_ver) = host_binary
                    .as_deref()
                    .and_then(|bin| probe_service_version(id, bin))
                {
                    host_ver
                } else if let Some(ref avail) = available_version {
                    avail.clone()
                } else {
                    "—".to_string()
                };

                let logs = logs_snapshot.get(id).cloned().unwrap_or_default();

                ServiceStatusInfo {
                    id: id.to_string(),
                    name: manifest_entry
                        .as_ref()
                        .map(|m| m.name.clone())
                        .unwrap_or_else(|| meta.name.to_string()),
                    version: display_version,
                    description: manifest_entry
                        .as_ref()
                        .map(|m| m.description.clone())
                        .unwrap_or_else(|| meta.description.to_string()),
                    port,
                    status,
                    pid,
                    disabled,
                    installed_managed,
                    installed_versions,
                    available_versions,
                    active_version,
                    available_version,
                    update_available,
                    host_binary,
                    host_source,
                    downloadable: manifest_entry
                        .as_ref()
                        .map(|m| m.targets.contains_key(platform))
                        .unwrap_or(false),
                    size_hint_mb: manifest_entry
                        .as_ref()
                        .map(|m| m.size_hint_mb)
                        .unwrap_or(0),
                    disk_bytes,
                    url,
                    logs,
                }
            })
            .collect()
    })
    .await
    .map_err(|e| format!("Failed listing services: {}", e))
}

fn sanitize_rel_path(path: &Path, strip: usize) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    let mut skipped = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                if skipped < strip {
                    skipped += 1;
                    continue;
                }
                clean.push(part);
            }
            Component::CurDir => continue,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn has_symlink_ancestor(dest: &Path, rel: &Path) -> bool {
    let mut cur = dest.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return true;
            }
        }
    }
    false
}

fn link_target_stays_within_dest(link_target: &Path, rel_entry: &Path, is_hardlink: bool) -> bool {
    let mut depth: isize = if is_hardlink {
        0
    } else {
        rel_entry
            .parent()
            .map(|p| p.components().count() as isize)
            .unwrap_or(0)
    };
    for comp in link_target.components() {
        match comp {
            Component::RootDir | Component::Prefix(_) => return false,
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
        }
    }
    true
}

pub async fn install_service(
    app: &AppHandle,
    service_id: &str,
    version: Option<&str>,
) -> Result<String, String> {
    let manifest = load_services_manifest();
    let platform = current_platform_key();

    let svc = find_manifest_service_entry(&manifest, service_id, version).ok_or_else(|| {
        if manifest.services.is_empty() {
            "Remote service catalog not synced yet. Connect to the internet and click Refresh."
                .to_string()
        } else {
            format!("Service '{}' not found in remote catalog", service_id)
        }
    })?;
    validate_runtime_version(&svc.version)?;

    let target = svc
        .targets
        .get(platform)
        .ok_or_else(|| format!("No portable download for {} on {}", svc.name, platform))?
        .clone();

    if !target.url.starts_with("https://") {
        return Err(format!("Refusing non-HTTPS download URL: {}", target.url));
    }

    let final_dir = service_install_dir(&svc.id, &svc.version);
    let _install_guard = InFlightGuard::try_acquire(
        &SERVICE_INSTALLS_IN_FLIGHT,
        format!("{}:{}", svc.id, svc.version),
    )
    .ok_or_else(|| format!("{} {} is already being installed", svc.name, svc.version))?;

    let staging = workbench_home()
        .join("runtimes")
        .join("services")
        .join(&svc.id)
        .join(format!(".staging-{}", svc.version));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir_all(&staging).map_err(|e| format!("Failed creating staging dir: {}", e))?;
    let mut staging_cleanup = StagingDirGuard::new(staging.clone());

    let _ = app.emit(
        "service-progress",
        ServiceProgressEvent {
            service_id: service_id.to_string(),
            stage: "downloading".to_string(),
            percent: 0,
        },
    );

    let client = reqwest::Client::builder()
        .user_agent("Workbench/0.1.0")
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;

    let extract_dir = staging.join("extracted");
    fs::create_dir_all(&extract_dir).map_err(|e| format!("Extract dir error: {}", e))?;

    if target.format == "homebrew-bottle" {
        let mut last_pct = 0u8;
        let res = crate::prebuilt::install_homebrew_bottle_tree(
            &client,
            &target.url,
            platform,
            &staging,
            &extract_dir,
            &final_dir,
            |pct, _, _| {
                if pct >= last_pct + 2 || pct >= 95 {
                    last_pct = pct;
                    let _ = app.emit(
                        "service-progress",
                        ServiceProgressEvent {
                            service_id: service_id.to_string(),
                            stage: if pct >= 96 {
                                "extracting".to_string()
                            } else {
                                "downloading".to_string()
                            },
                            percent: pct,
                        },
                    );
                }
            },
        )
        .await;

        if let Err(e) = res {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
    } else {
        let resp = client
            .get(&target.url)
            .send()
            .await
            .map_err(|e| format!("Download failed: {}", e))?;

        if !resp.status().is_success() {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!("Download returned HTTP {}", resp.status()));
        }

        let total = resp.content_length().unwrap_or(0);
        let archive_path = staging.join(format!("download.{}", target.format));
        let mut file =
            File::create(&archive_path).map_err(|e| format!("Temp file error: {}", e))?;
        let mut stream = resp.bytes_stream();
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;
        let mut last_pct = 0u8;

        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| format!("Stream error: {}", e))?;
            hasher.update(&chunk);
            file.write_all(&chunk)
                .map_err(|e| format!("Write error: {}", e))?;
            downloaded += chunk.len() as u64;
            let pct = downloaded
                .saturating_mul(100)
                .checked_div(total)
                .map(|p| p.min(99) as u8)
                .unwrap_or(50);
            if pct >= last_pct + 3 || downloaded == total {
                last_pct = pct;
                let _ = app.emit(
                    "service-progress",
                    ServiceProgressEvent {
                        service_id: service_id.to_string(),
                        stage: "downloading".to_string(),
                        percent: pct,
                    },
                );
            }
        }
        drop(file);

        if let Some(expected_sha) = target
            .sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let actual_sha: String = hasher
                .finalize()
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect();
            if !actual_sha.eq_ignore_ascii_case(expected_sha) {
                let _ = fs::remove_dir_all(&staging);
                return Err(format!(
                    "SHA-256 checksum mismatch for {} (expected {}, got {})",
                    svc.name, expected_sha, actual_sha
                ));
            }
        }

        let _ = app.emit(
            "service-progress",
            ServiceProgressEvent {
                service_id: service_id.to_string(),
                stage: "extracting".to_string(),
                percent: 99,
            },
        );

        let fmt = target.format.clone();
        let strip = target.strip_components;
        let ap = archive_path.clone();
        let ed = extract_dir.clone();

        tokio::task::spawn_blocking(move || -> Result<(), String> {
            if fmt == "tar.gz" {
                let f = File::open(&ap).map_err(|e| format!("Open tar.gz error: {}", e))?;
                let mut archive = Archive::new(GzDecoder::new(f));
                for entry_res in archive
                    .entries()
                    .map_err(|e| format!("Tar entries error: {}", e))?
                {
                    let mut entry = entry_res.map_err(|e| format!("Tar entry error: {}", e))?;
                    let entry_type = entry.header().entry_type();
                    if entry_type.is_character_special()
                        || entry_type.is_block_special()
                        || entry_type.is_fifo()
                    {
                        continue;
                    }
                    let raw = entry
                        .path()
                        .map_err(|e| format!("Tar path error: {}", e))?
                        .into_owned();
                    let Some(rel) = sanitize_rel_path(&raw, strip) else {
                        continue;
                    };
                    if entry_type.is_symlink() || entry_type.is_hard_link() {
                        let link_name = entry
                            .link_name()
                            .map_err(|e| format!("Invalid tar link target: {}", e))?;
                        let Some(link_target) = link_name else {
                            continue;
                        };
                        if !link_target_stays_within_dest(
                            &link_target,
                            &rel,
                            entry_type.is_hard_link(),
                        ) {
                            return Err(format!(
                                "Blocked unsafe tar link escaping archive root: {} -> {}",
                                rel.display(),
                                link_target.display()
                            ));
                        }
                    }
                    if let Some(parent_rel) = rel.parent() {
                        if has_symlink_ancestor(&ed, parent_rel) {
                            return Err(format!(
                                "Blocked tar extraction through symlinked parent directory: {}",
                                rel.display()
                            ));
                        }
                    }
                    let out = ed.join(&rel);
                    if let Some(p) = out.parent() {
                        fs::create_dir_all(p).map_err(|e| format!("Mkdir error: {}", e))?;
                    }
                    entry
                        .unpack(&out)
                        .map_err(|e| format!("Unpack error: {}", e))?;
                }
                Ok(())
            } else if fmt == "zip" {
                let f = File::open(&ap).map_err(|e| format!("Open zip error: {}", e))?;
                let mut zip =
                    zip::ZipArchive::new(f).map_err(|e| format!("Zip read error: {}", e))?;
                #[cfg(unix)]
                let mut deferred_symlinks: Vec<(PathBuf, PathBuf)> = Vec::new();
                for i in 0..zip.len() {
                    let mut item = zip
                        .by_index(i)
                        .map_err(|e| format!("Zip item error: {}", e))?;
                    let is_symlink = item
                        .unix_mode()
                        .is_some_and(|mode| (mode & 0o170000) == 0o120000);
                    let Some(enclosed) = item.enclosed_name().map(|p| p.to_path_buf()) else {
                        continue;
                    };
                    let Some(rel) = sanitize_rel_path(&enclosed, strip) else {
                        continue;
                    };
                    if is_symlink {
                        #[cfg(unix)]
                        {
                            use std::io::Read;
                            let mut target_str = String::new();
                            item.take(4096).read_to_string(&mut target_str).map_err(|e| {
                                format!(
                                    "Failed reading zip symlink target for {}: {}",
                                    rel.display(),
                                    e
                                )
                            })?;
                            if target_str.is_empty()
                                || target_str.contains('\0')
                                || target_str.len() >= 4096
                            {
                                return Err(format!(
                                    "Invalid zip symlink target for {}",
                                    rel.display()
                                ));
                            }
                            deferred_symlinks.push((rel, PathBuf::from(target_str)));
                        }
                        continue;
                    }
                    if let Some(parent_rel) = rel.parent() {
                        if has_symlink_ancestor(&ed, parent_rel) {
                            return Err(format!(
                                "Blocked zip extraction through symlinked parent directory: {}",
                                rel.display()
                            ));
                        }
                    }
                    let out = ed.join(&rel);
                    if item.is_dir() {
                        fs::create_dir_all(&out).map_err(|e| format!("Mkdir error: {}", e))?;
                    } else {
                        if let Some(p) = out.parent() {
                            fs::create_dir_all(p).map_err(|e| format!("Mkdir error: {}", e))?;
                        }
                        let mut out_f =
                            File::create(&out).map_err(|e| format!("Create error: {}", e))?;
                        std::io::copy(&mut item, &mut out_f)
                            .map_err(|e| format!("Copy error: {}", e))?;
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            if let Some(mode) = item.unix_mode() {
                                let safe_mode = mode & 0o755;
                                let _ = fs::set_permissions(
                                    &out,
                                    fs::Permissions::from_mode(safe_mode),
                                );
                            }
                        }
                    }
                }
                #[cfg(unix)]
                for (rel, link_target) in deferred_symlinks {
                    if !link_target_stays_within_dest(&link_target, &rel, false) {
                        return Err(format!(
                            "Blocked unsafe zip symlink escaping archive root: {} -> {}",
                            rel.display(),
                            link_target.display()
                        ));
                    }
                    if let Some(parent_rel) = rel.parent() {
                        if has_symlink_ancestor(&ed, parent_rel) {
                            return Err(format!(
                                "Blocked zip symlink through symlinked parent directory: {}",
                                rel.display()
                            ));
                        }
                    }
                    let out = ed.join(&rel);
                    if let Some(p) = out.parent() {
                        fs::create_dir_all(p).map_err(|e| format!("Mkdir error: {}", e))?;
                    }
                    let _ = fs::remove_file(&out);
                    std::os::unix::fs::symlink(&link_target, &out).map_err(|e| {
                        format!(
                            "Failed creating zip symlink {} -> {}: {}",
                            out.display(),
                            link_target.display(),
                            e
                        )
                    })?;
                }
                Ok(())
            } else {
                Err(format!("Unsupported service archive format: {}", fmt))
            }
        })
        .await
        .map_err(|e| format!("Extract task error: {}", e))??;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for bin in [
            "caddy",
            "bin/mariadbd",
            "bin/mariadb-install-db",
            "bin/postgres",
            "bin/initdb",
            "bin/psql",
            "bin/pg_dump",
            "bin/pg_dumpall",
            "redis-server",
        ] {
            let p = extract_dir.join(bin);
            if p.is_file() {
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
            }
        }
    }

    if let Some(p) = final_dir.parent() {
        fs::create_dir_all(p).map_err(|e| format!("Parent dir error: {}", e))?;
    }
    let backup_dir = workbench_home()
        .join("runtimes")
        .join("services")
        .join(&svc.id)
        .join(format!(".backup-{}", svc.version));
    if backup_dir.exists() {
        let _ = fs::remove_dir_all(&backup_dir);
    }
    let had_existing = final_dir.exists();
    if had_existing {
        fs::rename(&final_dir, &backup_dir).map_err(|e| format!("Backup error: {}", e))?;
    }
    if let Err(e) = fs::rename(&extract_dir, &final_dir) {
        if had_existing {
            let _ = fs::rename(&backup_dir, &final_dir);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("Finalize error: {}", e));
    }
    if had_existing {
        let _ = fs::remove_dir_all(&backup_dir);
    }
    staging_cleanup.disarm();
    let _ = fs::remove_dir_all(&staging);

    let _ = modify_config(|cfg| {
        if !cfg.active_service_versions.contains_key(service_id) {
            cfg.active_service_versions
                .insert(service_id.to_string(), svc.version.clone());
            return Ok(((), true));
        }
        Ok(((), false))
    });

    let _ = app.emit(
        "service-progress",
        ServiceProgressEvent {
            service_id: service_id.to_string(),
            stage: "done".to_string(),
            percent: 100,
        },
    );

    Ok(svc.version)
}

pub async fn uninstall_service(
    sup: &SharedSupervisor,
    service_id: &str,
    version: Option<&str>,
) -> Result<(), String> {
    let op_lock = service_op_lock(service_id);
    let _op_guard = op_lock.lock().await;

    let installed = list_installed_service_versions(service_id);
    if installed.is_empty() {
        return Ok(());
    }
    let cfg = load_config()?;
    let active = resolve_active_service_version(service_id, &cfg, &installed);
    let target_ver = match version {
        Some(v) => {
            validate_runtime_version(v)?;
            v.to_string()
        }
        None => active
            .clone()
            .ok_or_else(|| format!("No managed version installed for {}", service_id))?,
    };

    // Stop managed process first if removing the currently active version
    if active.as_deref() == Some(target_ver.as_str()) {
        let _ = stop_service_unlocked(sup, service_id).await;
    }

    let install_dir = service_install_dir(service_id, &target_ver);
    if install_dir.exists() {
        let svc_id_owned = service_id.to_string();
        tokio::task::spawn_blocking(move || fs::remove_dir_all(&install_dir))
            .await
            .map_err(|e| format!("Uninstall task failed: {}", e))?
            .map_err(|e| format!("Failed removing managed {} binaries: {}", svc_id_owned, e))?;
    }

    let remaining = list_installed_service_versions(service_id);
    let _ = modify_config(|c| {
        if c.active_service_versions.get(service_id).map(|v| v.as_str())
            == Some(target_ver.as_str())
        {
            if let Some(next_ver) = remaining.first() {
                c.active_service_versions
                    .insert(service_id.to_string(), next_ver.clone());
            } else {
                c.active_service_versions.remove(service_id);
            }
            return Ok(((), true));
        }
        Ok(((), false))
    });
    Ok(())
}

/// Switches the active managed version of a service.
/// If the service is running, gracefully stops it, activates `target_version`, and restarts it —
/// automatically rolling back to the previous version if the new version fails to start.
pub async fn switch_service_version(
    app: &AppHandle,
    sup: &SharedSupervisor,
    service_id: &str,
    target_version: &str,
) -> Result<ServiceStatusInfo, String> {
    validate_runtime_version(target_version)?;
    if managed_binary_for_service(service_id, target_version).is_none() {
        return Err(format!(
            "{} {} is not installed in Workbench.",
            service_id, target_version
        ));
    }

    let op_lock = service_op_lock(service_id);
    let _op_guard = op_lock.lock().await;

    let prev_version = {
        let cfg = load_config()?;
        let installed = list_installed_service_versions(service_id);
        resolve_active_service_version(service_id, &cfg, &installed)
    };

    let was_running = {
        let guard = sup.lock().await;
        guard.running.contains_key(service_id)
    };

    if was_running {
        stop_service_unlocked(sup, service_id).await?;
    }

    modify_config(|cfg| {
        cfg.active_service_versions
            .insert(service_id.to_string(), target_version.to_string());
        Ok(((), true))
    })?;

    if was_running {
        match start_service_unlocked(app, sup, service_id, None).await {
            Ok(info) => return Ok(info),
            Err(start_err) => {
                // Auto-rollback to previous version on startup failure
                if let Some(prev) = prev_version {
                    let _ = modify_config(|cfg| {
                        cfg.active_service_versions
                            .insert(service_id.to_string(), prev.clone());
                        Ok(((), true))
                    });
                    let _ = start_service_unlocked(app, sup, service_id, None).await;
                }
                return Err(format!(
                    "Failed starting {} {} (rolled back): {}",
                    service_id, target_version, start_err
                ));
            }
        }
    }

    let list = list_services(sup).await?;
    list.into_iter()
        .find(|s| s.id == service_id)
        .ok_or_else(|| format!("Service '{}' not found", service_id))
}

/// Downloads the latest version of `service_id` from the remote manifest while the current
/// version stays running, then performs a clean version switch with automatic rollback.
pub async fn upgrade_service(
    app: &AppHandle,
    sup: &SharedSupervisor,
    service_id: &str,
) -> Result<ServiceStatusInfo, String> {
    let installed_ver = install_service(app, service_id, None).await?;
    switch_service_version(app, sup, service_id, &installed_ver).await
}

/// Ensures `link` points at `target`, replacing a dangling symlink or a symlink pointing to a
/// different managed version under `managed_root`. Real files/dirs and external symlinks are kept.
#[cfg(unix)]
fn ensure_symlink_target(
    link: &Path,
    target: &Path,
    managed_root: Option<&Path>,
) -> Result<bool, String> {
    if let Ok(meta) = fs::symlink_metadata(link) {
        if !meta.file_type().is_symlink() {
            return Ok(false);
        }
        if link.exists() {
            let Ok(current) = fs::read_link(link) else {
                return Ok(false);
            };
            if current == target {
                return Ok(false);
            }
            if !managed_root.is_some_and(|mr| current.starts_with(mr)) {
                return Ok(false);
            }
        }
        fs::remove_file(link).map_err(|e| {
            format!(
                "Failed removing stale symlink {} ({}). Remove it manually and retry.",
                link.display(),
                e
            )
        })?;
    }
    std::os::unix::fs::symlink(target, link).map_err(|e| {
        format!(
            "PostgreSQL needs {} but it could not be created ({}). Create it manually: ln -s {} {}",
            link.display(),
            e,
            target.display(),
            link.display()
        )
    })?;
    Ok(true)
}

/// Homebrew PostgreSQL bottles bake absolute `sharedir`/`pkglibdir` paths (e.g. `/opt/homebrew/share/postgresql@18`)
/// into the binaries and do not relocate them. If those paths are missing or dangling, symlink them to the managed install.
#[cfg(unix)]
fn ensure_pg_prefix_links(postgres_bin: &Path) -> Result<(), String> {
    let Some(bin_dir) = postgres_bin.parent() else { return Ok(()) };
    let Some(root) = bin_dir.parent() else { return Ok(()) };
    let pg_config = bin_dir.join("pg_config");
    if !pg_config.is_file() {
        return Ok(());
    }
    let managed_root = workbench_home()
        .join("runtimes")
        .join("services")
        .join("postgresql");
    for (flag, rel) in [("--sharedir", "share/postgresql"), ("--pkglibdir", "lib/postgresql")] {
        let out = std::process::Command::new(&pg_config).arg(flag).output();
        let Ok(out) = out else { continue };
        let configured = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let actual = root.join(rel);
        if !configured.is_absolute() || !actual.is_dir() {
            continue;
        }
        // Already points at the managed install (relocation worked).
        if configured.starts_with(root) {
            continue;
        }
        let Some(parent) = configured.parent() else { continue };
        if !parent.is_dir() {
            continue;
        }
        ensure_symlink_target(&configured, &actual, Some(&managed_root))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_pg_prefix_links(_postgres_bin: &Path) -> Result<(), String> {
    Ok(())
}

// --- Pure Config Generators (Caddyfile, Apache, phpMyAdmin, Redis) ---

const RESERVED_DOMAINS: &[&str] = &[
    "phpmyadmin.test",
    "pma.test",
    "localhost.test",
    "workbench.test",
];

pub fn normalize_site_domain(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

pub fn validate_local_site(site: &LocalSite) -> Result<(), String> {
    let domain = normalize_site_domain(&site.domain);
    if domain.is_empty() || domain.len() > 253 {
        return Err("Site domain must be between 1 and 253 characters.".to_string());
    }
    if !domain
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        return Err(format!(
            "Invalid characters in site domain '{}'. Use letters, numbers, hyphens, and dots only.",
            site.domain
        ));
    }
    if !domain.ends_with(".test") || domain.len() <= ".test".len() {
        return Err("Local site domains must use the .test TLD (e.g. myapp.test).".to_string());
    }
    for label in domain.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!(
                "Invalid domain '{}': each label must be 1–63 characters with no consecutive dots.",
                domain
            ));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(format!(
                "Invalid domain '{}': labels cannot start or end with a hyphen.",
                domain
            ));
        }
    }
    if RESERVED_DOMAINS.contains(&domain.as_str()) {
        return Err(format!(
            "'{}' is a reserved system domain and cannot be assigned to a project.",
            domain
        ));
    }
    if site.server != "caddy" && site.server != "apache" {
        return Err(format!("Unsupported web server: {}", site.server));
    }
    if !matches!(site.mode.as_str(), "php" | "proxy" | "static") {
        return Err(format!("Unsupported site mode: {}", site.mode));
    }
    if site.mode == "proxy" {
        let port = site.proxy_port.unwrap_or(0);
        if port < 1024 {
            return Err("Proxy target port must be between 1024 and 65535.".to_string());
        }
        if matches!(port, 8080 | 8443 | 8081 | 8088 | 3306 | 6379 | 15353) {
            return Err(format!(
                "Proxy port {} conflicts with a Workbench internal service port.",
                port
            ));
        }
    }
    if site.project_path.trim().is_empty()
        || site.project_path.contains(['\n', '\r', '\0', '"', '{', '}'])
    {
        return Err("Project path is empty or contains invalid characters.".to_string());
    }
    if let Some(ref sub) = site.docroot_subpath {
        let trimmed = sub.trim();
        let norm = trimmed.replace('\\', "/");
        if trimmed.contains(['\n', '\r', '\0', '"', '{', '}'])
            || norm.starts_with('/')
            || norm.contains(':')
            || norm.split('/').any(|seg| seg == "..")
            || Path::new(trimmed)
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            return Err("Invalid docroot subpath.".to_string());
        }
    }
    Ok(())
}

fn resolve_site_docroot(site: &LocalSite) -> PathBuf {
    match &site.docroot_subpath {
        Some(sub) if !sub.trim().is_empty() => {
            let norm = sub.trim().replace('\\', "/");
            Path::new(&site.project_path).join(norm)
        }
        _ => Path::new(&site.project_path).to_path_buf(),
    }
}

/// Normalizes a filesystem path for quoted config directives (Caddyfile, Apache, Redis),
/// converting Windows backslashes to forward slashes so they are never treated as escape sequences.
fn config_path_str(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

#[cfg(target_os = "linux")]
fn build_managed_linux_ld_path(install_dir: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for sub in ["lib", "lib64"] {
        let dir = install_dir.join(sub);
        if dir.is_dir() {
            parts.push(dir.to_string_lossy().to_string());
        }
    }
    if parts.is_empty() {
        return None;
    }
    if let Ok(existing) = std::env::var("LD_LIBRARY_PATH") {
        if !existing.trim().is_empty() {
            parts.push(existing);
        }
    }
    Some(parts.join(":"))
}

#[cfg(target_os = "linux")]
fn apply_managed_linux_ld_path(cmd: &mut Command, install_dir: &Path) {
    if let Some(ld) = build_managed_linux_ld_path(install_dir) {
        cmd.env("LD_LIBRARY_PATH", ld);
    }
}

fn escape_php_single_quoted(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace(['\n', '\r', '\0'], "")
}

fn generate_random_secret_32() -> String {
    let mut hasher = Sha256::new();
    #[cfg(unix)]
    {
        use std::io::Read;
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
    let h = std::hash::BuildHasher::hash_one(&random_state, now);
    hasher.update(h.to_le_bytes());
    let digest = hasher.finalize();
    digest[..16].iter().map(|b| format!("{:02x}", b)).collect()
}

fn load_or_create_pma_secret() -> String {
    let dir = workbench_home().join("data").join("phpmyadmin");
    let secret_path = dir.join(".blowfish_secret");
    if let Ok(existing) = fs::read_to_string(&secret_path) {
        let trimmed = existing.trim();
        if trimmed.len() == 32 && trimmed.chars().all(|c| c.is_ascii_alphanumeric()) {
            return trimmed.to_string();
        }
    }
    let secret = generate_random_secret_32();
    if fs::create_dir_all(&dir).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            if let Ok(mut f) = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&secret_path)
            {
                let _ = f.write_all(secret.as_bytes());
                let _ = fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o600));
            }
        }
        #[cfg(not(unix))]
        {
            let _ = fs::write(&secret_path, &secret);
        }
    }
    secret
}

/// Assigns a deterministic, reorder-invariant loopback port in `19100..29099` for each PHP site
/// based on a stable hash of its domain, so adding/editing/removing one site never shifts another site's port.
fn php_site_worker_ports(sites: &[LocalSite]) -> HashMap<String, u16> {
    const BASE_PORT: u16 = 19100;
    const SPAN: u16 = 10_000;

    let mut domains: Vec<String> = sites
        .iter()
        .filter(|s| {
            (s.server == "caddy" || s.server == "apache")
                && s.mode == "php"
                && validate_local_site(s).is_ok()
        })
        .map(|s| normalize_site_domain(&s.domain))
        .collect();
    domains.sort();
    domains.dedup();

    let mut map = HashMap::new();
    let mut used = std::collections::HashSet::new();
    for dom in domains {
        // FNV-1a 32-bit hash for stability across Rust versions & platforms
        let mut h: u32 = 0x811c_9dc5;
        for b in dom.as_bytes() {
            h ^= *b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        let mut offset = (h % (SPAN as u32)) as u16;
        while !used.insert(BASE_PORT + offset) {
            offset = (offset + 1) % SPAN;
        }
        map.insert(dom, BASE_PORT + offset);
    }
    map
}

fn resolve_project_php_binary(project_path: &str) -> Option<PathBuf> {
    // 1. Respect per-project .workbench.toml PHP pin first
    if let Ok(pins) = crate::runtimes::get_project_pins(project_path) {
        if let Some(ver) = pins.get("php").map(|v| v.trim().trim_start_matches('v')) {
            if !ver.is_empty() {
                if let Ok(base) = crate::runtimes::safe_runtime_install_dir("php", ver) {
                    for cand in [
                        base.join("php"),
                        base.join("bin/php"),
                        base.join("php.exe"),
                        base.join("bin/php.exe"),
                    ] {
                        if cand.is_file() {
                            return Some(cand);
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback to Workbench active PHP shim
    let shim_php = shims_dir().join(if cfg!(target_os = "windows") {
        "php.exe"
    } else {
        "php"
    });
    if shim_php.is_file() {
        return Some(shim_php);
    }

    // 3. Fallback to host PHP
    find_host_binary(&["php"]).map(PathBuf::from)
}

async fn stop_php_site_workers(sup: &SharedSupervisor) {
    let _workers_guard = php_workers_lock().lock().await;
    stop_php_site_workers_unlocked(sup).await;
}

async fn stop_php_site_workers_unlocked(sup: &SharedSupervisor) {
    let workers: Vec<RunningProcess> = {
        let mut guard = sup.lock().await;
        guard.site_workers.drain().map(|(_, p)| p).collect()
    };
    for mut proc_info in workers {
        if let Some(pid) = proc_info.pid {
            #[cfg(unix)]
            {
                // Signal the entire process group (-pid) so forked PHP_CLI_SERVER_WORKERS children exit too
                let pgid = format!("-{}", pid);
                let _ = tokio::process::Command::new("kill")
                    .args(["-TERM", &pgid])
                    .status()
                    .await;
            }
            #[cfg(target_os = "windows")]
            {
                let mut cmd = tokio::process::Command::new("taskkill");
                cmd.creation_flags(0x08000000);
                let _ = cmd.args(["/PID", &pid.to_string(), "/T", "/F"]).status().await;
            }
        }
        if tokio::time::timeout(Duration::from_secs(2), proc_info.child.wait())
            .await
            .is_err()
        {
            #[cfg(unix)]
            if let Some(pid) = proc_info.pid {
                let pgid = format!("-{}", pid);
                let _ = tokio::process::Command::new("kill")
                    .args(["-KILL", &pgid])
                    .status()
                    .await;
            }
            let _ = proc_info.child.kill().await;
            let _ = proc_info.child.wait().await;
        }
    }

    // Sweep any orphaned Workbench PHP workers (e.g. from a prior crash or update)
    // so stale workers never squat on 19100+ ports and serve the wrong site.
    #[cfg(unix)]
    {
        let _ = tokio::process::Command::new("pkill")
            .args(["-f", "workbench-php-router.php"])
            .status()
            .await;
    }
}

async fn sync_php_site_workers(sup: &SharedSupervisor, sites: &[LocalSite]) {
    let _workers_guard = php_workers_lock().lock().await;
    stop_php_site_workers_unlocked(sup).await;

    let ports = php_site_worker_ports(sites);
    if ports.is_empty() {
        return;
    }

    // Brief settle window so OS releases previously bound worker ports cleanly on rapid reloads
    tokio::time::sleep(Duration::from_millis(120)).await;

    let router_dir = workbench_home().join("data").join("caddy");
    let _ = fs::create_dir_all(&router_dir);
    let router_path = router_dir.join("workbench-php-router.php");
    let router_src = r#"<?php
if (strtolower($_SERVER['HTTP_X_FORWARDED_PROTO'] ?? '') === 'https') {
    $_SERVER['HTTPS'] = 'on';
    $_SERVER['SERVER_PORT'] = '443';
}
$uri = urldecode(parse_url($_SERVER['REQUEST_URI'] ?? '/', PHP_URL_PATH) ?? '/');
if (str_contains($uri, '\\') || str_contains($uri, "\0")) {
    http_response_code(404);
    return true;
}
$docRoot = realpath($_SERVER['DOCUMENT_ROOT'] ?? getcwd());
if ($docRoot !== false && $uri !== '/') {
    $file = realpath($docRoot . $uri);
    if ($file !== false && str_starts_with($file, $docRoot . DIRECTORY_SEPARATOR) && is_file($file)) {
        return false;
    }
}
$_SERVER['SCRIPT_NAME'] = '/index.php';
$wbViteOrigin = $_SERVER['HTTP_X_WORKBENCH_VITE_ORIGIN'] ?? '';
if ($wbViteOrigin !== '') {
    $wbViteOrigin = rtrim($wbViteOrigin, '/');
    $wbViteOriginEsc = str_replace('/', '\\/', $wbViteOrigin);
    ob_start(function (string $buffer) use ($wbViteOrigin, $wbViteOriginEsc): string {
        $ct = '';
        foreach (headers_list() as $h) {
            if (stripos($h, 'content-type:') === 0) {
                $ct = strtolower($h);
                break;
            }
        }
        if (
            $ct !== ''
            && !str_contains($ct, 'text/html')
            && !str_contains($ct, 'application/json')
            && !str_contains($ct, 'text/javascript')
        ) {
            return $buffer;
        }
        if (!str_contains($buffer, $wbViteOrigin) && !str_contains($buffer, $wbViteOriginEsc)) {
            return $buffer;
        }
        $out = str_replace($wbViteOrigin . '/', '/', $buffer);
        $out = str_replace($wbViteOrigin, '', $out);
        if (str_contains($out, $wbViteOriginEsc)) {
            $out = str_replace($wbViteOriginEsc . '\\/', '\\/', $out);
            $out = str_replace($wbViteOriginEsc, '', $out);
        }
        if ($out !== $buffer) {
            header_remove('Content-Length');
        }
        return $out;
    });
}
require ($docRoot !== false ? $docRoot : ($_SERVER['DOCUMENT_ROOT'] ?? getcwd())) . '/index.php';
"#;
    let _ = fs::write(&router_path, router_src);

    for site in sites {
        if (site.server != "caddy" && site.server != "apache")
            || site.mode != "php"
            || validate_local_site(site).is_err()
        {
            continue;
        }
        let key = normalize_site_domain(&site.domain);
        let Some(&worker_port) = ports.get(&key) else {
            continue;
        };
        let Some(php_bin) = resolve_project_php_binary(&site.project_path) else {
            let mut guard = sup.lock().await;
            guard.push_log(
                &site.server,
                format!("Skipped PHP worker for {}: no PHP binary installed.", site.domain),
            );
            continue;
        };
        let docroot = resolve_site_docroot(site);
        if !docroot.is_dir() {
            continue;
        }

        // On Windows, reap any orphaned Workbench PHP worker squatting on this site's port
        #[cfg(target_os = "windows")]
        if !check_port_available(worker_port) {
            let _ = tokio::task::spawn_blocking(move || {
                use std::os::windows::process::CommandExt;
                let script = format!(
                    "Get-CimInstance Win32_Process -Filter \"Name = 'php.exe'\" -ErrorAction SilentlyContinue | \
                     Where-Object {{ $_.CommandLine -like '*workbench-php-router.php*' -and $_.CommandLine -like '*127.0.0.1:{port}*' }} | \
                     ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}",
                    port = worker_port
                );
                let mut c = std::process::Command::new("powershell");
                c.creation_flags(0x08000000);
                let _ = c
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-WindowStyle",
                        "Hidden",
                        "-Command",
                        &script,
                    ])
                    .status();
            })
            .await;
        }

        let mut cmd = Command::new(&php_bin);
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let wb_php_root = workbench_home().join("runtimes").join("php");
        if php_bin.starts_with(&wb_php_root) {
            if let Some(parent) = php_bin.parent() {
                let php_base = if parent.file_name().and_then(|n| n.to_str()) == Some("bin") {
                    parent.parent().unwrap_or(parent)
                } else {
                    parent
                };
                let _ = crate::runtimes::php_ext::ensure_php_ini(php_base);
                cmd.env("PHPRC", php_base);
                let sep = if cfg!(target_os = "windows") { ";" } else { ":" };
                let existing = std::env::var("PATH").unwrap_or_default();
                cmd.env("PATH", format!("{}{}{}", php_base.display(), sep, existing));
            }
        }
        cmd.env("PHP_CLI_SERVER_WORKERS", "4")
            .args(["-S", &format!("127.0.0.1:{}", worker_port), "-t"])
            .arg(&docroot)
            .arg(&router_path)
            .current_dir(&site.project_path)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        if let Ok(mut child) = cmd.spawn() {
            let pid = child.id();
            if let Some(err) = child.stderr.take() {
                let sup_c = Arc::clone(sup);
                let target_svc = site.server.clone();
                let dom = site.domain.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(err).lines();
                    while let Ok(Some(line)) = reader.next_line().await {
                        if line.contains("Error") || line.contains("Fatal") || line.contains("Failed") {
                            let mut g = sup_c.lock().await;
                            g.push_log(&target_svc, format!("[php:{}] {}", dom, line));
                        }
                    }
                });
            }
            let mut guard = sup.lock().await;
            guard.push_log(
                &site.server,
                format!(
                    "Started PHP worker for {} on 127.0.0.1:{} ({})",
                    site.domain,
                    worker_port,
                    php_bin.display()
                ),
            );
            guard.site_workers.insert(
                key,
                RunningProcess {
                    child,
                    pid,
                    port: worker_port,
                },
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveViteTarget {
    pub raw_origin: String,
    pub upstream_addr: String,
    pub port: u16,
    pub is_https: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViteHotStatus {
    pub domain: String,
    /// "none" | "running" | "stale"
    pub state: String,
    pub raw_url: Option<String>,
    pub upstream_addr: Option<String>,
    pub port: Option<u16>,
    pub has_build: bool,
}

static LIVE_VITE_TARGETS: OnceLock<std::sync::Mutex<HashMap<String, LiveViteTarget>>> =
    OnceLock::new();

fn live_vite_targets_lock() -> &'static std::sync::Mutex<HashMap<String, LiveViteTarget>> {
    LIVE_VITE_TARGETS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub fn active_vite_targets() -> HashMap<String, LiveViteTarget> {
    live_vite_targets_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

fn parse_vite_hot_url(raw: &str, site_domain: &str) -> Option<(String, u16, bool)> {
    let trimmed = raw.trim().trim_end_matches('/');
    let (is_https, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else {
        return None;
    };
    if rest.is_empty()
        || rest.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'"' | b'\'' | b'{' | b'}' | b';')
        })
    {
        return None;
    }
    let (host, port_str) = if let Some(after_open) = rest.strip_prefix('[') {
        let (ipv6, after_close) = after_open.split_once(']')?;
        let port_str = after_close.strip_prefix(':')?;
        (ipv6, port_str)
    } else {
        rest.rsplit_once(':')?
    };
    let port: u16 = port_str.parse().ok()?;
    if port < 1024 {
        return None;
    }
    let site_norm = normalize_site_domain(site_domain);
    let site_host = site_norm.split(':').next().unwrap_or(&site_norm);
    let host_allowed = host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "0.0.0.0"
        || (!site_host.is_empty() && host.eq_ignore_ascii_case(site_host));
    if !host_allowed {
        return None;
    }
    Some((trimmed.to_string(), port, is_https))
}

fn find_site_vite_hot_file(site: &LocalSite) -> Option<PathBuf> {
    let docroot = resolve_site_docroot(site);
    let docroot_hot = docroot.join("hot");
    if docroot_hot.is_file() {
        return Some(docroot_hot);
    }
    let root = Path::new(&site.project_path);
    let public_hot = root.join("public").join("hot");
    if public_hot.is_file() {
        return Some(public_hot);
    }
    let root_hot = root.join("hot");
    if root_hot.is_file() {
        return Some(root_hot);
    }
    None
}

fn site_has_vite_build(site: &LocalSite) -> bool {
    let docroot = resolve_site_docroot(site);
    if docroot.join("build").join("manifest.json").is_file() {
        return true;
    }
    Path::new(&site.project_path)
        .join("public")
        .join("build")
        .join("manifest.json")
        .is_file()
}

fn probe_vite_upstream(port: u16, blocked_ports: &[u16]) -> Option<String> {
    if blocked_ports.contains(&port) {
        return None;
    }
    let timeout = Duration::from_millis(60);
    let v4 = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    if std::net::TcpStream::connect_timeout(&v4, timeout).is_ok() {
        return Some(format!("127.0.0.1:{}", port));
    }
    let v6 = std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port));
    if std::net::TcpStream::connect_timeout(&v6, timeout).is_ok() {
        return Some(format!("[::1]:{}", port));
    }
    None
}

fn blocked_vite_ports_for_config(cfg: &WorkbenchConfig) -> Vec<u16> {
    let caddy_port = cfg.service_ports.get("caddy").copied().unwrap_or(8080);
    let caddy_https = if caddy_port == 80 {
        443
    } else {
        caddy_port.saturating_add(363)
    };
    let mut blocked = vec![
        caddy_port,
        caddy_https,
        cfg.service_ports.get("apache").copied().unwrap_or(8081),
        cfg.service_ports.get("phpmyadmin").copied().unwrap_or(8088),
        2019,
    ];
    blocked.extend(php_site_worker_ports(&cfg.sites).into_values());
    blocked.extend(crate::share::active_share_ports().into_iter().map(|(_, p)| p));
    blocked
}

fn inspect_site_vite_hot_for_site(
    site: &LocalSite,
    blocked_ports: &[u16],
) -> (ViteHotStatus, Option<LiveViteTarget>) {
    let domain = normalize_site_domain(&site.domain);
    let has_build = site_has_vite_build(site);
    if site.mode != "php" {
        return (
            ViteHotStatus {
                domain,
                state: "none".to_string(),
                raw_url: None,
                upstream_addr: None,
                port: None,
                has_build,
            },
            None,
        );
    }
    let Some(hot_path) = find_site_vite_hot_file(site) else {
        return (
            ViteHotStatus {
                domain,
                state: "none".to_string(),
                raw_url: None,
                upstream_addr: None,
                port: None,
                has_build,
            },
            None,
        );
    };
    let raw = fs::read_to_string(&hot_path).unwrap_or_default();
    let Some((raw_origin, port, is_https)) = parse_vite_hot_url(&raw, &site.domain) else {
        let trimmed = raw.trim();
        return (
            ViteHotStatus {
                domain,
                state: "stale".to_string(),
                raw_url: if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                },
                upstream_addr: None,
                port: None,
                has_build,
            },
            None,
        );
    };
    if let Some(upstream_addr) = probe_vite_upstream(port, blocked_ports) {
        let target = LiveViteTarget {
            raw_origin: raw_origin.clone(),
            upstream_addr: upstream_addr.clone(),
            port,
            is_https,
        };
        (
            ViteHotStatus {
                domain,
                state: "running".to_string(),
                raw_url: Some(raw_origin),
                upstream_addr: Some(upstream_addr),
                port: Some(port),
                has_build,
            },
            Some(target),
        )
    } else {
        (
            ViteHotStatus {
                domain,
                state: "stale".to_string(),
                raw_url: Some(raw_origin),
                upstream_addr: None,
                port: Some(port),
                has_build,
            },
            None,
        )
    }
}

pub fn refresh_live_vite_targets_for_config(cfg: &WorkbenchConfig) -> bool {
    let blocked = blocked_vite_ports_for_config(cfg);
    let mut next_map: HashMap<String, LiveViteTarget> = HashMap::new();
    for site in &cfg.sites {
        if site.mode != "php" || validate_local_site(site).is_err() {
            continue;
        }
        let (status, live) = inspect_site_vite_hot_for_site(site, &blocked);
        if let Some(target) = live {
            next_map.insert(status.domain, target);
        }
    }
    let mut guard = live_vite_targets_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if *guard != next_map {
        *guard = next_map;
        true
    } else {
        false
    }
}

pub fn inspect_all_vite_hot_statuses() -> Vec<ViteHotStatus> {
    let Ok(cfg) = load_config() else {
        return Vec::new();
    };
    let blocked = blocked_vite_ports_for_config(&cfg);
    let mut statuses = Vec::new();
    let mut next_map: HashMap<String, LiveViteTarget> = HashMap::new();
    for site in &cfg.sites {
        if site.mode != "php" || validate_local_site(site).is_err() {
            continue;
        }
        let (status, live) = inspect_site_vite_hot_for_site(site, &blocked);
        if let Some(target) = live {
            next_map.insert(status.domain.clone(), target);
        }
        statuses.push(status);
    }
    let mut guard = live_vite_targets_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    *guard = next_map;
    statuses
}

pub fn inspect_site_vite_hot(domain: &str) -> ViteHotStatus {
    let target = normalize_site_domain(domain);
    let Ok(cfg) = load_config() else {
        return ViteHotStatus {
            domain: target,
            state: "none".to_string(),
            raw_url: None,
            upstream_addr: None,
            port: None,
            has_build: false,
        };
    };
    let Some(site) = cfg
        .sites
        .iter()
        .find(|s| normalize_site_domain(&s.domain) == target)
    else {
        return ViteHotStatus {
            domain: target,
            state: "none".to_string(),
            raw_url: None,
            upstream_addr: None,
            port: None,
            has_build: false,
        };
    };
    let blocked = blocked_vite_ports_for_config(&cfg);
    let (status, live) = inspect_site_vite_hot_for_site(site, &blocked);
    let mut guard = live_vite_targets_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(t) = live {
        guard.insert(status.domain.clone(), t);
    } else {
        guard.remove(&status.domain);
    }
    status
}

pub fn clear_stale_vite_hot(domain: &str) -> Result<ViteHotStatus, String> {
    let target = normalize_site_domain(domain);
    let cfg = load_config()?;
    let site = cfg
        .sites
        .iter()
        .find(|s| normalize_site_domain(&s.domain) == target)
        .ok_or_else(|| format!("Site '{}' not found.", domain))?;
    let blocked = blocked_vite_ports_for_config(&cfg);
    let (status, _) = inspect_site_vite_hot_for_site(site, &blocked);
    if status.state == "running" {
        return Err(format!(
            "Vite dev server is actively running on port {} for {}. Stop `npm run dev` before removing public/hot.",
            status.port.unwrap_or(5173),
            status.domain
        ));
    }
    if let Some(hot_path) = find_site_vite_hot_file(site) {
        fs::remove_file(&hot_path)
            .map_err(|e| format!("Failed removing {}: {}", hot_path.display(), e))?;
    }
    refresh_live_vite_targets_for_config(&cfg);
    let (after, _) = inspect_site_vite_hot_for_site(site, &blocked);
    Ok(after)
}

pub fn generate_caddyfile(
    port: u16,
    sites: &[LocalSite],
    pma_port: u16,
    apache_port: u16,
) -> String {
    let lan_ip = get_local_lan_ip();
    let vite_targets = active_vite_targets();
    generate_caddyfile_with_options(
        port,
        sites,
        pma_port,
        apache_port,
        lan_ip.as_deref(),
        &vite_targets,
    )
}

pub fn generate_caddyfile_with_lan_ip(
    port: u16,
    sites: &[LocalSite],
    pma_port: u16,
    apache_port: u16,
    lan_ip: Option<&str>,
) -> String {
    let empty_vite = HashMap::new();
    generate_caddyfile_with_options(port, sites, pma_port, apache_port, lan_ip, &empty_vite)
}

pub fn generate_caddyfile_with_options(
    port: u16,
    sites: &[LocalSite],
    pma_port: u16,
    apache_port: u16,
    lan_ip: Option<&str>,
    vite_targets: &HashMap<String, LiveViteTarget>,
) -> String {
    let mut out = String::new();
    out.push_str("# Auto-generated by Workbench — do not edit manually\n");
    out.push_str("{\n\tauto_https disable_redirects\n}\n\n");

    let valid_caddy_sites: Vec<&LocalSite> = sites
        .iter()
        .filter(|s| s.server == "caddy" && validate_local_site(s).is_ok())
        .collect();
    let valid_apache_sites: Vec<&LocalSite> = sites
        .iter()
        .filter(|s| s.server == "apache" && validate_local_site(s).is_ok())
        .collect();
    let php_ports = php_site_worker_ports(sites);

    let https_port = if port == 80 { 443 } else { port.saturating_add(363) };
    let lan_exposed_site = valid_caddy_sites.iter().find(|s| s.expose_lan).copied();

    const CADDY_LOOPBACK_GUARD: &str =
        "\t@not_loopback not remote_ip 127.0.0.1 ::1\n\trespond @not_loopback \"Forbidden\" 403\n";

    out.push_str(&format!(
        "http://127.0.0.1:{} {{\n{}\trespond \"Workbench Caddy is running ({} sites linked)\" 200\n}}\n\n",
        port,
        CADDY_LOOPBACK_GUARD,
        valid_caddy_sites.len() + valid_apache_sites.len()
    ));

    if let Some(lan_site) = lan_exposed_site {
        if let Some(ip) = lan_ip {
            let dom = normalize_site_domain(&lan_site.domain);
            let vite = vite_targets.get(&dom);
            out.push_str(&format!("# LAN-exposed site: {}\n", dom));
            out.push_str(&format!("http://{}:{} {{\n", ip, port));
            write_caddy_site_body(&mut out, lan_site, &php_ports, false, vite, false);
            out.push_str("}\n\n");
        }
    }

    out.push_str(&format!(
        "http://phpmyadmin.test:{} {{\n{}\treverse_proxy 127.0.0.1:{}\n}}\n\n",
        port, CADDY_LOOPBACK_GUARD, pma_port
    ));
    out.push_str(&format!(
        "https://phpmyadmin.test:{} {{\n\ttls internal\n{}\treverse_proxy 127.0.0.1:{} {{\n\t\theader_up X-Forwarded-Proto https\n\t\theader_up X-Forwarded-Port 443\n\t}}\n}}\n\n",
        https_port, CADDY_LOOPBACK_GUARD, pma_port
    ));

    // Public shares (see share.rs): one loopback listener per shared site that matches any Host.
    for (domain, share_port) in crate::share::active_share_ports() {
        let share_dom = normalize_site_domain(&domain);
        if let Some(site) = valid_caddy_sites
            .iter()
            .find(|s| normalize_site_domain(&s.domain) == share_dom)
        {
            let dom = normalize_site_domain(&site.domain);
            let vite = vite_targets.get(&dom);
            out.push_str(&format!(
                "# Public share: {}\nhttp://:{} {{\n\tbind 127.0.0.1\n",
                dom, share_port
            ));
            write_share_guards_for_site(&mut out, site.mode == "proxy" || vite.is_some());
            // Shares are always https for visitors (Cloudflare terminates TLS), and Caddy would
            // otherwise overwrite the forwarded scheme with its own http.
            write_caddy_site_body(&mut out, site, &php_ports, true, vite, true);
            out.push_str("}\n\n");
        } else if let Some(site) = valid_apache_sites
            .iter()
            .find(|s| normalize_site_domain(&s.domain) == share_dom)
        {
            let dom = normalize_site_domain(&site.domain);
            let vite = vite_targets.get(&dom);
            let domain_only = dom.split(':').next().unwrap_or(&dom);
            out.push_str(&format!(
                "# Public share: {}\nhttp://:{} {{\n\tbind 127.0.0.1\n",
                domain_only, share_port
            ));
            write_share_guards_for_site(&mut out, vite.is_some());
            if let Some(v) = vite {
                write_vite_proxy_handlers(&mut out, v, true);
                out.push_str(&format!(
                    "\thandle {{\n\t\treverse_proxy 127.0.0.1:{} {{\n\t\t\theader_up Host {}\n\t\t\theader_up X-Forwarded-Host {{http.request.host}}\n\t\t\theader_up X-Forwarded-Proto https\n\t\t\theader_up X-Forwarded-Port 443\n\t\t}}\n\t}}\n}}\n\n",
                    apache_port, domain_only
                ));
            } else {
                out.push_str(&format!(
                    "\treverse_proxy 127.0.0.1:{} {{\n\t\theader_up Host {}\n\t\theader_up X-Forwarded-Host {{http.request.host}}\n\t\theader_up X-Forwarded-Proto https\n\t\theader_up X-Forwarded-Port 443\n\t}}\n}}\n\n",
                    apache_port, domain_only
                ));
            }
        }
    }

    for site in valid_caddy_sites {
        let dom = normalize_site_domain(&site.domain);
        let vite = vite_targets.get(&dom);
        let host = if dom.contains(':') {
            dom.clone()
        } else {
            format!("http://{}:{}", dom, port)
        };
        out.push_str(&format!("{} {{\n", host));
        if !site.expose_lan {
            out.push_str(CADDY_LOOPBACK_GUARD);
        }
        write_caddy_site_body(&mut out, site, &php_ports, false, vite, false);
        out.push_str("}\n\n");

        if site.https {
            let domain_only = dom.split(':').next().unwrap_or(&dom);
            out.push_str(&format!("https://{}:{} {{\n", domain_only, https_port));
            out.push_str("\ttls internal\n");
            if !site.expose_lan {
                out.push_str(CADDY_LOOPBACK_GUARD);
            }
            write_caddy_site_body(&mut out, site, &php_ports, true, vite, false);
            out.push_str("}\n\n");
        }
    }

    // Reverse-proxy Apache sites through Caddy so both Caddy and Apache .test domains
    // work simultaneously with optional automatic HTTPS.
    for site in valid_apache_sites {
        let dom = normalize_site_domain(&site.domain);
        let vite = vite_targets.get(&dom);
        let domain_only = dom.split(':').next().unwrap_or(&dom);
        out.push_str(&format!(
            "# Apache-backed site: {}\nhttp://{}:{} {{\n",
            domain_only, domain_only, port
        ));
        if !site.expose_lan {
            out.push_str(CADDY_LOOPBACK_GUARD);
        }
        if let Some(v) = vite {
            write_vite_proxy_handlers(&mut out, v, false);
            out.push_str(&format!(
                "\thandle {{\n\t\treverse_proxy 127.0.0.1:{} {{\n\t\t\theader_up Host {{http.request.host}}\n\t\t}}\n\t}}\n}}\n\n",
                apache_port
            ));
        } else {
            out.push_str(&format!(
                "\treverse_proxy 127.0.0.1:{} {{\n\t\theader_up Host {{http.request.host}}\n\t}}\n}}\n\n",
                apache_port
            ));
        }
        if site.https {
            out.push_str(&format!("https://{}:{} {{\n\ttls internal\n", domain_only, https_port));
            if !site.expose_lan {
                out.push_str(CADDY_LOOPBACK_GUARD);
            }
            if let Some(v) = vite {
                write_vite_proxy_handlers(&mut out, v, false);
                out.push_str(&format!(
                    "\thandle {{\n\t\treverse_proxy 127.0.0.1:{} {{\n\t\t\theader_up Host {{http.request.host}}\n\t\t\theader_up X-Forwarded-Proto https\n\t\t\theader_up X-Forwarded-Port 443\n\t\t}}\n\t}}\n}}\n\n",
                    apache_port
                ));
            } else {
                out.push_str(&format!(
                    "\treverse_proxy 127.0.0.1:{} {{\n\t\theader_up Host {{http.request.host}}\n\t\theader_up X-Forwarded-Proto https\n\t\theader_up X-Forwarded-Port 443\n\t}}\n}}\n\n",
                    apache_port
                ));
            }
        }
    }

    out
}

/// What a public share never serves, whatever the app does: dotfiles (`.env`, `.git`, …, but not
/// `/.well-known/`) and the development tools Laravel apps mount in local environments. Shared
/// requests are also kept out of search engines.
#[cfg_attr(not(test), allow(dead_code))]
fn write_share_guards(out: &mut String) {
    write_share_guards_for_site(out, false);
}

fn write_share_guards_for_site(out: &mut String, allow_vite_deps: bool) {
    out.push_str("\t@wb_backslash path_regexp wbbs \\x5c\n\trespond @wb_backslash 404\n");
    out.push_str("\t@wb_dotfiles {\n\t\tnot path /.well-known/*\n");
    if allow_vite_deps {
        out.push_str("\t\tnot path /node_modules/.vite/*\n");
    }
    out.push_str("\t\tpath_regexp wbdot (^|[/\\x5c])\\.[^/\\x5c]\n\t}\n\trespond @wb_dotfiles 404\n");
    out.push_str(
        "\t@wb_sensitive {\n\t\tpath /storage/logs/* *.sqlite* *.db *.sql *.bak\n\t}\n\trespond @wb_sensitive 404\n",
    );
    out.push_str(
        "\t@wb_devtools path /telescope /telescope/* /horizon /horizon/* /pulse /pulse/* /_debugbar /_debugbar/* /_ignition /_ignition/* /clockwork /clockwork/* /__clockwork /__clockwork/* /log-viewer /log-viewer/* /_boost /_boost/* /browser-logs /browser-logs/*\n\trespond @wb_devtools 404\n",
    );
    out.push_str("\theader X-Robots-Tag \"noindex, nofollow\"\n");
}

fn write_vite_proxy_handlers(out: &mut String, vite: &LiveViteTarget, is_share: bool) {
    if is_share {
        // Deliberately omit /@fs/* on public shares so Vite's filesystem endpoint cannot be probed remotely.
        out.push_str(
            "\t@wb_vite path /@vite/* /@id/* /@react-refresh /__vite_ping /resources/* /node_modules/*\n",
        );
    } else {
        out.push_str(
            "\t@wb_vite path /@vite/* /@fs/* /@id/* /@react-refresh /__vite_ping /resources/* /node_modules/*\n",
        );
    }
    out.push_str(
        "\t@wb_vite_ws {\n\t\theader Connection *Upgrade*\n\t\theader Upgrade websocket\n\t\theader Sec-WebSocket-Protocol *vite-hmr*\n\t}\n",
    );
    let upstream = if vite.is_https {
        format!("https://{}", vite.upstream_addr)
    } else {
        vite.upstream_addr.clone()
    };
    let tls_block = if vite.is_https {
        "\t\t\ttransport http {\n\t\t\t\ttls_insecure_skip_verify\n\t\t\t}\n"
    } else {
        ""
    };
    out.push_str(&format!(
        "\thandle @wb_vite {{\n\t\treverse_proxy {} {{\n{}\t\t\theader_up Host localhost:{}\n\t\t}}\n\t}}\n",
        upstream, tls_block, vite.port
    ));
    out.push_str(&format!(
        "\thandle @wb_vite_ws {{\n\t\treverse_proxy {} {{\n{}\t\t\theader_up Host localhost:{}\n\t\t}}\n\t}}\n",
        upstream, tls_block, vite.port
    ));
}

fn write_caddy_site_body(
    out: &mut String,
    site: &LocalSite,
    php_ports: &HashMap<String, u16>,
    is_https: bool,
    vite: Option<&LiveViteTarget>,
    is_share: bool,
) {
    if site.mode == "proxy" {
        let target_port = site.proxy_port.unwrap_or(5173);
        out.push_str(&format!(
            "\treverse_proxy 127.0.0.1:{} [::1]:{} {{\n\t\tlb_policy first\n\t\tfail_duration 5s\n",
            target_port, target_port
        ));
        if is_https {
            out.push_str("\t\theader_up X-Forwarded-Proto https\n\t\theader_up X-Forwarded-Port 443\n");
        }
        out.push_str("\t}\n");
    } else if site.mode == "php" {
        let worker_port = php_ports
            .get(&normalize_site_domain(&site.domain))
            .copied()
            .unwrap_or(19100);
        if let Some(v) = vite {
            write_vite_proxy_handlers(out, v, is_share);
            out.push_str(&format!(
                "\thandle {{\n\t\treverse_proxy 127.0.0.1:{} {{\n\t\t\theader_up X-Workbench-Vite-Origin \"{}\"\n",
                worker_port, v.raw_origin
            ));
            if is_https {
                out.push_str(
                    "\t\t\theader_up X-Forwarded-Proto https\n\t\t\theader_up X-Forwarded-Port 443\n",
                );
            }
            out.push_str("\t\t}\n\t}\n");
        } else {
            out.push_str(&format!(
                "\treverse_proxy 127.0.0.1:{} {{\n\t\theader_up -X-Workbench-Vite-Origin\n",
                worker_port
            ));
            if is_https {
                out.push_str(
                    "\t\theader_up X-Forwarded-Proto https\n\t\theader_up X-Forwarded-Port 443\n",
                );
            }
            out.push_str("\t}\n");
        }
    } else {
        let root = resolve_site_docroot(site);
        out.push_str(&format!("\troot * \"{}\"\n", config_path_str(&root)));
        out.push_str("\tfile_server\n");
    }
}

fn detect_apache_modules_dir(httpd_bin: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(prefix) = httpd_bin.parent().and_then(|p| p.parent()) {
        candidates.push(prefix.join("lib/httpd/modules"));
        candidates.push(prefix.join("libexec/apache2"));
        candidates.push(prefix.join("modules"));
        candidates.push(prefix.join("lib/apache2/modules"));
        candidates.push(prefix.join("lib64/httpd/modules"));
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from("/usr/libexec/apache2"));
        candidates.push(PathBuf::from("/opt/homebrew/lib/httpd/modules"));
    }
    #[cfg(target_os = "linux")]
    {
        candidates.push(PathBuf::from("/usr/lib/apache2/modules"));
        candidates.push(PathBuf::from("/usr/lib64/httpd/modules"));
        candidates.push(PathBuf::from("/usr/lib/httpd/modules"));
    }
    candidates.into_iter().find(|p| p.is_dir())
}

pub fn generate_apache_conf_for_runtime(
    port: u16,
    sites: &[LocalSite],
    modules_dir: Option<&Path>,
    data_dir: Option<&Path>,
) -> String {
    let valid_apache_sites: Vec<&LocalSite> = sites
        .iter()
        .filter(|s| s.server == "apache" && validate_local_site(s).is_ok())
        .collect();
    let any_lan = valid_apache_sites.iter().any(|s| s.expose_lan);
    let bind_addr = if any_lan { "0.0.0.0" } else { "127.0.0.1" };
    let vhost_addr = if any_lan { "*" } else { "127.0.0.1" };

    let mut out = String::new();
    out.push_str("# Auto-generated by Workbench — Apache virtual hosts\n");

    if let Some(mod_dir) = modules_dir {
        // Load exactly one MPM module (required by Apache 2.4+)
        let mpm_candidates = [
            ("mpm_event_module", "mod_mpm_event.so"),
            ("mpm_prefork_module", "mod_mpm_prefork.so"),
            ("mpm_worker_module", "mod_mpm_worker.so"),
        ];
        for (sym, file) in mpm_candidates {
            let p = mod_dir.join(file);
            if p.is_file() {
                out.push_str(&format!("LoadModule {} \"{}\"\n", sym, config_path_str(&p)));
                break;
            }
        }
        for (sym, file) in [
            ("unixd_module", "mod_unixd.so"),
            ("authz_core_module", "mod_authz_core.so"),
            ("dir_module", "mod_dir.so"),
            ("mime_module", "mod_mime.so"),
            ("rewrite_module", "mod_rewrite.so"),
            ("log_config_module", "mod_log_config.so"),
            ("proxy_module", "mod_proxy.so"),
            ("proxy_http_module", "mod_proxy_http.so"),
        ] {
            let p = mod_dir.join(file);
            if p.is_file() {
                out.push_str(&format!("LoadModule {} \"{}\"\n", sym, config_path_str(&p)));
            }
        }
        out.push('\n');
    }

    if let Some(dd) = data_dir {
        out.push_str(&format!(
            "PidFile \"{}\"\n",
            config_path_str(&dd.join("httpd.pid"))
        ));
        out.push_str(&format!(
            "ErrorLog \"{}\"\n",
            config_path_str(&dd.join("error.log"))
        ));
        out.push_str(&format!("DocumentRoot \"{}\"\n", config_path_str(dd)));
        // Ensure mod_mime has a valid TypesConfig even when /opt/homebrew/etc/httpd/mime.types is absent
        let mime_path = dd.join("mime.types");
        if !mime_path.is_file() {
            let _ = fs::write(
                &mime_path,
                "text/html html htm\ntext/css css\ntext/javascript js mjs\napplication/json json\nimage/svg+xml svg\nimage/png png\nimage/jpeg jpg jpeg\nimage/webp webp\nimage/x-icon ico\nfont/woff2 woff2\nfont/woff woff\napplication/pdf pdf\n",
            );
        }
        out.push_str(&format!("TypesConfig \"{}\"\n", config_path_str(&mime_path)));
    }

    out.push_str(&format!("Listen {}:{}\n", bind_addr, port));
    out.push_str("ServerName localhost\n");
    out.push_str("DirectoryIndex index.php index.html\n\n");

    // Default catch-all vhost so unmatched Host headers never silently fall back to the first project
    out.push_str(&format!("<VirtualHost {}:{}>\n", vhost_addr, port));
    out.push_str("    ServerName _default_\n");
    out.push_str("    ErrorDocument 403 \"Workbench: No Apache site matched this host.\"\n");
    out.push_str("    <Location />\n");
    out.push_str("        Require all denied\n");
    out.push_str("    </Location>\n");
    out.push_str("</VirtualHost>\n\n");

    let php_ports = php_site_worker_ports(sites);
    let has_proxy_mods = modules_dir
        .map(|m| m.join("mod_proxy.so").is_file() && m.join("mod_proxy_http.so").is_file())
        .unwrap_or(false);

    for site in valid_apache_sites {
        let dom = normalize_site_domain(&site.domain);
        let root = resolve_site_docroot(site);
        out.push_str(&format!("<VirtualHost {}:{}>\n", vhost_addr, port));
        out.push_str(&format!("    ServerName {}\n", dom));
        out.push_str(&format!("    DocumentRoot \"{}\"\n", config_path_str(&root)));
        out.push_str(&format!("    <Directory \"{}\">\n", config_path_str(&root)));
        out.push_str("        AllowOverride All\n");
        out.push_str("        Require all granted\n");
        out.push_str("    </Directory>\n");
        if has_proxy_mods && site.mode == "php" {
            if let Some(&worker_port) = php_ports.get(&dom) {
                out.push_str("    ProxyPreserveHost On\n");
                out.push_str(&format!("    ProxyPass / http://127.0.0.1:{}/\n", worker_port));
                out.push_str(&format!(
                    "    ProxyPassReverse / http://127.0.0.1:{}/\n",
                    worker_port
                ));
            }
        } else if has_proxy_mods && site.mode == "proxy" {
            let target_port = site.proxy_port.unwrap_or(5173);
            out.push_str("    ProxyPreserveHost On\n");
            out.push_str(&format!("    ProxyPass / http://127.0.0.1:{}/\n", target_port));
            out.push_str(&format!(
                "    ProxyPassReverse / http://127.0.0.1:{}/\n",
                target_port
            ));
        }
        out.push_str("</VirtualHost>\n\n");
    }

    out
}

pub fn generate_apache_conf(port: u16, sites: &[LocalSite]) -> String {
    generate_apache_conf_for_runtime(port, sites, None, None)
}

pub fn generate_phpmyadmin_config(mariadb_ports: &[(String, u16)]) -> String {
    let secret = load_or_create_pma_secret();
    let mut out = String::new();
    out.push_str("<?php\n");
    out.push_str("// Auto-generated by Workbench\n");
    out.push_str(&format!(
        "$cfg['blowfish_secret'] = '{}';\n",
        escape_php_single_quoted(&secret)
    ));
    out.push_str("$cfg['ExecTimeLimit'] = 600;\n");
    out.push_str("$cfg['MemoryLimit'] = '1024M';\n\n");

    let servers: Vec<(String, u16)> = if mariadb_ports.is_empty() {
        vec![("MariaDB (Local)".to_string(), 3306)]
    } else {
        mariadb_ports.to_vec()
    };

    for (idx, (label, port)) in servers.iter().enumerate() {
        let i = idx + 1;
        out.push_str(&format!(
            "$cfg['Servers'][{}]['verbose'] = '{}';\n",
            i,
            escape_php_single_quoted(label)
        ));
        out.push_str(&format!("$cfg['Servers'][{}]['host'] = '127.0.0.1';\n", i));
        out.push_str(&format!("$cfg['Servers'][{}]['port'] = '{}';\n", i, port));
        out.push_str(&format!("$cfg['Servers'][{}]['auth_type'] = 'cookie';\n", i));
        out.push_str(&format!(
            "$cfg['Servers'][{}]['AllowNoPassword'] = true;\n\n",
            i
        ));
    }

    out
}

pub async fn start_service(
    app: &AppHandle,
    sup: &SharedSupervisor,
    service_id: &str,
    override_port: Option<u16>,
) -> Result<ServiceStatusInfo, String> {
    let op_lock = service_op_lock(service_id);
    let _op_guard = op_lock.lock().await;
    start_service_unlocked(app, sup, service_id, override_port).await
}

async fn start_service_unlocked(
    app: &AppHandle,
    sup: &SharedSupervisor,
    service_id: &str,
    override_port: Option<u16>,
) -> Result<ServiceStatusInfo, String> {
    let meta = BUILTIN_SERVICES
        .iter()
        .find(|s| s.id == service_id)
        .ok_or_else(|| format!("Unknown service: {}", service_id))?;

    let cfg = if let Some(p) = override_port {
        modify_config(|c| {
            c.service_ports.insert(service_id.to_string(), p);
            Ok((c.clone(), true))
        })?
    } else {
        load_config()?
    };
    if cfg.disabled_services.iter().any(|d| d == service_id) {
        return Err(format!(
            "{} is disabled. Enable it in Services or Settings first.",
            meta.name
        ));
    }
    let port = override_port
        .or_else(|| cfg.service_ports.get(service_id).copied())
        .unwrap_or(meta.default_port);

    {
        let guard = sup.lock().await;
        if guard.running.contains_key(service_id) {
            return Err(format!("{} is already running", meta.name));
        }
    }

    if !check_port_available(port) {
        return Err(format!(
            "Port {} is already in use by another process. Change the port or stop the conflicting process.",
            port
        ));
    }

    let installed_versions = list_installed_service_versions(service_id);
    let active_ver = resolve_active_service_version(service_id, &cfg, &installed_versions);
    let data_ver_hint = active_ver.as_deref().unwrap_or("");
    let data_dir = service_data_dir(service_id, data_ver_hint);
    fs::create_dir_all(&data_dir).map_err(|e| format!("Failed creating data dir: {}", e))?;

    let mut cmd = match service_id {
        "caddy" => {
            let bin = active_ver
                .as_deref()
                .and_then(|v| managed_binary_for_service("caddy", v))
                .or_else(|| host_binary_for_service("caddy").map(PathBuf::from))
                .ok_or_else(|| "Caddy is not installed. Click Install first.".to_string())?;
            sync_php_site_workers(sup, &cfg.sites).await;
            let cfg_for_vite = cfg.clone();
            let _ = tokio::task::spawn_blocking(move || {
                refresh_live_vite_targets_for_config(&cfg_for_vite);
            })
            .await;
            let pma_port = cfg.service_ports.get("phpmyadmin").copied().unwrap_or(8088);
            let apache_port = cfg.service_ports.get("apache").copied().unwrap_or(8081);
            let caddyfile = data_dir.join("Caddyfile");
            write_caddyfile_atomic(
                &caddyfile,
                &generate_caddyfile(port, &cfg.sites, pma_port, apache_port),
            )?;
            let mut c = Command::new(bin);
            c.args(["run", "--config"]).arg(&caddyfile);
            c
        }
        "phpmyadmin" => {
            let pma_ver = active_ver
                .as_deref()
                .ok_or_else(|| "phpMyAdmin is not installed. Click Install first.".to_string())?;
            let pma_dir = service_install_dir("phpmyadmin", pma_ver);
            if !pma_dir.join("index.php").is_file() {
                return Err("phpMyAdmin is not installed. Click Install first.".to_string());
            }
            let mariadb_port = cfg.service_ports.get("mariadb").copied().unwrap_or(3306);
            let config_inc = pma_dir.join("config.inc.php");
            fs::write(
                &config_inc,
                generate_phpmyadmin_config(&[("MariaDB".to_string(), mariadb_port)]),
            )
            .map_err(|e| format!("Failed writing phpMyAdmin config.inc.php: {}", e))?;

            // Prefer Workbench PHP shim, fallback to host php
            let shim_php = shims_dir().join(if cfg!(target_os = "windows") {
                "php.exe"
            } else {
                "php"
            });
            let php_bin = if shim_php.is_file() {
                shim_php
            } else {
                find_host_binary(&["php"])
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        "PHP is required to serve phpMyAdmin. Install PHP in Runtimes first."
                            .to_string()
                    })?
            };
            let mut c = Command::new(php_bin);
            #[cfg(unix)]
            c.process_group(0);
            c.env("PHP_CLI_SERVER_WORKERS", "4")
                .args([
                    "-d",
                    "upload_max_filesize=512M",
                    "-d",
                    "post_max_size=512M",
                    "-d",
                    "memory_limit=1024M",
                    "-d",
                    "max_execution_time=600",
                    "-d",
                    "max_input_time=600",
                    "-d",
                    "max_input_vars=10000",
                    "-S",
                    &format!("127.0.0.1:{}", port),
                    "-t",
                ])
                .arg(&pma_dir);
            c
        }
        "redis" => {
            let managed_bin = active_ver
                .as_deref()
                .and_then(|v| managed_binary_for_service("redis", v));
            #[cfg(target_os = "linux")]
            let managed_install = managed_bin
                .as_ref()
                .and(active_ver.as_deref())
                .map(|v| service_install_dir("redis", v));
            let bin = managed_bin
                .or_else(|| host_binary_for_service("redis").map(PathBuf::from))
                .ok_or_else(|| {
                    "Redis binary not found. Install Redis via Workbench or Homebrew/apt."
                        .to_string()
                })?;
            let conf = data_dir.join("redis.conf");
            fs::write(
                &conf,
                format!(
                    "bind 127.0.0.1\nport {}\ndir \"{}\"\nappendonly no\nsave \"\"\n",
                    port,
                    config_path_str(&data_dir)
                ),
            )
            .map_err(|e| format!("Failed writing redis.conf: {}", e))?;
            let mut c = Command::new(bin);
            #[cfg(target_os = "linux")]
            if let Some(ref dir) = managed_install {
                apply_managed_linux_ld_path(&mut c, dir);
            }
            c.arg(&conf);
            c
        }
        "mariadb" => {
            let managed_bin = active_ver
                .as_deref()
                .and_then(|v| managed_binary_for_service("mariadb", v));
            let managed_basedir = managed_bin
                .as_ref()
                .and(active_ver.as_deref())
                .map(|v| service_install_dir("mariadb", v));
            let bin = managed_bin
                .or_else(|| host_binary_for_service("mariadb").map(PathBuf::from))
                .ok_or_else(|| {
                    "MariaDB binary not found. Install MariaDB via Workbench or Homebrew/apt."
                        .to_string()
                })?;

            let mysql_sys = data_dir.join("mysql");
            if !mysql_sys.is_dir() {
                // Clean any partial InnoDB/Aria files from an aborted earlier startup before initializing
                if let Ok(entries) = fs::read_dir(&data_dir) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.is_dir() {
                            let _ = fs::remove_dir_all(&p);
                        } else {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
                let init_bin = bin
                    .parent()
                    .and_then(|p| {
                        #[cfg(target_os = "windows")]
                        let names = ["mariadb-install-db.exe", "mysql_install_db.exe"];
                        #[cfg(not(target_os = "windows"))]
                        let names = ["mariadb-install-db", "mysql_install_db"];
                        names.into_iter().map(|n| p.join(n)).find(|c| c.is_file())
                    })
                    .or_else(|| {
                        find_host_binary(&["mariadb-install-db", "mysql_install_db"])
                            .map(PathBuf::from)
                    });
                if let Some(init) = init_bin {
                    let base_clone = managed_basedir.clone();
                    let data_clone = data_dir.clone();
                    let out = tokio::task::spawn_blocking(move || {
                        let mut init_cmd = std::process::Command::new(init);
                        #[cfg(windows)]
                        {
                            use std::os::windows::process::CommandExt;
                            init_cmd.creation_flags(0x08000000);
                        }
                        #[cfg(target_os = "windows")]
                        {
                            let _ = &base_clone;
                            init_cmd.arg(format!("--datadir={}", data_clone.display()));
                        }
                        #[cfg(not(target_os = "windows"))]
                        {
                            if let Some(ref base) = base_clone {
                                init_cmd.arg(format!("--basedir={}", base.display()));
                                #[cfg(target_os = "linux")]
                                if let Some(ld) = build_managed_linux_ld_path(base) {
                                    init_cmd.env("LD_LIBRARY_PATH", ld);
                                }
                            }
                            init_cmd
                                .arg(format!("--datadir={}", data_clone.display()))
                                .arg("--auth-root-authentication-method=normal")
                                .arg("--skip-test-db");
                        }
                        init_cmd.output()
                    })
                    .await
                    .map_err(|e| format!("MariaDB init task failed: {}", e))?
                    .map_err(|e| format!("Failed running mariadb-install-db: {}", e))?;
                    if !out.status.success() {
                        let err = format!(
                            "{}\n{}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        );
                        return Err(format!(
                            "MariaDB datadir initialization failed: {}",
                            err.trim()
                        ));
                    }
                }
            }

            // Auto-configure Workbench's Databases tab so managed MariaDB connects automatically
            let _ = modify_config(|c| {
                let mut changed = false;
                if let Some(local) = c.db_servers.iter_mut().find(|s| s.id == "local-mariadb") {
                    if local.port != port {
                        local.port = port;
                        local.name = format!("Local MariaDB ({})", port);
                        changed = true;
                    }
                } else if !c.db_servers.iter().any(|s| {
                    s.engine == "mariadb"
                        && (s.host == "127.0.0.1" || s.host == "localhost")
                        && s.port == port
                }) {
                    c.db_servers.insert(
                        0,
                        DbServerProfile {
                            id: "local-mariadb".to_string(),
                            name: format!("Local MariaDB ({})", port),
                            engine: "mariadb".to_string(),
                            host: "127.0.0.1".to_string(),
                            port,
                            username: "root".to_string(),
                            password: String::new(),
                        },
                    );
                    changed = true;
                }
                Ok(((), changed))
            });

            let mut c = Command::new(bin);
            if let Some(ref base) = managed_basedir {
                c.arg(format!("--basedir={}", base.display()));
                #[cfg(target_os = "linux")]
                apply_managed_linux_ld_path(&mut c, base);
            }
            c.arg(format!("--datadir={}", data_dir.display()))
                .arg(format!("--port={}", port))
                .arg("--bind-address=127.0.0.1")
                .arg("--max-allowed-packet=512M")
                .arg(format!("--pid-file={}", data_dir.join("mariadb.pid").display()))
                .arg("--console");
            #[cfg(unix)]
            c.arg(format!("--socket={}", data_dir.join("mariadb.sock").display()));
            c
        }
        "postgresql" => {
            let managed_bin = active_ver
                .as_deref()
                .and_then(|v| managed_binary_for_service("postgresql", v));
            #[cfg(target_os = "linux")]
            let managed_install = managed_bin
                .as_ref()
                .and(active_ver.as_deref())
                .map(|v| service_install_dir("postgresql", v));
            let bin = managed_bin
                .or_else(|| host_binary_for_service("postgresql").map(PathBuf::from))
                .ok_or_else(|| {
                    "PostgreSQL binary not found. Install PostgreSQL via Workbench or Homebrew/apt."
                        .to_string()
                })?;

            // Run before every start (not just initdb) so upgraded/removed patch versions or
            // deleted prefix links are repaired automatically.
            let bin_for_links = bin.clone();
            tokio::task::spawn_blocking(move || ensure_pg_prefix_links(&bin_for_links))
                .await
                .map_err(|e| format!("PostgreSQL prefix link task failed: {}", e))??;

            let pg_version_file = data_dir.join("PG_VERSION");
            if !pg_version_file.is_file() {
                // Clean any partial files from an aborted earlier startup before running initdb
                if let Ok(entries) = fs::read_dir(&data_dir) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.is_dir() {
                            let _ = fs::remove_dir_all(&p);
                        } else {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
                let initdb_bin = bin
                    .parent()
                    .and_then(|p| {
                        #[cfg(target_os = "windows")]
                        let names = ["initdb.exe"];
                        #[cfg(not(target_os = "windows"))]
                        let names = ["initdb"];
                        names.into_iter().map(|n| p.join(n)).find(|c| c.is_file())
                    })
                    .or_else(|| find_host_binary(&["initdb"]).map(PathBuf::from))
                    .ok_or_else(|| {
                        "PostgreSQL initdb binary not found alongside postgres.".to_string()
                    })?;

                let data_clone = data_dir.clone();
                #[cfg(target_os = "linux")]
                let install_clone = managed_install.clone();
                let out = tokio::task::spawn_blocking(move || {
                    let mut init_cmd = std::process::Command::new(initdb_bin);
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        init_cmd.creation_flags(0x08000000);
                    }
                    #[cfg(target_os = "linux")]
                    if let Some(ref dir) = install_clone {
                        let lib = dir.join("lib");
                        if lib.is_dir() {
                            let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
                            let next = if existing.is_empty() {
                                lib.display().to_string()
                            } else {
                                format!("{}:{}", lib.display(), existing)
                            };
                            init_cmd.env("LD_LIBRARY_PATH", next);
                        }
                    }
                    init_cmd.env("LC_ALL", "C");
                    init_cmd
                        .arg("-D")
                        .arg(&data_clone)
                        .args([
                            "-U",
                            "postgres",
                            "--encoding=UTF8",
                            "--locale=C",
                            "--auth-local=trust",
                            "--auth-host=trust",
                        ])
                        .output()
                })
                .await
                .map_err(|e| format!("PostgreSQL initdb task failed: {}", e))?
                .map_err(|e| format!("Failed running initdb: {}", e))?;

                if !out.status.success() {
                    let err = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    return Err(format!(
                        "PostgreSQL cluster initialization failed: {}",
                        err.trim()
                    ));
                }
            }

            // Auto-configure Workbench's Databases tab so managed PostgreSQL connects automatically
            let _ = modify_config(|c| {
                let mut changed = false;
                if let Some(local) = c.db_servers.iter_mut().find(|s| s.id == "local-postgresql") {
                    if local.port != port {
                        local.port = port;
                        local.name = format!("Local PostgreSQL ({})", port);
                        changed = true;
                    }
                } else if !c.auto_profiles_seeded.iter().any(|e| e == "postgresql")
                    && !c.db_servers.iter().any(|s| {
                        s.engine == "postgresql"
                            && (s.host == "127.0.0.1" || s.host == "localhost")
                            && s.port == port
                    })
                {
                    c.auto_profiles_seeded.push("postgresql".to_string());
                    c.db_servers.push(DbServerProfile {
                        id: "local-postgresql".to_string(),
                        name: format!("Local PostgreSQL ({})", port),
                        engine: "postgresql".to_string(),
                        host: "127.0.0.1".to_string(),
                        port,
                        username: "postgres".to_string(),
                        password: String::new(),
                    });
                    changed = true;
                }
                Ok(((), changed))
            });

            let mut c = Command::new(bin);
            #[cfg(target_os = "linux")]
            if let Some(ref dir) = managed_install {
                apply_managed_linux_ld_path(&mut c, dir);
            }
            // GUI-launched apps have no locale env; macOS postmaster then aborts ("became multithreaded").
            c.env("LC_ALL", "C");
            c.arg("-D")
                .arg(&data_dir)
                .args(["-p", &port.to_string(), "-h", "127.0.0.1"]);
            #[cfg(unix)]
            c.arg("-k").arg(&data_dir);
            c
        }
        "apache" => {
            let managed_bin = active_ver
                .as_deref()
                .and_then(|v| managed_binary_for_service("apache", v));
            #[cfg(target_os = "linux")]
            let managed_install = managed_bin
                .as_ref()
                .and(active_ver.as_deref())
                .map(|v| service_install_dir("apache", v));
            let bin = managed_bin
                .or_else(|| host_binary_for_service("apache").map(PathBuf::from))
                .ok_or_else(|| {
                    "Apache (httpd) not found on this machine. Install via Homebrew/apt or use Caddy."
                        .to_string()
                })?;
            // Ensure PHP site workers are synced whenever any PHP site worker is missing
            let needed_workers = php_site_worker_ports(&cfg.sites);
            let needs_sync = {
                let guard = sup.lock().await;
                needed_workers
                    .keys()
                    .any(|dom| !guard.site_workers.contains_key(dom))
            };
            if needs_sync {
                sync_php_site_workers(sup, &cfg.sites).await;
            }
            let modules_dir = detect_apache_modules_dir(&bin);
            let conf = data_dir.join("httpd-workbench.conf");
            fs::write(
                &conf,
                generate_apache_conf_for_runtime(
                    port,
                    &cfg.sites,
                    modules_dir.as_deref(),
                    Some(&data_dir),
                ),
            )
            .map_err(|e| format!("Failed writing Apache config: {}", e))?;
            let mut c = Command::new(bin);
            #[cfg(target_os = "linux")]
            if let Some(ref dir) = managed_install {
                apply_managed_linux_ld_path(&mut c, dir);
            }
            c.args(["-D", "FOREGROUND", "-f"]).arg(&conf);
            c
        }
        _ => return Err(format!("Unsupported service: {}", service_id)),
    };

    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed starting {}: {}", meta.name, e))?;
    let pid = child.id();

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    {
        let mut guard = sup.lock().await;
        guard.push_log(
            service_id,
            format!("Started {} on 127.0.0.1:{} (PID {:?})", meta.name, port, pid),
        );
        guard.running.insert(
            service_id.to_string(),
            RunningProcess { child, pid, port },
        );
    }

    // Stream stdout & stderr into ring buffer and frontend events
    if let Some(out) = stdout {
        let sup_c = Arc::clone(sup);
        let app_c = app.clone();
        let sid = service_id.to_string();
        tokio::spawn(async move {
            let mut reader = BufReader::new(out).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                {
                    let mut g = sup_c.lock().await;
                    g.push_log(&sid, line.clone());
                }
                let _ = app_c.emit(
                    "service-log",
                    ServiceLogEvent {
                        service_id: sid.clone(),
                        line,
                    },
                );
            }
            let _ = app_c.emit("services-changed", ());
        });
    }

    if let Some(err) = stderr {
        let sup_c = Arc::clone(sup);
        let app_c = app.clone();
        let sid = service_id.to_string();
        tokio::spawn(async move {
            let mut reader = BufReader::new(err).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                {
                    let mut g = sup_c.lock().await;
                    g.push_log(&sid, line.clone());
                }
                let _ = app_c.emit(
                    "service-log",
                    ServiceLogEvent {
                        service_id: sid.clone(),
                        line,
                    },
                );
            }
            let _ = app_c.emit("services-changed", ());
        });
    }

    // Brief startup health check: catch immediate crash (e.g. bad config, port bind failure, missing dylib)
    tokio::time::sleep(Duration::from_millis(300)).await;
    let early_exit_err = {
        let mut guard = sup.lock().await;
        if let Some(proc_info) = guard.running.get_mut(service_id) {
            match proc_info.child.try_wait() {
                Ok(Some(status)) => {
                    guard.running.remove(service_id);
                    let tail: Vec<String> = guard
                        .get_logs(service_id)
                        .into_iter()
                        .rev()
                        .take(5)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    Some(format!(
                        "{} exited immediately ({}): {}",
                        meta.name,
                        status,
                        tail.join(" | ")
                    ))
                }
                _ => None,
            }
        } else {
            None
        }
    };
    if let Some(err) = early_exit_err {
        return Err(err);
    }

    let list = list_services(sup).await?;
    list.into_iter()
        .find(|s| s.id == service_id)
        .ok_or_else(|| "Service vanished after start".to_string())
}

#[cfg(target_os = "windows")]
struct TempShutdownDefaults(PathBuf);

#[cfg(target_os = "windows")]
impl Drop for TempShutdownDefaults {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(target_os = "windows")]
fn attempt_windows_graceful_stop(service_id: &str, port: u16, pid: Option<u32>) -> bool {
    use std::os::windows::process::CommandExt;
    match service_id {
        "mariadb" => {
            let cfg = load_config().ok();
            let admin_bin = cfg
                .as_ref()
                .and_then(|c| {
                    let installed = list_installed_service_versions("mariadb");
                    resolve_active_service_version("mariadb", c, &installed)
                })
                .and_then(|ver| {
                    let base = service_install_dir("mariadb", &ver);
                    [
                        base.join("bin/mariadb-admin.exe"),
                        base.join("bin/mysqladmin.exe"),
                    ]
                    .into_iter()
                    .find(|p| p.is_file())
                })
                .or_else(|| {
                    crate::shell::find_binary_anywhere(&["mariadb-admin", "mysqladmin"])
                });
            if let Some(bin) = admin_bin {
                let matched = cfg.as_ref().and_then(|c| {
                    c.db_servers
                        .iter()
                        .find(|s| s.id == "local-mariadb")
                        .or_else(|| {
                            c.db_servers.iter().find(|s| {
                                (s.host == "127.0.0.1" || s.host == "localhost")
                                    && s.port == port
                            })
                        })
                });
                let username = matched
                    .map(|s| s.username.as_str())
                    .filter(|u| !u.trim().is_empty())
                    .unwrap_or("root");
                let password = matched.map(|s| s.password.as_str()).unwrap_or("");
                let mut cmd = std::process::Command::new(bin);
                cmd.creation_flags(0x08000000);
                let mut _tmp_cnf: Option<TempShutdownDefaults> = None;
                if !password.is_empty() {
                    let data_dir = workbench_home().join("data");
                    if fs::create_dir_all(&data_dir).is_ok() {
                        let ts = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        let cnf_path =
                            data_dir.join(format!(".my-stop-{}-{}.cnf", std::process::id(), ts));
                        let escaped = password
                            .replace('\\', "\\\\")
                            .replace('"', "\\\"")
                            .replace(['\r', '\n', '\0'], "");
                        let body = format!("[client]\npassword=\"{}\"\n", escaped);
                        if fs::write(&cnf_path, body).is_ok() {
                            cmd.arg(format!("--defaults-file={}", cnf_path.display()));
                            _tmp_cnf = Some(TempShutdownDefaults(cnf_path));
                        }
                    }
                }
                if _tmp_cnf.is_none() {
                    cmd.arg("--no-defaults");
                }
                if cmd
                    .args([
                        "--protocol=TCP",
                        "-h",
                        "127.0.0.1",
                        "-P",
                        &port.to_string(),
                        "-u",
                        username,
                        "shutdown",
                    ])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
                {
                    return true;
                }
            }
        }
        "redis" => {
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            if let Ok(mut stream) =
                std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500))
            {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                if stream.write_all(b"*1\r\n$8\r\nSHUTDOWN\r\n").is_ok() {
                    return true;
                }
            }
        }
        "caddy" => {
            if let Some(bin) = find_caddy_binary() {
                let mut cmd = std::process::Command::new(bin);
                cmd.creation_flags(0x08000000);
                if cmd
                    .arg("stop")
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
                {
                    return true;
                }
            }
        }
        _ => {}
    }

    if let Some(p) = pid {
        let mut cmd = std::process::Command::new("taskkill");
        cmd.creation_flags(0x08000000);
        let _ = cmd.args(["/PID", &p.to_string(), "/T"]).status();
        return true;
    }
    false
}

/// Gracefully terminates a supervised service (SIGTERM on Unix / service-specific shutdown on Windows),
/// waiting up to 5 seconds for clean database/cache flush before falling back to force-kill.
pub async fn stop_service(sup: &SharedSupervisor, service_id: &str) -> Result<(), String> {
    let op_lock = service_op_lock(service_id);
    let _op_guard = op_lock.lock().await;
    stop_service_unlocked(sup, service_id).await
}

async fn stop_service_unlocked(sup: &SharedSupervisor, service_id: &str) -> Result<(), String> {
    let (mut proc_opt, should_stop_php_workers) = {
        let mut guard = sup.lock().await;
        let removed = guard.running.remove(service_id);
        let stop_workers = (service_id == "caddy" || service_id == "apache")
            && !guard.running.contains_key("caddy")
            && !guard.running.contains_key("apache");
        (removed, stop_workers)
    };
    if should_stop_php_workers {
        stop_php_site_workers(sup).await;
    }
    if let Some(ref mut proc_info) = proc_opt {
        #[cfg(target_os = "windows")]
        let win_port = proc_info.port;
        if let Some(pid) = proc_info.pid {
            {
                let mut guard = sup.lock().await;
                guard.push_log(
                    service_id,
                    format!("Sending graceful shutdown signal to {} (PID {})...", service_id, pid),
                );
            }
            #[cfg(unix)]
            {
                // PostgreSQL uses SIGINT for fast shutdown (immediate rollback & checkpoint);
                // SIGTERM triggers smart shutdown which waits indefinitely for open connections.
                let sig = if service_id == "postgresql" {
                    "-INT"
                } else {
                    "-TERM"
                };
                // phpMyAdmin runs with PHP_CLI_SERVER_WORKERS in its own process group (process_group(0)),
                // so signal -pid to stop all forked workers along with the master process.
                let target = if service_id == "phpmyadmin" {
                    format!("-{}", pid)
                } else {
                    pid.to_string()
                };
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = std::process::Command::new("kill")
                        .args([sig, &target])
                        .status();
                })
                .await;
            }
            #[cfg(target_os = "windows")]
            {
                let sid = service_id.to_string();
                let _ = tokio::task::spawn_blocking(move || {
                    attempt_windows_graceful_stop(&sid, win_port, Some(pid))
                })
                .await;
            }
        }

        let graceful = tokio::time::timeout(Duration::from_secs(5), proc_info.child.wait()).await;
        let mode_msg = match graceful {
            Ok(_) => format!("Stopped {} gracefully.", service_id),
            Err(_) => {
                #[cfg(unix)]
                if service_id == "phpmyadmin" {
                    if let Some(pid) = proc_info.pid {
                        let pgid = format!("-{}", pid);
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = std::process::Command::new("kill")
                                .args(["-KILL", &pgid])
                                .status();
                        })
                        .await;
                    }
                }
                #[cfg(target_os = "windows")]
                if let Some(pid) = proc_info.pid {
                    let _ = tokio::task::spawn_blocking(move || {
                        use std::os::windows::process::CommandExt;
                        let mut cmd = std::process::Command::new("taskkill");
                        cmd.creation_flags(0x08000000);
                        let _ = cmd.args(["/PID", &pid.to_string(), "/T", "/F"]).status();
                    })
                    .await;
                }
                let _ = proc_info.child.kill().await;
                let _ = proc_info.child.wait().await;
                format!("Force-stopped {} after 5s graceful timeout.", service_id)
            }
        };
        let mut guard = sup.lock().await;
        guard.push_log(service_id, mode_msg);
        return Ok(());
    }

    // If not supervised by Workbench, check if an external process is listening on this service's port
    if let Some(meta) = BUILTIN_SERVICES.iter().find(|s| s.id == service_id) {
        let cfg = load_config().unwrap_or_default();
        let port = cfg
            .service_ports
            .get(service_id)
            .copied()
            .unwrap_or(meta.default_port);
        // Stop every PID listening on this service's configured port (e.g. forked PHP_CLI_SERVER_WORKERS
        // that share the listening socket), falling back directly to Workbench-owned process lookup.
        let mut ext_pids = find_pids_listening_on_port(port);
        if ext_pids.is_empty() {
            if let Some(pid) =
                find_managed_pid_by_process_names(service_process_names(service_id))
                    .filter(|&p| p > 0)
            {
                ext_pids.push(pid);
            }
        }
        if !ext_pids.is_empty() {
            let pid_label = ext_pids
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            #[cfg(unix)]
            {
                // PostgreSQL uses SIGINT for fast shutdown; SIGTERM waits indefinitely for open connections.
                let sig = if service_id == "postgresql" {
                    "-INT"
                } else {
                    "-TERM"
                };
                let pid_args: Vec<String> = ext_pids.iter().map(|p| p.to_string()).collect();
                let _ = tokio::task::spawn_blocking(move || {
                    let mut cmd = std::process::Command::new("kill");
                    cmd.arg(sig).args(&pid_args);
                    let _ = cmd.status();
                })
                .await;
            }
            #[cfg(target_os = "windows")]
            {
                let ext_pid = ext_pids[0];
                let sid = service_id.to_string();
                let _ = tokio::task::spawn_blocking(move || {
                    attempt_windows_graceful_stop(&sid, port, Some(ext_pid))
                })
                .await;
                if !check_port_available(port) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                if !check_port_available(port) {
                    let _ = tokio::task::spawn_blocking(move || {
                        use std::os::windows::process::CommandExt;
                        let mut cmd = std::process::Command::new("taskkill");
                        cmd.creation_flags(0x08000000);
                        let _ = cmd.args(["/PID", &ext_pid.to_string(), "/T", "/F"]).status();
                    })
                    .await;
                }
            }
            let mut guard = sup.lock().await;
            guard.push_log(
                service_id,
                format!(
                    "Sent graceful shutdown signal to external {} process (PID {}).",
                    meta.name, pid_label
                ),
            );
        }
    }
    Ok(())
}

/// Gracefully reloads Caddy with the latest Caddyfile + PHP workers (zero dropped connections),
/// falling back to a clean restart if Caddy's admin reload endpoint is unavailable.
pub async fn reload_caddy_or_restart(app: &AppHandle, sup: &SharedSupervisor) -> Result<(), String> {
    let op_lock = service_op_lock("caddy");
    let _op_guard = op_lock.lock().await;

    let cfg = load_config()?;
    let port = cfg.service_ports.get("caddy").copied().unwrap_or(8080);
    let pma_port = cfg.service_ports.get("phpmyadmin").copied().unwrap_or(8088);
    let apache_port = cfg.service_ports.get("apache").copied().unwrap_or(8081);

    sync_php_site_workers(sup, &cfg.sites).await;
    let cfg_for_vite = cfg.clone();
    let _ = tokio::task::spawn_blocking(move || {
        refresh_live_vite_targets_for_config(&cfg_for_vite);
    })
    .await;

    let data_dir = service_data_dir("caddy", "");
    let caddyfile = data_dir.join("Caddyfile");
    write_caddyfile_atomic(
        &caddyfile,
        &generate_caddyfile(port, &cfg.sites, pma_port, apache_port),
    )?;

    if let Some(bin) = find_caddy_binary() {
        let cf = caddyfile.clone();
        let reload_ok = tokio::task::spawn_blocking(move || {
            let mut cmd = std::process::Command::new(bin);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            cmd.args(["reload", "--config"])
                .arg(&cf)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false);

        if reload_ok {
            let mut guard = sup.lock().await;
            guard.push_log("caddy", "Reloaded Caddyfile gracefully.".to_string());
            return Ok(());
        }
    }

    stop_service_unlocked(sup, "caddy").await?;
    let _ = start_service_unlocked(app, sup, "caddy", None).await?;
    Ok(())
}

/// Gracefully reloads Caddy's Caddyfile without restarting PHP workers (used when external
/// `npm run dev` / `public/hot` state changes so live requests are never interrupted).
pub async fn reload_caddyfile_only(sup: &SharedSupervisor) -> Result<(), String> {
    let op_lock = service_op_lock("caddy");
    let _op_guard = op_lock.lock().await;

    let caddy_running = sup.lock().await.running.contains_key("caddy");
    if !caddy_running {
        return Ok(());
    }

    let cfg = load_config()?;
    let port = cfg.service_ports.get("caddy").copied().unwrap_or(8080);
    let pma_port = cfg.service_ports.get("phpmyadmin").copied().unwrap_or(8088);
    let apache_port = cfg.service_ports.get("apache").copied().unwrap_or(8081);

    let data_dir = service_data_dir("caddy", "");
    let caddyfile = data_dir.join("Caddyfile");
    write_caddyfile_atomic(
        &caddyfile,
        &generate_caddyfile(port, &cfg.sites, pma_port, apache_port),
    )?;

    if let Some(bin) = find_caddy_binary() {
        let cf = caddyfile.clone();
        let reload_ok = tokio::task::spawn_blocking(move || {
            let mut cmd = std::process::Command::new(bin);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            cmd.args(["reload", "--config"])
                .arg(&cf)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false);

        if reload_ok {
            let mut guard = sup.lock().await;
            guard.push_log(
                "caddy",
                "Reloaded Caddyfile for Vite dev server change.".to_string(),
            );
        }
    }
    Ok(())
}

/// Watches PHP sites' `public/hot` files while Caddy is running and hot-reloads Caddy whenever
/// an external `npm run dev` server starts, changes port, or stops.
pub fn spawn_vite_hot_watcher(app: AppHandle, sup: SharedSupervisor) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let caddy_running = sup.lock().await.running.contains_key("caddy");
            if !caddy_running {
                continue;
            }
            let changed = tokio::task::spawn_blocking(|| {
                load_config()
                    .ok()
                    .map(|cfg| refresh_live_vite_targets_for_config(&cfg))
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            if changed {
                let _ = reload_caddyfile_only(&sup).await;
                let _ = app.emit("vite-hot-changed", ());
            }
        }
    });
}

pub async fn restart_service(
    app: &AppHandle,
    sup: &SharedSupervisor,
    service_id: &str,
    port: Option<u16>,
) -> Result<ServiceStatusInfo, String> {
    let op_lock = service_op_lock(service_id);
    let _op_guard = op_lock.lock().await;
    stop_service_unlocked(sup, service_id).await?;
    start_service_unlocked(app, sup, service_id, port).await
}

pub async fn start_all_services(
    app: &AppHandle,
    sup: &SharedSupervisor,
) -> Result<Vec<String>, String> {
    let services = list_services(sup).await?;
    let mut started = Vec::new();
    let mut errors = Vec::new();

    for svc in services {
        if svc.disabled || !svc.installed_managed {
            continue;
        }
        if svc.status == "running" || svc.status == "external_running" {
            continue;
        }
        match start_service(app, sup, &svc.id, None).await {
            Ok(_) => started.push(svc.id),
            Err(e) => errors.push(format!("{}: {}", svc.name, e)),
        }
    }

    if started.is_empty() && !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(started)
}

pub async fn stop_all_services(sup: &SharedSupervisor) {
    let ids: Vec<String> = {
        let guard = sup.lock().await;
        guard.running.keys().cloned().collect()
    };
    let futs = ids.into_iter().map(|id| async move {
        let _ = stop_service(sup, &id).await;
    });
    futures_util::future::join_all(futs).await;
    stop_php_site_workers(sup).await;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceLogsResponse {
    pub service_id: String,
    pub source_path: Option<String>,
    pub lines: Vec<String>,
}

fn find_external_log_file(service_id: &str) -> Option<PathBuf> {
    #[cfg_attr(target_os = "windows", allow(unused_mut))]
    let mut candidate_dirs: Vec<PathBuf> = vec![workbench_home().join("logs")];

    #[cfg(target_os = "macos")]
    {
        candidate_dirs.extend([
            PathBuf::from("/Applications/ServBay/logs").join(service_id),
            PathBuf::from("/Applications/ServBay/logs"),
            PathBuf::from("/opt/homebrew/var/log"),
            PathBuf::from("/usr/local/var/log"),
        ]);
        if service_id == "mariadb" {
            candidate_dirs.push(PathBuf::from("/Applications/ServBay/db/mariadb"));
            candidate_dirs.push(PathBuf::from("/opt/homebrew/var/mysql"));
        }
        if service_id == "postgresql" {
            candidate_dirs.push(PathBuf::from("/Applications/ServBay/db/postgresql"));
            candidate_dirs.push(PathBuf::from("/opt/homebrew/var/postgresql"));
        }
        if service_id == "apache" {
            candidate_dirs.push(PathBuf::from("/Applications/ServBay/logs/apache"));
            candidate_dirs.push(PathBuf::from("/opt/homebrew/var/log/httpd"));
        }
    }

    #[cfg(target_os = "linux")]
    {
        candidate_dirs.extend([
            PathBuf::from("/var/log").join(service_id),
            PathBuf::from("/var/log/mysql"),
            PathBuf::from("/var/log/postgresql"),
            PathBuf::from("/var/log/apache2"),
            PathBuf::from("/var/log/httpd"),
            PathBuf::from("/var/log/redis"),
            PathBuf::from("/var/log/caddy"),
        ]);
    }

    let keywords: &[&str] = match service_id {
        "mariadb" => &["mariadb", "mysql", ".err"],
        "postgresql" => &["postgresql", "postgres", "pg_log"],
        "redis" => &["redis"],
        "caddy" => &["caddy"],
        "apache" => &["apache", "httpd", "error_log", "error.log"],
        "phpmyadmin" => &["phpmyadmin", "pma", "php"],
        _ => &[service_id],
    };

    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for dir in candidate_dirs {
        if !dir.is_dir() {
            continue;
        }
        // Check depth 0 and depth 1 (e.g. /Applications/ServBay/logs/mariadb/11.8/mariadb.err)
        let mut dirs_to_scan = vec![dir.clone()];
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                if e.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    dirs_to_scan.push(e.path());
                }
            }
        }
        for scan_dir in dirs_to_scan {
            let Ok(entries) = fs::read_dir(&scan_dir) else { continue };
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let lower = p.to_string_lossy().to_lowercase();
                let is_log_ext = lower.ends_with(".log") || lower.ends_with(".err") || lower.ends_with("error_log");
                if !is_log_ext {
                    continue;
                }
                if !keywords.iter().any(|k| lower.contains(k)) {
                    continue;
                }
                if let Ok(meta) = p.metadata() {
                    if meta.len() == 0 {
                        continue;
                    }
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                        best = Some((mtime, p));
                    }
                }
            }
        }
    }

    best.map(|(_, p)| p)
}

fn read_tail_lines(path: &Path, max_lines: usize) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = File::open(path) else {
        return vec![];
    };
    let Ok(meta) = file.metadata() else {
        return vec![];
    };
    // Seek directly to the last 128 KB instead of reading huge log files into RAM
    let len = meta.len();
    let tail_bytes = len.min(131_072);
    if len > tail_bytes && file.seek(SeekFrom::End(-(tail_bytes as i64))).is_err() {
        return vec![];
    }
    let mut buf = Vec::with_capacity(tail_bytes as usize);
    if file.read_to_end(&mut buf).is_err() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&buf);
    let all: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let skip = all.len().saturating_sub(max_lines);
    all.into_iter().skip(skip).collect()
}

pub async fn get_service_logs(
    sup: &SharedSupervisor,
    service_id: &str,
) -> Result<ServiceLogsResponse, String> {
    let in_memory = {
        let guard = sup.lock().await;
        guard.get_logs(service_id)
    };

    if !in_memory.is_empty() {
        return Ok(ServiceLogsResponse {
            service_id: service_id.to_string(),
            source_path: Some(
                workbench_home()
                    .join("logs")
                    .join(format!("{}.log", service_id))
                    .to_string_lossy()
                    .to_string(),
            ),
            lines: in_memory,
        });
    }

    let sid = service_id.to_string();
    tokio::task::spawn_blocking(move || {
        if let Some(log_file) = find_external_log_file(&sid) {
            let lines = read_tail_lines(&log_file, 200);
            ServiceLogsResponse {
                service_id: sid,
                source_path: Some(log_file.to_string_lossy().to_string()),
                lines,
            }
        } else {
            ServiceLogsResponse {
                service_id: sid,
                source_path: None,
                lines: vec![],
            }
        }
    })
    .await
    .map_err(|e| format!("Failed reading logs: {}", e))
}

fn normalize_project_path_for_compare(path: &str) -> String {
    let mut normalized = path.trim().replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        let bytes = normalized.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        normalized.pop();
    }
    let bytes = normalized.as_bytes();
    let is_windows_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if cfg!(target_os = "windows") || is_windows_drive {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

fn same_project_path(a: &str, b: &str) -> bool {
    normalize_project_path_for_compare(a) == normalize_project_path_for_compare(b)
}

fn apply_local_site_mutation(
    sites: &mut Vec<LocalSite>,
    site: LocalSite,
    previous_domain: Option<&str>,
) -> Result<(), String> {
    let prev_norm = previous_domain
        .map(normalize_site_domain)
        .filter(|d| !d.is_empty());

    let is_editing_same_domain = prev_norm
        .as_deref()
        .map(|prev| prev.eq_ignore_ascii_case(&site.domain))
        .unwrap_or(false);
    let is_rename = prev_norm
        .as_deref()
        .map(|prev| !prev.eq_ignore_ascii_case(&site.domain))
        .unwrap_or(false);

    // Duplicate check: block overwriting an existing domain unless editing it in place or
    // re-saving the same project path without rename.
    if let Some(conflict) = sites.iter().find(|s| {
        if !s.domain.eq_ignore_ascii_case(&site.domain) {
            return false;
        }
        if is_editing_same_domain {
            false
        } else if is_rename {
            true
        } else {
            !same_project_path(&s.project_path, &site.project_path)
        }
    }) {
        return Err(format!(
            "Domain '{}' is already linked to {}. Unlink it first or choose a different domain.",
            site.domain, conflict.project_path
        ));
    }

    // Proxy port conflict check: block two distinct proxy sites from silently sharing the same dev port
    if site.mode == "proxy" {
        if let Some(target_port) = site.proxy_port {
            if let Some(port_conflict) = sites.iter().find(|s| {
                s.mode == "proxy"
                    && s.proxy_port == Some(target_port)
                    && !s.domain.eq_ignore_ascii_case(&site.domain)
                    && !prev_norm
                        .as_deref()
                        .map(|prev| s.domain.eq_ignore_ascii_case(prev))
                        .unwrap_or(false)
            }) {
                return Err(format!(
                    "Proxy port {} is already assigned to '{}'. Use a distinct dev server port to avoid cross-project routing conflicts.",
                    target_port, port_conflict.domain
                ));
            }
        }
    }

    // If enabling LAN exposure on this Caddy site, ensure only one site claims the LAN port
    if site.expose_lan && site.server == "caddy" {
        for existing in sites.iter_mut() {
            let is_replaced = existing.domain.eq_ignore_ascii_case(&site.domain)
                || prev_norm
                    .as_deref()
                    .map(|prev| existing.domain.eq_ignore_ascii_case(prev))
                    .unwrap_or(false);
            if existing.server == "caddy" && !is_replaced {
                existing.expose_lan = false;
            }
        }
    }

    let existing_idx = sites.iter().position(|s| {
        prev_norm
            .as_deref()
            .map(|prev| s.domain.eq_ignore_ascii_case(prev))
            .unwrap_or(false)
            || s.domain.eq_ignore_ascii_case(&site.domain)
    });
    if let Some(idx) = existing_idx {
        sites[idx] = site;
        let kept_domain = sites[idx].domain.clone();
        let mut seen_idx = 0usize;
        sites.retain(|s| {
            let current = seen_idx;
            seen_idx += 1;
            if current == idx {
                return true;
            }
            !s.domain.eq_ignore_ascii_case(&kept_domain)
                && !prev_norm
                    .as_deref()
                    .map(|prev| s.domain.eq_ignore_ascii_case(prev))
                    .unwrap_or(false)
        });
    } else {
        sites.push(site);
    }
    Ok(())
}

pub fn add_or_replace_local_site(
    mut site: LocalSite,
    previous_domain: Option<&str>,
) -> Result<Vec<LocalSite>, String> {
    site.domain = normalize_site_domain(&site.domain);
    validate_local_site(&site)?;
    if !Path::new(&site.project_path).is_dir() {
        return Err(format!(
            "Project directory does not exist: {}",
            site.project_path
        ));
    }

    modify_config(|cfg| {
        apply_local_site_mutation(&mut cfg.sites, site, previous_domain)?;
        Ok((cfg.sites.clone(), true))
    })
}

pub fn add_local_site(site: LocalSite) -> Result<Vec<LocalSite>, String> {
    add_or_replace_local_site(site, None)
}

pub fn remove_local_site(domain: &str) -> Result<Vec<LocalSite>, String> {
    modify_config(|cfg| {
        cfg.sites.retain(|s| !s.domain.eq_ignore_ascii_case(domain));
        Ok((cfg.sites.clone(), true))
    })
}

// --- Local DNS (/etc/hosts), SSL CA Trust, and LAN IP Detection ---

const HOSTS_MARKER_START: &str = "# >>> Workbench Hosts >>>";
const HOSTS_MARKER_END: &str = "# <<< Workbench Hosts <<<";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkStatus {
    pub lan_ip: Option<String>,
    pub hosts_path: String,
    pub synced_domains: Vec<String>,
    pub missing_domains: Vec<String>,
    pub caddy_available: bool,
    pub caddy_port: u16,
    pub caddy_https_port: u16,
    pub apache_port: u16,
    pub portless_enabled: bool,
    pub wildcard_dns_enabled: bool,
    pub auto_sync_enabled: bool,
    pub ca_trusted: bool,
}

pub fn get_local_lan_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let addr = sock.local_addr().ok()?;
    let ip = addr.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip.to_string())
    }
}

pub fn hosts_file_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(sys_root) = std::env::var("SystemRoot") {
            PathBuf::from(sys_root).join(r"System32\drivers\etc\hosts")
        } else if let Ok(win_dir) = std::env::var("windir") {
            PathBuf::from(win_dir).join(r"System32\drivers\etc\hosts")
        } else {
            PathBuf::from(r"C:\Windows\System32\drivers\etc\hosts")
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/etc/hosts")
    }
}

fn strip_workbench_hosts_block(content: &str) -> String {
    let Some(start) = content.find(HOSTS_MARKER_START) else {
        return content.to_string();
    };
    let Some(end_rel) = content[start..].find(HOSTS_MARKER_END) else {
        return content.to_string();
    };
    let mut end = start + end_rel + HOSTS_MARKER_END.len();
    if content[end..].starts_with("\r\n") {
        end += 2;
    } else if content[end..].starts_with('\n') {
        end += 1;
    }
    let mut out = String::with_capacity(content.len());
    out.push_str(&content[..start]);
    out.push_str(&content[end..]);
    out
}

fn build_hosts_block(domains: &[String]) -> String {
    if domains.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(HOSTS_MARKER_START);
    out.push('\n');
    for d in domains {
        out.push_str(&format!("127.0.0.1 {}\n", d));
        out.push_str(&format!("::1 {}\n", d));
    }
    out.push_str(HOSTS_MARKER_END);
    out.push('\n');
    out
}

fn desired_hosts_domains(sites: &[LocalSite]) -> Vec<String> {
    let mut list: Vec<String> = vec!["phpmyadmin.test".to_string()];
    for s in sites {
        if validate_local_site(s).is_ok() {
            let host = normalize_site_domain(&s.domain);
            if !list.contains(&host) {
                list.push(host);
            }
        }
    }
    list
}

fn find_caddy_binary() -> Option<PathBuf> {
    let cfg = load_config().unwrap_or_default();
    let installed = list_installed_service_versions("caddy");
    if let Some(ver) = resolve_active_service_version("caddy", &cfg, &installed) {
        if let Some(managed) = managed_binary_for_service("caddy", &ver) {
            return Some(managed);
        }
    }
    host_binary_for_service("caddy").map(PathBuf::from)
}

const PF_ANCHOR_NAME: &str = "dev.aquinas.workbench";
const PF_ANCHOR_PATH: &str = "/etc/pf.anchors/dev.aquinas.workbench";
#[cfg(target_os = "macos")]
const PF_LAUNCHDAEMON_LABEL: &str = "dev.aquinas.workbench.pf";
#[cfg(target_os = "macos")]
const PF_LAUNCHDAEMON_PATH: &str = "/Library/LaunchDaemons/dev.aquinas.workbench.pf.plist";

#[cfg(target_os = "macos")]
fn build_macos_pf_launchdaemon() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>/sbin/pfctl</string>
        <string>-E</string>
        <string>-f</string>
        <string>/etc/pf.conf</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
"#,
        label = PF_LAUNCHDAEMON_LABEL
    )
}

#[cfg(target_os = "macos")]
fn tcp_port_accepts_loopback(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
}

fn is_portless_routing_active(caddy_port: u16) -> bool {
    if caddy_port == 80 {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(anchor) = fs::read_to_string(PF_ANCHOR_PATH) else {
            return false;
        };
        if !anchor.contains(&format!("port {}", caddy_port)) {
            return false;
        }
        let Ok(pf_conf) = fs::read_to_string("/etc/pf.conf") else {
            return false;
        };
        if !pf_conf.contains(PF_ANCHOR_NAME) {
            return false;
        }
        // Require the boot LaunchDaemon so pf stays enabled across macOS reboots.
        if !Path::new(PF_LAUNCHDAEMON_PATH).is_file() {
            return false;
        }
        // Live verification: if Caddy is currently listening on `caddy_port`, verify that
        // loopback port 80 actually forwards to it (catches pf being disabled at runtime).
        if tcp_port_accepts_loopback(caddy_port) && !tcp_port_accepts_loopback(80) {
            return false;
        }
        true
    }
    #[cfg(target_os = "linux")]
    {
        let caddy_https_port = caddy_port.saturating_add(363);
        fs::read_to_string("/run/workbench-portless")
            .map(|s| s.trim() == format!("{}:{}", caddy_port, caddy_https_port))
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let port_str = caddy_port.to_string();
        let mut cmd = std::process::Command::new("netsh");
        cmd.creation_flags(0x08000000);
        cmd.args(["interface", "portproxy", "show", "v4tov4"])
            .output()
            .map(|o| {
                let txt = String::from_utf8_lossy(&o.stdout);
                txt.lines().any(|line| {
                    let tokens: Vec<&str> = line.split_whitespace().collect();
                    tokens.contains(&"127.0.0.1")
                        && tokens.contains(&"80")
                        && tokens.contains(&port_str.as_str())
                })
            })
            .unwrap_or(false)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
fn build_macos_pf_anchor(caddy_port: u16, caddy_https_port: u16) -> String {
    format!(
        "# Managed by Workbench — portless .test local loopback routing\n\
         rdr pass on lo0 inet proto tcp from any to 127.0.0.1 port 80 -> 127.0.0.1 port {caddy_port}\n\
         rdr pass on lo0 inet proto tcp from any to 127.0.0.1 port 443 -> 127.0.0.1 port {caddy_https_port}\n\
         rdr pass on lo0 inet6 proto tcp from any to ::1 port 80 -> ::1 port {caddy_port}\n\
         rdr pass on lo0 inet6 proto tcp from any to ::1 port 443 -> ::1 port {caddy_https_port}\n"
    )
}

fn patch_macos_pf_conf(existing: &str) -> Result<String, String> {
    if existing.trim().is_empty() {
        return Err("Refusing to patch an empty /etc/pf.conf.".to_string());
    }
    let rdr_line = format!("rdr-anchor \"{}\"", PF_ANCHOR_NAME);
    let load_line = format!("load anchor \"{}\" from \"{}\"", PF_ANCHOR_NAME, PF_ANCHOR_PATH);

    // Strip any previous Workbench lines so patching is 100% idempotent
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|l| !l.contains(PF_ANCHOR_NAME))
        .map(|l| l.to_string())
        .collect();

    // Insert rdr-anchor in the translation section to obey pf.conf rule ordering
    if let Some(pos) = lines
        .iter()
        .rposition(|l| l.trim().starts_with("rdr-anchor"))
    {
        lines.insert(pos + 1, rdr_line);
    } else if let Some(pos) = lines.iter().rposition(|l| {
        let t = l.trim();
        t.starts_with("nat-anchor")
            || t.starts_with("binat-anchor")
            || t.starts_with("scrub-anchor")
    }) {
        lines.insert(pos + 1, rdr_line);
    } else if let Some(pos) = lines.iter().position(|l| {
        let t = l.trim();
        t.starts_with("anchor ")
            || t.starts_with("anchor\"")
            || t.starts_with("pass ")
            || t.starts_with("block ")
            || t.starts_with("load anchor")
    }) {
        lines.insert(pos, rdr_line);
    } else {
        lines.push(rdr_line);
    }

    lines.push(load_line);
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

fn is_wildcard_dns_active() -> bool {
    #[cfg(target_os = "macos")]
    {
        if !crate::dns::is_local_test_dns_running() {
            return false;
        }
        if let Ok(content) = fs::read_to_string("/etc/resolver/test") {
            let port_str = crate::dns::LOCAL_DNS_PORT.to_string();
            return content.contains("127.0.0.1") && content.contains(&port_str);
        }
        false
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn get_network_status() -> Result<NetworkStatus, String> {
    let cfg = load_config()?;
    let hosts_path = hosts_file_path();
    let hosts_content = fs::read_to_string(&hosts_path).unwrap_or_default();

    let desired = desired_hosts_domains(&cfg.sites);
    let wildcard_dns_enabled = is_wildcard_dns_active();
    let mut synced_domains = Vec::new();
    let mut missing_domains = Vec::new();

    if wildcard_dns_enabled {
        synced_domains = desired;
    } else {
        for domain in desired {
            let mapped = hosts_content.lines().any(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    return false;
                }
                let mut parts = trimmed.split_whitespace();
                let Some(ip) = parts.next() else { return false };
                if ip != "127.0.0.1" && ip != "::1" {
                    return false;
                }
                parts.any(|h| h.eq_ignore_ascii_case(&domain))
            });
            if mapped {
                synced_domains.push(domain);
            } else {
                missing_domains.push(domain);
            }
        }
    }

    let caddy_port = cfg.service_ports.get("caddy").copied().unwrap_or(8080);
    let caddy_https_port = if caddy_port == 80 {
        443
    } else {
        caddy_port.saturating_add(363)
    };
    let apache_port = cfg.service_ports.get("apache").copied().unwrap_or(8081);
    let portless_enabled = is_portless_routing_active(caddy_port);
    let auto_sync_enabled = wildcard_dns_enabled || is_hosts_writable(&hosts_path);
    let ca_trusted = is_local_ca_trusted();

    Ok(NetworkStatus {
        lan_ip: get_local_lan_ip(),
        hosts_path: hosts_path.to_string_lossy().to_string(),
        synced_domains,
        missing_domains,
        caddy_available: find_caddy_binary().is_some(),
        caddy_port,
        caddy_https_port,
        apache_port,
        portless_enabled,
        wildcard_dns_enabled,
        auto_sync_enabled,
        ca_trusted,
    })
}

#[cfg(target_os = "windows")]
mod win_cert_store {
    use std::ffi::c_void;

    const CERT_STORE_PROV_SYSTEM_W: *const c_void = 10usize as *const c_void;
    const CERT_STORE_READONLY_FLAG: u32 = 0x0000_8000;
    const CERT_SYSTEM_STORE_CURRENT_USER: u32 = 0x0001_0000;
    const CERT_SYSTEM_STORE_LOCAL_MACHINE: u32 = 0x0002_0000;

    #[allow(dead_code)]
    #[repr(C)]
    struct CertContext {
        dw_cert_encoding_type: u32,
        pb_cert_encoded: *const u8,
        cb_cert_encoded: u32,
        p_cert_info: *const c_void,
        h_cert_store: *mut c_void,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CertOpenStore(
            lpsz_store_provider: *const c_void,
            dw_encoding_type: u32,
            h_crypt_prov: usize,
            dw_flags: u32,
            pv_para: *const c_void,
        ) -> *mut c_void;
        fn CertEnumCertificatesInStore(
            h_cert_store: *mut c_void,
            p_prev_cert_context: *const CertContext,
        ) -> *const CertContext;
        fn CertFreeCertificateContext(p_cert_context: *const CertContext) -> i32;
        fn CertCloseStore(h_cert_store: *mut c_void, dw_flags: u32) -> i32;
    }

    fn store_contains_der_cert(store_location_flag: u32, target_der: &[u8]) -> bool {
        if target_der.is_empty() {
            return false;
        }
        let store_name: [u16; 5] = [b'R' as u16, b'O' as u16, b'O' as u16, b'T' as u16, 0];
        let store = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                0,
                0,
                store_location_flag | CERT_STORE_READONLY_FLAG,
                store_name.as_ptr() as *const c_void,
            )
        };
        if store.is_null() {
            return false;
        }

        let mut found = false;
        let mut ctx: *const CertContext = std::ptr::null();
        loop {
            ctx = unsafe { CertEnumCertificatesInStore(store, ctx) };
            if ctx.is_null() {
                break;
            }
            let (ptr, len) = unsafe { ((*ctx).pb_cert_encoded, (*ctx).cb_cert_encoded as usize) };
            if !ptr.is_null() && len == target_der.len() {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
                if bytes == target_der {
                    found = true;
                    unsafe { CertFreeCertificateContext(ctx) };
                    break;
                }
            }
        }
        unsafe { CertCloseStore(store, 0) };
        found
    }

    pub fn is_der_cert_trusted(target_der: &[u8]) -> bool {
        store_contains_der_cert(CERT_SYSTEM_STORE_LOCAL_MACHINE, target_der)
            || store_contains_der_cert(CERT_SYSTEM_STORE_CURRENT_USER, target_der)
    }
}

#[cfg(any(target_os = "windows", test))]
fn decode_first_pem_cert_der(pem: &str) -> Option<Vec<u8>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let start = pem.find(BEGIN)? + BEGIN.len();
    let rest = &pem[start..];
    let end = rest.find(END)?;
    let b64: Vec<u8> = rest[..end]
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if b64.is_empty() || !b64.len().is_multiple_of(4) {
        return None;
    }

    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let mut out = Vec::with_capacity((b64.len() / 4) * 3);
    let num_chunks = b64.len() / 4;
    for (idx, chunk) in b64.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == num_chunks;
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else {
            let c = val(chunk[2])?;
            if chunk[3] == b'=' {
                if !is_last {
                    return None;
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            } else {
                let d = val(chunk[3])?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

#[cfg(target_os = "windows")]
fn is_pem_cert_file_trusted(cert_path: &Path) -> bool {
    let Ok(pem) = fs::read_to_string(cert_path) else {
        return false;
    };
    let Some(der) = decode_first_pem_cert_der(&pem) else {
        return false;
    };
    win_cert_store::is_der_cert_trusted(&der)
}

fn is_local_ca_trusted() -> bool {
    #[cfg(target_os = "macos")]
    {
        let Some(cert) = caddy_local_root_cert_path() else {
            return false;
        };
        if !cert.is_file() {
            return false;
        }
        std::process::Command::new("security")
            .args(["verify-cert", "-c"])
            .arg(&cert)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "linux")]
    {
        [
            "/usr/local/share/ca-certificates/workbench-caddy-local-ca.crt",
            "/etc/pki/ca-trust/source/anchors/workbench-caddy-local-ca.crt",
            "/etc/ca-certificates/trust-source/anchors/workbench-caddy-local-ca.crt",
            "/etc/pki/trust/anchors/workbench-caddy-local-ca.crt",
        ]
        .iter()
        .any(|p| Path::new(p).is_file())
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(cert_path) = caddy_local_root_cert_path().filter(|p| p.is_file()) {
            return is_pem_cert_file_trusted(&cert_path);
        }
        let fallback = workbench_home()
            .join("data")
            .join("workbench-caddy-local-root.crt");
        if fallback.is_file() {
            return is_pem_cert_file_trusted(&fallback);
        }
        false
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

fn is_hosts_writable(path: &Path) -> bool {
    fs::OpenOptions::new().write(true).open(path).is_ok()
}

#[cfg(any(target_os = "windows", test))]
fn parse_windows_whoami_sid(raw: &str) -> Option<String> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?.trim();
    let candidate = line.rsplit(',').next()?.trim().trim_matches('"').trim();
    let rest = candidate.strip_prefix("S-1-5-")?;
    if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '-') {
        Some(candidate.to_string())
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
fn current_windows_user_sid() -> Option<String> {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("whoami");
    cmd.creation_flags(0x08000000);
    let out = cmd.args(["/user", "/fo", "csv", "/nh"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_windows_whoami_sid(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "windows")]
fn flush_windows_dns_cache() {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("ipconfig");
    cmd.creation_flags(0x08000000);
    let _ = cmd.arg("/flushdns").status();
}

fn build_hosts_updated_content(existing: &str, desired: &[String]) -> String {
    let existing_clean = existing.strip_prefix('\u{feff}').unwrap_or(existing);
    // On macOS, wildcard /etc/resolver/test replaces per-domain /etc/hosts entries so we strip
    // any stale Workbench block from /etc/hosts instead of growing it forever.
    let mut updated = strip_workbench_hosts_block(existing_clean);
    if !cfg!(target_os = "macos") {
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        let block = build_hosts_block(desired);
        if !block.is_empty() {
            if !updated.is_empty() && !updated.ends_with("\n\n") {
                updated.push('\n');
            }
            updated.push_str(&block);
        }
    }
    updated
}

/// Silently synchronizes Workbench's managed `.test` domain entries into the hosts file without
/// triggering any administrator/UAC elevation prompt. Returns `true` if sync is active/up to date.
pub fn try_silent_hosts_sync() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::dns::ensure_local_test_dns_running();
        is_wildcard_dns_active()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _guard = hosts_sync_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Ok(cfg) = load_config() else {
            return false;
        };
        let hosts_path = hosts_file_path();
        let Ok(existing) = fs::read_to_string(&hosts_path) else {
            return false;
        };
        let desired = desired_hosts_domains(&cfg.sites);
        let updated = build_hosts_updated_content(&existing, &desired);
        let normalized_existing = existing
            .strip_prefix('\u{feff}')
            .unwrap_or(&existing)
            .replace("\r\n", "\n");
        let normalized_updated = updated.replace("\r\n", "\n");
        if normalized_existing == normalized_updated {
            return true;
        }
        if fs::write(&hosts_path, &updated).is_ok() {
            #[cfg(target_os = "windows")]
            flush_windows_dns_cache();
            true
        } else {
            false
        }
    }
}

/// Best-effort cleanup of Workbench's hosts block during uninstall if the hosts file is writable.
pub fn strip_hosts_block_if_writable() {
    let _guard = hosts_sync_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let hosts_path = hosts_file_path();
    let Ok(existing) = fs::read_to_string(&hosts_path) else {
        return;
    };
    let clean = existing.strip_prefix('\u{feff}').unwrap_or(&existing);
    if !clean.contains(HOSTS_MARKER_START) {
        return;
    }
    let stripped = strip_workbench_hosts_block(clean);
    if fs::write(&hosts_path, stripped).is_ok() {
        #[cfg(target_os = "windows")]
        flush_windows_dns_cache();
    }
}

pub fn sync_hosts_file() -> Result<NetworkStatus, String> {
    crate::dns::ensure_local_test_dns_running();
    let cfg = load_config()?;
    let hosts_path = hosts_file_path();
    let desired = desired_hosts_domains(&cfg.sites);
    let caddy_port = cfg.service_ports.get("caddy").copied().unwrap_or(8080);
    let caddy_https_port = if caddy_port == 80 {
        443
    } else {
        caddy_port.saturating_add(363)
    };

    let updated = {
        let _guard = hosts_sync_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let existing = fs::read_to_string(&hosts_path)
            .map_err(|e| format!("Failed reading {}: {}", hosts_path.display(), e))?;
        let updated = build_hosts_updated_content(&existing, &desired);

        // Fast path (non-macOS): direct write when process already has hosts ACL AND portless routing is active
        #[cfg(not(target_os = "macos"))]
        if is_portless_routing_active(caddy_port)
            && is_hosts_writable(&hosts_path)
            && fs::write(&hosts_path, &updated).is_ok()
        {
            #[cfg(target_os = "windows")]
            flush_windows_dns_cache();
            return get_network_status();
        }
        updated
    };

    // Write staged hosts file inside Workbench data dir with create_new + 0600 and request native OS elevation
    let tmp_dir = workbench_home().join("data");
    fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("Failed creating staging dir: {}", e))?;
    let unique_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staged = tmp_dir.join(format!(".hosts-{}-{}.staged", std::process::id(), unique_ts));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)
            .map_err(|e| format!("Failed creating staged hosts file: {}", e))?;
        f.write_all(updated.as_bytes())
            .map_err(|e| format!("Failed writing staged hosts file: {}", e))?;
    }
    #[cfg(not(unix))]
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .map_err(|e| format!("Failed creating staged hosts file: {}", e))?;
        f.write_all(updated.as_bytes())
            .map_err(|e| format!("Failed writing staged hosts file: {}", e))?;
    }

    let staged_str = staged.to_string_lossy().to_string();

    #[cfg(target_os = "macos")]
    {
        // One-time setup: configure wildcard /etc/resolver/test (zero future password prompts!),
        // portless loopback pf anchor (80/443 -> 8080/8443), a boot LaunchDaemon so pf stays
        // enabled across macOS reboots, and clean stale /etc/hosts entries.
        let staged_pf_anchor =
            tmp_dir.join(format!(".pf-anchor-{}-{}.staged", std::process::id(), unique_ts));
        let staged_pf_conf =
            tmp_dir.join(format!(".pf-conf-{}-{}.staged", std::process::id(), unique_ts));
        let staged_resolver =
            tmp_dir.join(format!(".resolver-test-{}-{}.staged", std::process::id(), unique_ts));
        let staged_plist =
            tmp_dir.join(format!(".pf-plist-{}-{}.staged", std::process::id(), unique_ts));

        let anchor_content = build_macos_pf_anchor(caddy_port, caddy_https_port);
        let existing_pf_conf = fs::read_to_string("/etc/pf.conf")
            .map_err(|e| format!("Failed reading /etc/pf.conf: {}", e))?;
        let patched_pf_conf = patch_macos_pf_conf(&existing_pf_conf)?;
        let resolver_content = format!(
            "# Managed by Workbench — wildcard *.test local DNS\nnameserver 127.0.0.1\nport {}\n",
            crate::dns::LOCAL_DNS_PORT
        );
        let plist_content = build_macos_pf_launchdaemon();

        let cleanup_mac_staged = || {
            let _ = fs::remove_file(&staged);
            let _ = fs::remove_file(&staged_pf_anchor);
            let _ = fs::remove_file(&staged_pf_conf);
            let _ = fs::remove_file(&staged_resolver);
            let _ = fs::remove_file(&staged_plist);
        };
        if let Err(e) = fs::write(&staged_pf_anchor, anchor_content)
            .and_then(|_| fs::write(&staged_pf_conf, patched_pf_conf))
            .and_then(|_| fs::write(&staged_resolver, resolver_content))
            .and_then(|_| fs::write(&staged_plist, plist_content))
        {
            cleanup_mac_staged();
            return Err(format!("Failed writing macOS staged network files: {}", e));
        }

        let anchor_str = staged_pf_anchor.to_string_lossy().to_string();
        let pf_conf_str = staged_pf_conf.to_string_lossy().to_string();
        let resolver_str = staged_resolver.to_string_lossy().to_string();
        let plist_str = staged_plist.to_string_lossy().to_string();

        // Pass paths via argv and use AppleScript `quoted form of` to eliminate injection risks
        let script = "on run argv\n\
            set hostsSrc to item 1 of argv\n\
            set anchorSrc to item 2 of argv\n\
            set pfConfSrc to item 3 of argv\n\
            set resolverSrc to item 4 of argv\n\
            set plistSrc to item 5 of argv\n\
            do shell script \"cp \" & quoted form of hostsSrc & \" /etc/hosts && chmod 644 /etc/hosts && mkdir -p /etc/resolver && cp \" & quoted form of resolverSrc & \" /etc/resolver/test && chmod 644 /etc/resolver/test && cp \" & quoted form of anchorSrc & \" /etc/pf.anchors/dev.aquinas.workbench && chmod 644 /etc/pf.anchors/dev.aquinas.workbench && /sbin/pfctl -n -f \" & quoted form of pfConfSrc & \" && ([ -f /etc/pf.conf.workbench.bak ] || cp /etc/pf.conf /etc/pf.conf.workbench.bak) && cp \" & quoted form of pfConfSrc & \" /etc/pf.conf && chmod 644 /etc/pf.conf && cp \" & quoted form of plistSrc & \" /Library/LaunchDaemons/dev.aquinas.workbench.pf.plist && chown root:wheel /Library/LaunchDaemons/dev.aquinas.workbench.pf.plist && chmod 644 /Library/LaunchDaemons/dev.aquinas.workbench.pf.plist && /sbin/pfctl -f /etc/pf.conf && (/sbin/pfctl -E >/dev/null 2>&1 || true) && (launchctl bootout system/dev.aquinas.workbench.pf >/dev/null 2>&1 || true) && (launchctl bootstrap system /Library/LaunchDaemons/dev.aquinas.workbench.pf.plist >/dev/null 2>&1 || launchctl load -w /Library/LaunchDaemons/dev.aquinas.workbench.pf.plist >/dev/null 2>&1 || true) && dscacheutil -flushcache && killall -HUP mDNSResponder\" with administrator privileges\n\
            end run";
        let out = std::process::Command::new("osascript")
            .args([
                "-e",
                script,
                "--",
                &staged_str,
                &anchor_str,
                &pf_conf_str,
                &resolver_str,
                &plist_str,
            ])
            .output()
            .map_err(|e| format!("Failed launching macOS elevation prompt: {}", e))?;
        let _ = fs::remove_file(&staged);
        let _ = fs::remove_file(&staged_pf_anchor);
        let _ = fs::remove_file(&staged_pf_conf);
        let _ = fs::remove_file(&staged_resolver);
        let _ = fs::remove_file(&staged_plist);
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "Administrator permission was cancelled.".to_string()
            } else {
                err
            });
        }
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let script_path =
            tmp_dir.join(format!(".dns-sync-{}-{}.sh", std::process::id(), unique_ts));
        let sh_body = format!(
            "#!/bin/sh\n\
             set -e\n\
             HOSTS_SRC=\"$1\"\n\
             cp \"$HOSTS_SRC\" /etc/hosts\n\
             chmod 644 /etc/hosts\n\
             if command -v iptables >/dev/null 2>&1; then\n\
               if [ -f /run/workbench-portless ]; then\n\
                 OLD_CP=\"\"\n\
                 OLD_CHP=\"\"\n\
                 IFS=: read -r OLD_CP OLD_CHP < /run/workbench-portless || true\n\
                 case \"$OLD_CP\" in\n\
                   ''|*[!0-9]*) ;;\n\
                   *)\n\
                     while iptables -t nat -C OUTPUT -o lo -d 127.0.0.1 -p tcp --dport 80 -j REDIRECT --to-port \"$OLD_CP\" 2>/dev/null; do\n\
                       iptables -t nat -D OUTPUT -o lo -d 127.0.0.1 -p tcp --dport 80 -j REDIRECT --to-port \"$OLD_CP\"\n\
                     done\n\
                     if command -v ip6tables >/dev/null 2>&1; then\n\
                       while ip6tables -t nat -C OUTPUT -o lo -d ::1 -p tcp --dport 80 -j REDIRECT --to-port \"$OLD_CP\" 2>/dev/null; do\n\
                         ip6tables -t nat -D OUTPUT -o lo -d ::1 -p tcp --dport 80 -j REDIRECT --to-port \"$OLD_CP\" || break\n\
                       done\n\
                     fi\n\
                     ;;\n\
                 esac\n\
                 case \"$OLD_CHP\" in\n\
                   ''|*[!0-9]*) ;;\n\
                   *)\n\
                     while iptables -t nat -C OUTPUT -o lo -d 127.0.0.1 -p tcp --dport 443 -j REDIRECT --to-port \"$OLD_CHP\" 2>/dev/null; do\n\
                       iptables -t nat -D OUTPUT -o lo -d 127.0.0.1 -p tcp --dport 443 -j REDIRECT --to-port \"$OLD_CHP\"\n\
                     done\n\
                     if command -v ip6tables >/dev/null 2>&1; then\n\
                       while ip6tables -t nat -C OUTPUT -o lo -d ::1 -p tcp --dport 443 -j REDIRECT --to-port \"$OLD_CHP\" 2>/dev/null; do\n\
                         ip6tables -t nat -D OUTPUT -o lo -d ::1 -p tcp --dport 443 -j REDIRECT --to-port \"$OLD_CHP\" || break\n\
                       done\n\
                     fi\n\
                     ;;\n\
                 esac\n\
               fi\n\
               if [ \"{cp}\" -eq 80 ]; then\n\
                 rm -f /run/workbench-portless\n\
               else\n\
                 iptables -t nat -C OUTPUT -o lo -d 127.0.0.1 -p tcp --dport 80 -j REDIRECT --to-port {cp} 2>/dev/null || iptables -t nat -A OUTPUT -o lo -d 127.0.0.1 -p tcp --dport 80 -j REDIRECT --to-port {cp}\n\
                 iptables -t nat -C OUTPUT -o lo -d 127.0.0.1 -p tcp --dport 443 -j REDIRECT --to-port {chp} 2>/dev/null || iptables -t nat -A OUTPUT -o lo -d 127.0.0.1 -p tcp --dport 443 -j REDIRECT --to-port {chp}\n\
                 if command -v ip6tables >/dev/null 2>&1; then\n\
                   ip6tables -t nat -C OUTPUT -o lo -d ::1 -p tcp --dport 80 -j REDIRECT --to-port {cp} 2>/dev/null || ip6tables -t nat -A OUTPUT -o lo -d ::1 -p tcp --dport 80 -j REDIRECT --to-port {cp} 2>/dev/null || true\n\
                   ip6tables -t nat -C OUTPUT -o lo -d ::1 -p tcp --dport 443 -j REDIRECT --to-port {chp} 2>/dev/null || ip6tables -t nat -A OUTPUT -o lo -d ::1 -p tcp --dport 443 -j REDIRECT --to-port {chp} 2>/dev/null || true\n\
                 fi\n\
                 printf '%s:%s\\n' '{cp}' '{chp}' > /run/workbench-portless\n\
               fi\n\
             fi\n",
            cp = caddy_port,
            chp = caddy_https_port,
        );
        let mut sf = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&script_path)
            .map_err(|e| format!("Failed creating DNS sync script: {}", e))?;
        sf.write_all(sh_body.as_bytes())
            .map_err(|e| format!("Failed writing DNS sync script: {}", e))?;
        drop(sf);
        let script_str = script_path.to_string_lossy().to_string();
        let out = std::process::Command::new("pkexec")
            .args(["sh", &script_str, &staged_str])
            .output()
            .map_err(|e| format!("Failed launching pkexec: {}", e))?;
        let _ = fs::remove_file(&staged);
        let _ = fs::remove_file(&script_path);
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "Administrator permission was cancelled.".to_string()
            } else {
                err
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        let user_sid = current_windows_user_sid().unwrap_or_default();
        let cert_for_sync = if !is_local_ca_trusted() {
            caddy_local_root_cert_path()
                .filter(|p| p.is_file())
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };

        let script_path =
            tmp_dir.join(format!(".dns-sync-{}-{}.ps1", std::process::id(), unique_ts));
        let ps_script = format!(
            r#"Set-StrictMode -Off
$hostsPath = '{hosts}'
$stagedPath = '{staged}'
$userSid = '{sid}'
$certPath = '{cert}'

if (Test-Path $hostsPath) {{
    try {{
        Set-ItemProperty -Path $hostsPath -Name IsReadOnly -Value $false -ErrorAction SilentlyContinue
    }} catch {{}}
}}

$copied = $false
try {{
    Copy-Item -Force -LiteralPath $stagedPath -Destination $hostsPath
    $copied = $true
}} catch {{}}

if (-not $copied) {{
    try {{
        $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
        [System.IO.File]::WriteAllText($hostsPath, [System.IO.File]::ReadAllText($stagedPath, $utf8NoBom), $utf8NoBom)
        $copied = $true
    }} catch {{}}
}}

if (Test-Path $hostsPath) {{
    if ($userSid -match '^S-1-5-[0-9-]+$') {{
        try {{ & icacls.exe $hostsPath /grant ("*" + $userSid + ":(M)") /C /Q | Out-Null }} catch {{}}
    }}
}}

try {{
    netsh interface portproxy delete v4tov4 listenport=80 listenaddress=127.0.0.1 2>$null
    netsh interface portproxy add v4tov4 listenport=80 listenaddress=127.0.0.1 connectport={cp} connectaddress=127.0.0.1
    netsh interface portproxy delete v4tov4 listenport=443 listenaddress=127.0.0.1 2>$null
    netsh interface portproxy add v4tov4 listenport=443 listenaddress=127.0.0.1 connectport={chp} connectaddress=127.0.0.1
    netsh interface portproxy delete v6tov6 listenport=80 listenaddress=::1 2>$null
    netsh interface portproxy add v6tov6 listenport=80 listenaddress=::1 connectport={cp} connectaddress=::1
    netsh interface portproxy delete v6tov6 listenport=443 listenaddress=::1 2>$null
    netsh interface portproxy add v6tov6 listenport=443 listenaddress=::1 connectport={chp} connectaddress=::1
}} catch {{}}

if ($certPath -and (Test-Path -LiteralPath $certPath)) {{
    $caInstalled = $false
    try {{
        Import-Certificate -FilePath $certPath -CertStoreLocation 'Cert:\LocalMachine\Root' | Out-Null
        $caInstalled = $true
    }} catch {{}}
    if (-not $caInstalled) {{
        try {{ & certutil.exe -addstore -f ROOT $certPath | Out-Null }} catch {{}}
    }}
}}

ipconfig /flushdns

if (-not $copied) {{
    exit 2
}}
"#,
            hosts = hosts_path.to_string_lossy().replace('\'', "''"),
            staged = staged_str.replace('\'', "''"),
            sid = user_sid.replace('\'', "''"),
            cert = cert_for_sync.replace('\'', "''"),
            cp = caddy_port,
            chp = caddy_https_port,
        );

        let ps_script_bom = format!("\u{feff}{}", ps_script);
        fs::write(&script_path, &ps_script_bom)
            .map_err(|e| format!("Failed writing DNS setup script: {}", e))?;
        let script_str = script_path.to_string_lossy().to_string();

        let runner = "try { \
            $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator); \
            if ($isAdmin) { \
                & powershell.exe -NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File $env:WB_SYNC_SCRIPT; \
                exit $LASTEXITCODE \
            } \
            $argLine = '-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File \"' + $env:WB_SYNC_SCRIPT + '\"'; \
            $p = Start-Process -FilePath 'powershell.exe' -ArgumentList $argLine -Verb RunAs -Wait -PassThru -WindowStyle Hidden; \
            exit $p.ExitCode \
        } catch { exit 1 }";

        let mut cmd = std::process::Command::new("powershell");
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
        cmd.env("WB_SYNC_SCRIPT", &script_str);
        let out = cmd
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", runner])
            .output()
            .map_err(|e| format!("Failed launching UAC prompt: {}", e))?;

        let _ = fs::remove_file(&staged);
        let _ = fs::remove_file(&script_path);

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "Administrator permission was cancelled or could not be granted.".to_string()
            } else {
                err
            });
        }

        // Verify that hosts file actually contains the updated entries
        let check_hosts = fs::read_to_string(&hosts_path).unwrap_or_default();
        if !desired.is_empty() && !check_hosts.contains(HOSTS_MARKER_START) {
            return Err("Hosts file could not be updated. Please ensure an antivirus or security software is not locking the hosts file.".to_string());
        }
    }

    get_network_status()
}

fn caddy_local_root_cert_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir().map(|h| {
            h.join("Library/Application Support/Caddy/pki/authorities/local/root.crt")
        })
    }
    #[cfg(target_os = "linux")]
    {
        dirs::data_dir()
            .map(|d| d.join("caddy/pki/authorities/local/root.crt"))
            .or_else(|| {
                dirs::home_dir().map(|h| h.join(".local/share/caddy/pki/authorities/local/root.crt"))
            })
    }
    #[cfg(target_os = "windows")]
    {
        dirs::data_dir().map(|d| d.join("Caddy/pki/authorities/local/root.crt"))
    }
}

pub async fn trust_local_ca(app: &AppHandle, sup: &SharedSupervisor) -> Result<String, String> {
    let _caddy = find_caddy_binary().ok_or_else(|| {
        "Caddy is required for automatic local HTTPS certificates. Install Caddy in Services first."
            .to_string()
    })?;

    let mut cert_path = caddy_local_root_cert_path();
    let cert_exists = cert_path.as_ref().map(|p| p.is_file()).unwrap_or(false);

    // Ensure Caddy is running if the local CA hasn't been initialized yet
    let needs_running_caddy = !cert_exists || !cfg!(target_os = "macos");
    if needs_running_caddy && check_port_available(2019) {
        let already_supervised = {
            let guard = sup.lock().await;
            guard.running.contains_key("caddy")
        };
        if !already_supervised {
            let _ = start_service(app, sup, "caddy", None).await?;
        }
        // Give Caddy a moment to initialize its local PKI and bind :2019
        for _ in 0..25 {
            if !check_port_available(2019)
                && cert_path.as_ref().map(|p| p.is_file()).unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    // Trigger Caddy PKI generation or download root CA certificate directly from Caddy API if not on disk
    if !cert_path.as_ref().map(|p| p.is_file()).unwrap_or(false) {
        if let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
        {
            for _ in 0..3 {
                if let Ok(resp) = client.get("http://127.0.0.1:2019/pki/ca/local").send().await {
                    if let Ok(text) = resp.text().await {
                        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                            if let Some(pem) = json.get("root_certificate").and_then(|v| v.as_str()) {
                                let mut written = false;
                                if let Some(ref target) = cert_path {
                                    if let Some(parent) = target.parent() {
                                        let _ = fs::create_dir_all(parent);
                                    }
                                    if fs::write(target, pem).is_ok() {
                                        written = true;
                                    }
                                }
                                if !written {
                                    let fallback_dir = workbench_home().join("data");
                                    let _ = fs::create_dir_all(&fallback_dir);
                                    let fallback = fallback_dir.join("workbench-caddy-local-root.crt");
                                    if fs::write(&fallback, pem).is_ok() {
                                        cert_path = Some(fallback);
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(ref cert) = cert_path {
            if cert.is_file() {
                let cert_str = cert.to_string_lossy().to_string();
                let login_keychain = dirs::home_dir()
                    .map(|h| h.join("Library/Keychains/login.keychain-db"))
                    .filter(|p| p.exists())
                    .map(|p| p.to_string_lossy().to_string());

                // Run `security add-trusted-cert` directly inside the user's interactive Aqua GUI session
                // with explicit `-p ssl -p basic` trust policies so Chrome, Safari, Edge, Arc, and curl
                // all trust Caddy's local root CA cleanly.
                let out = tokio::task::spawn_blocking(move || {
                    let mut cmd = std::process::Command::new("security");
                    cmd.args(["add-trusted-cert", "-r", "trustRoot", "-p", "ssl", "-p", "basic"]);
                    if let Some(kc) = login_keychain {
                        cmd.args(["-k", &kc]);
                    }
                    cmd.arg(&cert_str);
                    cmd.output()
                })
                .await
                .map_err(|e| format!("Trust CA task failed: {}", e))?
                .map_err(|e| format!("Failed launching macOS Keychain trust prompt: {}", e))?;

                if out.status.success() {
                    return Ok("Caddy local root CA added to your macOS Login Keychain.".to_string());
                }
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(if err.is_empty() {
                    "Keychain trust authorization was cancelled.".to_string()
                } else {
                    err
                });
            }
        }
        Err("Caddy root certificate file could not be generated. Please ensure Caddy is running and try again.".to_string())
    }

    #[cfg(target_os = "linux")]
    {
        let cert = cert_path.ok_or_else(|| {
            "Could not locate Caddy's root certificate. Ensure Caddy is installed and running.".to_string()
        })?;
        if !cert.is_file() {
            return Err(format!(
                "Caddy root certificate was not found at {}. Start Caddy in Services and try again.",
                cert.display()
            ));
        }

        use std::os::unix::fs::OpenOptionsExt;
        let cert_str = cert.to_string_lossy().to_string();
        let unique_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = workbench_home().join("data");
        fs::create_dir_all(&tmp_dir)
            .map_err(|e| format!("Failed creating staging dir for CA script: {}", e))?;
        let script_path = tmp_dir.join(format!(".ca-trust-{}-{}.sh", std::process::id(), unique_ts));

        let sh_body = r#"#!/bin/sh
set -e
CERT="$1"

if [ ! -f "$CERT" ]; then
    echo "Certificate file not found: $CERT" >&2
    exit 1
fi

installed=0

# Arch / Manjaro / EndeavourOS (must precede Fedora's `update-ca-trust` binary check)
if [ -d /etc/ca-certificates/trust-source/anchors ]; then
    cp "$CERT" /etc/ca-certificates/trust-source/anchors/workbench-caddy-local-ca.crt
    chmod 644 /etc/ca-certificates/trust-source/anchors/workbench-caddy-local-ca.crt
    (trust extract-compat 2>/dev/null || update-ca-trust extract 2>/dev/null || update-ca-trust)
    installed=1
# openSUSE / SLES (must precede Debian's `update-ca-certificates` binary check)
elif [ -d /etc/pki/trust/anchors ]; then
    cp "$CERT" /etc/pki/trust/anchors/workbench-caddy-local-ca.crt
    chmod 644 /etc/pki/trust/anchors/workbench-caddy-local-ca.crt
    update-ca-certificates
    installed=1
# Fedora / RHEL / CentOS / Rocky / AlmaLinux / Amazon Linux
elif [ -d /etc/pki/ca-trust/source/anchors ]; then
    cp "$CERT" /etc/pki/ca-trust/source/anchors/workbench-caddy-local-ca.crt
    chmod 644 /etc/pki/ca-trust/source/anchors/workbench-caddy-local-ca.crt
    (update-ca-trust extract 2>/dev/null || update-ca-trust)
    installed=1
# Debian / Ubuntu / Pop!_OS / Mint
elif [ -d /usr/local/share/ca-certificates ] || command -v update-ca-certificates >/dev/null 2>&1; then
    mkdir -p /usr/local/share/ca-certificates
    cp "$CERT" /usr/local/share/ca-certificates/workbench-caddy-local-ca.crt
    chmod 644 /usr/local/share/ca-certificates/workbench-caddy-local-ca.crt
    update-ca-certificates
    installed=1
elif command -v update-ca-trust >/dev/null 2>&1; then
    mkdir -p /etc/pki/ca-trust/source/anchors
    cp "$CERT" /etc/pki/ca-trust/source/anchors/workbench-caddy-local-ca.crt
    chmod 644 /etc/pki/ca-trust/source/anchors/workbench-caddy-local-ca.crt
    (update-ca-trust extract 2>/dev/null || update-ca-trust)
    installed=1
fi

if [ "$installed" -eq 0 ]; then
    echo "Could not find a supported system CA trust directory." >&2
    exit 1
fi
"#;

        let mut sf = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&script_path)
            .map_err(|e| format!("Failed creating CA install script: {}", e))?;
        sf.write_all(sh_body.as_bytes())
            .map_err(|e| format!("Failed writing CA install script: {}", e))?;
        drop(sf);
        let script_str = script_path.to_string_lossy().to_string();
        let cert_arg = cert_str.clone();

        let out = tokio::task::spawn_blocking(move || {
            std::process::Command::new("pkexec")
                .args(["sh", &script_str, &cert_arg])
                .output()
        })
        .await
        .map_err(|e| format!("Trust CA task failed: {}", e))?
        .map_err(|e| format!("Failed launching pkexec for CA installation: {}", e))?;

        let _ = fs::remove_file(&script_path);

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() || out.status.code() == Some(126) {
                "Administrator permission was cancelled.".to_string()
            } else {
                err
            });
        }

        // Install to user's NSS stores (Chrome/Chromium/Firefox) if certutil is available
        let cert_str_clone = cert_str.clone();
        let nss_installed = tokio::task::spawn_blocking(move || {
            let mut updated = false;
            if let Some(home) = dirs::home_dir() {
                // Chrome / Chromium NSS database
                let nssdb = home.join(".pki/nssdb");
                let _ = fs::create_dir_all(&nssdb);
                let db_arg = format!("sql:{}", nssdb.display());
                if let Ok(cmd) = std::process::Command::new("certutil")
                    .args([
                        "-d",
                        &db_arg,
                        "-A",
                        "-t",
                        "C,,",
                        "-n",
                        "Workbench Caddy Local CA",
                        "-i",
                        &cert_str_clone,
                    ])
                    .output()
                {
                    if cmd.status.success() {
                        updated = true;
                    }
                }

                // Firefox profiles in ~/.mozilla/firefox
                let ff_dir = home.join(".mozilla/firefox");
                if let Ok(entries) = fs::read_dir(&ff_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() && path.join("cert9.db").exists() {
                            let prof_arg = format!("sql:{}", path.display());
                            let _ = std::process::Command::new("certutil")
                                .args([
                                    "-d",
                                    &prof_arg,
                                    "-A",
                                    "-t",
                                    "C,,",
                                    "-n",
                                    "Workbench Caddy Local CA",
                                    "-i",
                                    &cert_str_clone,
                                ])
                                .output();
                        }
                    }
                }
            }
            updated
        })
        .await
        .unwrap_or(false);

        let msg = if nss_installed {
            "Caddy local root CA added to Linux system trust store and browser NSS store.".to_string()
        } else {
            "Caddy local root CA added to Linux system trust store.".to_string()
        };
        return Ok(msg);
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(ref cert) = cert_path {
            if cert.is_file() {
                if is_pem_cert_file_trusted(cert) {
                    return Ok("Caddy local root CA is already trusted on Windows.".to_string());
                }
                let cert_str = cert.to_string_lossy().to_string();
                let tmp_dir = workbench_home().join("data");
                fs::create_dir_all(&tmp_dir)
                    .map_err(|e| format!("Failed creating staging dir for CA script: {}", e))?;
                let unique_ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                let script_path =
                    tmp_dir.join(format!(".ca-trust-{}-{}.ps1", std::process::id(), unique_ts));
                let ps_body = format!(
                    "Set-StrictMode -Off\n\
                     $ErrorActionPreference = 'Stop'\n\
                     $certPath = '{cert}'\n\
                     $installed = $false\n\
                     try {{\n\
                         Import-Certificate -FilePath $certPath -CertStoreLocation 'Cert:\\LocalMachine\\Root' | Out-Null\n\
                         $installed = $true\n\
                     }} catch {{}}\n\
                     if (-not $installed) {{\n\
                         & certutil.exe -addstore -f ROOT $certPath\n\
                         if ($LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}\n\
                     }}\n",
                    cert = cert_str.replace('\'', "''")
                );
                fs::write(&script_path, format!("\u{feff}{}", ps_body))
                    .map_err(|e| format!("Failed writing CA install script: {}", e))?;
                let script_str = script_path.to_string_lossy().to_string();

                let admin_out = tokio::task::spawn_blocking(move || {
                    use std::os::windows::process::CommandExt;
                    let runner = "try { \
                        $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator); \
                        if ($isAdmin) { \
                            & powershell.exe -NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File $env:WB_CA_SCRIPT; \
                            exit $LASTEXITCODE \
                        } \
                        $argLine = '-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File \"' + $env:WB_CA_SCRIPT + '\"'; \
                        $p = Start-Process -FilePath 'powershell.exe' -ArgumentList $argLine -Verb RunAs -Wait -PassThru -WindowStyle Hidden; \
                        exit $p.ExitCode \
                    } catch { exit 1223 }";
                    let mut cmd = std::process::Command::new("powershell");
                    cmd.creation_flags(0x08000000);
                    cmd.env("WB_CA_SCRIPT", &script_str);
                    cmd.args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", runner])
                        .output()
                })
                .await
                .map_err(|e| format!("Trust CA task failed: {}", e))?
                .map_err(|e| format!("Failed launching UAC prompt for CA trust: {}", e))?;

                let _ = fs::remove_file(&script_path);

                if admin_out.status.success() {
                    if is_pem_cert_file_trusted(cert) {
                        return Ok(
                            "Caddy local root CA added to Windows Trusted Root Certification Authorities."
                                .to_string(),
                        );
                    }
                    return Err(
                        "Certificate installer finished, but the Caddy root CA was not verified in Windows Trusted Root Certification Authorities."
                            .to_string(),
                    );
                }
                let stderr = String::from_utf8_lossy(&admin_out.stderr).trim().to_string();
                return Err(if admin_out.status.code() == Some(1223) {
                    "Administrator permission was cancelled.".to_string()
                } else if !stderr.is_empty() {
                    stderr
                } else {
                    format!(
                        "Failed trusting Caddy root CA (exit status {}).",
                        admin_out.status
                    )
                });
            }
        }

        if is_local_ca_trusted() {
            return Ok("Caddy local root CA is already trusted on Windows.".to_string());
        }

        let _ = _caddy;
        return Err(
            "Caddy root certificate file could not be generated. Please ensure Caddy is running and try again."
                .to_string(),
        );
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let out = tokio::task::spawn_blocking(move || std::process::Command::new(_caddy).arg("trust").output())
            .await
            .map_err(|e| format!("Trust CA task failed: {}", e))?
            .map_err(|e| format!("Failed running 'caddy trust': {}", e))?;

        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .trim()
        .to_string();

        if out.status.success() {
            Ok(if combined.is_empty() {
                "Local development root CA trusted successfully.".to_string()
            } else {
                combined
            })
        } else {
            Err(if combined.is_empty() {
                format!("'caddy trust' exited with status {}", out.status)
            } else {
                combined
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_services_cover_core_stack() {
        assert!(BUILTIN_SERVICES.iter().any(|s| s.id == "caddy"));
        assert!(BUILTIN_SERVICES.iter().any(|s| s.id == "phpmyadmin"));
        assert!(BUILTIN_SERVICES.iter().any(|s| s.id == "mariadb"));
        assert!(BUILTIN_SERVICES.iter().any(|s| s.id == "postgresql"));
        assert!(BUILTIN_SERVICES.iter().any(|s| s.id == "redis"));
        assert!(BUILTIN_SERVICES.iter().any(|s| s.id == "apache"));
    }

    #[test]
    fn share_guards_block_dotfiles_and_dev_tools() {
        let mut g = String::new();
        write_share_guards(&mut g);
        assert!(g.contains("respond @wb_backslash 404"));
        assert!(g.contains("respond @wb_dotfiles 404"));
        assert!(g.contains("not path /.well-known/*"));
        assert!(g.contains("respond @wb_sensitive 404"));
        assert!(g.contains("/storage/logs/*") && g.contains("*.sqlite*"));
        assert!(g.contains("/telescope/*") && g.contains("/_debugbar/*") && g.contains("/horizon/*"));
        assert!(g.contains("X-Robots-Tag"));
    }

    #[test]
    fn generates_caddyfile_and_apache_and_pma_configs() {
        let sites = vec![
            LocalSite {
                domain: "shop.test".to_string(),
                project_path: "/work/shop".to_string(),
                server: "caddy".to_string(),
                mode: "php".to_string(),
                proxy_port: None,
                docroot_subpath: Some("public".to_string()),
                https: true,
                expose_lan: true,
            },
            LocalSite {
                domain: "web.test".to_string(),
                project_path: "/work/web".to_string(),
                server: "caddy".to_string(),
                mode: "proxy".to_string(),
                proxy_port: Some(5173),
                docroot_subpath: None,
                https: false,
                expose_lan: false,
            },
            LocalSite {
                domain: "legacy.test".to_string(),
                project_path: "/work/legacy".to_string(),
                server: "apache".to_string(),
                mode: "php".to_string(),
                proxy_port: None,
                docroot_subpath: Some("public".to_string()),
                https: false,
                expose_lan: false,
            },
        ];

        let caddy = generate_caddyfile_with_lan_ip(8080, &sites, 8088, 8081, Some("192.168.1.50"));
        let php_ports = php_site_worker_ports(&sites);
        let shop_port = php_ports["shop.test"];
        assert!(caddy.contains("http://192.168.1.50:8080 {\n"));
        assert!(caddy.contains("http://127.0.0.1:8080 {\n\t@not_loopback not remote_ip 127.0.0.1 ::1"));
        assert!(caddy.contains("http://shop.test:8080 {\n\treverse_proxy"));
        assert!(caddy.contains("http://web.test:8080 {\n\t@not_loopback not remote_ip 127.0.0.1 ::1"));
        assert!(caddy.contains("https://shop.test:8443"));
        assert!(caddy.contains("tls internal"));
        assert!(caddy.contains(&format!("reverse_proxy 127.0.0.1:{}", shop_port)));
        assert!(caddy.contains("reverse_proxy 127.0.0.1:5173"));

        let caddy_no_lan = generate_caddyfile_with_lan_ip(8080, &sites, 8088, 8081, None);
        assert!(!caddy_no_lan.contains("# LAN-exposed site:"));

        // Reordering sites must NOT change any domain's assigned PHP worker port
        let mut reversed = sites.clone();
        reversed.reverse();
        assert_eq!(php_site_worker_ports(&reversed)["shop.test"], shop_port);
        assert!(caddy.contains("http://phpmyadmin.test:8080 {\n\t@not_loopback not remote_ip 127.0.0.1 ::1"));
        assert!(caddy.contains("https://phpmyadmin.test:8443 {\n\ttls internal\n\t@not_loopback not remote_ip 127.0.0.1 ::1"));
        assert!(caddy.contains("http://legacy.test:8080 {\n\t@not_loopback not remote_ip 127.0.0.1 ::1"));
        assert!(caddy.contains("reverse_proxy 127.0.0.1:8081"));

        let apache = generate_apache_conf(8081, &sites);
        assert!(apache.contains("ServerName _default_"));
        assert!(apache.contains("Require all denied"));
        assert!(apache.contains("ServerName legacy.test"));
        assert!(apache.contains("AllowOverride All"));
        // Caddy must not emit a bare `:8080` catch-all that hijacks unlinked *.test domains
        assert!(!caddy.contains(", :8080 {"));
        assert!(!caddy.contains("\n:8080 {"));

        let pma = generate_phpmyadmin_config(&[
            ("MariaDB 11.4".to_string(), 3306),
            ("MariaDB 10.11".to_string(), 3307),
        ]);
        assert!(pma.contains("$cfg['Servers'][1]['port'] = '3306';"));
        assert!(pma.contains("$cfg['Servers'][2]['port'] = '3307';"));
    }

    #[test]
    fn validates_local_site_and_blocks_config_injection() {
        let base = LocalSite {
            domain: "myapp.test".to_string(),
            project_path: "/work/myapp".to_string(),
            server: "caddy".to_string(),
            mode: "php".to_string(),
            proxy_port: None,
            docroot_subpath: Some("public".to_string()),
            https: true,
            expose_lan: false,
        };
        assert!(validate_local_site(&base).is_ok());

        let mut reserved = base.clone();
        reserved.domain = "phpmyadmin.test".to_string();
        assert!(validate_local_site(&reserved).is_err());

        let mut injected_path = base.clone();
        injected_path.project_path = "/work/app\"\n\trespond \"pwned".to_string();
        assert!(validate_local_site(&injected_path).is_err());

        let mut bad_docroot = base.clone();
        bad_docroot.docroot_subpath = Some("../etc".to_string());
        assert!(validate_local_site(&bad_docroot).is_err());

        let mut bs_docroot = base.clone();
        bs_docroot.docroot_subpath = Some(r"a\..\..\etc".to_string());
        assert!(validate_local_site(&bs_docroot).is_err());

        let mut bad_port = base;
        bad_port.mode = "proxy".to_string();
        bad_port.proxy_port = Some(3306);
        assert!(validate_local_site(&bad_port).is_err());
    }

    #[test]
    fn hosts_block_roundtrip_preserves_existing_entries() {
        let existing = "127.0.0.1 localhost\n::1 localhost\n";
        let block = build_hosts_block(&["shop.test".to_string()]);
        let combined = format!("{}{}", existing, block);
        assert!(combined.contains("127.0.0.1 shop.test"));
        assert!(combined.contains("::1 shop.test"));
        assert_eq!(strip_workbench_hosts_block(&combined), existing);
    }

    #[test]
    fn patches_macos_pf_conf_safely_and_idempotently() {
        assert!(patch_macos_pf_conf("").is_err());
        assert!(patch_macos_pf_conf("   \n  ").is_err());

        let apple_pf = "\
scrub-anchor \"com.apple/*\"
nat-anchor \"com.apple/*\"
rdr-anchor \"com.apple/*\"
dummynet-anchor \"com.apple/*\"
anchor \"com.apple/*\"
load anchor \"com.apple\" from \"/etc/pf.anchors/com.apple\"
";
        let once = patch_macos_pf_conf(apple_pf).unwrap();
        let expected_rdr = format!("rdr-anchor \"{}\"", PF_ANCHOR_NAME);
        let expected_load = format!(
            "load anchor \"{}\" from \"{}\"",
            PF_ANCHOR_NAME, PF_ANCHOR_PATH
        );
        assert!(once.contains(&format!("rdr-anchor \"com.apple/*\"\n{}\n", expected_rdr)));
        assert!(once.ends_with(&format!("{}\n", expected_load)));

        // Re-patching must remain idempotent
        let twice = patch_macos_pf_conf(&once).unwrap();
        assert_eq!(twice, once);

        // No existing rdr-anchor: must insert BEFORE filter rules (`block all`)
        let filter_only = "set block-policy return\nblock all\n";
        let patched_filter = patch_macos_pf_conf(filter_only).unwrap();
        let rdr_idx = patched_filter.find(&expected_rdr).unwrap();
        let block_idx = patched_filter.find("block all").unwrap();
        assert!(rdr_idx < block_idx);
    }

    #[test]
    fn atomic_local_site_rename_preserves_port_and_rolls_back_on_conflict() {
        let mut sites = vec![
            LocalSite {
                domain: "app.test".to_string(),
                project_path: "/work/app".to_string(),
                server: "caddy".to_string(),
                mode: "proxy".to_string(),
                proxy_port: Some(5173),
                docroot_subpath: None,
                https: true,
                expose_lan: false,
            },
            LocalSite {
                domain: "other.test".to_string(),
                project_path: "/work/other".to_string(),
                server: "caddy".to_string(),
                mode: "php".to_string(),
                proxy_port: None,
                docroot_subpath: Some("public".to_string()),
                https: false,
                expose_lan: false,
            },
        ];

        // Renaming onto another project's domain fails and leaves original domain intact
        let conflict = LocalSite {
            domain: "other.test".to_string(),
            project_path: "/work/app".to_string(),
            server: "caddy".to_string(),
            mode: "proxy".to_string(),
            proxy_port: Some(5173),
            docroot_subpath: None,
            https: true,
            expose_lan: false,
        };
        assert!(apply_local_site_mutation(&mut sites, conflict, Some("app.test")).is_err());
        assert!(sites.iter().any(|s| s.domain == "app.test"));

        // Renaming to a free domain while keeping proxy port 5173 succeeds atomically
        let renamed = LocalSite {
            domain: "renamed.test".to_string(),
            project_path: "/work/app".to_string(),
            server: "caddy".to_string(),
            mode: "proxy".to_string(),
            proxy_port: Some(5173),
            docroot_subpath: None,
            https: true,
            expose_lan: false,
        };
        assert!(apply_local_site_mutation(&mut sites, renamed, Some("app.test")).is_ok());
        assert!(!sites.iter().any(|s| s.domain == "app.test"));
        assert!(sites
            .iter()
            .any(|s| s.domain == "renamed.test" && s.proxy_port == Some(5173)));
    }

    #[test]
    fn in_flight_guard_blocks_duplicate_and_releases_on_drop() {
        static TEST_IN_FLIGHT: OnceLock<std::sync::Mutex<HashSet<String>>> = OnceLock::new();
        let first = InFlightGuard::try_acquire(&TEST_IN_FLIGHT, "caddy:2.11".to_string());
        assert!(first.is_some());
        assert!(InFlightGuard::try_acquire(&TEST_IN_FLIGHT, "caddy:2.11".to_string()).is_none());
        assert!(InFlightGuard::try_acquire(&TEST_IN_FLIGHT, "mariadb:11.4".to_string()).is_some());
        drop(first);
        assert!(InFlightGuard::try_acquire(&TEST_IN_FLIGHT, "caddy:2.11".to_string()).is_some());
    }

    #[test]
    fn decodes_pem_certificate_to_der_and_rejects_invalid() {
        // "Hello!" -> SGVsbG8h (no padding), "Hello" -> SGVsbG8= (1 pad), "Hi" -> SGk= (wait: "Hi" -> SGk=, "A" -> QQ==)
        let pem_no_pad = "-----BEGIN CERTIFICATE-----\nSGVs\nbG8h\n-----END CERTIFICATE-----\n";
        assert_eq!(
            decode_first_pem_cert_der(pem_no_pad).as_deref(),
            Some(b"Hello!".as_slice())
        );
        let pem_one_pad = "-----BEGIN CERTIFICATE-----\nSGVsbG8=\n-----END CERTIFICATE-----";
        assert_eq!(
            decode_first_pem_cert_der(pem_one_pad).as_deref(),
            Some(b"Hello".as_slice())
        );
        let pem_two_pad = "-----BEGIN CERTIFICATE-----\nQQ==\n-----END CERTIFICATE-----";
        assert_eq!(
            decode_first_pem_cert_der(pem_two_pad).as_deref(),
            Some(b"A".as_slice())
        );

        assert!(decode_first_pem_cert_der("not a cert").is_none());
        assert!(decode_first_pem_cert_der("-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----").is_none());
        assert!(decode_first_pem_cert_der("-----BEGIN CERTIFICATE-----\nQQ=A\n-----END CERTIFICATE-----").is_none());
    }

    #[test]
    fn parses_windows_whoami_sid_safely() {
        assert_eq!(
            parse_windows_whoami_sid("\"xtremelite-pc\\\\aquinas\",\"S-1-5-21-4017232532-1805537802-2519521907-1002\"\r\n")
                .as_deref(),
            Some("S-1-5-21-4017232532-1805537802-2519521907-1002")
        );
        assert_eq!(
            parse_windows_whoami_sid("\"user\",\"S-1-5-18;icacls foo\""),
            None
        );
        assert_eq!(parse_windows_whoami_sid("not-a-sid"), None);
    }

    #[test]
    fn normalizes_project_paths_for_cross_platform_comparison() {
        assert!(same_project_path(r"C:\Work\App\", "c:/work/app"));
        assert!(same_project_path(r"C:\", "c:/"));
        #[cfg(not(target_os = "windows"))]
        assert!(!same_project_path("/srv/App", "/srv/app"));
    }

    #[test]
    fn apply_local_site_mutation_preserves_order_and_handles_edits_and_renames() {
        let mut sites = vec![
            LocalSite {
                domain: "first.test".to_string(),
                project_path: r"C:\Work\a".to_string(),
                server: "caddy".to_string(),
                mode: "proxy".to_string(),
                proxy_port: Some(5173),
                docroot_subpath: None,
                https: true,
                expose_lan: false,
            },
            LocalSite {
                domain: "second.test".to_string(),
                project_path: r"C:\Work\b".to_string(),
                server: "caddy".to_string(),
                mode: "php".to_string(),
                proxy_port: None,
                docroot_subpath: Some("public".to_string()),
                https: false,
                expose_lan: false,
            },
            LocalSite {
                domain: "sameproj.test".to_string(),
                project_path: r"C:\Work\a".to_string(),
                server: "caddy".to_string(),
                mode: "static".to_string(),
                proxy_port: None,
                docroot_subpath: None,
                https: false,
                expose_lan: false,
            },
        ];

        // 1. Renaming index 0 preserves its index ahead of second.test
        let renamed_first = LocalSite {
            domain: "renamed.test".to_string(),
            project_path: r"C:\Work\a".to_string(),
            server: "caddy".to_string(),
            mode: "proxy".to_string(),
            proxy_port: Some(5173),
            docroot_subpath: None,
            https: true,
            expose_lan: false,
        };
        assert!(apply_local_site_mutation(&mut sites, renamed_first, Some("first.test")).is_ok());
        assert_eq!(sites[0].domain, "renamed.test");
        assert_eq!(sites[1].domain, "second.test");

        // 2. Renaming onto another domain already linked to the SAME project fails and leaves both intact
        let collide_same_proj = LocalSite {
            domain: "sameproj.test".to_string(),
            project_path: r"C:\Work\a".to_string(),
            server: "caddy".to_string(),
            mode: "proxy".to_string(),
            proxy_port: Some(5173),
            docroot_subpath: None,
            https: true,
            expose_lan: false,
        };
        assert!(
            apply_local_site_mutation(&mut sites, collide_same_proj, Some("renamed.test")).is_err()
        );
        assert!(sites.iter().any(|s| s.domain == "renamed.test"));
        assert!(sites.iter().any(|s| s.domain == "sameproj.test"));

        // 3. Editing renamed.test in place allows changing project_path without false duplicate error
        let changed_path = LocalSite {
            domain: "renamed.test".to_string(),
            project_path: r"C:\Work\new_a".to_string(),
            server: "caddy".to_string(),
            mode: "proxy".to_string(),
            proxy_port: Some(5173),
            docroot_subpath: None,
            https: true,
            expose_lan: false,
        };
        assert!(
            apply_local_site_mutation(&mut sites, changed_path, Some("renamed.test")).is_ok()
        );
        assert_eq!(sites[0].project_path, r"C:\Work\new_a");

        // 4. Re-adding with previous_domain = None succeeds when Windows path casing/slashes match
        let re_add = LocalSite {
            domain: "renamed.test".to_string(),
            project_path: "c:/work/new_a/".to_string(),
            server: "caddy".to_string(),
            mode: "proxy".to_string(),
            proxy_port: Some(5173),
            docroot_subpath: None,
            https: true,
            expose_lan: false,
        };
        assert!(apply_local_site_mutation(&mut sites, re_add, None).is_ok());
        assert_eq!(sites[0].project_path, "c:/work/new_a/");
    }

    #[test]
    fn parses_and_validates_vite_hot_urls() {
        assert_eq!(
            parse_vite_hot_url("http://[::1]:5173/\r\n", "ezy-loan.test"),
            Some(("http://[::1]:5173".to_string(), 5173, false))
        );
        assert_eq!(
            parse_vite_hot_url("http://127.0.0.1:5174", "ezy-loan.test"),
            Some(("http://127.0.0.1:5174".to_string(), 5174, false))
        );
        assert_eq!(
            parse_vite_hot_url("http://0.0.0.0:5173", "ezy-loan.test"),
            Some(("http://0.0.0.0:5173".to_string(), 5173, false))
        );
        assert_eq!(
            parse_vite_hot_url("https://ezy-loan.test:5173", "ezy-loan.test"),
            Some(("https://ezy-loan.test:5173".to_string(), 5173, true))
        );

        assert!(parse_vite_hot_url("http://evil.com:5173", "ezy-loan.test").is_none());
        assert!(parse_vite_hot_url("http://127.0.0.1:80", "ezy-loan.test").is_none());
        assert!(parse_vite_hot_url("http://127.0.0.1:5173/evil", "ezy-loan.test").is_none());
        assert!(parse_vite_hot_url("http://127.0.0.1:5173\nrespond 200", "ezy-loan.test").is_none());
        assert!(parse_vite_hot_url("ftp://127.0.0.1:5173", "ezy-loan.test").is_none());
    }

    #[test]
    fn generates_caddyfile_with_same_origin_vite_proxy_for_local_and_share() {
        let sites = vec![
            LocalSite {
                domain: "ezy-loan.test".to_string(),
                project_path: "/work/ezy-loan".to_string(),
                server: "caddy".to_string(),
                mode: "php".to_string(),
                proxy_port: None,
                docroot_subpath: Some("public".to_string()),
                https: true,
                expose_lan: false,
            },
            LocalSite {
                domain: "plain.test".to_string(),
                project_path: "/work/plain".to_string(),
                server: "caddy".to_string(),
                mode: "php".to_string(),
                proxy_port: None,
                docroot_subpath: Some("public".to_string()),
                https: false,
                expose_lan: false,
            },
            LocalSite {
                domain: "spa.test".to_string(),
                project_path: "/work/spa".to_string(),
                server: "caddy".to_string(),
                mode: "proxy".to_string(),
                proxy_port: Some(5174),
                docroot_subpath: None,
                https: false,
                expose_lan: false,
            },
        ];
        let vite = LiveViteTarget {
            raw_origin: "http://[::1]:5173".to_string(),
            upstream_addr: "127.0.0.1:5173".to_string(),
            port: 5173,
            is_https: false,
        };
        let mut vite_map = HashMap::new();
        vite_map.insert("ezy-loan.test".to_string(), vite.clone());

        let caddy = generate_caddyfile_with_options(8080, &sites, 8088, 8081, None, &vite_map);
        assert!(caddy.contains("@wb_vite path /@vite/* /@fs/* /@id/* /@react-refresh /__vite_ping /resources/* /node_modules/*"));
        assert!(caddy.contains("header Sec-WebSocket-Protocol *vite-hmr*"));
        assert!(caddy.contains("header_up Host localhost:5173"));
        assert!(caddy.contains("header_up X-Workbench-Vite-Origin \"http://[::1]:5173\""));
        assert!(caddy.contains("header_up -X-Workbench-Vite-Origin"));
        assert!(caddy.contains("reverse_proxy 127.0.0.1:5174 [::1]:5174"));
        assert!(caddy.contains("lb_policy first"));

        let mut share_guards = String::new();
        write_share_guards_for_site(&mut share_guards, true);
        assert!(share_guards.contains("not path /.well-known/*"));
        assert!(share_guards.contains("not path /node_modules/.vite/*"));
        assert!(share_guards.contains("respond @wb_dotfiles 404"));

        let mut share_vite = String::new();
        write_vite_proxy_handlers(&mut share_vite, &vite, true);
        assert!(share_vite.contains("/@vite/*"));
        assert!(share_vite.contains("/resources/*"));
        assert!(share_vite.contains("/node_modules/*"));
        assert!(!share_vite.contains("/@fs/*"));
    }

    #[test]
    fn inspects_live_vs_stale_vite_hot_using_ephemeral_listener() {
        let dir = tempfile::tempdir().unwrap();
        let public_dir = dir.path().join("public");
        fs::create_dir_all(public_dir.join("build")).unwrap();
        fs::write(public_dir.join("build").join("manifest.json"), "{}").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        fs::write(
            public_dir.join("hot"),
            format!("http://[::1]:{}\n", port),
        )
        .unwrap();

        let site = LocalSite {
            domain: "ezy-loan.test".to_string(),
            project_path: dir.path().to_string_lossy().to_string(),
            server: "caddy".to_string(),
            mode: "php".to_string(),
            proxy_port: None,
            docroot_subpath: Some("public".to_string()),
            https: true,
            expose_lan: false,
        };
        let blocked = [8080, 8443, 8081, 8088, 2019];

        let (running, live) = inspect_site_vite_hot_for_site(&site, &blocked);
        assert_eq!(running.state, "running");
        assert_eq!(running.port, Some(port));
        assert_eq!(
            running.upstream_addr.as_deref(),
            Some(format!("127.0.0.1:{}", port).as_str())
        );
        assert!(running.has_build);
        assert!(live.is_some());

        drop(listener);
        let (stale, live_after) = inspect_site_vite_hot_for_site(&site, &blocked);
        assert_eq!(stale.state, "stale");
        assert_eq!(stale.port, Some(port));
        assert!(stale.upstream_addr.is_none());
        assert!(live_after.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn external_process_matching_ignores_unrelated_daemons() {
        let home = "/Users/dev/.workbench";
        // Realistic `ps -o pid=,args=` output with leading spaces and multi-space padding
        assert_eq!(
            match_managed_process_line(
                "  7536 /opt/homebrew/bin/postgres -D /tmp/leadly -p 54329",
                &["postgres", "postmaster"],
                home
            ),
            None
        );
        assert_eq!(
            match_managed_process_line(
                " 99488   /Users/dev/.workbench/runtimes/services/postgresql/18.7/bin/postgres -D /Users/dev/.workbench/data/postgresql/18 -p 5432",
                &["postgres", "postmaster"],
                home
            ),
            Some(99488)
        );
        assert_eq!(
            match_managed_process_line(
                "1234 redis-server 127.0.0.1:6379",
                &["redis-server"],
                home
            ),
            None
        );
        // Managed home path containing spaces
        let spaced_home = "/Users/Jane Doe/.workbench";
        assert_eq!(
            match_managed_process_line(
                "  4210 /Users/Jane Doe/.workbench/runtimes/services/redis/8.12.2/bin/redis-server /Users/Jane Doe/.workbench/data/redis/redis.conf",
                &["redis-server"],
                spaced_home
            ),
            Some(4210)
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_symlink_target_replaces_dangling_and_keeps_valid() {
        let dir = tempfile::tempdir().unwrap();
        let managed_root = dir.path().join("managed");
        let target_missing = managed_root.join("18.6");
        let target_old_managed = managed_root.join("18.7");
        let target_new_managed = managed_root.join("18.8");
        let external_target = dir.path().join("homebrew-pg");
        let link = dir.path().join("postgresql@18");
        fs::create_dir_all(&target_old_managed).unwrap();
        fs::create_dir_all(&target_new_managed).unwrap();
        fs::create_dir_all(&external_target).unwrap();

        // Dangling symlink gets replaced
        std::os::unix::fs::symlink(&target_missing, &link).unwrap();
        assert!(ensure_symlink_target(&link, &target_new_managed, Some(&managed_root)).unwrap());
        assert_eq!(fs::read_link(&link).unwrap(), target_new_managed);

        // Same valid target is a no-op
        assert!(!ensure_symlink_target(&link, &target_new_managed, Some(&managed_root)).unwrap());

        // Valid symlink pointing to another managed version gets retargeted
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&target_old_managed, &link).unwrap();
        assert!(ensure_symlink_target(&link, &target_new_managed, Some(&managed_root)).unwrap());
        assert_eq!(fs::read_link(&link).unwrap(), target_new_managed);

        // Valid external symlink outside managed_root is kept untouched
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&external_target, &link).unwrap();
        assert!(!ensure_symlink_target(&link, &target_new_managed, Some(&managed_root)).unwrap());
        assert_eq!(fs::read_link(&link).unwrap(), external_target);
    }
}
