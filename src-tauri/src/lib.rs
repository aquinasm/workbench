pub mod commands;
pub mod config;
pub mod databases;
pub mod db;
pub mod dns;
pub mod git;
pub mod github;
pub mod manifests;
pub mod mcp_bridge;
pub mod mcp_manager;
pub mod prebuilt;
pub mod runtimes;
pub mod services;
pub mod share;
pub mod shell;
pub mod storage;
pub mod telemetry;
pub mod tray;

use services::{stop_all_services, ServiceSupervisor, SharedSupervisor};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::{Manager, RunEvent, WindowEvent};
use telemetry::{SharedTelemetry, TelemetryState};
use tokio::sync::Mutex;

struct InstanceGuard {
    listener: std::net::TcpListener,
    lock_path: PathBuf,
    nonce: String,
}

enum InstanceAcquire {
    Primary(InstanceGuard),
    SecondarySignaled,
    FallbackRun,
}

fn try_signal_existing_instance(lock_path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(lock_path) else {
        return false;
    };
    let mut lines = raw.lines();
    let Some(port) = lines.next().and_then(|s| s.trim().parse::<u16>().ok()) else {
        return false;
    };
    if port == 0 {
        return false;
    }
    let Some(nonce) = lines.next().map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(250))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(500)));
    use std::io::{BufRead, BufReader, Write};
    if stream
        .write_all(format!("SHOW {}\n", nonce).as_bytes())
        .is_err()
    {
        return false;
    }
    let _ = stream.flush();
    let mut resp = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut resp).is_ok() && resp.trim() == "OK"
}

fn try_acquire_instance_at(lock_path: &Path) -> InstanceAcquire {
    if try_signal_existing_instance(lock_path) {
        return InstanceAcquire::SecondarySignaled;
    }
    let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", 0)) else {
        return InstanceAcquire::FallbackRun;
    };
    let Ok(local_addr) = listener.local_addr() else {
        return InstanceAcquire::FallbackRun;
    };
    let port = local_addr.port();
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(pid.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(port.to_le_bytes());
    let nonce: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();

    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let name = lock_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(".instance.lock");
    let tmp_path = lock_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{}.{}.{}.tmp", name, pid, nanos));
    let _ = std::fs::remove_file(&tmp_path);
    let content = format!("{}\n{}\n{}\n", port, nonce, pid);
    let write_ok = {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
                .and_then(|mut f| f.write_all(content.as_bytes()))
                .is_ok()
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp_path, content.as_bytes()).is_ok()
        }
    };
    if !write_ok || std::fs::rename(&tmp_path, lock_path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return InstanceAcquire::FallbackRun;
    }

    InstanceAcquire::Primary(InstanceGuard {
        listener,
        lock_path: lock_path.to_path_buf(),
        nonce,
    })
}

fn cleanup_instance_lock(lock_path: &Path, nonce: &str) {
    if let Ok(raw) = std::fs::read_to_string(lock_path) {
        if raw.lines().nth(1).map(str::trim) == Some(nonce) {
            let _ = std::fs::remove_file(lock_path);
        }
    }
}

fn spawn_instance_listener(
    listener: std::net::TcpListener,
    nonce: String,
    app_handle: tauri::AppHandle,
) {
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Read, Write};
        let expected = format!("SHOW {}", nonce);
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(500)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(500)));
            let Ok(mut write_stream) = stream.try_clone() else {
                continue;
            };
            let mut reader = BufReader::new(stream.take(256));
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && line.trim() == expected {
                let ah = app_handle.clone();
                let _ = app_handle.run_on_main_thread(move || tray::show_main_window(&ah));
                let _ = write_stream.write_all(b"OK\n");
                let _ = write_stream.flush();
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = config::ensure_layout();
    let lock_path = config::workbench_home().join("data").join(".instance.lock");
    let (instance_listener, instance_cleanup) = match try_acquire_instance_at(&lock_path) {
        InstanceAcquire::SecondarySignaled => return,
        InstanceAcquire::Primary(guard) => (
            Some((guard.listener, guard.nonce.clone())),
            Some((guard.lock_path, guard.nonce)),
        ),
        InstanceAcquire::FallbackRun => (None, None),
    };
    let supervisor: SharedSupervisor = Arc::new(Mutex::new(ServiceSupervisor::default()));
    let telemetry: SharedTelemetry = Arc::new(Mutex::new(TelemetryState::default()));
    let mcp_http: mcp_manager::SharedMcpHttp = Arc::new(Mutex::new(mcp_manager::McpHttpState::default()));
    let sup_for_exit = Arc::clone(&supervisor);
    let mcp_http_for_exit = Arc::clone(&mcp_http);
    let sup_for_vite = Arc::clone(&supervisor);
    let sup_for_mcp = Arc::clone(&supervisor);
    let mcp_token_cell: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let mcp_token_setup = Arc::clone(&mcp_token_cell);

    let app = tauri::Builder::default()
        .manage(supervisor)
        .manage(telemetry)
        .manage(mcp_http)
        .manage(share::ShareManager::default())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
            if let Some((listener, nonce)) = instance_listener {
                spawn_instance_listener(listener, nonce, app.handle().clone());
            }
            share::kill_orphans();
            databases::cleanup_stale_temp_defaults();
            dns::spawn_local_test_dns();
            services::spawn_vite_hot_watcher(app.handle().clone(), sup_for_vite);
            let mcp_shares = app.state::<share::ShareManager>().inner().clone();
            if let Some(tok) = mcp_bridge::spawn_mcp_bridge(app.handle().clone(), sup_for_mcp, mcp_shares) {
                if let Ok(mut guard) = mcp_token_setup.lock() {
                    *guard = Some(tok);
                }
            }
            tray::init_tray(app)?;
            tauri::async_runtime::spawn(async {
                #[cfg(target_os = "windows")]
                {
                    let _ = runtimes::php_ext::ensure_php_ca_bundle().await;
                }
                let _ = tokio::task::spawn_blocking(|| {
                    #[cfg(target_os = "windows")]
                    shell::upgrade_legacy_windows_shell_integration_if_needed();
                    runtimes::php_ext::ensure_all_managed_php_inis();
                    let _ = runtimes::sync_shims();
                    let _ = mcp_manager::sync_mcp_binary_if_needed(true);
                    services::try_silent_hosts_sync();
                })
                .await;
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                // Keep Workbench and all running services alive in the system tray / menubar
                // when closing the window on macOS, Windows, and Linux.
                api.prevent_close();
                tray::hide_to_tray(window.app_handle(), window);
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_config,
            commands::update_config,
            commands::pick_workspace_folder,
            commands::add_scan_root,
            commands::remove_scan_root,
            commands::discover_projects_fast_cmd,
            commands::scan_projects,
            commands::hibernate_project_cmd,
            commands::hibernate_projects_bulk,
            commands::wake_project_cmd,
            commands::scan_global_caches_cmd,
            commands::clean_global_cache_cmd,
            commands::get_cleanup_stats_cmd,
            commands::get_shell_status_cmd,
            commands::install_shell_integration_cmd,
            commands::remove_shell_integration_cmd,
            commands::clean_uninstall_cmd,
            commands::detect_system_tools_cmd,
            commands::open_in_terminal,
            commands::list_runtimes_cmd,
            commands::refresh_catalog_cmd,
            commands::install_runtime_cmd,
            commands::uninstall_runtime_cmd,
            commands::set_default_runtime_cmd,
            commands::sync_shims_cmd,
            commands::get_rustup_status_cmd,
            commands::install_rustup_cmd,
            commands::install_rustup_toolchain_cmd,
            commands::set_default_rustup_toolchain_cmd,
            commands::uninstall_rustup_toolchain_cmd,
            commands::get_project_pins_cmd,
            commands::set_project_pin_cmd,
            commands::list_services_cmd,
            commands::install_service_cmd,
            commands::uninstall_service_cmd,
            commands::switch_service_version_cmd,
            commands::upgrade_service_cmd,
            commands::start_service_cmd,
            commands::stop_service_cmd,
            commands::restart_service_cmd,
            commands::start_all_services_cmd,
            commands::stop_all_services_cmd,
            commands::get_service_logs_cmd,
            commands::list_shares_cmd,
            commands::start_share_cmd,
            commands::stop_share_cmd,
            commands::stop_all_shares_cmd,
            commands::check_site_vite_hot_cmd,
            commands::list_vite_hot_statuses_cmd,
            commands::inspect_site_vite_hot_cmd,
            commands::clear_stale_vite_hot_cmd,
            commands::add_local_site_cmd,
            commands::remove_local_site_cmd,
            commands::preview_webserver_config_cmd,
            commands::get_network_status_cmd,
            commands::sync_hosts_file_cmd,
            commands::trust_local_ca_cmd,
            commands::inspect_php_version_cmd,
            commands::toggle_php_extension_cmd,
            commands::update_php_ini_settings_cmd,
            commands::save_db_server_cmd,
            commands::remove_db_server_cmd,
            commands::inspect_db_server_cmd,
            commands::list_database_tables_cmd,
            commands::inspect_table_cmd,
            commands::create_database_cmd,
            commands::drop_database_cmd,
            commands::create_db_user_cmd,
            commands::drop_db_user_cmd,
            commands::assign_user_to_database_cmd,
            commands::revoke_user_from_database_cmd,
            commands::export_database_cmd,
            commands::import_database_cmd,
            commands::export_db_server_cmd,
            commands::import_db_server_cmd,
            commands::check_for_updates_cmd,
            commands::install_app_update_cmd,
            commands::get_system_stats_cmd,
            commands::get_github_status_cmd,
            commands::list_github_repos_cmd,
            commands::clone_github_repo_cmd,
            commands::save_github_token_cmd,
            commands::disconnect_github_cmd,
            commands::get_git_status_cmd,
            commands::update_git_config_cmd,
            commands::set_git_config_entry_cmd,
            commands::get_vc_redist_status_cmd,
            commands::install_vc_redist_cmd,
            commands::get_mcp_info_cmd,
            commands::get_mcp_overview_cmd,
            commands::install_mcp_binary_cmd,
            commands::connect_workbench_mcp_client_cmd,
            commands::disconnect_workbench_mcp_client_cmd,
            commands::save_custom_mcp_server_cmd,
            commands::remove_custom_mcp_server_cmd,
            commands::toggle_custom_mcp_client_cmd,
            commands::start_mcp_http_cmd,
            commands::stop_mcp_http_cmd,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Workbench");

    let shares_for_exit = app.state::<share::ShareManager>().inner().clone();
    app.run(move |app_handle, event| match event {
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => {
            tray::show_main_window(app_handle);
        }
        RunEvent::Exit => {
            shares_for_exit.stop_all(app_handle);
            tauri::async_runtime::block_on(mcp_manager::stop_mcp_http(&mcp_http_for_exit));
            tauri::async_runtime::block_on(stop_all_services(&sup_for_exit));
            if let Ok(guard) = mcp_token_cell.lock() {
                if let Some(ref tok) = *guard {
                    mcp_bridge::cleanup_bridge_file(tok);
                }
            }
            if let Some((ref lock_path, ref nonce)) = instance_cleanup {
                cleanup_instance_lock(lock_path, nonce);
            }
        }
        _ => {
            let _ = app_handle;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn single_instance_lock_signals_live_owner_and_recovers_stale_lock() {
        let tmp = tempdir().unwrap();
        let lock_path = tmp.path().join(".instance.lock");

        let guard = match try_acquire_instance_at(&lock_path) {
            InstanceAcquire::Primary(g) => g,
            _ => panic!("expected primary instance acquisition"),
        };
        assert!(lock_path.is_file());

        let expected = format!("SHOW {}", guard.nonce);
        let listener = guard.listener;
        let handle = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), expected);
            writer.write_all(b"OK\n").unwrap();
            writer.flush().unwrap();
        });

        assert!(matches!(
            try_acquire_instance_at(&lock_path),
            InstanceAcquire::SecondarySignaled
        ));
        handle.join().unwrap();

        // Wrong nonce must not remove another instance's lock
        cleanup_instance_lock(&lock_path, "different-nonce");
        assert!(lock_path.is_file());

        // Matching nonce removes the lock cleanly
        cleanup_instance_lock(&lock_path, &guard.nonce);
        assert!(!lock_path.exists());

        // Stale lock file pointing to an unreachable port must be replaced cleanly
        std::fs::write(&lock_path, "1\nstale-nonce\n999999\n").unwrap();
        assert!(matches!(
            try_acquire_instance_at(&lock_path),
            InstanceAcquire::Primary(_)
        ));
    }
}
