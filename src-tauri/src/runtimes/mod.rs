pub mod php_ext;
pub mod vcredist;

use crate::config::{load_config, modify_config, shims_dir, workbench_home};
use crate::manifests::{
    compare_semver, load_cached_runtimes_manifest, series_of, RuntimesManifestFile,
};
use crate::storage::dir_size_bytes;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use tar::Archive;
use tauri::{AppHandle, Emitter};
use xz2::read::XzDecoder;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeVersionEntry {
    pub tool: String,
    pub series: String,
    pub version: String,
    pub label: String,
    pub channel: String,
    pub size_hint_mb: u64,
    pub installed: bool,
    pub is_default: bool,
    pub is_external: bool,
    pub source: Option<String>,
    pub disk_bytes: u64,
    pub available_on_platform: bool,
    pub install_path: Option<String>,
    pub update_available: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeProgressEvent {
    pub tool: String,
    pub version: String,
    pub stage: String,
    pub percent: u8,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RustupToolchain {
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RustupStatus {
    pub available: bool,
    pub toolchains: Vec<RustupToolchain>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShimSyncReport {
    pub shims_dir: String,
    pub mode: String,
    pub shims_created: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ProjectWorkbenchFile {
    #[serde(default)]
    runtimes: HashMap<String, String>,
}

pub fn current_platform_key() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        "unsupported"
    }
}

fn load_manifest() -> RuntimesManifestFile {
    load_cached_runtimes_manifest()
}

pub fn validate_runtime_tool(tool: &str) -> Result<(), String> {
    match tool {
        "php" | "composer" | "node" | "pnpm" | "flutter" | "git" => Ok(()),
        _ => Err(format!("Unsupported runtime tool: {}", tool)),
    }
}

pub fn validate_runtime_version(version: &str) -> Result<(), String> {
    let v = version.trim();
    if v.is_empty()
        || v.len() > 64
        || v.starts_with('.')
        || v.contains("..")
        || v.contains('/')
        || v.contains('\\')
    {
        return Err(format!("Invalid runtime version: {}", version));
    }
    if !v
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
    {
        return Err(format!("Invalid characters in runtime version: {}", version));
    }
    Ok(())
}

pub fn safe_runtime_install_dir(tool: &str, version: &str) -> Result<PathBuf, String> {
    validate_runtime_tool(tool)?;
    validate_runtime_version(version)?;
    Ok(workbench_home().join("runtimes").join(tool).join(version))
}

pub fn runtime_install_dir(tool: &str, version: &str) -> PathBuf {
    workbench_home().join("runtimes").join(tool).join(version)
}

fn extract_semver_token(raw: &str) -> Option<String> {
    for token in raw.split_whitespace() {
        let cleaned = token
            .trim_start_matches('v')
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.');
        let parts: Vec<&str> = cleaned.split('.').collect();
        if parts.len() >= 2 && parts[0].chars().all(|c| c.is_ascii_digit()) && !parts[0].is_empty() {
            return Some(cleaned.to_string());
        }
    }
    None
}

pub fn list_runtime_catalog() -> Result<Vec<RuntimeVersionEntry>, String> {
    let manifest = load_manifest();
    let mut cfg = load_config()?;
    let platform = current_platform_key();

    // Index latest remote version per (tool, series) so older disk-installed patch versions show update_available
    let mut latest_by_series: HashMap<(String, String), String> = HashMap::new();
    for rt in &manifest.runtimes {
        if !rt.targets.contains_key(platform) {
            continue;
        }
        let ser = rt
            .series
            .clone()
            .unwrap_or_else(|| series_of(&rt.tool, &rt.version));
        let key = (rt.tool.clone(), ser);
        let replace = latest_by_series
            .get(&key)
            .map(|cur| compare_semver(&rt.version, cur) == std::cmp::Ordering::Greater)
            .unwrap_or(true);
        if replace {
            latest_by_series.insert(key, rt.version.clone());
        }
    }

    let mut items: Vec<RuntimeVersionEntry> = manifest
        .runtimes
        .into_iter()
        .map(|rt| {
            let install_dir = runtime_install_dir(&rt.tool, &rt.version);
            let installed = install_dir.is_dir();
            let disk_bytes = if installed {
                dir_size_bytes(&install_dir)
            } else {
                0
            };
            let is_default = cfg
                .defaults
                .get(&rt.tool)
                .map(|d| d == &rt.version)
                .unwrap_or(false);
            let available_on_platform = rt.targets.contains_key(platform);
            let ser = rt
                .series
                .unwrap_or_else(|| series_of(&rt.tool, &rt.version));

            RuntimeVersionEntry {
                tool: rt.tool,
                series: ser,
                version: rt.version,
                label: rt.label,
                channel: rt.channel,
                size_hint_mb: rt.size_hint_mb,
                installed,
                is_default,
                is_external: false,
                source: if installed {
                    Some("Workbench".to_string())
                } else {
                    None
                },
                disk_bytes,
                available_on_platform,
                install_path: if installed {
                    Some(install_dir.to_string_lossy().to_string())
                } else {
                    None
                },
                update_available: None,
            }
        })
        .collect();

    // Auto-detect already-installed external runtimes (Homebrew, ServBay, Herd, FVM, System)
    // and integrate them as first-class selectable runtimes marked as External.
    let detected = crate::shell::detect_runtime_tools();
    let mut new_external_paths: Vec<(String, String)> = Vec::new();
    for tool_info in detected.into_iter().filter(|t| t.installed) {
        let Some(bin_path) = tool_info.binary_path else {
            continue;
        };
        let semver = tool_info
            .version
            .as_deref()
            .and_then(extract_semver_token)
            .unwrap_or_else(|| "system".to_string());
        let ext_ver = format!("ext-{}", semver);
        let map_key = format!("{}:{}", tool_info.id, ext_ver);
        if cfg.external_paths.get(&map_key).map(|s| s.as_str()) != Some(bin_path.as_str()) {
            cfg.external_paths.insert(map_key.clone(), bin_path.clone());
            new_external_paths.push((map_key, bin_path.clone()));
        }
        let is_default = cfg
            .defaults
            .get(&tool_info.id)
            .map(|d| d == &ext_ver)
            .unwrap_or(false);
        let src_label = tool_info
            .source
            .clone()
            .unwrap_or_else(|| "System".to_string());

        items.insert(
            0,
            RuntimeVersionEntry {
                tool: tool_info.id.clone(),
                series: series_of(&tool_info.id, &semver),
                version: ext_ver,
                label: format!("{} {} ({})", tool_info.name, semver, src_label),
                channel: "external".to_string(),
                size_hint_mb: 0,
                installed: true,
                is_default,
                is_external: true,
                source: Some(src_label),
                disk_bytes: 0,
                available_on_platform: true,
                install_path: Some(bin_path),
                update_available: None,
            },
        );
    }
    if !new_external_paths.is_empty() {
        let _ = modify_config(|c| {
            let mut changed = false;
            for (k, v) in new_external_paths {
                if c.external_paths.get(&k).map(|s| s.as_str()) != Some(v.as_str()) {
                    c.external_paths.insert(k, v);
                    changed = true;
                }
            }
            Ok(((), changed))
        });
    }

    // Also include any manually-placed or older managed versions found on disk not in the manifest
    let runtimes_root = workbench_home().join("runtimes");
    for tool in ["php", "composer", "node", "pnpm", "flutter", "git"] {
        let tool_dir = runtimes_root.join(tool);
        if let Ok(entries) = fs::read_dir(&tool_dir) {
            for entry in entries.flatten() {
                if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    continue;
                }
                let ver = entry.file_name().to_string_lossy().to_string();
                if ver.starts_with('.') {
                    continue;
                }
                if items.iter().any(|i| i.tool == tool && i.version == ver) {
                    continue;
                }
                let path = entry.path();
                let is_default = cfg
                    .defaults
                    .get(tool)
                    .map(|d| d == &ver)
                    .unwrap_or(false);
                let ser = series_of(tool, &ver);
                let update_available = latest_by_series
                    .get(&(tool.to_string(), ser.clone()))
                    .filter(|latest| compare_semver(latest, &ver) == std::cmp::Ordering::Greater)
                    .cloned();
                items.push(RuntimeVersionEntry {
                    tool: tool.to_string(),
                    series: ser,
                    version: ver.clone(),
                    label: format!("{} {}", tool.to_uppercase(), ver),
                    channel: "installed".to_string(),
                    size_hint_mb: 0,
                    installed: true,
                    is_default,
                    is_external: false,
                    source: Some("Workbench".to_string()),
                    disk_bytes: dir_size_bytes(&path),
                    available_on_platform: true,
                    install_path: Some(path.to_string_lossy().to_string()),
                    update_available,
                });
            }
        }
    }

    Ok(items)
}

fn sanitize_archive_rel_path(path: &Path, strip_components: usize) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    let mut skipped = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                if skipped < strip_components {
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

fn extract_tar<R: std::io::Read>(
    reader: R,
    dest: &Path,
    strip_components: usize,
) -> Result<(), String> {
    let mut archive = Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|e| format!("Failed to read tar entries: {}", e))?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("Corrupt tar entry: {}", e))?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_character_special()
            || entry_type.is_block_special()
            || entry_type.is_fifo()
        {
            continue;
        }
        let raw_path = entry
            .path()
            .map_err(|e| format!("Invalid tar path: {}", e))?
            .into_owned();
        let Some(rel) = sanitize_archive_rel_path(&raw_path, strip_components) else {
            continue;
        };
        if entry_type.is_hard_link() {
            let link_name = entry
                .link_name()
                .map_err(|e| format!("Invalid tar link target: {}", e))?;
            let Some(target) = link_name else {
                continue;
            };
            let Some(target_rel) = sanitize_archive_rel_path(&target, strip_components) else {
                return Err(format!(
                    "Blocked unsafe tar hard link escaping archive root: {} -> {}",
                    rel.display(),
                    target.display()
                ));
            };
            if target_rel == rel {
                continue;
            }
            if has_symlink_ancestor(dest, &target_rel) {
                return Err(format!(
                    "Blocked tar hard link through symlinked source directory: {} -> {}",
                    rel.display(),
                    target.display()
                ));
            }
            if let Some(parent_rel) = rel.parent() {
                if has_symlink_ancestor(dest, parent_rel) {
                    return Err(format!(
                        "Blocked tar extraction through symlinked parent directory: {}",
                        rel.display()
                    ));
                }
            }
            let link_src = dest.join(&target_rel);
            let src_meta = fs::symlink_metadata(&link_src).map_err(|e| {
                format!(
                    "Failed resolving tar hard link source {} for {}: {}",
                    link_src.display(),
                    rel.display(),
                    e
                )
            })?;
            if src_meta.file_type().is_symlink() {
                return Err(format!(
                    "Blocked tar hard link targeting symlink: {} -> {}",
                    rel.display(),
                    target.display()
                ));
            }
            let canonical_dest = fs::canonicalize(dest)
                .map_err(|e| format!("Failed canonicalizing extract dir {}: {}", dest.display(), e))?;
            let canonical_src = fs::canonicalize(&link_src).map_err(|e| {
                format!(
                    "Failed canonicalizing tar hard link source {}: {}",
                    link_src.display(),
                    e
                )
            })?;
            if !canonical_src.starts_with(&canonical_dest) {
                return Err(format!(
                    "Blocked unsafe tar hard link escaping archive root: {} -> {}",
                    rel.display(),
                    target.display()
                ));
            }
            let out_path = dest.join(&rel);
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating dir {}: {}", parent.display(), e))?;
            }
            let _ = fs::remove_file(&out_path);
            if fs::hard_link(&link_src, &out_path).is_err() {
                fs::copy(&link_src, &out_path).map_err(|e| {
                    format!(
                        "Failed materializing tar hard link {} -> {}: {}",
                        out_path.display(),
                        link_src.display(),
                        e
                    )
                })?;
            }
            continue;
        }
        if entry_type.is_symlink() {
            let link_name = entry
                .link_name()
                .map_err(|e| format!("Invalid tar link target: {}", e))?;
            let Some(target) = link_name else {
                continue;
            };
            if !link_target_stays_within_dest(&target, &rel, false) {
                return Err(format!(
                    "Blocked unsafe tar link escaping archive root: {} -> {}",
                    rel.display(),
                    target.display()
                ));
            }
        }
        if let Some(parent_rel) = rel.parent() {
            if has_symlink_ancestor(dest, parent_rel) {
                return Err(format!(
                    "Blocked tar extraction through symlinked parent directory: {}",
                    rel.display()
                ));
            }
        }
        let out_path = dest.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed creating dir {}: {}", parent.display(), e))?;
        }
        entry
            .unpack(&out_path)
            .map_err(|e| format!("Failed extracting {}: {}", out_path.display(), e))?;
    }
    Ok(())
}

fn extract_zip(archive_path: &Path, dest: &Path, strip_components: usize) -> Result<(), String> {
    let file = File::open(archive_path)
        .map_err(|e| format!("Failed opening zip {}: {}", archive_path.display(), e))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| format!("Failed reading zip archive: {}", e))?;

    #[cfg(unix)]
    let mut deferred_symlinks: Vec<(PathBuf, PathBuf)> = Vec::new();

    for i in 0..zip.len() {
        let mut item = zip
            .by_index(i)
            .map_err(|e| format!("Failed reading zip entry {}: {}", i, e))?;
        let is_symlink = item
            .unix_mode()
            .is_some_and(|mode| (mode & 0o170000) == 0o120000);
        let Some(enclosed) = item.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let Some(rel) = sanitize_archive_rel_path(&enclosed, strip_components) else {
            continue;
        };
        if is_symlink {
            #[cfg(unix)]
            {
                use std::io::Read;
                let mut target_str = String::new();
                item.take(4096)
                    .read_to_string(&mut target_str)
                    .map_err(|e| {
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
                    return Err(format!("Invalid zip symlink target for {}", rel.display()));
                }
                deferred_symlinks.push((rel, PathBuf::from(target_str)));
            }
            continue;
        }
        if let Some(parent_rel) = rel.parent() {
            if has_symlink_ancestor(dest, parent_rel) {
                return Err(format!(
                    "Blocked zip extraction through symlinked parent directory: {}",
                    rel.display()
                ));
            }
        }
        let out_path = dest.join(&rel);

        if item.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("Failed creating dir {}: {}", out_path.display(), e))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating dir {}: {}", parent.display(), e))?;
            }
            let mut outfile = File::create(&out_path)
                .map_err(|e| format!("Failed creating {}: {}", out_path.display(), e))?;
            std::io::copy(&mut item, &mut outfile)
                .map_err(|e| format!("Failed writing {}: {}", out_path.display(), e))?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Some(mode) = item.unix_mode() {
                    let safe_mode = mode & 0o755;
                    let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(safe_mode));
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
            if has_symlink_ancestor(dest, parent_rel) {
                return Err(format!(
                    "Blocked zip symlink through symlinked parent directory: {}",
                    rel.display()
                ));
            }
        }
        let out_path = dest.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed creating dir {}: {}", parent.display(), e))?;
        }
        let _ = fs::remove_file(&out_path);
        std::os::unix::fs::symlink(&link_target, &out_path).map_err(|e| {
            format!(
                "Failed creating zip symlink {} -> {}: {}",
                out_path.display(),
                link_target.display(),
                e
            )
        })?;
    }

    Ok(())
}

#[cfg(unix)]
fn ensure_executable_bins(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for candidate in [
        dir.join("php"),
        dir.join("bin/php"),
        dir.join("bin/node"),
        dir.join("bin/npm"),
        dir.join("bin/npx"),
        dir.join("pnpm"),
        dir.join("bin/pnpm"),
        dir.join("bin/flutter"),
        dir.join("bin/dart"),
        dir.join("bin/git"),
    ] {
        if candidate.is_file() {
            let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o755));
        }
    }
}

static RUNTIME_INSTALLS_IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

struct RuntimeInFlightGuard {
    key: String,
    set: &'static Mutex<HashSet<String>>,
}

impl RuntimeInFlightGuard {
    fn try_acquire_in(set: &'static Mutex<HashSet<String>>, key: String) -> Option<Self> {
        let mut guard = set.lock().unwrap_or_else(|p| p.into_inner());
        if guard.insert(key.clone()) {
            Some(Self { key, set })
        } else {
            None
        }
    }

    fn try_acquire(key: String) -> Option<Self> {
        let set = RUNTIME_INSTALLS_IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()));
        Self::try_acquire_in(set, key)
    }
}

impl Drop for RuntimeInFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.set.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove(&self.key);
    }
}

struct RuntimeStagingGuard {
    path: PathBuf,
    active: bool,
}

impl RuntimeStagingGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for RuntimeStagingGuard {
    fn drop(&mut self) {
        if self.active && self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub async fn install_runtime(
    app: &AppHandle,
    tool: &str,
    version: &str,
) -> Result<RuntimeVersionEntry, String> {
    let manifest = load_manifest();
    let catalog_empty = manifest.runtimes.is_empty();
    let platform = current_platform_key();

    let entry = manifest
        .runtimes
        .into_iter()
        .find(|r| r.tool == tool && r.version == version)
        .ok_or_else(|| {
            if catalog_empty {
                "Remote runtime catalog not synced yet. Connect to the internet and click Refresh."
                    .to_string()
            } else {
                format!("Runtime {} {} not found in remote catalog", tool, version)
            }
        })?;

    let target = entry
        .targets
        .get(platform)
        .ok_or_else(|| format!("{} {} is not available for {}", tool, version, platform))?
        .clone();

    if !target.url.starts_with("https://") {
        return Err(format!("Refusing non-HTTPS download URL: {}", target.url));
    }

    let final_dir = safe_runtime_install_dir(tool, version)?;
    let _install_guard = RuntimeInFlightGuard::try_acquire(format!("{}:{}", tool, version))
        .ok_or_else(|| format!("{} {} is already being installed", tool, version))?;

    let staging_dir = workbench_home()
        .join("runtimes")
        .join(tool)
        .join(format!(".staging-{}", version));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    fs::create_dir_all(&staging_dir)
        .map_err(|e| format!("Failed creating staging dir: {}", e))?;
    let mut staging_cleanup = RuntimeStagingGuard::new(staging_dir.clone());

    let _ = app.emit(
        "runtime-progress",
        RuntimeProgressEvent {
            tool: tool.to_string(),
            version: version.to_string(),
            stage: "downloading".to_string(),
            percent: 0,
            downloaded_bytes: 0,
            total_bytes: 0,
        },
    );

    let client = reqwest::Client::builder()
        .user_agent("Workbench/0.1.0")
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;

    let extract_dir = staging_dir.join("extracted");
    fs::create_dir_all(&extract_dir)
        .map_err(|e| format!("Failed creating extract dir: {}", e))?;

    let mut downloaded: u64 = 0;
    let mut total_bytes: u64 = 0;

    if target.format == "homebrew-bottle" {
        let mut last_percent = 0u8;
        let res = crate::prebuilt::install_homebrew_bottle_tree(
            &client,
            &target.url,
            platform,
            &staging_dir,
            &extract_dir,
            &final_dir,
            |pct, dl, tot| {
                downloaded = dl;
                total_bytes = tot;
                if pct >= last_percent + 2 || pct >= 95 {
                    last_percent = pct;
                    let _ = app.emit(
                        "runtime-progress",
                        RuntimeProgressEvent {
                            tool: tool.to_string(),
                            version: version.to_string(),
                            stage: if pct >= 96 {
                                "extracting".to_string()
                            } else {
                                "downloading".to_string()
                            },
                            percent: pct,
                            downloaded_bytes: dl,
                            total_bytes: tot,
                        },
                    );
                }
            },
        )
        .await;

        if let Err(e) = res {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(e);
        }
    } else {
        // Resolve live PHP archive URLs dynamically so point-release lag or Windows archive moves never 404
        let resolved_url = if tool == "php" && target.url.contains("dl.static-php.dev") {
            match crate::prebuilt::resolve_static_php_url(&client, &target.url, version, platform)
                .await
            {
                Ok(u) => u,
                Err(e) => {
                    let _ = fs::remove_dir_all(&staging_dir);
                    return Err(e);
                }
            }
        } else if tool == "php" && target.url.contains("windows.php.net") {
            crate::prebuilt::resolve_windows_php_url(&client, &target.url).await
        } else {
            target.url.clone()
        };

        let resp = client
            .get(&resolved_url)
            .send()
            .await
            .map_err(|e| format!("Download failed for {}: {}", resolved_url, e))?;

        if !resp.status().is_success() {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(format!(
                "Download returned HTTP {} for {}",
                resp.status(),
                resolved_url
            ));
        }

        total_bytes = resp.content_length().unwrap_or(0);
        let archive_name = match target.filename.as_deref() {
            Some(f) => match validate_manifest_filename(f) {
                Ok(valid) => valid.to_string(),
                Err(e) => {
                    let _ = fs::remove_dir_all(&staging_dir);
                    return Err(e);
                }
            },
            None => format!("download.{}", target.format),
        };
        let archive_path = staging_dir.join(&archive_name);

        let mut file = File::create(&archive_path)
            .map_err(|e| format!("Failed creating temp file: {}", e))?;
        let mut stream = resp.bytes_stream();
        let mut hasher = Sha256::new();
        let mut last_percent: u8 = 0;

        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| format!("Stream read error: {}", e))?;
            hasher.update(&chunk);
            file.write_all(&chunk)
                .map_err(|e| format!("Disk write error: {}", e))?;
            downloaded += chunk.len() as u64;

            let pct = downloaded
                .saturating_mul(100)
                .checked_div(total_bytes)
                .map(|p| p.min(99) as u8)
                .unwrap_or(50);
            if pct >= last_percent + 2 || downloaded == total_bytes {
                last_percent = pct;
                let _ = app.emit(
                    "runtime-progress",
                    RuntimeProgressEvent {
                        tool: tool.to_string(),
                        version: version.to_string(),
                        stage: "downloading".to_string(),
                        percent: pct,
                        downloaded_bytes: downloaded,
                        total_bytes,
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
                let _ = fs::remove_dir_all(&staging_dir);
                return Err(format!(
                    "SHA-256 checksum mismatch for {} {} (expected {}, got {})",
                    tool, version, expected_sha, actual_sha
                ));
            }
        }

        let _ = app.emit(
            "runtime-progress",
            RuntimeProgressEvent {
                tool: tool.to_string(),
                version: version.to_string(),
                stage: "extracting".to_string(),
                percent: 99,
                downloaded_bytes: downloaded,
                total_bytes,
            },
        );

        let fmt = target.format.clone();
        let strip = target.strip_components;
        let archive_clone = archive_path.clone();
        let extract_clone = extract_dir.clone();
        let raw_filename = target.filename.clone();

        tokio::task::spawn_blocking(move || -> Result<(), String> {
            match fmt.as_str() {
                "tar.gz" => {
                    let f = File::open(&archive_clone)
                        .map_err(|e| format!("Failed opening archive: {}", e))?;
                    extract_tar(GzDecoder::new(f), &extract_clone, strip)
                }
                "tar.xz" => {
                    let f = File::open(&archive_clone)
                        .map_err(|e| format!("Failed opening archive: {}", e))?;
                    extract_tar(XzDecoder::new(f), &extract_clone, strip)
                }
                "zip" => extract_zip(&archive_clone, &extract_clone, strip),
                "raw" => {
                    let target_name = match raw_filename.as_deref() {
                        Some(f) => validate_manifest_filename(f)?,
                        None => "binary",
                    };
                    fs::copy(&archive_clone, extract_clone.join(target_name))
                        .map_err(|e| format!("Failed copying binary: {}", e))?;
                    Ok(())
                }
                other => Err(format!("Unsupported archive format: {}", other)),
            }
        })
        .await
        .map_err(|e| format!("Extraction task failed: {}", e))??;
    }

    #[cfg(unix)]
    ensure_executable_bins(&extract_dir);

    if let Some(parent) = final_dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating runtime dir: {}", e))?;
    }
    let backup_dir = workbench_home()
        .join("runtimes")
        .join(tool)
        .join(format!(".backup-{}", version));
    if backup_dir.exists() {
        let _ = fs::remove_dir_all(&backup_dir);
    }
    let had_existing = final_dir.exists();
    if had_existing {
        fs::rename(&final_dir, &backup_dir)
            .map_err(|e| format!("Failed backing up existing version: {}", e))?;
    }
    if let Err(e) = fs::rename(&extract_dir, &final_dir) {
        if had_existing {
            let _ = fs::rename(&backup_dir, &final_dir);
        }
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(format!("Failed finalizing runtime install: {}", e));
    }
    if had_existing {
        let _ = fs::remove_dir_all(&backup_dir);
    }
    staging_cleanup.disarm();
    let _ = fs::remove_dir_all(&staging_dir);

    if tool == "php" {
        #[cfg(target_os = "windows")]
        {
            let _ = php_ext::ensure_php_ca_bundle().await;
        }
        let dir_for_ini = final_dir.clone();
        let _ = tokio::task::spawn_blocking(move || php_ext::ensure_php_ini(&dir_for_ini)).await;
    }

    // If no default is set for this tool yet, set this newly installed version as default
    let is_default = modify_config(|cfg| {
        if !cfg.defaults.contains_key(tool) {
            cfg.defaults.insert(tool.to_string(), version.to_string());
            Ok((true, true))
        } else {
            let already = cfg.defaults.get(tool).map(|v| v == version).unwrap_or(false);
            Ok((already, false))
        }
    })?;

    let _ = sync_shims();

    // VS17 Windows PHP builds require Visual C++ 2015–2022 Redistributable (VCRUNTIME140.dll >= 14.44).
    // Automatically prompt to upgrade if missing or outdated so `php` / `composer` work immediately.
    #[cfg(target_os = "windows")]
    if tool == "php" {
        let vc = tokio::task::spawn_blocking(vcredist::get_vc_redist_status)
            .await
            .ok();
        if vc.map(|s| !s.compatible).unwrap_or(false) {
            let _ = vcredist::install_vc_redist().await;
        }
    }

    let _ = app.emit(
        "runtime-progress",
        RuntimeProgressEvent {
            tool: tool.to_string(),
            version: version.to_string(),
            stage: "done".to_string(),
            percent: 100,
            downloaded_bytes: downloaded,
            total_bytes,
        },
    );

    Ok(RuntimeVersionEntry {
        tool: tool.to_string(),
        series: entry
            .series
            .unwrap_or_else(|| series_of(tool, version)),
        version: version.to_string(),
        label: entry.label,
        channel: entry.channel,
        size_hint_mb: entry.size_hint_mb,
        installed: true,
        is_default,
        is_external: false,
        source: Some("Workbench".to_string()),
        disk_bytes: dir_size_bytes(&final_dir),
        available_on_platform: true,
        install_path: Some(final_dir.to_string_lossy().to_string()),
        update_available: None,
    })
}

pub fn uninstall_runtime(tool: &str, version: &str) -> Result<u64, String> {
    if version.starts_with("ext-") {
        return Err("External runtimes are managed outside Workbench and cannot be uninstalled here.".to_string());
    }
    let dir = safe_runtime_install_dir(tool, version)?;
    if !dir.is_dir() {
        return Ok(0);
    }
    let runtimes_root = workbench_home().join("runtimes");
    let canonical_root = fs::canonicalize(&runtimes_root)
        .map_err(|e| format!("Failed canonicalizing runtimes dir: {}", e))?;
    let canonical_dir = fs::canonicalize(&dir)
        .map_err(|e| format!("Failed canonicalizing runtime dir: {}", e))?;
    if !canonical_dir.starts_with(&canonical_root) || canonical_dir == canonical_root {
        return Err("Refusing to remove directory outside Workbench runtimes.".to_string());
    }
    let bytes = dir_size_bytes(&canonical_dir);
    fs::remove_dir_all(&canonical_dir)
        .map_err(|e| format!("Failed removing {} {}: {}", tool, version, e))?;

    modify_config(|cfg| {
        if cfg.defaults.get(tool).map(|d| d == version).unwrap_or(false) {
            cfg.defaults.remove(tool);
            // Promote another installed version if available
            let tool_dir = workbench_home().join("runtimes").join(tool);
            if let Ok(entries) = fs::read_dir(&tool_dir) {
                if let Some(next_ver) = entries
                    .flatten()
                    .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .find(|v| !v.starts_with('.'))
                {
                    cfg.defaults.insert(tool.to_string(), next_ver);
                }
            }
            return Ok(((), true));
        }
        Ok(((), false))
    })?;

    let _ = sync_shims();
    Ok(bytes)
}

pub fn set_default_runtime(tool: &str, version: &str) -> Result<(), String> {
    validate_runtime_tool(tool)?;
    validate_runtime_version(version)?;
    if !version.starts_with("ext-") {
        let dir = safe_runtime_install_dir(tool, version)?;
        if !dir.is_dir() {
            return Err(format!("{} {} is not installed", tool, version));
        }
    }
    modify_config(|cfg| {
        if version.starts_with("ext-") {
            let key = format!("{}:{}", tool, version);
            if !cfg.external_paths.contains_key(&key) {
                return Err(format!("External runtime {} {} was not found", tool, version));
            }
        }
        cfg.defaults.insert(tool.to_string(), version.to_string());
        Ok(((), true))
    })?;
    let _ = sync_shims();
    Ok(())
}

fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

fn next_shim_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SHIM_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    SHIM_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn temp_sibling_path(dst: &Path, prefix: &str) -> PathBuf {
    let name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("shim");
    let seq = next_shim_seq();
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{}-{}-{}-{}", prefix, name, std::process::id(), seq))
}

pub fn atomic_replace_file(tmp: &Path, dst: &Path) -> Result<(), String> {
    #[cfg(not(target_os = "windows"))]
    {
        if let Err(e) = fs::rename(tmp, dst) {
            let _ = fs::remove_file(tmp);
            return Err(format!("Failed replacing {}: {}", dst.display(), e));
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let first_err = match fs::rename(tmp, dst) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        if fs::symlink_metadata(dst).is_ok() {
            let old = temp_sibling_path(dst, "old");
            if let Err(e) = fs::rename(dst, &old) {
                let _ = fs::remove_file(tmp);
                return Err(format!(
                    "Failed staging replacement for {}: {}",
                    dst.display(),
                    e
                ));
            }
            if let Err(e) = fs::rename(tmp, dst) {
                let _ = fs::rename(&old, dst);
                let _ = fs::remove_file(tmp);
                return Err(format!("Failed replacing {}: {}", dst.display(), e));
            }
            let _ = fs::remove_file(&old);
            return Ok(());
        }
        let _ = fs::remove_file(tmp);
        Err(format!("Failed replacing {}: {}", dst.display(), first_err))
    }
}

fn copy_if_changed(src: &Path, dst: &Path) -> Result<(), String> {
    if let (Ok(src_bytes), Ok(dst_bytes)) = (fs::read(src), fs::read(dst)) {
        if src_bytes == dst_bytes {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(dst) {
                    if (meta.permissions().mode() & 0o111) == 0 {
                        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(0o755));
                    }
                }
            }
            return Ok(());
        }
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating dir {}: {}", parent.display(), e))?;
    }
    let tmp = temp_sibling_path(dst, "tmp");
    fs::copy(src, &tmp).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed copying {} to {}: {}", src.display(), dst.display(), e)
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    atomic_replace_file(&tmp, dst)
}

#[cfg_attr(target_os = "windows", allow(unused_variables))]
fn atomic_write_script(dst: &Path, content: &str, executable: bool) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating dir {}: {}", parent.display(), e))?;
    }
    let tmp = temp_sibling_path(dst, "tmp");
    fs::write(&tmp, content).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed writing {}: {}", dst.display(), e)
    })?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    atomic_replace_file(&tmp, dst)
}

fn cleanup_stale_shim_temps(sdir: &Path) {
    let Ok(entries) = fs::read_dir(sdir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".tmp-") || name.starts_with(".old-") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn locate_companion_binary(bin_name: &str) -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join(bin_name);
            if is_non_empty_file(&beside) {
                return Some(beside);
            }
            // In dev mode, current_exe is in target/debug/workbench -> target/debug/<bin_name>
            if let Some(parent) = dir.parent() {
                let candidate = parent.join(bin_name);
                if is_non_empty_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn locate_shim_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(target_os = "windows") {
        "workbench-shim.exe"
    } else {
        "workbench-shim"
    };
    locate_companion_binary(bin_name)
}

fn sync_mcp_binary(sdir: &Path) {
    let bin_name = if cfg!(target_os = "windows") {
        "workbench-mcp.exe"
    } else {
        "workbench-mcp"
    };
    if let Some(mcp_bin) = locate_companion_binary(bin_name) {
        let _ = copy_if_changed(&mcp_bin, &sdir.join(bin_name));
    }
}

pub fn sync_shims() -> Result<ShimSyncReport, String> {
    php_ext::ensure_all_managed_php_inis();

    let sdir = shims_dir();
    fs::create_dir_all(&sdir).map_err(|e| format!("Failed creating shims dir: {}", e))?;
    cleanup_stale_shim_temps(&sdir);
    sync_mcp_binary(&sdir);

    let shim_names = [
        "php", "composer", "node", "npm", "npx", "corepack", "pnpm", "pnpx", "flutter", "dart",
        "git",
    ];
    let mut created = Vec::new();

    if let Some(shim_bin) = locate_shim_binary() {
        let master = sdir.join(if cfg!(target_os = "windows") {
            "workbench-shim.exe"
        } else {
            "workbench-shim"
        });
        copy_if_changed(&shim_bin, &master)?;

        for name in shim_names {
            #[cfg(target_os = "windows")]
            {
                let target = sdir.join(format!("{}.exe", name));
                let _ = copy_if_changed(&master, &target);
                // Clean up legacy .cmd fallback wrappers so CreateProcess/Claude/shells resolve the native .exe shim
                let legacy_cmd = sdir.join(format!("{}.cmd", name));
                if legacy_cmd.is_file() {
                    let _ = fs::remove_file(&legacy_cmd);
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let target = sdir.join(name);
                if fs::read_link(&target).ok().as_deref() != Some(master.as_path()) {
                    let tmp_link = temp_sibling_path(&target, "tmp-link");
                    let _ = fs::remove_file(&tmp_link);
                    std::os::unix::fs::symlink(&master, &tmp_link)
                        .map_err(|e| format!("Failed creating shim symlink {}: {}", name, e))?;
                    if let Err(e) = fs::rename(&tmp_link, &target) {
                        let _ = fs::remove_file(&tmp_link);
                        return Err(format!("Failed updating shim symlink {}: {}", name, e));
                    }
                }
            }
            created.push(name.to_string());
        }

        return Ok(ShimSyncReport {
            shims_dir: sdir.to_string_lossy().to_string(),
            mode: "native-rust-shim".to_string(),
            shims_created: created,
        });
    }

    // Lightweight fallback wrapper scripts if native shim binary isn't built alongside yet
    let cfg = load_config()?;
    let wb_home = workbench_home();

    for name in shim_names {
        let tool = match name {
            "php" => "php",
            "composer" => "composer",
            "node" | "npm" | "npx" | "corepack" => "node",
            "pnpm" | "pnpx" => "pnpm",
            "flutter" | "dart" => "flutter",
            "git" => "git",
            _ => continue,
        };
        let Some(ver) = cfg.defaults.get(tool) else {
            continue;
        };
        if validate_runtime_version(ver).is_err() {
            continue;
        }
        let external_bin: Option<PathBuf> = if ver.starts_with("ext-") {
            let key = format!("{}:{}", tool, ver);
            let Some(primary_str) = cfg.external_paths.get(&key) else {
                continue;
            };
            let primary = PathBuf::from(primary_str);
            if !primary.is_file() {
                continue;
            }
            if name == tool || (tool == "composer" && name == "composer") {
                Some(primary)
            } else if let Some(parent) = primary.parent() {
                #[cfg(target_os = "windows")]
                let sib = ["exe", "cmd", "bat"]
                    .into_iter()
                    .map(|ext| parent.join(format!("{}.{}", name, ext)))
                    .find(|p| p.is_file());
                #[cfg(not(target_os = "windows"))]
                let sib = {
                    let cand = parent.join(name);
                    if cand.is_file() { Some(cand) } else { None }
                };
                sib.or(Some(primary))
            } else {
                Some(primary)
            }
        } else {
            None
        };
        let base = wb_home.join("runtimes").join(tool).join(ver);
        #[cfg(not(target_os = "windows"))]
        {
            let sq = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"));
            let is_pnpm_dlx = |bin: &Path| {
                name == "pnpx"
                    && bin
                        .file_stem()
                        .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case("pnpm"))
            };
            let script = if let Some(ext_bin) = external_bin {
                if is_pnpm_dlx(&ext_bin) {
                    format!("#!/usr/bin/env sh\nexec {} dlx \"$@\"\n", sq(&ext_bin))
                } else {
                    format!("#!/usr/bin/env sh\nexec {} \"$@\"\n", sq(&ext_bin))
                }
            } else if name == "composer" {
                let phar = base.join("composer.phar");
                format!(
                    "#!/usr/bin/env sh\nexec {} {} \"$@\"\n",
                    sq(&sdir.join("php")),
                    sq(&phar)
                )
            } else {
                let bin = if matches!(name, "pnpm" | "pnpx") {
                    if base.join("pnpm").is_file() {
                        base.join("pnpm")
                    } else if base.join("bin/pnpm").is_file() {
                        base.join("bin/pnpm")
                    } else {
                        base.join("pnpm")
                    }
                } else if base.join("bin").join(name).is_file() {
                    base.join("bin").join(name)
                } else {
                    base.join(name)
                };
                if name == "php" {
                    format!(
                        "#!/usr/bin/env sh\nexport PHPRC={}\nexec {} \"$@\"\n",
                        sq(&base),
                        sq(&bin)
                    )
                } else if name == "git" {
                    let mut env_prefix = String::new();
                    let exec_path = base.join("libexec/git-core");
                    if exec_path.is_dir() {
                        env_prefix.push_str(&format!(
                            "export GIT_EXEC_PATH=\"${{GIT_EXEC_PATH:-{}}}\"\n",
                            exec_path.to_string_lossy().replace('"', "\\\"")
                        ));
                    }
                    let template_dir = base.join("share/git-core/templates");
                    if template_dir.is_dir() {
                        env_prefix.push_str(&format!(
                            "export GIT_TEMPLATE_DIR=\"${{GIT_TEMPLATE_DIR:-{}}}\"\n",
                            template_dir.to_string_lossy().replace('"', "\\\"")
                        ));
                    }
                    format!("#!/usr/bin/env sh\n{}exec {} \"$@\"\n", env_prefix, sq(&bin))
                } else if is_pnpm_dlx(&bin) {
                    format!("#!/usr/bin/env sh\nexec {} dlx \"$@\"\n", sq(&bin))
                } else {
                    format!("#!/usr/bin/env sh\nexec {} \"$@\"\n", sq(&bin))
                }
            };
            let target = sdir.join(name);
            atomic_write_script(&target, &script, true)?;
            created.push(name.to_string());
        }
        #[cfg(target_os = "windows")]
        {
            let is_pnpm_dlx = |bin: &Path| {
                name == "pnpx"
                    && bin
                        .file_stem()
                        .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case("pnpm"))
            };
            let script = if let Some(ext_bin) = external_bin {
                if is_pnpm_dlx(&ext_bin) {
                    format!("@echo off\r\ncall \"{}\" dlx %*\r\n", ext_bin.display())
                } else {
                    format!("@echo off\r\ncall \"{}\" %*\r\n", ext_bin.display())
                }
            } else if name == "composer" {
                let phar = base.join("composer.phar");
                format!("@echo off\r\ncall \"{}\\php.cmd\" \"{}\" %*\r\n", sdir.display(), phar.display())
            } else {
                let candidates = match name {
                    "npm" | "npx" | "corepack" => vec![
                        base.join(format!("{}.cmd", name)),
                        base.join("bin").join(format!("{}.cmd", name)),
                    ],
                    "pnpm" | "pnpx" => vec![
                        base.join("pnpm.exe"),
                        base.join("bin").join("pnpm.exe"),
                        base.join("pnpm.cmd"),
                        base.join("bin").join("pnpm.cmd"),
                    ],
                    "flutter" | "dart" => vec![
                        base.join("bin").join(format!("{}.bat", name)),
                        base.join("flutter/bin").join(format!("{}.bat", name)),
                    ],
                    "git" => vec![
                        base.join("cmd/git.exe"),
                        base.join("mingw64/bin/git.exe"),
                        base.join("bin/git.exe"),
                        base.join("git.exe"),
                    ],
                    _ => vec![
                        base.join(format!("{}.exe", name)),
                        base.join("bin").join(format!("{}.exe", name)),
                    ],
                };
                let fallback_stem = if name == "pnpx" { "pnpm" } else { name };
                let bin = candidates
                    .into_iter()
                    .find(|p| p.is_file())
                    .unwrap_or_else(|| base.join(format!("{}.exe", fallback_stem)));
                if name == "php" {
                    format!(
                        "@echo off\r\nsetlocal\r\nset \"PHPRC={}\"\r\nset \"PATH={};%PATH%\"\r\ncall \"{}\" %*\r\n",
                        base.display(),
                        base.display(),
                        bin.display()
                    )
                } else if name == "git" {
                    let mut extra_dirs = Vec::new();
                    for sub in ["cmd", "mingw64\\bin", "usr\\bin", "bin"] {
                        let d = base.join(sub);
                        if d.is_dir() {
                            extra_dirs.push(d.display().to_string());
                        }
                    }
                    if extra_dirs.is_empty() {
                        format!("@echo off\r\ncall \"{}\" %*\r\n", bin.display())
                    } else {
                        format!(
                            "@echo off\r\nsetlocal\r\nset \"PATH={};%PATH%\"\r\ncall \"{}\" %*\r\n",
                            extra_dirs.join(";"),
                            bin.display()
                        )
                    }
                } else if is_pnpm_dlx(&bin) {
                    format!("@echo off\r\ncall \"{}\" dlx %*\r\n", bin.display())
                } else {
                    format!("@echo off\r\ncall \"{}\" %*\r\n", bin.display())
                }
            };
            let target = sdir.join(format!("{}.cmd", name));
            atomic_write_script(&target, &script, false)?;
            created.push(name.to_string());
        }
    }

    Ok(ShimSyncReport {
        shims_dir: sdir.to_string_lossy().to_string(),
        mode: "wrapper-script".to_string(),
        shims_created: created,
    })
}

// --- Rustup Delegation ---

static RUSTUP_INSTALL_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

pub fn find_rustup_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(target_os = "windows") {
        "rustup.exe"
    } else {
        "rustup"
    };
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(cargo_home).join("bin").join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    crate::shell::find_binary_anywhere(&["rustup"]).map(PathBuf::from)
}

fn rustup_command() -> Result<Command, String> {
    let bin = find_rustup_binary()
        .ok_or_else(|| "rustup was not found on your system.".to_string())?;
    let mut cmd = Command::new(&bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    if let Some(bin_dir) = bin.parent() {
        let sep = if cfg!(target_os = "windows") { ";" } else { ":" };
        let existing = std::env::var("PATH").unwrap_or_default();
        let next = if existing.is_empty() {
            bin_dir.display().to_string()
        } else {
            format!("{}{}{}", bin_dir.display(), sep, existing)
        };
        cmd.env("PATH", next);
    }
    Ok(cmd)
}

fn rustup_init_target() -> Result<(&'static str, &'static str), String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        return Ok(("aarch64-apple-darwin", "rustup-init"));
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        return Ok(("x86_64-apple-darwin", "rustup-init"));
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        return Ok(("x86_64-unknown-linux-gnu", "rustup-init"));
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        return Ok(("aarch64-unknown-linux-gnu", "rustup-init"));
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        return Ok(("x86_64-pc-windows-msvc", "rustup-init.exe"));
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        return Ok(("aarch64-pc-windows-msvc", "rustup-init.exe"));
    }
    #[allow(unreachable_code)]
    Err("Unsupported platform for automatic rustup installation.".to_string())
}

fn parse_sha256_file(raw: &str) -> Option<String> {
    let token = raw.split_whitespace().next()?.to_ascii_lowercase();
    if token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(token)
    } else {
        None
    }
}

pub fn get_rustup_status() -> RustupStatus {
    let Ok(mut cmd) = rustup_command() else {
        return RustupStatus {
            available: false,
            toolchains: vec![],
        };
    };
    let output = cmd.args(["toolchain", "list"]).output();

    let Ok(out) = output else {
        return RustupStatus {
            available: false,
            toolchains: vec![],
        };
    };

    if !out.status.success() {
        return RustupStatus {
            available: false,
            toolchains: vec![],
        };
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let toolchains = stdout
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with("no installed"))
        .map(|line| {
            let is_default = line.contains("(default)") || line.contains("(active, default)");
            let name = line.split_whitespace().next().unwrap_or(line).to_string();
            RustupToolchain { name, is_default }
        })
        .collect();

    RustupStatus {
        available: true,
        toolchains,
    }
}

pub fn run_rustup_action(args: &[&str]) -> Result<String, String> {
    let mut cmd = rustup_command()?;
    let out = cmd
        .args(args)
        .output()
        .map_err(|e| format!("Failed executing rustup: {}", e))?;

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(combined.trim().to_string())
    } else {
        Err(format!("rustup failed: {}", combined.trim()))
    }
}

pub async fn install_rustup(
    app: &AppHandle,
    default_toolchain: Option<&str>,
) -> Result<RustupStatus, String> {
    let _lock = RUSTUP_INSTALL_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .try_lock()
        .map_err(|_| "Rust (rustup) installation is already in progress.".to_string())?;

    if find_rustup_binary().is_some() {
        return tokio::task::spawn_blocking(get_rustup_status)
            .await
            .map_err(|e| format!("Failed checking rustup status: {}", e));
    }

    let (triple, filename) = rustup_init_target()?;
    let toolchain = default_toolchain
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("stable")
        .to_string();
    let emit = |stage: &str, percent: u8, downloaded_bytes: u64, total_bytes: u64| {
        let _ = app.emit(
            "runtime-progress",
            RuntimeProgressEvent {
                tool: "rust".to_string(),
                version: "rustup".to_string(),
                stage: stage.to_string(),
                percent,
                downloaded_bytes,
                total_bytes,
            },
        );
    };

    let staging_dir = workbench_home()
        .join("cache")
        .join(format!("rustup-init-{}", std::process::id()));
    let _staging_guard = RuntimeStagingGuard::new(staging_dir.clone());

    let res: Result<RustupStatus, String> = async {
        emit("downloading", 0, 0, 0);
        fs::create_dir_all(&staging_dir)
            .map_err(|e| format!("Failed creating rustup staging dir: {}", e))?;

        let client = reqwest::Client::builder()
            .user_agent("Workbench/0.1.0")
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| format!("HTTP client error: {}", e))?;

        let base_url = format!("https://static.rust-lang.org/rustup/dist/{}/{}", triple, filename);
        let sha_url = format!("{}.sha256", base_url);
        let sha_resp = client
            .get(&sha_url)
            .send()
            .await
            .map_err(|e| format!("Failed downloading rustup checksum: {}", e))?;
        if !sha_resp.status().is_success() {
            return Err(format!(
                "Failed downloading rustup checksum (HTTP {}).",
                sha_resp.status()
            ));
        }
        let sha_text = sha_resp
            .text()
            .await
            .map_err(|e| format!("Failed reading rustup checksum: {}", e))?;
        let expected_sha = parse_sha256_file(&sha_text)
            .ok_or_else(|| "Invalid SHA-256 checksum received for rustup-init.".to_string())?;

        let resp = client
            .get(&base_url)
            .send()
            .await
            .map_err(|e| format!("Failed downloading rustup-init: {}", e))?;
        if !resp.status().is_success() {
            return Err(format!(
                "Failed downloading rustup-init (HTTP {}).",
                resp.status()
            ));
        }
        let total_bytes = resp.content_length().unwrap_or(0);
        let installer_path = staging_dir.join(filename);
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut last_percent = 0u8;
        {
            let mut file = File::create(&installer_path)
                .map_err(|e| format!("Failed creating {}: {}", installer_path.display(), e))?;
            let mut stream = resp.bytes_stream();
            while let Some(chunk_res) = stream.next().await {
                let chunk =
                    chunk_res.map_err(|e| format!("Download interrupted for rustup-init: {}", e))?;
                file.write_all(&chunk)
                    .map_err(|e| format!("Failed writing rustup-init: {}", e))?;
                hasher.update(&chunk);
                downloaded += chunk.len() as u64;
                if total_bytes > 0 {
                    let pct = ((downloaded as f64 / total_bytes as f64) * 80.0).round() as u8;
                    let pct = pct.min(80);
                    if pct >= last_percent + 2 || pct >= 80 {
                        last_percent = pct;
                        emit("downloading", pct, downloaded, total_bytes);
                    }
                }
            }
            file.flush()
                .map_err(|e| format!("Failed flushing rustup-init: {}", e))?;
        }

        emit("verifying", 82, downloaded, total_bytes);
        let actual_sha: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();
        if actual_sha != expected_sha {
            return Err(format!(
                "SHA-256 verification failed for rustup-init (expected {}, got {}).",
                expected_sha, actual_sha
            ));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&installer_path, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("Failed marking rustup-init executable: {}", e))?;
        }

        emit("installing", 85, downloaded, total_bytes);
        let installer_clone = installer_path.clone();
        let tc_clone = toolchain.clone();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = Command::new(&installer_clone);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            cmd.args(["-y", "--default-toolchain", &tc_clone])
                .stdin(Stdio::null())
                .output()
        })
        .await
        .map_err(|e| format!("rustup-init task failed: {}", e))?
        .map_err(|e| format!("Failed executing rustup-init: {}", e))?;

        if !out.status.success() {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return Err(format!("rustup-init failed: {}", combined.trim()));
        }

        let status = tokio::task::spawn_blocking(get_rustup_status)
            .await
            .map_err(|e| format!("Failed checking rustup status: {}", e))?;
        if !status.available {
            return Err(
                "rustup-init finished, but the rustup binary was not found in ~/.cargo/bin or CARGO_HOME."
                    .to_string(),
            );
        }
        Ok(status)
    }
    .await;

    emit("done", 100, 0, 0);
    drop(_staging_guard);
    res
}

// --- Per-Project .workbench.toml Pinning ---

pub fn get_project_pins(project_path: &str) -> Result<HashMap<String, String>, String> {
    let file = Path::new(project_path).join(".workbench.toml");
    if !file.is_file() {
        return Ok(HashMap::new());
    }
    let raw = fs::read_to_string(&file)
        .map_err(|e| format!("Failed reading {}: {}", file.display(), e))?;
    let parsed: ProjectWorkbenchFile = toml::from_str(&raw)
        .map_err(|e| format!("Failed parsing {}: {}", file.display(), e))?;
    Ok(parsed.runtimes)
}

pub fn set_project_pin(
    project_path: &str,
    tool: &str,
    version: Option<&str>,
) -> Result<HashMap<String, String>, String> {
    let dir = Path::new(project_path);
    if !dir.is_dir() {
        return Err(format!("Project directory does not exist: {}", project_path));
    }
    let file = dir.join(".workbench.toml");
    let mut parsed = if file.is_file() {
        let raw = fs::read_to_string(&file).unwrap_or_default();
        toml::from_str::<ProjectWorkbenchFile>(&raw).unwrap_or_default()
    } else {
        ProjectWorkbenchFile::default()
    };

    match version.map(|v| v.trim()).filter(|v| !v.is_empty()) {
        Some(v) => {
            parsed.runtimes.insert(tool.to_string(), v.to_string());
        }
        None => {
            parsed.runtimes.remove(tool);
        }
    }

    if parsed.runtimes.is_empty() {
        if file.is_file() {
            let _ = fs::remove_file(&file);
        }
    } else {
        let content = toml::to_string_pretty(&parsed)
            .map_err(|e| format!("Failed serializing .workbench.toml: {}", e))?;
        fs::write(&file, content)
            .map_err(|e| format!("Failed writing {}: {}", file.display(), e))?;
    }

    Ok(parsed.runtimes)
}

fn validate_manifest_filename(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\', '\0']) {
        return Err(format!("Invalid target filename '{}'", raw));
    }
    let mut comps = Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed),
        _ => Err(format!("Invalid target filename '{}'", raw)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn manifest_cache_defaults_cleanly_when_absent() {
        let tmp = tempdir().unwrap();
        let manifest = crate::manifests::load_cached_runtimes_manifest_from_dir(tmp.path());
        assert!(manifest.runtimes.is_empty());
        assert!(manifest.schema_version <= crate::manifests::MAX_SUPPORTED_SCHEMA_VERSION);
    }

    #[test]
    fn blocks_path_traversal_in_archives() {
        assert!(sanitize_archive_rel_path(Path::new("../etc/passwd"), 0).is_none());
        assert!(sanitize_archive_rel_path(Path::new("/abs/path"), 0).is_none());
        assert_eq!(
            sanitize_archive_rel_path(Path::new("node-v22.14.0/bin/node"), 1),
            Some(PathBuf::from("bin/node"))
        );
    }

    #[test]
    fn project_pins_roundtrip_and_cleanup() {
        let tmp = tempdir().unwrap();
        let proj = tmp.path().to_string_lossy().to_string();

        let pins = set_project_pin(&proj, "php", Some("8.4.4")).unwrap();
        assert_eq!(pins.get("php").map(|s| s.as_str()), Some("8.4.4"));
        assert!(tmp.path().join(".workbench.toml").is_file());

        let loaded = get_project_pins(&proj).unwrap();
        assert_eq!(loaded.get("php").map(|s| s.as_str()), Some("8.4.4"));

        // Clearing last pin removes .workbench.toml cleanly
        let empty = set_project_pin(&proj, "php", None).unwrap();
        assert!(empty.is_empty());
        assert!(!tmp.path().join(".workbench.toml").exists());
    }

    #[test]
    fn validates_runtime_tool_and_version() {
        assert!(validate_runtime_tool("php").is_ok());
        assert!(validate_runtime_tool("node").is_ok());
        assert!(validate_runtime_tool("pnpm").is_ok());
        assert!(validate_runtime_tool("git").is_ok());
        assert!(validate_runtime_tool("ruby").is_err());

        assert!(validate_runtime_version("8.4.23").is_ok());
        assert!(validate_runtime_version("ext-8.4.23").is_ok());
        assert!(validate_runtime_version("../etc").is_err());
        assert!(validate_runtime_version(".hidden").is_err());
        assert!(validate_runtime_version("8.4/bin").is_err());
        assert!(validate_runtime_version("").is_err());
    }

    #[test]
    fn validates_manifest_target_filenames() {
        assert_eq!(validate_manifest_filename("composer.phar").unwrap(), "composer.phar");
        assert!(validate_manifest_filename("../evil").is_err());
        assert!(validate_manifest_filename("/etc/passwd").is_err());
        assert!(validate_manifest_filename(r"C:\evil.exe").is_err());
        assert!(validate_manifest_filename("sub/bin").is_err());
        assert!(validate_manifest_filename("").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn extract_zip_restores_in_bounds_symlinks_and_blocks_escapes() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let tmp = tempdir().unwrap();
        let good_zip = tmp.path().join("flutter.zip");
        let dest = tmp.path().join("out");
        fs::create_dir_all(&dest).unwrap();

        {
            let file = File::create(&good_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            // Symlink entry listed BEFORE its target regular file to exercise two-pass safety
            writer
                .add_symlink(
                    "flutter/bin/cache/artifacts/engine/Current",
                    "Versions/A",
                    SimpleFileOptions::default(),
                )
                .unwrap();

            let file_opts = SimpleFileOptions::default().unix_permissions(0o755);
            writer
                .start_file("flutter/bin/cache/artifacts/engine/Versions/A", file_opts)
                .unwrap();
            writer.write_all(b"binary-data").unwrap();
            writer.finish().unwrap();
        }

        extract_zip(&good_zip, &dest, 1).unwrap();
        let link_path = dest.join("bin/cache/artifacts/engine/Current");
        assert!(fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link_path).unwrap(), Path::new("Versions/A"));
        assert_eq!(fs::read(&link_path).unwrap(), b"binary-data");

        // Escaping symlink must be rejected
        let evil_zip = tmp.path().join("evil-sym.zip");
        let evil_dest = tmp.path().join("evil-out");
        fs::create_dir_all(&evil_dest).unwrap();
        {
            let file = File::create(&evil_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .add_symlink(
                    "pkg/bin/escape",
                    "../../../../etc/passwd",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            writer.finish().unwrap();
        }
        let err = extract_zip(&evil_zip, &evil_dest, 1).unwrap_err();
        assert!(err.contains("Blocked unsafe zip symlink"));
    }

    #[test]
    fn copy_if_changed_atomically_updates_files() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src-shim");
        let dst = tmp.path().join("shims/php");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();

        fs::write(&src, b"v1").unwrap();
        copy_if_changed(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"v1");

        // Second identical copy is a clean no-op
        copy_if_changed(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"v1");

        // Changed content atomically updates destination with zero leftover temp files
        fs::write(&src, b"v2-updated").unwrap();
        copy_if_changed(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"v2-updated");

        let leftovers: Vec<_> = fs::read_dir(dst.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".tmp-") || n.starts_with(".old-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn runtime_in_flight_guard_blocks_duplicate_and_cleans_up() {
        static TEST_SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
        let set = TEST_SET.get_or_init(|| Mutex::new(HashSet::new()));
        let g1 = RuntimeInFlightGuard::try_acquire_in(set, "php:8.4.23".to_string());
        assert!(g1.is_some());
        assert!(RuntimeInFlightGuard::try_acquire_in(set, "php:8.4.23".to_string()).is_none());
        assert!(RuntimeInFlightGuard::try_acquire_in(set, "node:24.0.0".to_string()).is_some());
        drop(g1);
        assert!(RuntimeInFlightGuard::try_acquire_in(set, "php:8.4.23".to_string()).is_some());

        let tmp = tempdir().unwrap();
        let staging = tmp.path().join(".staging-test");
        fs::create_dir_all(&staging).unwrap();
        {
            let _guard = RuntimeStagingGuard::new(staging.clone());
        }
        assert!(!staging.exists());
    }

    #[test]
    fn parses_rustup_sha256_and_resolves_target() {
        let unix_fmt = "217d1f3386b158fa54c14e234bf59b060abfb955d511e2603e94ace0467796f8 *./rustup-init\n";
        assert_eq!(
            parse_sha256_file(unix_fmt).as_deref(),
            Some("217d1f3386b158fa54c14e234bf59b060abfb955d511e2603e94ace0467796f8")
        );
        let win_fmt = "0DC87B5146CAE6CC2F7DD73BA0C44D5937CDBB50B3937D6A5BB3B9A8F303876B\n";
        assert_eq!(
            parse_sha256_file(win_fmt).as_deref(),
            Some("0dc87b5146cae6cc2f7dd73ba0c44d5937cdbb50b3937d6a5bb3b9a8f303876b")
        );
        assert!(parse_sha256_file("not-a-hash").is_none());
        assert!(parse_sha256_file("").is_none());
        assert!(parse_sha256_file(&"z".repeat(64)).is_none());

        let (triple, filename) = rustup_init_target().unwrap();
        assert!(!triple.is_empty());
        if cfg!(target_os = "windows") {
            assert_eq!(filename, "rustup-init.exe");
        } else {
            assert_eq!(filename, "rustup-init");
        }
    }

    #[test]
    fn extract_tar_resolves_hard_links_inside_dest_and_blocks_escapes() {
        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("extracted");
        fs::create_dir_all(&dest).unwrap();

        // Build a tar archive with a stripped top-level folder and an in-archive hard link
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let payload = b"MIT License";
            let mut file_hdr = tar::Header::new_gnu();
            file_hdr.set_size(payload.len() as u64);
            file_hdr.set_mode(0o644);
            file_hdr.set_cksum();
            builder
                .append_data(&mut file_hdr, "pkg/dist/a/LICENSE", &payload[..])
                .unwrap();

            let mut link_hdr = tar::Header::new_gnu();
            link_hdr.set_entry_type(tar::EntryType::Link);
            link_hdr.set_size(0);
            link_hdr.set_mode(0o644);
            builder
                .append_link(&mut link_hdr, "pkg/dist/b/LICENSE", "pkg/dist/a/LICENSE")
                .unwrap();
            builder.finish().unwrap();
        }
        extract_tar(&tar_bytes[..], &dest, 1).unwrap();
        assert_eq!(fs::read(dest.join("dist/a/LICENSE")).unwrap(), b"MIT License");
        assert_eq!(fs::read(dest.join("dist/b/LICENSE")).unwrap(), b"MIT License");

        // Escaping hard link must be rejected
        let mut evil_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut evil_bytes);
            let mut link_hdr = tar::Header::new_gnu();
            link_hdr.set_entry_type(tar::EntryType::Link);
            link_hdr.set_size(0);
            link_hdr.set_mode(0o644);
            builder
                .append_link(&mut link_hdr, "dist/escape", "../outside-secret")
                .unwrap();
            builder.finish().unwrap();
        }
        let evil_dest = tmp.path().join("evil-extracted");
        fs::create_dir_all(&evil_dest).unwrap();
        let err = extract_tar(&evil_bytes[..], &evil_dest, 0).unwrap_err();
        assert!(err.contains("Blocked unsafe tar hard link"));
    }
}
