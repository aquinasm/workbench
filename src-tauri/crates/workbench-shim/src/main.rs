use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[derive(Debug, Default, Deserialize)]
struct ProjectWorkbenchToml {
    #[serde(default)]
    runtimes: HashMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct GlobalWorkbenchToml {
    #[serde(default)]
    defaults: HashMap<String, String>,
    #[serde(default)]
    external_paths: HashMap<String, String>,
}

const SHIM_DEPTH_ENV: &str = "WORKBENCH_SHIM_DEPTH";
const MAX_SHIM_DEPTH: u32 = 16;

fn next_shim_depth(raw: Option<&str>) -> Result<u32, String> {
    let current = raw
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    if current >= MAX_SHIM_DEPTH {
        return Err(format!(
            "recursion limit ({}) exceeded — check PATH and external tool paths for loops",
            MAX_SHIM_DEPTH
        ));
    }
    Ok(current + 1)
}

fn load_global_config(wb_home: &Path) -> GlobalWorkbenchToml {
    let global_cfg = wb_home.join("config.toml");
    fs::read_to_string(global_cfg)
        .ok()
        .and_then(|raw| toml::from_str::<GlobalWorkbenchToml>(&raw).ok())
        .unwrap_or_default()
}

fn is_same_path(a: &Path, b: &Path) -> bool {
    if same_dir(a, b) {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => same_dir(&ca, &cb),
        _ => false,
    }
}

fn is_inside_dir(candidate: &Path, dir: &Path) -> bool {
    let Some(parent) = candidate.parent() else {
        return false;
    };
    is_same_path(parent, dir)
}

fn is_self_or_shim(candidate: &Path, shims_dir: &Path, self_exe: Option<&Path>) -> bool {
    is_inside_dir(candidate, shims_dir)
        || self_exe
            .map(|se| is_same_path(candidate, se))
            .unwrap_or(false)
}

fn resolve_external_binary(
    wb_home: &Path,
    tool: &str,
    requested: &str,
    bin_name: &str,
    shims_dir: &Path,
    self_exe: Option<&Path>,
) -> Option<PathBuf> {
    let cfg = load_global_config(wb_home);
    let key = format!("{}:{}", tool, requested);
    let primary = PathBuf::from(cfg.external_paths.get(&key)?);
    if !primary.is_file() {
        return None;
    }
    let resolved = if bin_name == tool || (tool == "composer" && bin_name == "composer") {
        primary
    } else {
        // Resolve sibling binary (e.g. npm/npx next to external node, or dart next to external flutter)
        let parent = primary.parent()?;
        #[cfg(target_os = "windows")]
        let found = ["exe", "cmd", "bat"]
            .into_iter()
            .map(|ext| parent.join(format!("{}.{}", bin_name, ext)))
            .find(|sib| sib.is_file())
            .or_else(|| {
                let sib = parent.join(bin_name);
                sib.is_file().then_some(sib)
            });
        #[cfg(not(target_os = "windows"))]
        let found = {
            let sib = parent.join(bin_name);
            sib.is_file().then_some(sib)
        };
        found.unwrap_or(primary)
    };
    if is_self_or_shim(&resolved, shims_dir, self_exe) {
        None
    } else {
        Some(resolved)
    }
}

fn workbench_home() -> PathBuf {
    if let Ok(custom) = env::var("WORKBENCH_HOME") {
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

/// Maps a CLI shim name (e.g. `npm`, `dart`) to its parent runtime tool key (`node`, `flutter`).
fn tool_for_binary(bin_name: &str) -> &'static str {
    match bin_name {
        "php" | "php-fpm" | "php-cgi" => "php",
        "composer" => "composer",
        "node" | "npm" | "npx" | "corepack" => "node",
        "flutter" | "dart" => "flutter",
        "git" => "git",
        _ => "unknown",
    }
}

/// Walks up from `start_dir` checking `.workbench.toml` and ecosystem version files.
pub fn resolve_requested_version(start_dir: &Path, tool: &str, wb_home: &Path) -> Option<String> {
    let mut current = Some(start_dir);
    while let Some(dir) = current {
        // 1. Highest priority: .workbench.toml
        let wb_file = dir.join(".workbench.toml");
        if wb_file.is_file() {
            if let Ok(raw) = fs::read_to_string(&wb_file) {
                if let Ok(parsed) = toml::from_str::<ProjectWorkbenchToml>(&raw) {
                    if let Some(v) = parsed.runtimes.get(tool) {
                        let trimmed = v.trim().trim_start_matches('v');
                        if !trimmed.is_empty() {
                            return Some(trimmed.to_string());
                        }
                    }
                }
            }
        }

        // 2. Ecosystem files
        let eco_version = match tool {
            "php" => read_first_line(&dir.join(".php-version")),
            "node" => read_first_line(&dir.join(".nvmrc"))
                .or_else(|| read_first_line(&dir.join(".node-version"))),
            "flutter" => read_fvmrc(&dir.join(".fvmrc")),
            _ => None,
        };
        if let Some(v) = eco_version {
            return Some(v);
        }

        current = dir.parent();
    }

    // 3. Fallback: global default in ~/.workbench/config.toml
    let global_cfg = wb_home.join("config.toml");
    if let Ok(raw) = fs::read_to_string(global_cfg) {
        if let Ok(parsed) = toml::from_str::<GlobalWorkbenchToml>(&raw) {
            if let Some(v) = parsed.defaults.get(tool) {
                let trimmed = v.trim().trim_start_matches('v');
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }

    None
}

fn read_first_line(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let line = raw.lines().next()?.trim().trim_start_matches('v');
    if line.is_empty() {
        None
    } else {
        Some(line.to_string())
    }
}

fn read_fvmrc(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let v = val.get("flutter")?.as_str()?.trim().trim_start_matches('v');
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

/// Finds the best matching installed version directory under `~/.workbench/runtimes/<tool>/`.
pub fn match_installed_version(
    wb_home: &Path,
    tool: &str,
    requested: Option<&str>,
) -> Option<String> {
    let tool_dir = wb_home.join("runtimes").join(tool);
    let entries = fs::read_dir(&tool_dir).ok()?;
    let mut versions: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| !name.starts_with('.'))
        .collect();

    if versions.is_empty() {
        return None;
    }

    // Sort descending so highest matching semver is chosen first
    versions.sort_by(|a, b| compare_versions(b, a));

    if let Some(req) = requested {
        // Exact match first
        if let Some(exact) = versions.iter().find(|v| v.as_str() == req) {
            return Some(exact.clone());
        }
        // Prefix match (e.g. "8.3" -> "8.3.17", "22" -> "22.14.0")
        let prefix_dot = format!("{}.", req);
        if let Some(prefixed) = versions.iter().find(|v| v.starts_with(&prefix_dot)) {
            return Some(prefixed.clone());
        }
    }

    versions.into_iter().next()
}

fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> Vec<u64> {
        s.split('.')
            .map(|part| {
                part.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect()
    };
    parse(a).cmp(&parse(b))
}

fn resolve_binary_path(wb_home: &Path, tool: &str, version: &str, bin_name: &str) -> Option<PathBuf> {
    let base = wb_home.join("runtimes").join(tool).join(version);
    #[cfg(target_os = "windows")]
    let candidates: Vec<PathBuf> = match bin_name {
        "php" => vec![base.join("php.exe"), base.join("bin/php.exe")],
        "node" => vec![base.join("node.exe"), base.join("bin/node.exe")],
        "npm" => vec![base.join("npm.cmd"), base.join("bin/npm.cmd")],
        "npx" => vec![base.join("npx.cmd"), base.join("bin/npx.cmd")],
        "corepack" => vec![base.join("corepack.cmd"), base.join("bin/corepack.cmd")],
        "flutter" => vec![base.join("bin/flutter.bat"), base.join("flutter/bin/flutter.bat")],
        "dart" => vec![base.join("bin/dart.bat"), base.join("flutter/bin/dart.bat")],
        "git" => vec![
            base.join("cmd/git.exe"),
            base.join("mingw64/bin/git.exe"),
            base.join("bin/git.exe"),
            base.join("git.exe"),
        ],
        "composer" => vec![base.join("composer.phar")],
        _ => vec![base.join(format!("{}.exe", bin_name))],
    };
    #[cfg(not(target_os = "windows"))]
    let candidates: Vec<PathBuf> = match bin_name {
        "composer" => vec![base.join("composer.phar")],
        "flutter" | "dart" => vec![
            base.join("bin").join(bin_name),
            base.join("flutter/bin").join(bin_name),
        ],
        _ => vec![base.join("bin").join(bin_name), base.join(bin_name)],
    };

    candidates.into_iter().find(|p| p.is_file())
}

fn same_dir(a: &Path, b: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(target_os = "windows"))]
    {
        a == b
    }
}

fn find_host_fallback_in_dirs(
    bin_name: &str,
    path_dirs: &[PathBuf],
    shims_dir: &Path,
    self_exe: Option<&Path>,
) -> Option<PathBuf> {
    let canonical_shims = fs::canonicalize(shims_dir).ok();
    for dir in path_dirs {
        if same_dir(dir, shims_dir) {
            continue;
        }
        if let (Some(ref cs), Ok(cd)) = (&canonical_shims, fs::canonicalize(dir)) {
            if same_dir(&cd, cs) {
                continue;
            }
        }
        #[cfg(target_os = "windows")]
        {
            for ext in ["exe", "cmd", "bat"] {
                let candidate = dir.join(format!("{}.{}", bin_name, ext));
                if candidate.is_file() && !is_self_or_shim(&candidate, shims_dir, self_exe) {
                    return Some(candidate);
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let candidate = dir.join(bin_name);
            if candidate.is_file() && !is_self_or_shim(&candidate, shims_dir, self_exe) {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_host_fallback(
    bin_name: &str,
    shims_dir: &Path,
    self_exe: Option<&Path>,
) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    let path_dirs: Vec<PathBuf> = env::split_paths(&path_var).collect();
    find_host_fallback_in_dirs(bin_name, &path_dirs, shims_dir, self_exe)
}

#[cfg(windows)]
mod win_ctrl {
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;

    type HandlerRoutine = unsafe extern "system" fn(ctrl_type: u32) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<HandlerRoutine>, add: i32) -> i32;
    }

    unsafe extern "system" fn handler(ctrl_type: u32) -> i32 {
        if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
            1
        } else {
            0
        }
    }

    /// Installs a non-inherited Ctrl+C handler so the shim waits for the child process
    /// rather than terminating prematurely while still letting the child handle Ctrl+C.
    pub fn install_handler() {
        unsafe {
            SetConsoleCtrlHandler(Some(handler), 1);
        }
    }
}

fn exec_command(mut cmd: Command, next_depth: u32) -> ! {
    cmd.env(SHIM_DEPTH_ENV, next_depth.to_string());
    #[cfg(unix)]
    {
        let err = cmd.exec();
        eprintln!("workbench-shim: failed to exec target: {}", err);
        process::exit(127);
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        win_ctrl::install_handler();
        match cmd.status() {
            Ok(status) => process::exit(status.code().unwrap_or(1)),
            Err(err) => {
                eprintln!("workbench-shim: failed to run target: {}", err);
                process::exit(127);
            }
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let self_exe = env::current_exe().ok();
    let mut invoked = Path::new(&args[0])
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if tool_for_binary(&invoked) == "unknown" {
        if let Some(ref exe) = self_exe {
            if let Some(stem) = exe.file_stem() {
                let candidate = stem.to_string_lossy().to_ascii_lowercase();
                if tool_for_binary(&candidate) != "unknown" {
                    invoked = candidate;
                }
            }
        }
    }

    let next_depth = match next_shim_depth(env::var(SHIM_DEPTH_ENV).ok().as_deref()) {
        Ok(d) => d,
        Err(msg) => {
            eprintln!("workbench-shim: '{}': {}", invoked, msg);
            process::exit(127);
        }
    };

    let tool = tool_for_binary(&invoked);
    let wb_home = workbench_home();
    let shims_dir = wb_home.join("shims");
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let passthrough_args = &args[1..];

    if tool == "composer" {
        let req_composer = resolve_requested_version(&cwd, "composer", &wb_home);
        if let Some(ref req) = req_composer {
            if let Some(ext_bin) = resolve_external_binary(
                &wb_home,
                "composer",
                req,
                "composer",
                &shims_dir,
                self_exe.as_deref(),
            ) {
                let mut cmd = Command::new(ext_bin);
                cmd.args(passthrough_args);
                exec_command(cmd, next_depth);
            }
        }
        if let Some(ver) = match_installed_version(&wb_home, "composer", req_composer.as_deref()) {
            if let Some(phar) = resolve_binary_path(&wb_home, "composer", &ver, "composer") {
                let req_php = resolve_requested_version(&cwd, "php", &wb_home);
                let mut managed_php_base: Option<PathBuf> = None;
                let php_bin = req_php
                    .as_deref()
                    .and_then(|r| {
                        resolve_external_binary(
                            &wb_home,
                            "php",
                            r,
                            "php",
                            &shims_dir,
                            self_exe.as_deref(),
                        )
                    })
                    .or_else(|| {
                        match_installed_version(&wb_home, "php", req_php.as_deref()).and_then(
                            |pv| {
                                let bin = resolve_binary_path(&wb_home, "php", &pv, "php")?;
                                managed_php_base = Some(wb_home.join("runtimes").join("php").join(pv));
                                Some(bin)
                            },
                        )
                    })
                    .or_else(|| find_host_fallback("php", &shims_dir, self_exe.as_deref()))
                    .unwrap_or_else(|| PathBuf::from("php"));
                let mut cmd = Command::new(&php_bin);
                if let Some(ref php_base) = managed_php_base {
                    cmd.env("PHPRC", php_base);
                }
                let mut path_prefixes: Vec<PathBuf> = Vec::new();
                if let Some(parent) = php_bin.parent() {
                    if !parent.as_os_str().is_empty() {
                        path_prefixes.push(parent.to_path_buf());
                    }
                }
                if let Some(ref php_base) = managed_php_base {
                    if !path_prefixes.contains(php_base) {
                        path_prefixes.push(php_base.clone());
                    }
                }
                if !path_prefixes.is_empty() {
                    if let Ok(existing_path) = env::var("PATH") {
                        let sep = if cfg!(target_os = "windows") { ";" } else { ":" };
                        let prefix = path_prefixes
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(sep);
                        cmd.env("PATH", format!("{}{}{}", prefix, sep, existing_path));
                    }
                }
                cmd.arg(phar).args(passthrough_args);
                exec_command(cmd, next_depth);
            }
        }
    } else if tool != "unknown" {
        let req = resolve_requested_version(&cwd, tool, &wb_home);
        if let Some(ref req_ver) = req {
            if let Some(ext_bin) = resolve_external_binary(
                &wb_home,
                tool,
                req_ver,
                &invoked,
                &shims_dir,
                self_exe.as_deref(),
            ) {
                let mut cmd = Command::new(&ext_bin);
                if let Some(bin_parent) = ext_bin.parent() {
                    if let Ok(existing_path) = env::var("PATH") {
                        let sep = if cfg!(target_os = "windows") { ";" } else { ":" };
                        cmd.env("PATH", format!("{}{}{}", bin_parent.display(), sep, existing_path));
                    }
                }
                cmd.args(passthrough_args);
                exec_command(cmd, next_depth);
            }
        }
        if let Some(ver) = match_installed_version(&wb_home, tool, req.as_deref()) {
            if let Some(target_bin) = resolve_binary_path(&wb_home, tool, &ver, &invoked) {
                let mut cmd = Command::new(&target_bin);
                let tool_base = wb_home.join("runtimes").join(tool).join(&ver);
                if tool == "php" {
                    cmd.env("PHPRC", &tool_base);
                } else if tool == "git" {
                    let exec_path = tool_base.join("libexec/git-core");
                    if exec_path.is_dir() && env::var_os("GIT_EXEC_PATH").is_none() {
                        cmd.env("GIT_EXEC_PATH", &exec_path);
                    }
                    let template_dir = tool_base.join("share/git-core/templates");
                    if template_dir.is_dir() && env::var_os("GIT_TEMPLATE_DIR").is_none() {
                        cmd.env("GIT_TEMPLATE_DIR", &template_dir);
                    }
                }
                let mut extra_path_dirs: Vec<PathBuf> = Vec::new();
                if let Some(bin_parent) = target_bin.parent() {
                    extra_path_dirs.push(bin_parent.to_path_buf());
                }
                if tool == "git" {
                    for sub in ["cmd", "mingw64/bin", "usr/bin", "bin"] {
                        let candidate = tool_base.join(sub);
                        if candidate.is_dir() && !extra_path_dirs.contains(&candidate) {
                            extra_path_dirs.push(candidate);
                        }
                    }
                }
                if !extra_path_dirs.is_empty() {
                    if let Ok(existing_path) = env::var("PATH") {
                        let sep = if cfg!(target_os = "windows") { ";" } else { ":" };
                        let prefix = extra_path_dirs
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(sep);
                        cmd.env("PATH", format!("{}{}{}", prefix, sep, existing_path));
                    }
                }
                cmd.args(passthrough_args);
                exec_command(cmd, next_depth);
            }
        }
    }

    // Fallback to host PATH binary if not yet installed in Workbench
    if let Some(fallback) = find_host_fallback(&invoked, &shims_dir, self_exe.as_deref()) {
        let mut cmd = Command::new(fallback);
        cmd.args(passthrough_args);
        exec_command(cmd, next_depth);
    }

    eprintln!(
        "workbench-shim: '{}' is not installed in Workbench or on your system PATH. Install a version in Workbench -> Runtimes.",
        invoked
    );
    process::exit(127);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolves_workbench_toml_over_ecosystem_and_global() {
        let tmp = tempdir().unwrap();
        let wb_home = tmp.path().join(".workbench");
        let project = tmp.path().join("app");
        let nested = project.join("src/routes");
        fs::create_dir_all(&wb_home).unwrap();
        fs::create_dir_all(&nested).unwrap();

        fs::write(wb_home.join("config.toml"), "[defaults]\nphp = \"8.2\"\nnode = \"20\"\n").unwrap();
        fs::write(project.join(".php-version"), "8.3\n").unwrap();
        fs::write(project.join(".nvmrc"), "v22.14.0\n").unwrap();
        fs::write(project.join(".workbench.toml"), "[runtimes]\nphp = \"8.4\"\n").unwrap();

        // .workbench.toml beats .php-version and global default
        assert_eq!(
            resolve_requested_version(&nested, "php", &wb_home).as_deref(),
            Some("8.4")
        );
        // .nvmrc beats global default when not in .workbench.toml
        assert_eq!(
            resolve_requested_version(&nested, "node", &wb_home).as_deref(),
            Some("22.14.0")
        );
    }

    #[test]
    fn matches_prefix_and_picks_highest_semver() {
        let tmp = tempdir().unwrap();
        let wb_home = tmp.path().join(".workbench");
        fs::create_dir_all(wb_home.join("runtimes/php/8.3.10")).unwrap();
        fs::create_dir_all(wb_home.join("runtimes/php/8.3.17")).unwrap();
        fs::create_dir_all(wb_home.join("runtimes/php/8.4.4")).unwrap();

        assert_eq!(
            match_installed_version(&wb_home, "php", Some("8.3")).as_deref(),
            Some("8.3.17")
        );
        assert_eq!(
            match_installed_version(&wb_home, "php", None).as_deref(),
            Some("8.4.4")
        );
    }

    #[test]
    fn resolves_fvmrc_and_compares_multidigit_semver() {
        let tmp = tempdir().unwrap();
        let wb_home = tmp.path().join(".workbench");
        let project = tmp.path().join("flutter_app");
        fs::create_dir_all(&wb_home).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(".fvmrc"), r#"{"flutter": "3.50.1"}"#).unwrap();

        assert_eq!(
            resolve_requested_version(&project, "flutter", &wb_home).as_deref(),
            Some("3.50.1")
        );
        assert_eq!(tool_for_binary("corepack"), "node");
        assert_eq!(tool_for_binary("dart"), "flutter");
        assert_eq!(tool_for_binary("git"), "git");
        assert_eq!(
            compare_versions("8.3.10", "8.3.2"),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn match_installed_version_skips_staging_and_backup_dirs() {
        let tmp = tempdir().unwrap();
        let wb_home = tmp.path().join(".workbench");
        fs::create_dir_all(wb_home.join("runtimes/php/.staging-9.9.9")).unwrap();
        fs::create_dir_all(wb_home.join("runtimes/php/.backup-9.9.9")).unwrap();
        assert_eq!(match_installed_version(&wb_home, "php", None), None);

        fs::create_dir_all(wb_home.join("runtimes/php/8.4.23")).unwrap();
        assert_eq!(
            match_installed_version(&wb_home, "php", None).as_deref(),
            Some("8.4.23")
        );
    }

    #[test]
    fn recursion_depth_guard_enforces_limit() {
        assert_eq!(next_shim_depth(None), Ok(1));
        assert_eq!(next_shim_depth(Some("bad")), Ok(1));
        assert_eq!(next_shim_depth(Some("15")), Ok(16));
        assert!(next_shim_depth(Some("16")).is_err());
        assert!(next_shim_depth(Some("99")).is_err());
    }

    #[test]
    fn host_fallback_skips_shims_dir_and_self_binary() {
        let tmp = tempdir().unwrap();
        let shims = tmp.path().join("shims");
        let self_dir = tmp.path().join("loop-alias");
        let real_dir = tmp.path().join("usr-bin");
        fs::create_dir_all(&shims).unwrap();
        fs::create_dir_all(&self_dir).unwrap();
        fs::create_dir_all(&real_dir).unwrap();

        #[cfg(target_os = "windows")]
        let bin_filename = "php.exe";
        #[cfg(not(target_os = "windows"))]
        let bin_filename = "php";

        let shim_bin = shims.join(bin_filename);
        let self_bin = self_dir.join(bin_filename);
        let real_bin = real_dir.join(bin_filename);
        fs::write(&shim_bin, b"").unwrap();
        fs::write(&self_bin, b"").unwrap();
        fs::write(&real_bin, b"").unwrap();

        let resolved = find_host_fallback_in_dirs(
            "php",
            &[shims.clone(), self_dir, real_dir],
            &shims,
            Some(&self_bin),
        );
        assert_eq!(resolved.as_deref(), Some(real_bin.as_path()));
    }
}
