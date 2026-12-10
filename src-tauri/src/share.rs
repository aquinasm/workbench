//! Public site sharing through Cloudflare quick tunnels (`cloudflared tunnel --url …`).
//!
//! A share gives a local `.test` site a random `https://<words>.trycloudflare.com` address, with
//! no Cloudflare account. It is for previews only: a share lasts at most [`LIFETIME`], ends when
//! Workbench quits, and only the shared site is reachable — cloudflared talks to a loopback Caddy
//! listener that serves that one site, so other sites, phpMyAdmin and Caddy's status page are
//! never reachable through the tunnel.

use crate::config::{load_config, workbench_home};
use crate::runtimes::current_platform_key;
use crate::services::SharedSupervisor;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant;

/// How long a share lasts. A preview link shouldn't outlive the working day it was made for.
pub const LIFETIME: Duration = Duration::from_secs(8 * 60 * 60);
const START_TIMEOUT: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LOG_LINES: usize = 200;

/// Pinned cloudflared release. `--allowed-mail` (protected quick tunnels) needs >= 2026.9.3.
const CLOUDFLARED_VERSION: &str = "2026.12.0";

struct Download {
    platform: &'static str,
    url: &'static str,
    sha256: &'static str,
    /// The download is a .tgz containing `cloudflared`; otherwise it is the raw executable.
    tgz: bool,
}

const DOWNLOADS: &[Download] = &[
    Download {
        platform: "macos-aarch64",
        url: "https://github.com/cloudflare/cloudflared/releases/download/2026.12.0/cloudflared-darwin-arm64.tgz",
        sha256: "898c3fbb9660b56c1badc03e9cb978e9c503c206dc9ce611126da681de726d60",
        tgz: true,
    },
    Download {
        platform: "linux-x86_64",
        url: "https://github.com/cloudflare/cloudflared/releases/download/2026.12.0/cloudflared-linux-amd64",
        sha256: "55a73f40dfac9bee4a3bde83d8e8ff9364ba35816c4921adca949dc4fb9ba3ef",
        tgz: false,
    },
    Download {
        platform: "windows-x86_64",
        url: "https://github.com/cloudflare/cloudflared/releases/download/2026.12.0/cloudflared-windows-amd64.exe",
        sha256: "d0e5ea55d46d0d28e5b55029f5a960b08751594634eb75e43652aeeb0082bcba",
        tgz: false,
    },
];

/// One share, as the UI sees it.
#[derive(Debug, Clone, Serialize)]
pub struct ShareStatus {
    pub site: String,
    /// "starting" | "running" | "failed"
    pub state: String,
    pub url: Option<String>,
    /// Emails (or `*@domain`) allowed in; empty means anyone with the URL.
    pub allow: Vec<String>,
    pub started_at: String,
    pub expires_at: Option<String>,
    pub error: Option<String>,
    pub log: Vec<String>,
}

/// Loopback ports Caddy serves shared sites on, by site: `generate_caddyfile` adds a block for each.
/// A share gets a port of its own that matches any `Host`, so cloudflared passes the public
/// address through and the app builds its links (assets, redirects) from it.
static SHARE_PORTS: Mutex<Vec<(String, u16)>> = Mutex::new(Vec::new());

pub fn active_share_ports() -> Vec<(String, u16)> {
    SHARE_PORTS.lock().map(|g| g.clone()).unwrap_or_default()
}

fn free_port() -> Result<u16, String> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

async fn port_accepts(port: u16, wait: Duration) -> bool {
    let end = Instant::now() + wait;
    loop {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

struct Entry {
    id: u64,
    status: ShareStatus,
    cancel: Arc<Notify>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    shares: HashMap<String, Entry>,
}

#[derive(Clone, Default)]
pub struct ShareManager(Arc<Mutex<Inner>>);

impl ShareManager {
    pub fn list(&self) -> Vec<ShareStatus> {
        let g = self.0.lock().unwrap();
        let mut out: Vec<ShareStatus> = g.shares.values().map(|e| e.status.clone()).collect();
        out.sort_by(|a, b| a.site.cmp(&b.site));
        out
    }

    fn update(&self, site: &str, id: u64, f: impl FnOnce(&mut ShareStatus)) {
        let mut g = self.0.lock().unwrap();
        if let Some(e) = g.shares.get_mut(site) {
            if e.id == id {
                f(&mut e.status);
            }
        }
    }

    fn push_log(&self, site: &str, id: u64, line: &str) {
        self.update(site, id, |s| {
            if s.log.len() >= MAX_LOG_LINES {
                s.log.remove(0);
            }
            s.log.push(line.to_string());
        });
    }

    /// Ends a site's share (and forgets a failed one). Reports whether there was one.
    pub fn stop(&self, app: &AppHandle, site: &str) -> bool {
        let removed = self.0.lock().unwrap().shares.remove(&site.to_ascii_lowercase());
        let Some(e) = removed else { return false };
        e.cancel.notify_one();
        let _ = app.emit("shares-changed", ());
        true
    }

    /// Cancels every share without waiting for Caddy reloads (safe when Caddy is stopping or exiting).
    pub fn cancel_all(&self, app: &AppHandle) {
        let entries: Vec<Entry> = {
            let mut g = self.0.lock().unwrap();
            g.shares.drain().map(|(_, e)| e).collect()
        };
        if let Ok(mut ports) = SHARE_PORTS.lock() {
            ports.clear();
        }
        let had_any = !entries.is_empty();
        for e in entries {
            e.cancel.notify_one();
        }
        if had_any {
            let _ = app.emit("shares-changed", ());
        }
    }

    /// Ends every share (Workbench is quitting). The tunnels are killed right here, from their pid
    /// files, because the tasks that own them may not get to run before the process exits.
    pub fn stop_all(&self, app: &AppHandle) {
        self.cancel_all(app);
        kill_orphans();
    }

    /// Stops every active share and reloads Caddy once if Caddy is running.
    pub async fn stop_all_and_reload(&self, app: &AppHandle, sup: &SharedSupervisor) {
        self.cancel_all(app);
        let caddy_running = sup.lock().await.running.contains_key("caddy");
        if caddy_running {
            let _ = tokio::time::timeout(
                Duration::from_secs(20),
                crate::services::reload_caddy_or_restart(app, sup),
            )
            .await;
        }
    }

    /// Stops active shares for sites backed by `server` (e.g., `"apache"`).
    pub fn stop_for_server(&self, app: &AppHandle, server: &str) {
        let Ok(cfg) = load_config() else { return };
        for s in cfg.sites {
            if s.server == server {
                self.stop(app, &s.domain);
            }
        }
    }

    /// Starts sharing a site; returns once the share is under way (follow it with `list`).
    pub async fn start(
        &self,
        app: &AppHandle,
        sup: &SharedSupervisor,
        site: &str,
        allow: Vec<String>,
    ) -> Result<(), String> {
        let domain = site.trim().to_ascii_lowercase();
        let allow = normalize_allow(&allow)?;

        let cfg = load_config()?;
        let site_cfg = cfg
            .sites
            .iter()
            .find(|s| s.domain.eq_ignore_ascii_case(&domain))
            .ok_or_else(|| format!("{} isn't a Workbench site", domain))?;
        if domain.contains(':') || domain.contains('/') {
            return Err(format!(
                "{} uses a custom host or port, which can't be shared yet",
                domain
            ));
        }
        // Apache sites are reverse-proxied by Caddy, so every share goes through Caddy.
        {
            let guard = sup.lock().await;
            if !guard.running.contains_key("caddy") {
                return Err("Start Caddy first: shared sites are served through it.".to_string());
            }
            if site_cfg.server == "apache" && !guard.running.contains_key("apache") {
                return Err("Start Apache first: this site is served by Apache.".to_string());
            }
        }

        let cancel = Arc::new(Notify::new());
        let id;
        {
            let mut g = self.0.lock().unwrap();
            if let Some(old) = g.shares.get(&domain) {
                if old.status.state != "failed" {
                    return if old.status.allow == allow {
                        Ok(())
                    } else {
                        Err(format!(
                            "{} is already shared with other settings — stop that share first",
                            domain
                        ))
                    };
                }
                g.shares.remove(&domain);
            }
            g.next_id += 1;
            id = g.next_id;
            g.shares.insert(
                domain.clone(),
                Entry {
                    id,
                    status: ShareStatus {
                        site: domain.clone(),
                        state: "starting".into(),
                        url: None,
                        allow: allow.clone(),
                        started_at: chrono::Utc::now().to_rfc3339(),
                        expires_at: None,
                        error: None,
                        log: Vec::new(),
                    },
                    cancel: Arc::clone(&cancel),
                },
            );
        }
        let _ = app.emit("shares-changed", ());

        let mgr = self.clone();
        let app = app.clone();
        let sup = Arc::clone(sup);
        tokio::spawn(async move {
            mgr.run(&app, &sup, &domain, id, allow, cancel).await;
            let _ = app.emit("shares-changed", ());
        });
        Ok(())
    }

    fn fail(&self, site: &str, id: u64, msg: String) {
        self.push_log(site, id, &format!("[workbench] {}", msg));
        self.update(site, id, |s| {
            s.state = "failed".into();
            s.error = Some(msg);
            s.url = None;
            s.expires_at = None;
        });
    }

    async fn run(
        &self,
        app: &AppHandle,
        sup: &SharedSupervisor,
        site: &str,
        id: u64,
        allow: Vec<String>,
        cancel: Arc<Notify>,
    ) {
        let port = match free_port() {
            Ok(p) => p,
            Err(e) => return self.fail(site, id, e),
        };
        self.run_tunnel(app, sup, site, id, allow, port, cancel).await;
        // Drop the share's Caddy listener again (unless a newer share of the site took over).
        let removed = {
            let mut g = SHARE_PORTS.lock().unwrap();
            let before = g.len();
            g.retain(|(d, p)| !(d == site && *p == port));
            g.len() != before
        };
        if removed {
            let caddy_running = sup.lock().await.running.contains_key("caddy");
            if caddy_running {
                let _ = tokio::time::timeout(
                    Duration::from_secs(20),
                    crate::services::reload_caddy_or_restart(app, sup),
                )
                .await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_tunnel(
        &self,
        app: &AppHandle,
        sup: &SharedSupervisor,
        site: &str,
        id: u64,
        allow: Vec<String>,
        share_port: u16,
        cancel: Arc<Notify>,
    ) {
        self.push_log(site, id, &format!("[workbench] sharing {}", site));
        let bin = tokio::select! {
            r = ensure_cloudflared() => match r {
                Ok(b) => b,
                Err(e) => return self.fail(site, id, e),
            },
            _ = cancel.notified() => return,
        };

        // Caddy serves the site on a loopback port of its own for the length of the share.
        {
            let g = self.0.lock().unwrap();
            if !g.shares.get(site).is_some_and(|e| e.id == id) {
                return;
            }
            let mut ports = SHARE_PORTS.lock().unwrap();
            ports.retain(|(d, _)| d != site);
            ports.push((site.to_string(), share_port));
        }
        let reloaded = tokio::select! {
            r = tokio::time::timeout(Duration::from_secs(30), crate::services::reload_caddy_or_restart(app, sup)) => r,
            _ = cancel.notified() => return,
        };
        match reloaded {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return self.fail(site, id, format!("Couldn't reload Caddy: {}", e)),
            Err(_) => return self.fail(site, id, "Reloading Caddy timed out. Restart Caddy from Services and try again.".into()),
        }
        let ready = tokio::select! {
            ok = port_accepts(share_port, Duration::from_secs(5)) => ok,
            _ = cancel.notified() => return,
        };
        if !ready {
            return self.fail(site, id, "Caddy didn't start serving the share — see the Caddy log.".into());
        }

        let run_dir = workbench_home().join("run");
        let data_dir = workbench_home().join("data").join("cloudflared");
        let _ = std::fs::create_dir_all(&run_dir);
        let _ = std::fs::create_dir_all(&data_dir);
        // An empty config of our own: cloudflared would otherwise read ~/.cloudflared/config.yml,
        // and a named tunnel configured there would stop the quick tunnel from starting.
        let config = data_dir.join("config.yml");
        if let Err(e) = std::fs::write(&config, "# Workbench's quick tunnels use no settings from here.\n") {
            return self.fail(site, id, e.to_string());
        }

        let args = tunnel_args(&config.to_string_lossy(), share_port, &allow);
        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .current_dir(bin.parent().unwrap_or(&data_dir))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return self.fail(site, id, format!("Couldn't start cloudflared: {}", e)),
        };
        let pid_file = run_dir.join(format!("share-{}-{}.pid", site, id));
        if let Some(pid) = child.id() {
            let _ = std::fs::write(&pid_file, pid.to_string());
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
        }

        let mut url: Option<String> = None;
        let mut connected = false;
        let mut blocked = false;
        let mut running = false;
        let mut last_line = String::new();
        let start = Instant::now();
        let mut connect_deadline: Option<Instant> = None;
        let mut expires: Option<Instant> = None;

        loop {
            let deadline = if running {
                expires.unwrap()
            } else if url.is_some() {
                connect_deadline.unwrap()
            } else {
                start + START_TIMEOUT
            };
            tokio::select! {
                _ = cancel.notified() => break,
                _ = tokio::time::sleep_until(deadline) => {
                    if running {
                        self.push_log(site, id, "[workbench] the share expired");
                        let mut g = self.0.lock().unwrap();
                        if g.shares.get(site).is_some_and(|e| e.id == id) {
                            g.shares.remove(site);
                        }
                    } else if url.is_some() {
                        self.fail(site, id, connect_error(blocked));
                    } else {
                        self.fail(site, id, "cloudflared didn't report the tunnel's address".into());
                    }
                    break;
                }
                line = rx.recv() => {
                    let Some(line) = line else {
                        let status = child.wait().await.ok().map(|s| s.to_string()).unwrap_or_default();
                        let msg = if running {
                            format!("The tunnel closed ({}): {}", status, last_line)
                        } else {
                            format!("cloudflared exited ({}): {}", status, last_line)
                        };
                        self.fail(site, id, msg);
                        break;
                    };
                    self.push_log(site, id, &line);
                    if !line.trim().is_empty() && !line.contains('|') && !line.contains("+---") {
                        last_line = line.trim().to_string();
                    }
                    if url.is_none() {
                        if let Some(u) = parse_tunnel_url(&line) {
                            url = Some(u);
                            connect_deadline = Some(Instant::now() + CONNECT_TIMEOUT);
                        }
                    }
                    if line.contains("Registered tunnel connection") {
                        connected = true;
                    }
                    if line.contains("precheck complete") && line.contains("hard_fail=true") {
                        blocked = true;
                    }
                    // The address exists before the tunnel does: show it once connected.
                    if !running && connected {
                        if let Some(u) = url.clone() {
                            // The name is created with the tunnel and takes a moment to resolve;
                            // showing the link earlier makes the first visit fail (and get cached).
                            let host = u.trim_start_matches("https://").to_string();
                            tokio::select! {
                                _ = wait_resolvable(&host, Duration::from_secs(30)) => {}
                                _ = cancel.notified() => break,
                            }
                            running = true;
                            expires = Some(Instant::now() + LIFETIME);
                            let exp = (chrono::Utc::now() + chrono::Duration::from_std(LIFETIME).unwrap()).to_rfc3339();
                            self.push_log(site, id, &format!("[workbench] shared at {}", u));
                            self.update(site, id, |s| {
                                s.state = "running".into();
                                s.url = Some(u);
                                s.expires_at = Some(exp);
                                s.error = None;
                            });
                            let _ = app.emit("shares-changed", ());
                        }
                    }
                }
            }
        }
        let _ = child.kill().await;
        let _ = std::fs::remove_file(&pid_file);
    }
}

/// Waits until `host` resolves (or `max` passes).
async fn wait_resolvable(host: &str, max: Duration) {
    let end = Instant::now() + max;
    while Instant::now() < end {
        if tokio::net::lookup_host((host, 443)).await.map(|mut a| a.next().is_some()).unwrap_or(false) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(750)).await;
    }
}

fn connect_error(blocked: bool) -> String {
    if blocked {
        "This network blocks Cloudflare's tunnels (outbound port 7844, UDP and TCP). Try another network, or turn off the VPN or firewall in the way.".into()
    } else {
        "cloudflared couldn't connect to Cloudflare — see the log.".into()
    }
}

/// Arguments for a quick tunnel to the share's Caddy listener on `share_port`. The public host
/// is passed through unchanged, so the app builds its links from it.
pub fn tunnel_args(config: &str, share_port: u16, allow: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "tunnel".into(),
        "--config".into(),
        config.into(),
        "--no-autoupdate".into(),
        "--metrics".into(),
        "127.0.0.1:0".into(),
        "--url".into(),
        format!("http://127.0.0.1:{}", share_port),
    ];
    for a in allow {
        args.push(format!("--allowed-mail={}", a));
    }
    args
}

/// The quick tunnel's address in one of cloudflared's log lines.
pub fn parse_tunnel_url(line: &str) -> Option<String> {
    const SUFFIX: &str = ".trycloudflare.com";
    let start = line.find("https://")? + "https://".len();
    let rest = &line[start..];
    let host_len = rest
        .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'))
        .unwrap_or(rest.len());
    let host = &rest[..host_len];
    let label = host.strip_suffix(SUFFIX)?;
    if label.is_empty() || label.contains('.') || label == "api" {
        return None;
    }
    Some(format!("https://{}", host))
}

/// Checks and lowercases allowed emails (`a@b.c` or `*@b.c`), dropping duplicates.
pub fn normalize_allow(allow: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for a in allow {
        let a = a.trim().to_ascii_lowercase();
        if a.is_empty() {
            continue;
        }
        if !valid_allow_entry(&a) {
            return Err(format!("\"{}\" is not an email address or *@domain", a));
        }
        if !out.contains(&a) {
            out.push(a);
        }
    }
    Ok(out)
}

fn valid_allow_entry(a: &str) -> bool {
    if a.len() > 254 {
        return false;
    }
    let Some((local, domain)) = a.split_once('@') else {
        return false;
    };
    let local_ok = local == "*"
        || (!local.is_empty()
            && !local.starts_with('-')
            && local
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".!#$%&'+/=?^_{|}~-".contains(c)));
    let labels: Vec<&str> = domain.split('.').collect();
    let domain_ok = labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    local_ok && domain_ok
}

fn cloudflared_exe(version: &str) -> PathBuf {
    let name = if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" };
    workbench_home()
        .join("runtimes")
        .join("cloudflared")
        .join(version)
        .join(name)
}

static DOWNLOAD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Reports whether the site has a Vite `hot` marker (typically `public/hot`), which points at
/// a local dev server unreachable to remote share visitors.
pub fn site_has_vite_hot(domain: &str) -> bool {
    let Ok(cfg) = load_config() else {
        return false;
    };
    let target = domain.trim();
    let Some(site) = cfg
        .sites
        .iter()
        .find(|s| s.domain.eq_ignore_ascii_case(target))
    else {
        return false;
    };
    let root = std::path::Path::new(&site.project_path);
    if root.join("public").join("hot").is_file() || root.join("hot").is_file() {
        return true;
    }
    if let Some(sub) = site.docroot_subpath.as_deref() {
        let trimmed = sub.trim();
        if !trimmed.is_empty() && root.join(trimmed).join("hot").is_file() {
            return true;
        }
    }
    false
}

/// cloudflared's executable, downloaded (and checked against its published SHA-256) on first use.
async fn ensure_cloudflared() -> Result<PathBuf, String> {
    let exe = cloudflared_exe(CLOUDFLARED_VERSION);
    if exe.is_file() {
        return Ok(exe);
    }
    let _guard = DOWNLOAD_LOCK.lock().await;
    if exe.is_file() {
        return Ok(exe);
    }
    let platform = current_platform_key();
    let dl = DOWNLOADS
        .iter()
        .find(|d| d.platform == platform)
        .ok_or_else(|| "cloudflared isn't available for this platform yet".to_string())?;

    let client = crate::manifests::shared_http_client()?;
    let resp = client
        .get(dl.url)
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .map_err(|e| format!("Couldn't download cloudflared: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Couldn't download cloudflared: HTTP {}", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Couldn't download cloudflared: {}", e))?;
    let actual: String = Sha256::digest(&bytes).iter().map(|b| format!("{:02x}", b)).collect();
    if !actual.eq_ignore_ascii_case(dl.sha256) {
        return Err("The cloudflared download failed its SHA-256 check.".to_string());
    }

    let tgz = dl.tgz;
    let target = exe.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let dir = target.parent().ok_or("bad install path")?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!(".download-{}-{}", std::process::id(), seq));
        let res = (|| -> Result<(), String> {
            if tgz {
                let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
                let mut done = false;
                for entry in archive.entries().map_err(|e| e.to_string())? {
                    let mut entry = entry.map_err(|e| e.to_string())?;
                    let is_bin = entry
                        .path()
                        .map_err(|e| e.to_string())?
                        .file_name()
                        .map(|n| n == "cloudflared")
                        .unwrap_or(false);
                    if is_bin && entry.header().entry_type().is_file() {
                        entry.unpack(&tmp).map_err(|e| e.to_string())?;
                        done = true;
                        break;
                    }
                }
                if !done {
                    return Err("The cloudflared package has no cloudflared executable.".into());
                }
            } else {
                std::fs::write(&tmp, &bytes[..]).map_err(|e| e.to_string())?;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| e.to_string())?;
            }
            if target.is_file() {
                let _ = std::fs::remove_file(&tmp);
                return Ok(());
            }
            std::fs::rename(&tmp, &target).map_err(|e| e.to_string())
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    })
    .await
    .map_err(|e| e.to_string())??;

    // Older versions are no longer needed.
    if let Some(parent) = exe.parent().and_then(|p| p.parent()) {
        if let Ok(entries) = std::fs::read_dir(parent) {
            for e in entries.flatten() {
                if e.file_name() != CLOUDFLARED_VERSION {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
    }
    Ok(exe)
}

/// Stops the cloudflared tunnels recorded in pid files: at startup those a crashed Workbench left
/// behind, and at exit all of them.
pub fn kill_orphans() {
    let run_dir = workbench_home().join("run");
    let Ok(entries) = std::fs::read_dir(&run_dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.starts_with("share-") && name.ends_with(".pid")) {
            continue;
        }
        if let Some(pid) = std::fs::read_to_string(e.path())
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            if is_cloudflared(pid) {
                kill_pid(pid);
            }
        }
        let _ = std::fs::remove_file(e.path());
    }
}

#[cfg(unix)]
fn is_cloudflared(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("cloudflared"))
        .unwrap_or(false)
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
}

#[cfg(windows)]
fn is_cloudflared(pid: u32) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {}", pid), "/FO", "CSV", "/NH"])
        .creation_flags(0x08000000)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase().contains("cloudflared"))
        .unwrap_or(false)
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .creation_flags(0x08000000)
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quick_tunnel_url() {
        let l = "2026-12-03T10:00:00Z INF |  https://quiet-river-lamp.trycloudflare.com                      |";
        assert_eq!(
            parse_tunnel_url(l).as_deref(),
            Some("https://quiet-river-lamp.trycloudflare.com")
        );
        assert_eq!(parse_tunnel_url("INF Requesting new quick Tunnel on trycloudflare.com..."), None);
        assert_eq!(parse_tunnel_url("GET https://api.trycloudflare.com/tunnel"), None);
        assert_eq!(parse_tunnel_url("https://example.com"), None);
    }

    #[test]
    fn normalizes_allow_list() {
        let out = normalize_allow(&["  Bob@Acme.com".into(), "bob@acme.com".into(), "*@client.io".into(), "".into()]).unwrap();
        assert_eq!(out, vec!["bob@acme.com", "*@client.io"]);
        assert!(normalize_allow(&["nope".into()]).is_err());
        assert!(normalize_allow(&["a@b".into()]).is_err());
        assert!(normalize_allow(&["*x@b.com".into()]).is_err());
    }

    #[test]
    fn builds_tunnel_args() {
        let a = tunnel_args("/c.yml", 8080, &["a@b.co".into()]);
        assert!(a.windows(2).any(|w| w == ["--url", "http://127.0.0.1:8080"]));
        assert!(!a.iter().any(|x| x == "--http-host-header"));
        assert!(a.contains(&"--allowed-mail=a@b.co".to_string()));
    }
}
