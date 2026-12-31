use crate::config::{
    db_path, is_valid_dir, load_config, modify_config, shims_dir, DbServerProfile, DeleteMode,
    LocalSite, WorkbenchConfig,
};
use crate::databases::{
    assign_user_to_database, create_database, create_db_user, drop_database, drop_db_user,
    export_database, export_server, import_database, import_server, inspect_db_server,
    inspect_table, list_database_tables, remove_db_server, revoke_user_from_database,
    save_db_server, DbServerInspection, DbTableInfo, DbTablePreview,
};
use crate::db::{CleanupStats, Database};
use crate::runtimes::php_ext::{
    inspect_php_version, toggle_php_extension, update_php_ini_settings, PhpIniSettings,
    PhpVersionDetails,
};
use crate::runtimes::{
    get_project_pins, get_rustup_status, install_runtime, install_rustup, list_runtime_catalog,
    run_rustup_action, set_default_runtime, set_project_pin, sync_shims, uninstall_runtime,
    RuntimeVersionEntry, RustupStatus, ShimSyncReport,
};
use crate::services::{
    add_or_replace_local_site, clear_stale_vite_hot, generate_apache_conf, generate_caddyfile,
    get_network_status, get_service_logs, inspect_all_vite_hot_statuses, inspect_site_vite_hot,
    install_service, list_services, normalize_site_domain, refresh_live_vite_targets_for_config,
    reload_caddy_or_restart, reload_caddyfile_only, remove_local_site, restart_service,
    start_all_services, start_service, stop_all_services, stop_service, switch_service_version,
    sync_hosts_file, trust_local_ca, try_silent_hosts_sync, uninstall_service, upgrade_service,
    NetworkStatus, ServiceLogsResponse, ServiceStatusInfo, SharedSupervisor, ViteHotStatus,
};
use crate::shell::{
    clean_uninstall_workbench, detect_system_tools, get_shell_status, install_shell_integration,
    remove_shell_integration, DetectedTool, ShellIntegrationStatus, UninstallReport,
};
use crate::storage::{
    clean_global_cache, discover_projects_fast, hibernate_project, scan_global_caches,
    scan_workspaces, GlobalCacheInfo, HibernateResult, ScanResult,
};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_dialog::DialogExt;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

#[derive(Debug, Clone, Serialize)]
pub struct WakeLogEvent {
    pub project_path: String,
    pub line: String,
    pub stream: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WakeDoneEvent {
    pub project_path: String,
    pub success: bool,
    pub message: String,
}

#[tauri::command]
pub fn get_config() -> Result<WorkbenchConfig, String> {
    ensure_local_db_profiles().map(crate::config::sanitize_config_for_frontend)
}

/// Adds a Databases-tab profile once for each installed Workbench-managed PostgreSQL/Redis
/// engine. Seeded engines are recorded so deleting an auto-added profile keeps it deleted.
fn ensure_local_db_profiles() -> Result<WorkbenchConfig, String> {
    use crate::config::{workbench_home, DbServerProfile};
    modify_config(|c| {
        let mut changed = false;
        let services_root = workbench_home().join("runtimes/services");
        for (engine, label, default_port, user, bins) in [
            (
                "postgresql",
                "PostgreSQL",
                5432u16,
                "postgres",
                &["bin/postgres", "bin/postgres.exe"][..],
            ),
            (
                "redis",
                "Redis",
                6379u16,
                "",
                &["redis-server", "redis-server.exe", "bin/redis-server"][..],
            ),
        ] {
            if c.auto_profiles_seeded.iter().any(|e| e == engine) {
                continue;
            }
            // Require a real installed version directory containing the service binary
            // (ignore empty leftover dirs or metadata like .DS_Store).
            let installed = std::fs::read_dir(services_root.join(engine))
                .map(|entries| {
                    entries.flatten().any(|entry| {
                        let p = entry.path();
                        p.is_dir() && bins.iter().any(|rel| p.join(rel).is_file())
                    })
                })
                .unwrap_or(false);
            if !installed {
                continue;
            }
            c.auto_profiles_seeded.push(engine.to_string());
            changed = true;
            if c.db_servers.iter().any(|s| s.engine == engine) {
                continue;
            }
            let port = c.service_ports.get(engine).copied().unwrap_or(default_port);
            c.db_servers.push(DbServerProfile {
                id: format!("local-{}", engine),
                name: format!("Local {} ({})", label, port),
                engine: engine.to_string(),
                host: "127.0.0.1".to_string(),
                port,
                username: user.to_string(),
                password: String::new(),
            });
        }
        Ok((c.clone(), changed))
    })
}

#[tauri::command]
pub fn update_config(config: crate::config::WorkbenchConfigPatch) -> Result<WorkbenchConfig, String> {
    modify_config(|existing| {
        if let Some(delete_mode) = config.delete_mode {
            existing.delete_mode = delete_mode;
        }
        if let Some(stale_days) = config.stale_days {
            existing.stale_days = stale_days.clamp(1, 365);
        }
        if let Some(theme) = config.theme {
            existing.theme = theme;
        }
        if let Some(disabled_services) = config.disabled_services {
            existing.disabled_services = disabled_services;
        }
        if let Some(disabled_runtimes) = config.disabled_runtimes {
            existing.disabled_runtimes = disabled_runtimes;
        }
        if let Some(auto_check_updates) = config.auto_check_updates {
            existing.auto_check_updates = auto_check_updates;
        }
        if let Some(initial_setup_completed) = config.initial_setup_completed {
            existing.initial_setup_completed = initial_setup_completed;
        }
        Ok((
            crate::config::sanitize_config_for_frontend(existing.clone()),
            true,
        ))
    })
}

#[tauri::command]
pub async fn pick_workspace_folder(app: AppHandle) -> Result<Option<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Select Workspace Folder to Scan")
        .pick_folder(move |folder_path| {
            let resolved = folder_path.and_then(|fp| fp.into_path().ok()).map(|p| {
                p.to_string_lossy().to_string()
            });
            let _ = tx.send(resolved);
        });

    rx.await
        .map_err(|_| "Folder picker was cancelled unexpectedly".to_string())
}

#[tauri::command]
pub fn add_scan_root(path: String) -> Result<WorkbenchConfig, String> {
    if !is_valid_dir(&path) {
        return Err(format!("Directory does not exist: {}", path));
    }
    modify_config(|cfg| {
        let mut changed = false;
        if !cfg.scan_roots.contains(&path) {
            cfg.scan_roots.push(path);
            changed = true;
        }
        Ok((
            crate::config::sanitize_config_for_frontend(cfg.clone()),
            changed,
        ))
    })
}

#[tauri::command]
pub fn remove_scan_root(path: String) -> Result<WorkbenchConfig, String> {
    modify_config(|cfg| {
        let before = cfg.scan_roots.len();
        cfg.scan_roots.retain(|r| r != &path);
        Ok((
            crate::config::sanitize_config_for_frontend(cfg.clone()),
            cfg.scan_roots.len() != before,
        ))
    })
}

#[tauri::command]
pub async fn discover_projects_fast_cmd() -> Result<ScanResult, String> {
    let cfg = load_config()?;
    tokio::task::spawn_blocking(move || discover_projects_fast(&cfg.scan_roots))
        .await
        .map_err(|e| format!("Fast discovery failed: {}", e))
}

#[tauri::command]
pub async fn scan_projects() -> Result<ScanResult, String> {
    let cfg = load_config()?;
    tokio::task::spawn_blocking(move || scan_workspaces(&cfg.scan_roots))
        .await
        .map_err(|e| format!("Scan task failed: {}", e))
}

#[tauri::command]
pub async fn hibernate_project_cmd(
    project_path: String,
    selected_artifacts: Option<Vec<String>>,
    delete_mode: Option<DeleteMode>,
) -> Result<HibernateResult, String> {
    let cfg = load_config()?;
    let mode = delete_mode.unwrap_or(cfg.delete_mode);
    let mode_label = match mode {
        DeleteMode::Trash => "trash",
        DeleteMode::Permanent => "permanent",
    }
    .to_string();

    tokio::task::spawn_blocking(move || {
        let res = hibernate_project(&project_path, selected_artifacts.as_deref(), &mode)?;
        if res.bytes_reclaimed > 0 {
            if let Ok(db) = Database::open(&db_path()) {
                let _ = db.record_cleanup(
                    &res.project_path,
                    &res.project_name,
                    "project_hibernate",
                    res.bytes_reclaimed,
                    &mode_label,
                );
            }
        }
        Ok(res)
    })
    .await
    .map_err(|e| format!("Hibernate task failed: {}", e))?
}

#[tauri::command]
pub async fn hibernate_projects_bulk(
    project_paths: Vec<String>,
    delete_mode: Option<DeleteMode>,
) -> Result<Vec<HibernateResult>, String> {
    let cfg = load_config()?;
    let mode = delete_mode.unwrap_or(cfg.delete_mode);
    let mode_label = match mode {
        DeleteMode::Trash => "trash",
        DeleteMode::Permanent => "permanent",
    }
    .to_string();

    tokio::task::spawn_blocking(move || {
        let mut results = Vec::new();
        let db = Database::open(&db_path()).ok();
        for p in project_paths {
            match hibernate_project(&p, None, &mode) {
                Ok(res) => {
                    if res.bytes_reclaimed > 0 {
                        if let Some(ref db_conn) = db {
                            let _ = db_conn.record_cleanup(
                                &res.project_path,
                                &res.project_name,
                                "project_hibernate",
                                res.bytes_reclaimed,
                                &mode_label,
                            );
                        }
                    }
                    results.push(res);
                }
                Err(err) => {
                    results.push(HibernateResult {
                        project_path: p.clone(),
                        project_name: p,
                        bytes_reclaimed: 0,
                        deleted_artifacts: vec![],
                        errors: vec![err],
                    });
                }
            }
        }
        Ok(results)
    })
    .await
    .map_err(|e| format!("Bulk hibernate task failed: {}", e))?
}

#[tauri::command]
pub async fn wake_project_cmd(app: AppHandle, project_path: String) -> Result<(), String> {
    let proj_for_inspect = project_path.clone();
    let info = tokio::task::spawn_blocking(move || {
        crate::storage::inspect_project_fast(Path::new(&proj_for_inspect))
    })
    .await
    .map_err(|e| format!("Project inspection failed: {}", e))?
    .ok_or_else(|| format!("Project not recognized at {}", project_path))?;

    if info.wake_commands.is_empty() {
        return Err("No restore commands detected for this project.".to_string());
    }

    let cmds = info.wake_commands.clone();
    let proj = project_path.clone();

    tokio::spawn(async move {
        #[cfg(target_os = "windows")]
        {
            let _ = crate::runtimes::php_ext::ensure_php_ca_bundle().await;
        }
        let _ = tokio::task::spawn_blocking(crate::runtimes::php_ext::ensure_all_managed_php_inis).await;

        let mut all_ok = true;
        let vc_mismatch = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        for cmd_str in cmds {
            let _ = app.emit(
                "wake-log",
                WakeLogEvent {
                    project_path: proj.clone(),
                    line: format!("$ {}", cmd_str),
                    stream: "info".to_string(),
                },
            );

            let parts: Vec<&str> = cmd_str.split_whitespace().collect();
            let Some((program, prog_args)) = parts.split_first() else {
                continue;
            };

            let mut command = if cfg!(target_os = "windows") {
                let mut c = Command::new("cmd");
                #[cfg(windows)]
                c.creation_flags(0x08000000);
                c.arg("/C").arg(program).args(prog_args);
                c
            } else {
                let mut c = Command::new(program);
                c.args(prog_args);
                c
            };

            command
                .current_dir(&proj)
                .kill_on_drop(true)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            // Prepend Workbench shims to PATH so Wake runs with pinned project versions
            let shims = shims_dir();
            if shims.is_dir() {
                let sep = if cfg!(target_os = "windows") { ";" } else { ":" };
                let existing = std::env::var("PATH").unwrap_or_default();
                command.env("PATH", format!("{}{}{}", shims.display(), sep, existing));
            }

            match command.spawn() {
                Ok(mut child) => {
                    let stdout = child.stdout.take();
                    let stderr = child.stderr.take();

                    let app_out = app.clone();
                    let proj_out = proj.clone();
                    let vc_out = std::sync::Arc::clone(&vc_mismatch);
                    let out_task = tokio::spawn(async move {
                        if let Some(out) = stdout {
                            let mut reader = BufReader::new(out).lines();
                            while let Ok(Some(line)) = reader.next_line().await {
                                if line.to_ascii_lowercase().contains("vcruntime140.dll") {
                                    vc_out.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                let _ = app_out.emit(
                                    "wake-log",
                                    WakeLogEvent {
                                        project_path: proj_out.clone(),
                                        line,
                                        stream: "stdout".to_string(),
                                    },
                                );
                            }
                        }
                    });

                    let app_err = app.clone();
                    let proj_err = proj.clone();
                    let vc_err = std::sync::Arc::clone(&vc_mismatch);
                    let err_task = tokio::spawn(async move {
                        if let Some(err) = stderr {
                            let mut reader = BufReader::new(err).lines();
                            while let Ok(Some(line)) = reader.next_line().await {
                                if line.to_ascii_lowercase().contains("vcruntime140.dll") {
                                    vc_err.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                let _ = app_err.emit(
                                    "wake-log",
                                    WakeLogEvent {
                                        project_path: proj_err.clone(),
                                        line,
                                        stream: "stderr".to_string(),
                                    },
                                );
                            }
                        }
                    });

                    let status = child.wait().await;
                    let _ = out_task.await;
                    let _ = err_task.await;

                    match status {
                        Ok(s) if s.success() => {}
                        Ok(s) => {
                            all_ok = false;
                            let _ = app.emit(
                                "wake-log",
                                WakeLogEvent {
                                    project_path: proj.clone(),
                                    line: format!("Command exited with status {}", s),
                                    stream: "stderr".to_string(),
                                },
                            );
                            break;
                        }
                        Err(e) => {
                            all_ok = false;
                            let _ = app.emit(
                                "wake-log",
                                WakeLogEvent {
                                    project_path: proj.clone(),
                                    line: format!("Failed waiting for command: {}", e),
                                    stream: "stderr".to_string(),
                                },
                            );
                            break;
                        }
                    }
                }
                Err(e) => {
                    all_ok = false;
                    let _ = app.emit(
                        "wake-log",
                        WakeLogEvent {
                            project_path: proj.clone(),
                            line: format!("Failed to spawn '{}': {}", cmd_str, e),
                            stream: "stderr".to_string(),
                        },
                    );
                    break;
                }
            }
        }

        let _ = app.emit(
            "wake-done",
            WakeDoneEvent {
                project_path: proj,
                success: all_ok,
                message: if all_ok {
                    "Project dependencies restored successfully.".to_string()
                } else if vc_mismatch.load(std::sync::atomic::Ordering::Relaxed) {
                    "PHP requires a newer Windows Visual C++ Redistributable (VCRUNTIME140.dll 14.44+). Click 'Install VC++ Runtime & Retry' in Wake Output."
                        .to_string()
                } else {
                    "Wake finished with errors. Check terminal output.".to_string()
                },
            },
        );
    });

    Ok(())
}

#[tauri::command]
pub async fn scan_global_caches_cmd() -> Result<Vec<GlobalCacheInfo>, String> {
    tokio::task::spawn_blocking(scan_global_caches)
        .await
        .map_err(|e| format!("Cache scan failed: {}", e))
}

#[tauri::command]
pub async fn clean_global_cache_cmd(
    cache_id: String,
    delete_mode: Option<DeleteMode>,
) -> Result<u64, String> {
    let cfg = load_config()?;
    let mode = delete_mode.unwrap_or(cfg.delete_mode);
    let mode_label = match mode {
        DeleteMode::Trash => "trash",
        DeleteMode::Permanent => "permanent",
    }
    .to_string();

    tokio::task::spawn_blocking(move || {
        let (name, bytes) = clean_global_cache(&cache_id, &mode)?;
        if bytes > 0 {
            if let Ok(db) = Database::open(&db_path()) {
                let _ = db.record_cleanup(&cache_id, &name, "global_cache", bytes, &mode_label);
            }
        }
        Ok(bytes)
    })
    .await
    .map_err(|e| format!("Clean cache failed: {}", e))?
}

#[tauri::command]
pub fn get_cleanup_stats_cmd() -> Result<CleanupStats, String> {
    let _ = crate::config::ensure_layout()?;
    let db = Database::open(&db_path())?;
    db.get_cleanup_stats(15)
}

#[tauri::command]
pub fn get_shell_status_cmd() -> ShellIntegrationStatus {
    get_shell_status()
}

#[tauri::command]
pub fn install_shell_integration_cmd() -> Result<ShellIntegrationStatus, String> {
    install_shell_integration()
}

#[tauri::command]
pub fn remove_shell_integration_cmd() -> Result<Vec<String>, String> {
    remove_shell_integration()
}

#[tauri::command]
pub async fn clean_uninstall_cmd(
    sup: State<'_, SharedSupervisor>,
) -> Result<UninstallReport, String> {
    stop_all_services(&sup).await;
    tokio::task::spawn_blocking(clean_uninstall_workbench)
        .await
        .map_err(|e| format!("Clean uninstall task failed: {}", e))?
}

#[tauri::command]
pub async fn detect_system_tools_cmd() -> Result<Vec<DetectedTool>, String> {
    tokio::task::spawn_blocking(detect_system_tools)
        .await
        .map_err(|e| format!("Tool detection failed: {}", e))
}

#[tauri::command]
pub fn open_in_terminal(path: String) -> Result<(), String> {
    if !is_valid_dir(&path) {
        return Err(format!("Directory does not exist: {}", path));
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-a", "Terminal", &path])
            .spawn()
            .map_err(|e| format!("Failed to open Terminal: {}", e))?;
    }
    #[cfg(target_os = "windows")]
    {
        let wt = std::process::Command::new("wt")
            .args(["-d", &path])
            .spawn();
        if wt.is_err() {
            std::process::Command::new("cmd")
                .current_dir(&path)
                .args(["/C", "start", "cmd"])
                .spawn()
                .map_err(|e| format!("Failed to open terminal: {}", e))?;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let mut tried_names: Vec<&str> = Vec::new();
        if let Some(term) = std::env::var_os("TERMINAL").filter(|t| !t.is_empty()) {
            if std::process::Command::new(&term)
                .current_dir(&path)
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
            tried_names.push("$TERMINAL");
        }
        let ghostty_dir = format!("--working-directory={}", path);
        let candidates: Vec<(&str, Vec<&str>)> = vec![
            ("x-terminal-emulator", vec![]),
            ("ptyxis", vec!["--working-directory", &path]),
            ("kgx", vec!["--working-directory", &path]),
            ("gnome-terminal", vec!["--working-directory", &path]),
            ("konsole", vec!["--workdir", &path]),
            ("xfce4-terminal", vec!["--working-directory", &path]),
            ("mate-terminal", vec!["--working-directory", &path]),
            ("cosmic-term", vec![]),
            ("kitty", vec!["--directory", &path]),
            ("alacritty", vec!["--working-directory", &path]),
            ("wezterm", vec!["start", "--cwd", &path]),
            ("ghostty", vec![ghostty_dir.as_str()]),
            ("foot", vec!["--working-directory", &path]),
            ("tilix", vec!["-w", &path]),
            ("xterm", vec![]),
        ];
        let mut launched = false;
        for (prog, args) in candidates {
            tried_names.push(prog);
            if std::process::Command::new(prog)
                .args(args)
                .current_dir(&path)
                .spawn()
                .is_ok()
            {
                launched = true;
                break;
            }
        }
        if !launched {
            return Err(format!(
                "Failed to open terminal (tried: {}). Install a supported terminal emulator or set $TERMINAL.",
                tried_names.join(", ")
            ));
        }
    }
    Ok(())
}

// --- Phase 2: Multi-Version Runtime Manager & Shims ---

#[tauri::command]
pub async fn list_runtimes_cmd() -> Result<Vec<RuntimeVersionEntry>, String> {
    tokio::task::spawn_blocking(list_runtime_catalog)
        .await
        .map_err(|e| format!("Failed listing runtimes: {}", e))?
}

#[tauri::command]
pub async fn install_runtime_cmd(
    app: AppHandle,
    tool: String,
    version: String,
) -> Result<RuntimeVersionEntry, String> {
    install_runtime(&app, &tool, &version).await
}

#[tauri::command]
pub async fn uninstall_runtime_cmd(tool: String, version: String) -> Result<u64, String> {
    tokio::task::spawn_blocking(move || {
        let bytes = uninstall_runtime(&tool, &version)?;
        if bytes > 0 {
            if let Ok(db) = Database::open(&db_path()) {
                let _ = db.record_cleanup(
                    &format!("runtime:{}:{}", tool, version),
                    &format!("{} {}", tool, version),
                    "runtime_uninstall",
                    bytes,
                    "permanent",
                );
            }
        }
        Ok(bytes)
    })
    .await
    .map_err(|e| format!("Uninstall runtime task failed: {}", e))?
}

#[tauri::command]
pub async fn refresh_catalog_cmd() -> crate::manifests::CatalogSyncStatus {
    crate::manifests::refresh_remote_manifests().await
}

#[tauri::command]
pub async fn set_default_runtime_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    tool: String,
    version: String,
) -> Result<(), String> {
    set_default_runtime(&tool, &version)?;
    if tool == "php" {
        let (caddy_running, apache_running) = {
            let guard = sup.lock().await;
            (
                guard.running.contains_key("caddy"),
                guard.running.contains_key("apache"),
            )
        };
        if caddy_running {
            let _ = reload_caddy_or_restart(&app, &sup).await;
        } else if apache_running {
            let _ = restart_service(&app, &sup, "apache", None).await;
        }
    }
    Ok(())
}

#[tauri::command]
pub fn sync_shims_cmd() -> Result<ShimSyncReport, String> {
    sync_shims()
}

#[tauri::command]
pub async fn get_rustup_status_cmd() -> Result<RustupStatus, String> {
    tokio::task::spawn_blocking(get_rustup_status)
        .await
        .map_err(|e| format!("Failed checking rustup: {}", e))
}

#[tauri::command]
pub async fn install_rustup_cmd(
    app: AppHandle,
    toolchain: Option<String>,
) -> Result<RustupStatus, String> {
    let tc = match toolchain.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_rustup_toolchain(raw)?),
        None => None,
    };
    install_rustup(&app, tc.as_deref()).await
}

fn validate_rustup_toolchain(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.starts_with('-') {
        return Err("Invalid rustup toolchain name.".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("Invalid characters in rustup toolchain name.".to_string());
    }
    Ok(trimmed.to_string())
}

#[tauri::command]
pub async fn install_rustup_toolchain_cmd(toolchain: String) -> Result<String, String> {
    let tc = validate_rustup_toolchain(&toolchain)?;
    tokio::task::spawn_blocking(move || run_rustup_action(&["toolchain", "install", &tc]))
        .await
        .map_err(|e| format!("rustup install failed: {}", e))?
}

#[tauri::command]
pub async fn set_default_rustup_toolchain_cmd(toolchain: String) -> Result<String, String> {
    let tc = validate_rustup_toolchain(&toolchain)?;
    tokio::task::spawn_blocking(move || run_rustup_action(&["default", &tc]))
        .await
        .map_err(|e| format!("rustup default failed: {}", e))?
}

#[tauri::command]
pub async fn uninstall_rustup_toolchain_cmd(toolchain: String) -> Result<String, String> {
    let tc = validate_rustup_toolchain(&toolchain)?;
    tokio::task::spawn_blocking(move || run_rustup_action(&["toolchain", "uninstall", &tc]))
        .await
        .map_err(|e| format!("rustup uninstall failed: {}", e))?
}

#[tauri::command]
pub fn get_project_pins_cmd(project_path: String) -> Result<HashMap<String, String>, String> {
    get_project_pins(&project_path)
}

#[tauri::command]
pub async fn set_project_pin_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    project_path: String,
    tool: String,
    version: Option<String>,
) -> Result<HashMap<String, String>, String> {
    let pins = set_project_pin(&project_path, &tool, version.as_deref())?;
    if tool == "php" {
        let (caddy_running, apache_running) = {
            let guard = sup.lock().await;
            (
                guard.running.contains_key("caddy"),
                guard.running.contains_key("apache"),
            )
        };
        if caddy_running {
            let _ = reload_caddy_or_restart(&app, &sup).await;
        } else if apache_running {
            let _ = restart_service(&app, &sup, "apache", None).await;
        }
    }
    Ok(pins)
}

// --- Phase 3: Local Services Supervisor, Web Servers & phpMyAdmin ---

#[tauri::command]
pub async fn list_services_cmd(
    sup: State<'_, SharedSupervisor>,
) -> Result<Vec<ServiceStatusInfo>, String> {
    list_services(&sup).await
}

#[tauri::command]
pub async fn install_service_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    service_id: String,
    version: Option<String>,
) -> Result<String, String> {
    let res = install_service(&app, &service_id, version.as_deref()).await;
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    res
}

#[tauri::command]
pub async fn uninstall_service_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    service_id: String,
    version: Option<String>,
) -> Result<(), String> {
    let res = uninstall_service(&sup, &service_id, version.as_deref()).await;
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    res
}

#[tauri::command]
pub async fn switch_service_version_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    service_id: String,
    version: String,
) -> Result<ServiceStatusInfo, String> {
    let res = switch_service_version(&app, &sup, &service_id, &version).await;
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    res
}

#[tauri::command]
pub async fn upgrade_service_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    service_id: String,
) -> Result<ServiceStatusInfo, String> {
    let res = upgrade_service(&app, &sup, &service_id).await;
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    res
}

#[tauri::command]
pub async fn start_service_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    service_id: String,
    port: Option<u16>,
) -> Result<ServiceStatusInfo, String> {
    let res = start_service(&app, &sup, &service_id, port).await;
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    res
}

#[tauri::command]
pub async fn stop_service_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    shares: State<'_, crate::share::ShareManager>,
    service_id: String,
) -> Result<(), String> {
    if service_id == "caddy" {
        shares.cancel_all(&app);
    } else if service_id == "apache" {
        shares.stop_for_server(&app, "apache");
    }
    let res = stop_service(&sup, &service_id).await;
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    res
}

#[tauri::command]
pub async fn restart_service_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    service_id: String,
    port: Option<u16>,
) -> Result<ServiceStatusInfo, String> {
    let res = restart_service(&app, &sup, &service_id, port).await;
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    res
}

#[tauri::command]
pub async fn start_all_services_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
) -> Result<Vec<String>, String> {
    let res = start_all_services(&app, &sup).await;
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    res
}

#[tauri::command]
pub async fn stop_all_services_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    shares: State<'_, crate::share::ShareManager>,
) -> Result<(), String> {
    shares.cancel_all(&app);
    stop_all_services(&sup).await;
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    Ok(())
}

#[tauri::command]
pub async fn get_service_logs_cmd(
    sup: State<'_, SharedSupervisor>,
    service_id: String,
) -> Result<ServiceLogsResponse, String> {
    get_service_logs(&sup, &service_id).await
}

#[tauri::command]
pub async fn add_local_site_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    shares: State<'_, crate::share::ShareManager>,
    site: LocalSite,
    previous_domain: Option<String>,
) -> Result<Vec<LocalSite>, String> {
    let server = site.server.clone();
    let target_domain = normalize_site_domain(&site.domain);
    let prev_norm = previous_domain
        .as_deref()
        .map(normalize_site_domain)
        .filter(|d| !d.is_empty());
    let prev_was_apache = load_config()
        .map(|c| {
            let match_dom = prev_norm.as_deref().unwrap_or(&target_domain);
            c.sites
                .iter()
                .any(|s| s.server == "apache" && s.domain.eq_ignore_ascii_case(match_dom))
        })
        .unwrap_or(false);
    let sites = add_or_replace_local_site(site, previous_domain.as_deref())?;
    if let Some(ref prev) = prev_norm {
        if !prev.eq_ignore_ascii_case(&target_domain) {
            shares.stop(&app, prev);
        }
    }
    let _ = tokio::task::spawn_blocking(try_silent_hosts_sync).await;
    let (caddy_running, apache_running) = {
        let guard = sup.lock().await;
        (
            guard.running.contains_key("caddy"),
            guard.running.contains_key("apache"),
        )
    };
    // Caddy proxies both Caddy sites and Apache sites, so always gracefully reload it when running
    if caddy_running {
        let _ = reload_caddy_or_restart(&app, &sup).await;
    }
    if (server == "apache" || prev_was_apache) && apache_running {
        let _ = restart_service(&app, &sup, "apache", None).await;
    }
    if caddy_running || apache_running {
        let _ = app.emit("services-changed", ());
    }
    crate::tray::refresh_tray_menu(&app, &sup).await;
    Ok(sites)
}

#[tauri::command]
pub fn list_shares_cmd(shares: State<'_, crate::share::ShareManager>) -> Vec<crate::share::ShareStatus> {
    shares.list()
}

#[tauri::command]
pub async fn start_share_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    shares: State<'_, crate::share::ShareManager>,
    domain: String,
    allow: Vec<String>,
) -> Result<Vec<crate::share::ShareStatus>, String> {
    shares.start(&app, &sup, &domain, allow).await?;
    Ok(shares.list())
}

#[tauri::command]
pub fn stop_share_cmd(
    app: AppHandle,
    shares: State<'_, crate::share::ShareManager>,
    domain: String,
) -> Vec<crate::share::ShareStatus> {
    shares.stop(&app, &domain);
    shares.list()
}

#[tauri::command]
pub async fn stop_all_shares_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    shares: State<'_, crate::share::ShareManager>,
) -> Result<Vec<crate::share::ShareStatus>, String> {
    shares.stop_all_and_reload(&app, &sup).await;
    Ok(shares.list())
}

#[tauri::command]
pub fn check_site_vite_hot_cmd(domain: String) -> bool {
    crate::share::site_has_vite_hot(&domain)
}

#[tauri::command]
pub async fn list_vite_hot_statuses_cmd() -> Result<Vec<ViteHotStatus>, String> {
    tokio::task::spawn_blocking(inspect_all_vite_hot_statuses)
        .await
        .map_err(|e| format!("Failed inspecting Vite status: {}", e))
}

#[tauri::command]
pub async fn inspect_site_vite_hot_cmd(domain: String) -> Result<ViteHotStatus, String> {
    tokio::task::spawn_blocking(move || inspect_site_vite_hot(&domain))
        .await
        .map_err(|e| format!("Failed inspecting Vite status: {}", e))
}

#[tauri::command]
pub async fn clear_stale_vite_hot_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    domain: String,
) -> Result<ViteHotStatus, String> {
    let status = tokio::task::spawn_blocking(move || clear_stale_vite_hot(&domain))
        .await
        .map_err(|e| format!("Failed clearing stale public/hot: {}", e))??;
    let _ = reload_caddyfile_only(&sup).await;
    let _ = app.emit("vite-hot-changed", ());
    Ok(status)
}

#[tauri::command]
pub async fn remove_local_site_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    shares: State<'_, crate::share::ShareManager>,
    domain: String,
) -> Result<Vec<LocalSite>, String> {
    let sites = remove_local_site(&domain)?;
    shares.stop(&app, &domain);
    let _ = tokio::task::spawn_blocking(try_silent_hosts_sync).await;
    let (caddy_running, apache_running) = {
        let guard = sup.lock().await;
        (
            guard.running.contains_key("caddy"),
            guard.running.contains_key("apache"),
        )
    };
    if caddy_running {
        let _ = reload_caddy_or_restart(&app, &sup).await;
    }
    if apache_running {
        let _ = restart_service(&app, &sup, "apache", None).await;
    }
    let _ = app.emit("services-changed", ());
    crate::tray::refresh_tray_menu(&app, &sup).await;
    Ok(sites)
}

#[tauri::command]
pub fn preview_webserver_config_cmd(server: String) -> Result<String, String> {
    let cfg = load_config()?;
    if server == "apache" {
        let port = cfg.service_ports.get("apache").copied().unwrap_or(8081);
        Ok(generate_apache_conf(port, &cfg.sites))
    } else {
        let port = cfg.service_ports.get("caddy").copied().unwrap_or(8080);
        let pma_port = cfg.service_ports.get("phpmyadmin").copied().unwrap_or(8088);
        let apache_port = cfg.service_ports.get("apache").copied().unwrap_or(8081);
        refresh_live_vite_targets_for_config(&cfg);
        Ok(generate_caddyfile(port, &cfg.sites, pma_port, apache_port))
    }
}

#[tauri::command]
pub async fn get_network_status_cmd() -> Result<NetworkStatus, String> {
    tokio::task::spawn_blocking(get_network_status)
        .await
        .map_err(|e| format!("Network status check failed: {}", e))?
}

#[tauri::command]
pub async fn sync_hosts_file_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
) -> Result<NetworkStatus, String> {
    let res = tokio::task::spawn_blocking(sync_hosts_file)
        .await
        .map_err(|e| format!("Hosts sync failed: {}", e))?;
    crate::tray::refresh_tray_menu(&app, &sup).await;
    res
}

#[tauri::command]
pub async fn trust_local_ca_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
) -> Result<String, String> {
    trust_local_ca(&app, &sup).await
}

// --- PHP Extensions & php.ini Management ---

#[tauri::command]
pub async fn inspect_php_version_cmd(version: String) -> Result<PhpVersionDetails, String> {
    tokio::task::spawn_blocking(move || inspect_php_version(&version))
        .await
        .map_err(|e| format!("Failed inspecting PHP: {}", e))?
}

#[tauri::command]
pub async fn toggle_php_extension_cmd(
    version: String,
    ext_name: String,
    enable: bool,
) -> Result<PhpVersionDetails, String> {
    tokio::task::spawn_blocking(move || toggle_php_extension(&version, &ext_name, enable))
        .await
        .map_err(|e| format!("Failed toggling PHP extension: {}", e))?
}

#[tauri::command]
pub async fn update_php_ini_settings_cmd(
    version: String,
    settings: PhpIniSettings,
) -> Result<PhpVersionDetails, String> {
    tokio::task::spawn_blocking(move || update_php_ini_settings(&version, settings))
        .await
        .map_err(|e| format!("Failed updating php.ini: {}", e))?
}

// --- Dedicated Databases Management ---

#[tauri::command]
pub fn save_db_server_cmd(profile: DbServerProfile) -> Result<Vec<DbServerProfile>, String> {
    save_db_server(profile)
}

#[tauri::command]
pub fn remove_db_server_cmd(server_id: String) -> Result<Vec<DbServerProfile>, String> {
    remove_db_server(&server_id)
}

#[tauri::command]
pub async fn inspect_db_server_cmd(server_id: String) -> Result<DbServerInspection, String> {
    tokio::task::spawn_blocking(move || inspect_db_server(&server_id))
        .await
        .map_err(|e| format!("DB inspection task failed: {}", e))?
}

#[tauri::command]
pub async fn list_database_tables_cmd(
    server_id: String,
    database: String,
) -> Result<Vec<DbTableInfo>, String> {
    tokio::task::spawn_blocking(move || list_database_tables(&server_id, &database))
        .await
        .map_err(|e| format!("List tables task failed: {}", e))?
}

#[tauri::command]
pub async fn inspect_table_cmd(
    server_id: String,
    database: String,
    table: String,
    limit: Option<u32>,
    offset: Option<u64>,
) -> Result<DbTablePreview, String> {
    tokio::task::spawn_blocking(move || {
        inspect_table(
            &server_id,
            &database,
            &table,
            limit.unwrap_or(50),
            offset.unwrap_or(0),
        )
    })
    .await
    .map_err(|e| format!("Inspect table task failed: {}", e))?
}

#[tauri::command]
pub async fn create_database_cmd(
    server_id: String,
    name: String,
    charset: Option<String>,
    collation: Option<String>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        create_database(&server_id, &name, charset.as_deref(), collation.as_deref())
    })
    .await
    .map_err(|e| format!("Create DB task failed: {}", e))?
}

#[tauri::command]
pub async fn drop_database_cmd(server_id: String, name: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || drop_database(&server_id, &name))
        .await
        .map_err(|e| format!("Drop DB task failed: {}", e))?
}

#[tauri::command]
pub async fn create_db_user_cmd(
    server_id: String,
    username: String,
    host: String,
    password: String,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || create_db_user(&server_id, &username, &host, &password))
        .await
        .map_err(|e| format!("Create user task failed: {}", e))?
}

#[tauri::command]
pub async fn drop_db_user_cmd(
    server_id: String,
    username: String,
    host: String,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || drop_db_user(&server_id, &username, &host))
        .await
        .map_err(|e| format!("Drop user task failed: {}", e))?
}

#[tauri::command]
pub async fn assign_user_to_database_cmd(
    server_id: String,
    username: String,
    host: String,
    database: String,
    read_only: bool,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        assign_user_to_database(&server_id, &username, &host, &database, read_only)
    })
    .await
    .map_err(|e| format!("Assign user task failed: {}", e))?
}

#[tauri::command]
pub async fn revoke_user_from_database_cmd(
    server_id: String,
    username: String,
    host: String,
    database: String,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        revoke_user_from_database(&server_id, &username, &host, &database)
    })
    .await
    .map_err(|e| format!("Revoke user task failed: {}", e))?
}

#[tauri::command]
pub async fn export_database_cmd(
    app: AppHandle,
    server_id: String,
    database: String,
) -> Result<Option<(String, u64)>, String> {
    let default_name = format!("{}.sql.gz", database);
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title(format!("Export {} Backup", database))
        .set_file_name(&default_name)
        .add_filter("Gzipped SQL Backup", &["gz", "sql"])
        .save_file(move |fp| {
            let resolved = fp.and_then(|f| f.into_path().ok()).map(|p| {
                p.to_string_lossy().to_string()
            });
            let _ = tx.send(resolved);
        });

    let Some(out_path) = rx
        .await
        .map_err(|_| "Save dialog cancelled unexpectedly".to_string())?
    else {
        return Ok(None);
    };

    let out_clone = out_path.clone();
    let app_clone = app.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        export_database(&app_clone, &server_id, &database, &out_clone)
    })
    .await
    .map_err(|e| format!("Export task failed: {}", e))??;

    Ok(Some((out_path, bytes)))
}

#[tauri::command]
pub async fn import_database_cmd(
    app: AppHandle,
    server_id: String,
    database: String,
) -> Result<Option<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title(format!("Import SQL Backup into {}", database))
        .add_filter("SQL / Gzipped SQL", &["sql", "gz"])
        .pick_file(move |fp| {
            let resolved = fp.and_then(|f| f.into_path().ok()).map(|p| {
                p.to_string_lossy().to_string()
            });
            let _ = tx.send(resolved);
        });

    let Some(in_path) = rx
        .await
        .map_err(|_| "Open dialog cancelled unexpectedly".to_string())?
    else {
        return Ok(None);
    };

    let in_clone = in_path.clone();
    let app_clone = app.clone();
    tokio::task::spawn_blocking(move || {
        import_database(&app_clone, &server_id, &database, &in_clone)
    })
    .await
    .map_err(|e| format!("Import task failed: {}", e))??;

    Ok(Some(in_path))
}

#[tauri::command]
pub async fn export_db_server_cmd(
    app: AppHandle,
    server_id: String,
) -> Result<Option<(String, u64, usize)>, String> {
    let default_name = format!("{}-all-databases.sql.gz", server_id);
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Export Entire Server Backup")
        .set_file_name(&default_name)
        .add_filter("Gzipped SQL Backup", &["gz", "sql"])
        .save_file(move |fp| {
            let resolved = fp.and_then(|f| f.into_path().ok()).map(|p| {
                p.to_string_lossy().to_string()
            });
            let _ = tx.send(resolved);
        });

    let Some(out_path) = rx
        .await
        .map_err(|_| "Save dialog cancelled unexpectedly".to_string())?
    else {
        return Ok(None);
    };

    let out_clone = out_path.clone();
    let app_clone = app.clone();
    let (bytes, db_count) =
        tokio::task::spawn_blocking(move || export_server(&app_clone, &server_id, &out_clone))
            .await
            .map_err(|e| format!("Server export task failed: {}", e))??;

    Ok(Some((out_path, bytes, db_count)))
}

#[tauri::command]
pub async fn import_db_server_cmd(
    app: AppHandle,
    server_id: String,
) -> Result<Option<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Import SQL Backup into Server")
        .add_filter("SQL / Gzipped SQL", &["sql", "gz"])
        .pick_file(move |fp| {
            let resolved = fp.and_then(|f| f.into_path().ok()).map(|p| {
                p.to_string_lossy().to_string()
            });
            let _ = tx.send(resolved);
        });

    let Some(in_path) = rx
        .await
        .map_err(|_| "Open dialog cancelled unexpectedly".to_string())?
    else {
        return Ok(None);
    };

    let in_clone = in_path.clone();
    let app_clone = app.clone();
    tokio::task::spawn_blocking(move || import_server(&app_clone, &server_id, &in_clone))
        .await
        .map_err(|e| format!("Server import task failed: {}", e))??;

    Ok(Some(in_path))
}

// --- GitHub Releases Update Checker ---

/// Override at compile time with `WORKBENCH_GITHUB_REPO=owner/repo`
const GITHUB_REPO: &str = match option_env!("WORKBENCH_GITHUB_REPO") {
    Some(r) => r,
    None => "aquinasm/workbench",
};

#[derive(Debug, Clone, Serialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub release_url: Option<String>,
    pub checked: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppUpdateProgressEvent {
    pub stage: String, // "downloading" | "installing" | "restarting" | "error"
    pub percent: u8,
    pub message: String,
}

#[derive(Debug, serde::Deserialize)]
struct GithubReleaseAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, serde::Deserialize)]
struct GithubLatestRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<GithubReleaseAsset>,
}

fn parse_semver_key(raw: &str) -> (u64, u64, u64, u8, u8, u64) {
    let cleaned = raw.trim().trim_start_matches(['v', 'V']);
    let mut split = cleaned.splitn(2, '-');
    let core = split.next().unwrap_or(cleaned);
    let pre = split.next();

    let mut parts = core.split('.');
    let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);

    // SemVer ordering: prerelease (0) < stable (1); alpha (1) < beta (2) < rc (3)
    match pre {
        None | Some("") => (major, minor, patch, 1, 0, 0),
        Some(tag) => {
            let lower = tag.to_ascii_lowercase();
            let pre_rank = if lower.starts_with("alpha") {
                1
            } else if lower.starts_with("beta") {
                2
            } else if lower.starts_with("rc") {
                3
            } else {
                0
            };
            let pre_num = lower
                .rsplit(|c: char| !c.is_ascii_digit())
                .find(|s| !s.is_empty())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            (major, minor, patch, 0, pre_rank, pre_num)
        }
    }
}

fn is_newer_version(current: &str, latest: &str) -> bool {
    parse_semver_key(latest) > parse_semver_key(current)
}

fn has_platform_release_asset(assets: &[GithubReleaseAsset]) -> bool {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        assets
            .iter()
            .any(|a| a.name == "Workbench_aarch64.app.tar.gz" || a.name.ends_with(".dmg"))
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        assets
            .iter()
            .any(|a| a.name.ends_with(".msi") || a.name.ends_with("-setup.exe"))
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        assets
            .iter()
            .any(|a| a.name.ends_with(".AppImage") || a.name.ends_with(".deb") || a.name.ends_with(".rpm"))
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        !assets.is_empty()
    }
}

#[tauri::command]
pub async fn check_for_updates_cmd() -> Result<UpdateCheckResult, String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let api_url = format!("https://api.github.com/repos/{}/releases/latest", GITHUB_REPO);
    let fallback_releases_url = format!("https://github.com/{}/releases", GITHUB_REPO);

    let client = reqwest::Client::builder()
        .user_agent(format!("Workbench/{}", current))
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;

    let resp = match client
        .get(&api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(UpdateCheckResult {
                current_version: current,
                latest_version: None,
                update_available: false,
                release_url: Some(fallback_releases_url),
                checked: false,
                error: Some(format!("Unable to reach GitHub: {}", e)),
            });
        }
    };

    // 404 on /releases/latest means either no release yet or only pre-releases (e.g. public beta)
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        let list_url = format!("https://api.github.com/repos/{}/releases?per_page=5", GITHUB_REPO);
        if let Ok(list_resp) = client
            .get(&list_url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
        {
            if let Ok(text) = list_resp.text().await {
                if let Ok(list) = serde_json::from_str::<Vec<GithubLatestRelease>>(&text) {
                    if let Some(ready) = list
                        .into_iter()
                        .find(|r| has_platform_release_asset(&r.assets))
                    {
                        let latest_clean = ready
                            .tag_name
                            .trim()
                            .trim_start_matches(['v', 'V'])
                            .to_string();
                        let update_available = is_newer_version(&current, &latest_clean);
                        let safe_url = if ready.html_url.starts_with("https://github.com/") {
                            ready.html_url
                        } else {
                            fallback_releases_url
                        };
                        return Ok(UpdateCheckResult {
                            current_version: current,
                            latest_version: Some(latest_clean),
                            update_available,
                            release_url: Some(safe_url),
                            checked: true,
                            error: None,
                        });
                    }
                }
            }
        }
        return Ok(UpdateCheckResult {
            current_version: current.clone(),
            latest_version: Some(current),
            update_available: false,
            release_url: Some(fallback_releases_url),
            checked: true,
            error: None,
        });
    }

    if !resp.status().is_success() {
        return Ok(UpdateCheckResult {
            current_version: current,
            latest_version: None,
            update_available: false,
            release_url: Some(fallback_releases_url),
            checked: false,
            error: Some(format!("GitHub API returned HTTP {}", resp.status().as_u16())),
        });
    }

    let body = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading GitHub response: {}", e))?;

    let release: GithubLatestRelease = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            return Ok(UpdateCheckResult {
                current_version: current,
                latest_version: None,
                update_available: false,
                release_url: Some(fallback_releases_url),
                checked: false,
                error: Some(format!("Invalid release metadata: {}", e)),
            });
        }
    };

    let latest_clean = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    let update_available =
        is_newer_version(&current, &latest_clean) && has_platform_release_asset(&release.assets);
    let safe_url = if release.html_url.starts_with("https://github.com/") {
        release.html_url
    } else {
        fallback_releases_url
    };

    Ok(UpdateCheckResult {
        current_version: current,
        latest_version: Some(latest_clean),
        update_available,
        release_url: Some(safe_url),
        checked: true,
        error: None,
    })
}

#[tauri::command]
pub async fn install_app_update_cmd(
    app: AppHandle,
    sup: State<'_, SharedSupervisor>,
    tag: Option<String>,
) -> Result<String, String> {
    use futures_util::StreamExt;
    use std::io::Write;

    let emit = |stage: &str, percent: u8, message: String| {
        let _ = app.emit(
            "app-update-progress",
            AppUpdateProgressEvent {
                stage: stage.to_string(),
                percent,
                message,
            },
        );
    };

    let current = env!("CARGO_PKG_VERSION");
    let client = reqwest::Client::builder()
        .user_agent(format!("Workbench/{}", current))
        .connect_timeout(std::time::Duration::from_secs(5))
        .read_timeout(std::time::Duration::from_secs(45))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;

    emit("downloading", 2, "Fetching release metadata...".to_string());

    let list_url = format!(
        "https://api.github.com/repos/{}/releases?per_page=5",
        GITHUB_REPO
    );
    let body = client
        .get(&list_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Failed reaching GitHub Releases: {}", e))?
        .text()
        .await
        .map_err(|e| format!("Failed reading GitHub Releases response: {}", e))?;

    let releases: Vec<GithubLatestRelease> = serde_json::from_str(&body)
        .map_err(|e| format!("Invalid GitHub Releases JSON: {}", e))?;

    let target_release = if let Some(ref wanted_tag) = tag {
        let clean_wanted = wanted_tag.trim().trim_start_matches(['v', 'V']);
        releases
            .into_iter()
            .find(|r| r.tag_name.trim().trim_start_matches(['v', 'V']) == clean_wanted)
    } else {
        releases.into_iter().next()
    }
    .ok_or_else(|| "Target release not found on GitHub.".to_string())?;

    // Select platform-appropriate release asset
    let asset = {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            target_release
                .assets
                .iter()
                .find(|a| a.name == "Workbench_aarch64.app.tar.gz")
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        {
            target_release
                .assets
                .iter()
                .find(|a| a.name.ends_with(".msi"))
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            target_release
                .assets
                .iter()
                .find(|a| a.name.ends_with(".AppImage"))
        }
        #[cfg(not(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "x86_64")
        )))]
        {
            None::<&GithubReleaseAsset>
        }
    }
    .ok_or_else(|| {
        format!(
            "No compatible auto-update asset found in {}.",
            target_release.tag_name
        )
    })?;

    if !asset.browser_download_url.starts_with("https://github.com/")
        && !asset
            .browser_download_url
            .starts_with("https://objects.githubusercontent.com/")
        && !asset
            .browser_download_url
            .starts_with("https://release-assets.githubusercontent.com/")
    {
        return Err(format!(
            "Refusing untrusted update URL: {}",
            asset.browser_download_url
        ));
    }

    #[cfg(target_os = "linux")]
    let appimage_target = std::env::var("APPIMAGE").ok().filter(|p| !p.trim().is_empty());
    #[cfg(target_os = "linux")]
    if appimage_target.is_none() {
        return Err(format!(
            "OPEN_RELEASE:{}",
            target_release.html_url
        ));
    }

    let asset_name = asset.name.trim();
    let is_safe_asset_name = !asset_name.is_empty()
        && !asset_name.contains(['/', '\\', '\0'])
        && {
            let mut comps = Path::new(asset_name).components();
            matches!(
                (comps.next(), comps.next()),
                (Some(std::path::Component::Normal(_)), None)
            )
        };
    if !is_safe_asset_name {
        return Err(format!("Refusing unsafe release asset name: {}", asset.name));
    }

    let staging = crate::config::workbench_home()
        .join("data")
        .join(".update-staging");
    if staging.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    std::fs::create_dir_all(&staging)
        .map_err(|e| format!("Failed creating update staging dir: {}", e))?;

    let download_path = staging.join(asset_name);
    emit(
        "downloading",
        5,
        format!("Downloading {}...", target_release.tag_name),
    );

    let resp = client
        .get(&asset.browser_download_url)
        .send()
        .await
        .map_err(|e| format!("Update download failed: {}", e))?;
    if !resp.status().is_success() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("Update download returned HTTP {}", resp.status()));
    }

    let total = resp.content_length().unwrap_or(0);
    let mut file = std::fs::File::create(&download_path)
        .map_err(|e| format!("Failed creating update file: {}", e))?;
    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_pct: u8 = 5;

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| format!("Update download stream error: {}", e))?;
        file.write_all(&chunk)
            .map_err(|e| format!("Failed writing update file: {}", e))?;
        downloaded += chunk.len() as u64;
        if total > 0 {
            let pct = (5 + ((downloaded as f64 / total as f64) * 85.0) as u8).min(90);
            if pct >= last_pct + 2 || pct == 90 {
                last_pct = pct;
                emit(
                    "downloading",
                    pct,
                    format!("Downloading {} ({}%)...", target_release.tag_name, pct),
                );
            }
        }
    }
    drop(file);

    emit("installing", 94, "Preparing installation...".to_string());

    #[cfg(target_os = "macos")]
    {
        let extract_dir = staging.join("extracted");
        std::fs::create_dir_all(&extract_dir)
            .map_err(|e| format!("Failed creating extract dir: {}", e))?;

        let dl_clone = download_path.clone();
        let ex_clone = extract_dir.clone();
        let prep_res = tokio::task::spawn_blocking(move || -> Result<std::path::PathBuf, String> {
            let out = std::process::Command::new("tar")
                .args(["-xzf"])
                .arg(&dl_clone)
                .arg("-C")
                .arg(&ex_clone)
                .output()
                .map_err(|e| format!("Failed extracting update archive: {}", e))?;
            if !out.status.success() {
                return Err(format!(
                    "Failed extracting update archive: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let new_app = ex_clone.join("Workbench.app");
            if !new_app.is_dir() {
                return Err("Workbench.app not found inside update archive.".to_string());
            }
            let _ = std::process::Command::new("xattr")
                .args(["-dr", "com.apple.quarantine"])
                .arg(&new_app)
                .output();
            let sig_ok = std::process::Command::new("codesign")
                .args(["--verify", "--deep", "--strict"])
                .arg(&new_app)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !sig_ok {
                let _ = std::process::Command::new("codesign")
                    .args(["--force", "--deep", "--sign", "-"])
                    .arg(&new_app)
                    .output();
            }
            Ok(new_app)
        })
        .await
        .map_err(|e| format!("Update extraction task error: {}", e))??;

        // Detect enclosing .app bundle path (defaulting to /Applications/Workbench.app)
        let target_app = std::env::current_exe()
            .ok()
            .and_then(|exe| {
                exe.ancestors()
                    .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
                    .map(|p| p.to_path_buf())
            })
            .unwrap_or_else(|| std::path::PathBuf::from("/Applications/Workbench.app"));

        emit("restarting", 98, "Restarting Workbench...".to_string());
        stop_all_services(&sup).await;

        let pid = std::process::id().to_string();
        let swap_script = r#"
PID="$1"
NEW_APP="$2"
TARGET_APP="$3"
STAGING="$4"
i=0
while kill -0 "$PID" 2>/dev/null && [ "$i" -lt 40 ]; do
  sleep 0.15
  i=$((i + 1))
done
BACKUP="${TARGET_APP}.old"
rm -rf "$BACKUP"
if [ -d "$TARGET_APP" ]; then
  mv "$TARGET_APP" "$BACKUP"
fi
if mv "$NEW_APP" "$TARGET_APP"; then
  rm -rf "$BACKUP"
else
  if [ -d "$BACKUP" ]; then
    mv "$BACKUP" "$TARGET_APP"
  fi
fi
rm -rf "$STAGING"
open -n "$TARGET_APP"
"#;

        std::process::Command::new("/bin/sh")
            .args(["-c", swap_script, "--", &pid])
            .arg(&prep_res)
            .arg(&target_app)
            .arg(&staging)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed launching updater helper: {}", e))?;

        let app_exit = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            app_exit.exit(0);
        });
    }

    #[cfg(target_os = "windows")]
    {
        emit("restarting", 98, "Launching installer...".to_string());
        stop_all_services(&sup).await;
        let mut cmd = std::process::Command::new("msiexec");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        cmd.arg("/i")
            .arg(&download_path)
            .arg("/passive")
            .spawn()
            .map_err(|e| format!("Failed launching MSI installer: {}", e))?;
        let app_exit = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            app_exit.exit(0);
        });
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(target_img) = appimage_target {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&download_path, std::fs::Permissions::from_mode(0o755));
            emit("restarting", 98, "Restarting Workbench...".to_string());
            stop_all_services(&sup).await;
            let pid = std::process::id().to_string();
            let swap_script = r#"
PID="$1"
NEW_IMG="$2"
TARGET_IMG="$3"
STAGING="$4"
i=0
while kill -0 "$PID" 2>/dev/null && [ "$i" -lt 40 ]; do
  sleep 0.15
  i=$((i + 1))
done
mv -f "$NEW_IMG" "$TARGET_IMG"
chmod +x "$TARGET_IMG"
rm -rf "$STAGING"
"$TARGET_IMG" >/dev/null 2>&1 &
"#;
            std::process::Command::new("/bin/sh")
                .args(["-c", swap_script, "--", &pid])
                .arg(&download_path)
                .arg(&target_img)
                .arg(&staging)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed launching AppImage updater: {}", e))?;
            let app_exit = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                app_exit.exit(0);
            });
        }
    }

    Ok(target_release.tag_name)
}

#[tauri::command]
pub async fn get_system_stats_cmd(
    telemetry: State<'_, crate::telemetry::SharedTelemetry>,
) -> Result<crate::telemetry::SystemStats, String> {
    let tel = std::sync::Arc::clone(telemetry.inner());
    tokio::task::spawn_blocking(move || {
        let mut guard = tel.blocking_lock();
        guard.sample()
    })
    .await
    .map_err(|e| format!("Telemetry sampling failed: {}", e))
}

#[tauri::command]
pub async fn get_github_status_cmd() -> Result<crate::github::GitHubStatus, String> {
    crate::github::get_github_status().await
}

#[tauri::command]
pub async fn list_github_repos_cmd(
    search: Option<String>,
) -> Result<Vec<crate::github::GitHubRepo>, String> {
    crate::github::list_github_repos(search).await
}

#[tauri::command]
pub async fn clone_github_repo_cmd(
    payload: crate::github::CloneRepoPayload,
) -> Result<crate::github::CloneResult, String> {
    crate::github::clone_github_repo(payload).await
}

#[tauri::command]
pub async fn save_github_token_cmd(token: String) -> Result<crate::github::GitHubStatus, String> {
    crate::github::save_github_token(token).await
}

#[tauri::command]
pub async fn disconnect_github_cmd() -> Result<(), String> {
    crate::github::disconnect_github().await
}

#[tauri::command]
pub async fn get_git_status_cmd() -> Result<crate::git::GitStatus, String> {
    tokio::task::spawn_blocking(crate::git::get_git_status)
        .await
        .map_err(|e| format!("Failed checking Git status: {}", e))?
}

#[tauri::command]
pub async fn update_git_config_cmd(
    config: crate::git::GitGlobalConfig,
) -> Result<crate::git::GitStatus, String> {
    tokio::task::spawn_blocking(move || crate::git::update_git_config(config))
        .await
        .map_err(|e| format!("Failed updating Git config: {}", e))?
}

#[tauri::command]
pub async fn set_git_config_entry_cmd(
    key: String,
    value: Option<String>,
) -> Result<crate::git::GitStatus, String> {
    tokio::task::spawn_blocking(move || crate::git::set_git_config_entry(key, value))
        .await
        .map_err(|e| format!("Failed updating Git config entry: {}", e))?
}

#[tauri::command]
pub async fn get_vc_redist_status_cmd() -> Result<crate::runtimes::vcredist::VcRedistStatus, String> {
    tokio::task::spawn_blocking(crate::runtimes::vcredist::get_vc_redist_status)
        .await
        .map_err(|e| format!("Failed checking Visual C++ Runtime: {}", e))
}

#[tauri::command]
pub async fn install_vc_redist_cmd() -> Result<crate::runtimes::vcredist::VcRedistStatus, String> {
    crate::runtimes::vcredist::install_vc_redist().await
}

#[tauri::command]
pub fn get_mcp_info_cmd() -> crate::mcp_bridge::McpInfo {
    crate::mcp_bridge::get_mcp_info()
}

#[tauri::command]
pub async fn get_mcp_overview_cmd(
    http_state: State<'_, crate::mcp_manager::SharedMcpHttp>,
) -> Result<crate::mcp_manager::McpOverview, String> {
    crate::mcp_manager::get_mcp_overview(&http_state).await
}

#[tauri::command]
pub async fn install_mcp_binary_cmd() -> Result<String, String> {
    tokio::task::spawn_blocking(crate::mcp_manager::install_mcp_binary)
        .await
        .map_err(|e| format!("Install MCP binary task failed: {}", e))?
}

#[tauri::command]
pub async fn connect_workbench_mcp_client_cmd(client_id: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || crate::mcp_manager::connect_workbench_to_client(&client_id))
        .await
        .map_err(|e| format!("Connect MCP client task failed: {}", e))?
}

#[tauri::command]
pub async fn disconnect_workbench_mcp_client_cmd(client_id: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        crate::mcp_manager::disconnect_workbench_from_client(&client_id)
    })
    .await
    .map_err(|e| format!("Disconnect MCP client task failed: {}", e))?
}

#[tauri::command]
pub async fn save_custom_mcp_server_cmd(
    entry: crate::config::McpServerEntry,
) -> Result<Vec<crate::config::McpServerEntry>, String> {
    tokio::task::spawn_blocking(move || crate::mcp_manager::save_custom_mcp_server(entry))
        .await
        .map_err(|e| format!("Save MCP server task failed: {}", e))?
}

#[tauri::command]
pub async fn remove_custom_mcp_server_cmd(
    server_id: String,
) -> Result<Vec<crate::config::McpServerEntry>, String> {
    tokio::task::spawn_blocking(move || crate::mcp_manager::remove_custom_mcp_server(&server_id))
        .await
        .map_err(|e| format!("Remove MCP server task failed: {}", e))?
}

#[tauri::command]
pub async fn toggle_custom_mcp_client_cmd(
    server_id: String,
    client_id: String,
    connect: bool,
) -> Result<Vec<crate::config::McpServerEntry>, String> {
    tokio::task::spawn_blocking(move || {
        crate::mcp_manager::toggle_custom_mcp_client(&server_id, &client_id, connect)
    })
    .await
    .map_err(|e| format!("Toggle MCP client task failed: {}", e))?
}

#[tauri::command]
pub async fn start_mcp_http_cmd(
    http_state: State<'_, crate::mcp_manager::SharedMcpHttp>,
    port: Option<u16>,
    regenerate_token: Option<bool>,
) -> Result<crate::mcp_manager::McpHttpStatus, String> {
    crate::mcp_manager::start_mcp_http(&http_state, port, regenerate_token.unwrap_or(false)).await
}

#[tauri::command]
pub async fn stop_mcp_http_cmd(
    http_state: State<'_, crate::mcp_manager::SharedMcpHttp>,
) -> Result<crate::mcp_manager::McpHttpStatus, String> {
    Ok(crate::mcp_manager::stop_mcp_http(&http_state).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_beta_and_stable_releases() {
        assert!(is_newer_version("0.1.0-beta.1", "0.1.0-beta.2"));
        assert!(!is_newer_version("0.1.0-beta.2", "0.1.0-beta.2"));
        assert!(!is_newer_version("0.1.0-beta.2", "0.1.0-beta.1"));
        assert!(is_newer_version("0.1.0-beta.2", "0.1.0-rc.1"));
        assert!(is_newer_version("0.1.0-beta.2", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "0.1.0-beta.2"));
        assert!(is_newer_version("0.1.0", "0.1.1"));
    }

    #[test]
    fn validates_rustup_toolchain_names() {
        assert_eq!(validate_rustup_toolchain("stable").unwrap(), "stable");
        assert_eq!(
            validate_rustup_toolchain("nightly-2026-11-01").unwrap(),
            "nightly-2026-11-01"
        );
        assert!(validate_rustup_toolchain("--help").is_err());
        assert!(validate_rustup_toolchain("stable; rm -rf /").is_err());
        assert!(validate_rustup_toolchain("").is_err());
    }
}
