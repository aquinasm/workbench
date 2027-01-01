use crate::config::{shims_dir, workbench_home};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MARKER_START: &str = "# >>> Workbench >>>";
const MARKER_END: &str = "# <<< Workbench <<<";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellIntegrationStatus {
    pub shell_name: String,
    pub profile_path: String,
    pub shims_path: String,
    pub installed: bool,
    pub workbench_home: String,
    pub os_platform: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UninstallReport {
    pub shell_profiles_cleaned: Vec<String>,
    pub workbench_home_removed: bool,
    pub removed_path: String,
    pub user_projects_touched: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedTool {
    pub id: String,
    pub name: String,
    pub category: String,
    pub installed: bool,
    pub version: Option<String>,
    pub binary_path: Option<String>,
    pub source: Option<String>,
}

fn detect_shell_profile() -> (String, PathBuf) {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    #[cfg(target_os = "windows")]
    {
        let docs = dirs::document_dir().unwrap_or_else(|| home.join("Documents"));
        return (
            "Windows User PATH + PowerShell".to_string(),
            docs.join("WindowsPowerShell\\Microsoft.PowerShell_profile.ps1"),
        );
    }

    #[cfg(not(target_os = "windows"))]
    {
        let shell_env = std::env::var("SHELL").unwrap_or_default();
        if shell_env.ends_with("zsh") {
            ("zsh".to_string(), home.join(".zshrc"))
        } else if shell_env.ends_with("fish") {
            ("fish".to_string(), home.join(".config/fish/config.fish"))
        } else if shell_env.ends_with("bash") {
            let bashrc = home.join(".bashrc");
            if bashrc.exists() {
                ("bash".to_string(), bashrc)
            } else {
                ("bash".to_string(), home.join(".bash_profile"))
            }
        } else {
            #[cfg(target_os = "macos")]
            {
                ("zsh".to_string(), home.join(".zshrc"))
            }
            #[cfg(not(target_os = "macos"))]
            {
                ("bash".to_string(), home.join(".bashrc"))
            }
        }
    }
}

fn normalize_windows_path_entry(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
}

pub fn contains_windows_path(path_value: &str, target_dir: &str) -> bool {
    let needle = normalize_windows_path_entry(target_dir);
    if needle.is_empty() {
        return false;
    }
    path_value
        .split(';')
        .any(|part| normalize_windows_path_entry(part) == needle)
}

pub fn prepend_windows_path(path_value: &str, target_dir: &str) -> String {
    let clean_target = target_dir.trim().trim_matches('"').trim_end_matches(['\\', '/']);
    let needle = clean_target.to_ascii_lowercase();
    let mut parts: Vec<String> = Vec::new();
    if !clean_target.is_empty() {
        parts.push(clean_target.to_string());
    }
    for entry in path_value.split(';') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if normalize_windows_path_entry(trimmed) == needle {
            continue;
        }
        parts.push(trimmed.to_string());
    }
    parts.join(";")
}

pub fn remove_from_windows_path(path_value: &str, target_dir: &str) -> (String, bool) {
    let needle = normalize_windows_path_entry(target_dir);
    let mut parts: Vec<String> = Vec::new();
    let mut removed = false;
    for entry in path_value.split(';') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if normalize_windows_path_entry(trimmed) == needle {
            removed = true;
            continue;
        }
        parts.push(trimmed.to_string());
    }
    (parts.join(";"), removed)
}

pub fn decode_utf8_hex(hex: &str) -> Result<String, String> {
    let trimmed = hex.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if !trimmed.is_ascii() || trimmed.len() % 2 != 0 {
        return Err("Invalid hex string when decoding UTF-8 output.".to_string());
    }
    let mut bytes = Vec::with_capacity(trimmed.len() / 2);
    for chunk in trimmed.as_bytes().chunks_exact(2) {
        let s = std::str::from_utf8(chunk)
            .map_err(|_| "Invalid ASCII hex chunk.".to_string())?;
        let byte = u8::from_str_radix(s, 16)
            .map_err(|_| format!("Invalid hex byte '{}'.", s))?;
        bytes.push(byte);
    }
    String::from_utf8(bytes)
        .map_err(|e| format!("Decoded hex bytes are not valid UTF-8: {}", e))
}

#[cfg(target_os = "windows")]
fn read_windows_user_path() -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new("powershell");
    cmd.creation_flags(0x08000000);
    let out = cmd
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            "$k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false); \
             if ($k) { \
               $v = [string]$k.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames); \
               $k.Close(); \
               if ($v.Length -gt 0) { \
                 [Console]::Out.Write([BitConverter]::ToString([System.Text.Encoding]::UTF8.GetBytes($v)).Replace('-', '')) \
               } \
             }",
        ])
        .output()
        .map_err(|e| format!("Failed reading Windows User PATH: {}", e))?;
    if !out.status.success() {
        return Err("Failed querying HKCU\\Environment\\Path".to_string());
    }
    decode_utf8_hex(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "windows")]
fn write_windows_user_path(new_path: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let script = "$val = $env:WB_NEW_PATH; \
         if ($null -eq $val) { $val = '' }; \
         $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true); \
         if (-not $k) { $k = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment') }; \
         $k.SetValue('Path', $val, [Microsoft.Win32.RegistryValueKind]::ExpandString); \
         $k.Close(); \
         try { \
           Add-Type -Namespace WbWin32 -Name NativeMethods -MemberDefinition '[DllImport(\"user32.dll\", SetLastError=true, CharSet=CharSet.Auto)] public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);' -ErrorAction SilentlyContinue; \
           $res = [UIntPtr]::Zero; \
           [WbWin32.NativeMethods]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$res) | Out-Null \
         } catch {}";
    let mut cmd = Command::new("powershell");
    cmd.creation_flags(0x08000000);
    cmd.env("WB_NEW_PATH", new_path);
    let out = cmd
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .output()
        .map_err(|e| format!("Failed updating Windows User PATH: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "Failed writing HKCU\\Environment\\Path".to_string()
        } else {
            stderr
        });
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn is_in_windows_user_path(shims: &Path) -> bool {
    let shims_str = shims.to_string_lossy();
    read_windows_user_path()
        .map(|raw| contains_windows_path(&raw, &shims_str))
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn windows_powershell_profiles() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let mut doc_roots = Vec::new();
    if let Some(docs) = dirs::document_dir() {
        doc_roots.push(docs);
    }
    let fallback_docs = home.join("Documents");
    if !doc_roots
        .iter()
        .any(|d| d.to_string_lossy().eq_ignore_ascii_case(&fallback_docs.to_string_lossy()))
    {
        doc_roots.push(fallback_docs);
    }
    let mut profiles = Vec::new();
    for root in doc_roots {
        profiles.push(root.join("WindowsPowerShell\\Microsoft.PowerShell_profile.ps1"));
        profiles.push(root.join("PowerShell\\Microsoft.PowerShell_profile.ps1"));
    }
    profiles
}

fn build_shell_block(shell_name: &str, shims: &Path) -> Result<String, String> {
    let shims_str = shims.to_string_lossy();
    if shims_str.contains('\n') || shims_str.contains('\r') || shims_str.contains('\0') {
        return Err("Invalid characters in Workbench shims path.".to_string());
    }
    let block = if shell_name == "fish" {
        let escaped = shims_str.replace('\\', "\\\\").replace('\'', "\\'");
        format!(
            "{}\nfish_add_path -p '{}'\n{}\n",
            MARKER_START, escaped, MARKER_END
        )
    } else if shell_name.contains("PowerShell") {
        let escaped = shims_str.replace('\'', "''");
        format!(
            "{}\n$env:PATH = '{};' + $env:PATH\n{}\n",
            MARKER_START, escaped, MARKER_END
        )
    } else {
        let escaped = shims_str.replace('\'', "'\\''");
        format!(
            "{}\nexport PATH='{}':\"$PATH\"\n{}\n",
            MARKER_START, escaped, MARKER_END
        )
    };
    Ok(block)
}

pub fn strip_workbench_block(content: &str) -> (String, bool) {
    let Some(start_idx) = content.find(MARKER_START) else {
        return (content.to_string(), false);
    };
    let Some(end_rel) = content[start_idx..].find(MARKER_END) else {
        return (content.to_string(), false);
    };
    let mut end_idx = start_idx + end_rel + MARKER_END.len();
    if content[end_idx..].starts_with("\r\n") {
        end_idx += 2;
    } else if content[end_idx..].starts_with('\n') {
        end_idx += 1;
    }
    let mut prefix = &content[..start_idx];
    if content[end_idx..].is_empty() {
        if prefix.ends_with("\r\n\r\n") {
            prefix = &prefix[..prefix.len() - 2];
        } else if prefix.ends_with("\n\n") {
            prefix = &prefix[..prefix.len() - 1];
        }
    }
    let mut result = String::with_capacity(content.len());
    result.push_str(prefix);
    result.push_str(&content[end_idx..]);
    (result, true)
}

pub fn get_shell_status() -> ShellIntegrationStatus {
    #[cfg_attr(target_os = "windows", allow(unused_variables))]
    let (shell_name, profile_path) = detect_shell_profile();
    let shims = shims_dir();
    #[cfg(target_os = "windows")]
    let (installed, display_profile) = (
        is_in_windows_user_path(&shims),
        "HKCU\\Environment\\Path (User PATH)".to_string(),
    );
    #[cfg(not(target_os = "windows"))]
    let (installed, display_profile) = (
        fs::read_to_string(&profile_path)
            .map(|c| c.contains(MARKER_START) && c.contains(MARKER_END))
            .unwrap_or(false),
        profile_path.to_string_lossy().to_string(),
    );

    ShellIntegrationStatus {
        shell_name,
        profile_path: display_profile,
        shims_path: shims.to_string_lossy().to_string(),
        installed,
        workbench_home: workbench_home().to_string_lossy().to_string(),
        os_platform: std::env::consts::OS.to_string(),
    }
}

fn write_profile_block(profile_path: &Path, block: &str) -> Result<(), String> {
    if let Some(parent) = profile_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create shell profile parent dir: {}", e))?;
    }
    let existing = fs::read_to_string(profile_path).unwrap_or_default();
    let (cleaned, _) = strip_workbench_block(&existing);
    let had_bom = cleaned.starts_with('\u{feff}');
    let body = cleaned.strip_prefix('\u{feff}').unwrap_or(&cleaned);

    let mut updated = String::new();
    if had_bom {
        updated.push('\u{feff}');
    }
    #[cfg(target_os = "windows")]
    if !had_bom
        && profile_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("ps1"))
    {
        updated.push('\u{feff}');
    }
    updated.push_str(body);
    if !body.is_empty() && !body.ends_with('\n') {
        updated.push('\n');
    }
    if !body.is_empty() && !body.ends_with("\n\n") && !body.ends_with("\r\n\r\n") {
        updated.push('\n');
    }
    updated.push_str(block);

    fs::write(profile_path, updated)
        .map_err(|e| format!("Failed to write {}: {}", profile_path.display(), e))
}

pub fn install_shell_integration() -> Result<ShellIntegrationStatus, String> {
    let (shell_name, profile_path) = detect_shell_profile();
    let shims = shims_dir();
    fs::create_dir_all(&shims)
        .map_err(|e| format!("Failed to create shims dir: {}", e))?;

    let block = build_shell_block(&shell_name, &shims)?;

    #[cfg(target_os = "windows")]
    {
        let shims_str = shims.to_string_lossy().to_string();
        let current = read_windows_user_path()?;
        let updated = prepend_windows_path(&current, &shims_str);
        write_windows_user_path(&updated)?;

        // Also update current process PATH so immediate subprocesses inherit shims
        if let Ok(proc_path) = std::env::var("PATH") {
            let next_proc = prepend_windows_path(&proc_path, &shims_str);
            std::env::set_var("PATH", next_proc);
        }

        // Best-effort update both Windows PowerShell 5.1 and PowerShell 7 profiles too
        for ps_profile in windows_powershell_profiles() {
            let _ = write_profile_block(&ps_profile, &block);
        }
        let _ = profile_path;
    }

    #[cfg(not(target_os = "windows"))]
    {
        write_profile_block(&profile_path, &block)?;
    }

    let _ = crate::runtimes::sync_shims();

    Ok(get_shell_status())
}

/// On Windows, upgrades legacy installations that only wrote the PowerShell 7 profile
/// (without adding Workbench shims to `HKCU\Environment\Path`).
#[cfg(target_os = "windows")]
pub fn upgrade_legacy_windows_shell_integration_if_needed() {
    let shims = shims_dir();
    if is_in_windows_user_path(&shims) {
        return;
    }
    let has_legacy_ps_marker = windows_powershell_profiles().into_iter().any(|p| {
        fs::read_to_string(&p)
            .map(|c| c.contains(MARKER_START) && c.contains(MARKER_END))
            .unwrap_or(false)
    });
    let setup_done = crate::config::load_config()
        .map(|c| c.initial_setup_completed)
        .unwrap_or(false);
    if has_legacy_ps_marker || (setup_done && shims.is_dir()) {
        let _ = install_shell_integration();
    }
}

pub fn remove_shell_integration() -> Result<Vec<String>, String> {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut candidates = vec![
        home.join(".zshrc"),
        home.join(".bashrc"),
        home.join(".bash_profile"),
        home.join(".config/fish/config.fish"),
        home.join("Documents/PowerShell/Microsoft.PowerShell_profile.ps1"),
        home.join("Documents/WindowsPowerShell/Microsoft.PowerShell_profile.ps1"),
    ];
    #[cfg(target_os = "windows")]
    for p in windows_powershell_profiles() {
        if !candidates
            .iter()
            .any(|c| c.to_string_lossy().eq_ignore_ascii_case(&p.to_string_lossy()))
        {
            candidates.push(p);
        }
    }

    let mut cleaned_profiles = Vec::new();

    #[cfg(target_os = "windows")]
    {
        let shims = shims_dir();
        if let Ok(current) = read_windows_user_path() {
            let (updated, changed) = remove_from_windows_path(&current, &shims.to_string_lossy());
            if changed {
                write_windows_user_path(&updated)?;
                cleaned_profiles.push("HKCU\\Environment\\Path".to_string());
            }
        }
    }

    for profile in candidates {
        if !profile.is_file() {
            continue;
        }
        let content = fs::read_to_string(&profile)
            .map_err(|e| format!("Failed reading {}: {}", profile.display(), e))?;
        let (stripped, changed) = strip_workbench_block(&content);
        if changed {
            fs::write(&profile, stripped)
                .map_err(|e| format!("Failed updating {}: {}", profile.display(), e))?;
            cleaned_profiles.push(profile.to_string_lossy().to_string());
        }
    }
    Ok(cleaned_profiles)
}

/// Cleanly removes ONLY Workbench's shell integration and `~/.workbench` app data.
/// Never touches any user project directories.
pub fn clean_uninstall_workbench() -> Result<UninstallReport, String> {
    let cleaned = remove_shell_integration()?;
    crate::services::strip_hosts_block_if_writable();
    let wb_home = workbench_home();
    let removed_path = wb_home.to_string_lossy().to_string();

    let mut removed = false;
    if wb_home.exists() {
        // Extra safety check: ensure path ends with .workbench or Workbench
        let folder_name = wb_home
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if folder_name != ".workbench" && folder_name != "Workbench" {
            return Err(format!(
                "Refusing to remove unexpected Workbench home path: {}",
                removed_path
            ));
        }
        fs::remove_dir_all(&wb_home)
            .map_err(|e| format!("Failed removing {}: {}", removed_path, e))?;
        removed = true;
    }

    Ok(UninstallReport {
        shell_profiles_cleaned: cleaned,
        workbench_home_removed: removed,
        removed_path,
        user_projects_touched: false,
    })
}

pub fn extra_search_dirs() -> Vec<PathBuf> {
    let mut dirs_list = Vec::new();
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    if let Some(path_var) = std::env::var_os("PATH") {
        for p in std::env::split_paths(&path_var) {
            if p.is_dir() {
                dirs_list.push(p);
            }
        }
    }

    if let Some(pnpm_home) = std::env::var_os("PNPM_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(pnpm_home);
        if p.is_dir() {
            dirs_list.push(p);
        }
    }

    #[cfg(target_os = "macos")]
    {
        for p in [
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/opt/homebrew/sbin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/local/sbin"),
            PathBuf::from("/Applications/ServBay/bin"),
            PathBuf::from("/Applications/ServBay/script/alias"),
            home.join("Library/pnpm"),
            home.join(".cargo/bin"),
            home.join("fvm/default/bin"),
            home.join("development/flutter/bin"),
            home.join("flutter/bin"),
            home.join(".composer/vendor/bin"),
            home.join(".config/herd/bin"),
        ] {
            if p.is_dir() {
                dirs_list.push(p);
            }
        }
        // Check Homebrew keg-only opt formulas (e.g. php@8.3, mariadb@10.11, httpd)
        if let Ok(entries) = fs::read_dir("/opt/homebrew/opt") {
            for entry in entries.flatten() {
                let bin = entry.path().join("bin");
                if bin.is_dir() {
                    dirs_list.push(bin);
                }
                let sbin = entry.path().join("sbin");
                if sbin.is_dir() {
                    dirs_list.push(sbin);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        for p in [
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/usr/sbin"),
            PathBuf::from("/snap/bin"),
            home.join(".cargo/bin"),
            home.join("flutter/bin"),
            home.join("fvm/default/bin"),
            home.join(".local/bin"),
            home.join(".local/share/pnpm"),
        ] {
            if p.is_dir() {
                dirs_list.push(p);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let mut win_dirs = vec![
            PathBuf::from("C:\\Program Files\\nodejs"),
            PathBuf::from("C:\\Program Files\\Git\\cmd"),
            PathBuf::from("C:\\Program Files\\Git\\bin"),
            PathBuf::from("C:\\Program Files (x86)\\Git\\cmd"),
            PathBuf::from("C:\\flutter\\bin"),
            PathBuf::from("C:\\php"),
            home.join(".cargo\\bin"),
            home.join("scoop\\shims"),
        ];
        if let Some(local) = dirs::data_local_dir() {
            win_dirs.push(local.join("Programs\\Git\\cmd"));
            win_dirs.push(local.join("pnpm"));
        }
        for p in win_dirs {
            if p.is_dir() {
                dirs_list.push(p);
            }
        }
    }

    // Deduplicate while preserving priority order
    let mut seen = std::collections::HashSet::new();
    dirs_list.retain(|p| seen.insert(p.clone()));
    dirs_list
}

pub fn classify_source(path: &Path) -> String {
    let s = path.to_string_lossy().to_lowercase();
    if s.contains(".workbench") || s.contains("\\workbench\\") || s.contains("/workbench/") {
        "Workbench".to_string()
    } else if s.contains("homebrew") || s.contains("cellar") {
        "Homebrew".to_string()
    } else if s.contains("servbay") {
        "ServBay".to_string()
    } else if s.contains("herd") {
        "Herd".to_string()
    } else if s.contains(".nvm") {
        "nvm".to_string()
    } else if s.contains(".fnm") {
        "fnm".to_string()
    } else if s.contains("fvm") {
        "FVM".to_string()
    } else if s.contains(".cargo") {
        "rustup / Cargo".to_string()
    } else if s.contains("scoop") {
        "Scoop".to_string()
    } else if s.contains("library/pnpm") || s.contains(".local/share/pnpm") || s.contains("\\local\\pnpm") {
        "pnpm".to_string()
    } else {
        "System".to_string()
    }
}

pub fn find_binary_in_dirs(names: &[&str], search_dirs: &[PathBuf]) -> Option<PathBuf> {
    let wb_shims = shims_dir();
    #[cfg(target_os = "windows")]
    let wb_shims_norm = normalize_windows_path_entry(&wb_shims.to_string_lossy());
    for dir in search_dirs {
        // Skip Workbench's own shims dir when probing host-installed tools
        #[cfg(target_os = "windows")]
        if normalize_windows_path_entry(&dir.to_string_lossy()) == wb_shims_norm {
            continue;
        }
        #[cfg(not(target_os = "windows"))]
        if *dir == wb_shims {
            continue;
        }
        for name in names {
            #[cfg(target_os = "windows")]
            let candidates = [
                dir.join(format!("{}.exe", name)),
                dir.join(format!("{}.cmd", name)),
                dir.join(format!("{}.bat", name)),
                dir.join(name),
            ];
            #[cfg(not(target_os = "windows"))]
            let candidates = [dir.join(name)];

            for cand in candidates {
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

pub fn find_binary_anywhere(names: &[&str]) -> Option<PathBuf> {
    let search_dirs = extra_search_dirs();
    find_binary_in_dirs(names, &search_dirs)
}

fn build_probe_path(
    bin_parent: Option<&Path>,
    search_dirs: &[PathBuf],
    wb_shims: &Path,
) -> Option<std::ffi::OsString> {
    #[cfg(target_os = "windows")]
    let wb_shims_norm = normalize_windows_path_entry(&wb_shims.to_string_lossy());
    let is_shims = |p: &Path| {
        #[cfg(target_os = "windows")]
        {
            normalize_windows_path_entry(&p.to_string_lossy()) == wb_shims_norm
        }
        #[cfg(not(target_os = "windows"))]
        {
            p == wb_shims
        }
    };

    let mut seen = std::collections::HashSet::new();
    let mut dirs_list: Vec<PathBuf> = Vec::new();
    let mut push_dir = |p: &Path| {
        if p.as_os_str().is_empty() || is_shims(p) {
            return;
        }
        #[cfg(target_os = "windows")]
        let key = normalize_windows_path_entry(&p.to_string_lossy());
        #[cfg(not(target_os = "windows"))]
        let key = p.to_path_buf();
        if seen.insert(key) {
            dirs_list.push(p.to_path_buf());
        }
    };

    if let Some(parent) = bin_parent {
        push_dir(parent);
    }
    for dir in search_dirs {
        push_dir(dir);
    }

    if dirs_list.is_empty() {
        None
    } else {
        std::env::join_paths(dirs_list).ok()
    }
}

fn probe_tool(bins: &[&str], args: &[&str]) -> (bool, Option<String>, Option<String>, Option<String>) {
    let search_dirs = extra_search_dirs();
    let wb_shims = shims_dir();
    let Some(bin_path) = find_binary_in_dirs(bins, &search_dirs) else {
        return (false, None, None, None);
    };

    let source = Some(classify_source(&bin_path));
    let mut cmd = Command::new(&bin_path);
    if let Some(probe_path) = build_probe_path(bin_path.parent(), &search_dirs, &wb_shims) {
        cmd.env("PATH", probe_path);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let version = cmd
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let stdout = String::from_utf8_lossy(&o.stdout);
            let stderr = String::from_utf8_lossy(&o.stderr);
            let combined = if stdout.trim().is_empty() {
                stderr.to_string()
            } else {
                stdout.to_string()
            };
            combined.lines().next().map(|l| l.trim().to_string())
        });

    // On macOS, `/usr/bin/git` exists as an xcrun stub even when Xcode Command Line Tools are not installed.
    // Treat `git` as absent if `git --version` fails.
    if bins.contains(&"git") && version.is_none() {
        return (false, None, None, None);
    }

    (
        true,
        version,
        Some(bin_path.to_string_lossy().to_string()),
        source,
    )
}

type ToolSpec<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], &'a [&'a str]);

pub fn detect_system_tools() -> Vec<DetectedTool> {
    use rayon::prelude::*;

    let specs: &[ToolSpec<'_>] = &[
        ("php", "PHP", "runtime", &["php"], &["-v"]),
        ("composer", "Composer", "runtime", &["composer"], &["--version"]),
        ("node", "Node.js", "runtime", &["node"], &["-v"]),
        ("npm", "npm", "runtime", &["npm"], &["-v"]),
        ("pnpm", "pnpm", "runtime", &["pnpm"], &["-v"]),
        ("flutter", "Flutter", "runtime", &["flutter"], &["--version"]),
        ("git", "Git", "runtime", &["git"], &["--version"]),
        ("rust", "Rust (rustc)", "runtime", &["rustc"], &["-V"]),
        ("cargo", "Cargo", "runtime", &["cargo"], &["-V"]),
        ("mariadb", "MariaDB / MySQL", "service", &["mariadbd", "mysqld", "mariadb"], &["--version"]),
        ("postgresql", "PostgreSQL", "service", &["postgres", "psql"], &["--version"]),
        ("redis", "Redis", "service", &["redis-server"], &["--version"]),
        ("caddy", "Caddy", "service", &["caddy"], &["version"]),
        ("apache", "Apache HTTP", "service", &["httpd", "apache2"], &["-v"]),
    ];

    specs
        .par_iter()
        .map(|(id, name, category, bins, args)| {
            let (installed, version, binary_path, source) = probe_tool(bins, args);
            DetectedTool {
                id: id.to_string(),
                name: name.to_string(),
                category: category.to_string(),
                installed,
                version,
                binary_path,
                source,
            }
        })
        .collect()
}

/// Probes the external runtime tools managed in the Runtimes catalog in parallel.
pub fn detect_runtime_tools() -> Vec<DetectedTool> {
    use rayon::prelude::*;

    let specs: &[ToolSpec<'_>] = &[
        ("php", "PHP", "runtime", &["php"], &["-v"]),
        ("composer", "Composer", "runtime", &["composer"], &["--version"]),
        ("node", "Node.js", "runtime", &["node"], &["-v"]),
        ("pnpm", "pnpm", "runtime", &["pnpm"], &["-v"]),
        ("flutter", "Flutter", "runtime", &["flutter"], &["--version"]),
        ("git", "Git", "runtime", &["git"], &["--version"]),
    ];

    specs
        .par_iter()
        .map(|(id, name, category, bins, args)| {
            let (installed, version, binary_path, source) = probe_tool(bins, args);
            DetectedTool {
                id: id.to_string(),
                name: name.to_string(),
                category: category.to_string(),
                installed,
                version,
                binary_path,
                source,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_block_strip_preserves_original_content() {
        let original = "export EDITOR=nvim\nalias ll='ls -la'\n";
        let block = build_shell_block("zsh", Path::new("/Users/test/.workbench/shims")).unwrap();
        let combined = format!("{}\n{}", original, block);

        let (stripped, changed) = strip_workbench_block(&combined);
        assert!(changed);
        assert_eq!(stripped, original);
    }

    #[test]
    fn shell_block_escapes_and_rejects_control_chars() {
        assert!(build_shell_block("zsh", Path::new("/tmp/bad\npath")).is_err());
        let fish = build_shell_block("fish", Path::new("/Users/o'neil/.workbench/shims")).unwrap();
        assert!(fish.contains("fish_add_path -p '/Users/o\\'neil/.workbench/shims'"));
        let ps = build_shell_block(
            "Windows User PATH + PowerShell",
            Path::new("C:\\O'Neil\\Workbench\\shims"),
        )
        .unwrap();
        assert!(ps.contains("C:\\O''Neil\\Workbench\\shims;"));
    }

    #[test]
    fn windows_user_path_helpers_deduplicate_case_insensitively_and_preserve_vars() {
        let shims = r"C:\Users\Alice\AppData\Local\Workbench\shims";
        let existing = r"%USERPROFILE%\AppData\Local\Microsoft\WindowsApps;C:\Users\alice\AppData\Local\Workbench\shims\;C:\Windows\System32";

        assert!(contains_windows_path(existing, shims));
        assert!(!contains_windows_path(r"%USERPROFILE%\bin;C:\Tools", shims));

        let prepended = prepend_windows_path(existing, shims);
        assert_eq!(
            prepended,
            r"C:\Users\Alice\AppData\Local\Workbench\shims;%USERPROFILE%\AppData\Local\Microsoft\WindowsApps;C:\Windows\System32"
        );

        let (removed_path, changed) = remove_from_windows_path(&prepended, &format!("{}\\", shims));
        assert!(changed);
        assert_eq!(
            removed_path,
            r"%USERPROFILE%\AppData\Local\Microsoft\WindowsApps;C:\Windows\System32"
        );

        let (_, changed_again) = remove_from_windows_path(&removed_path, shims);
        assert!(!changed_again);
    }

    #[test]
    fn classify_source_recognizes_windows_workbench_paths() {
        assert_eq!(
            classify_source(Path::new(r"C:\Users\Alice\AppData\Local\Workbench\shims\git.exe")),
            "Workbench"
        );
        assert_eq!(
            classify_source(Path::new("/Users/alice/.workbench/shims/node")),
            "Workbench"
        );
    }

    #[test]
    fn decodes_utf8_hex_windows_paths() {
        let non_ascii = r"C:\Users\José\AppData\Local\Workbench\shims";
        let hex: String = non_ascii
            .as_bytes()
            .iter()
            .map(|b| format!("{:02X}", b))
            .collect();
        assert_eq!(decode_utf8_hex(&hex).unwrap(), non_ascii);
        assert_eq!(decode_utf8_hex("  433a5c62696e \r\n").unwrap(), r"C:\bin");
        assert_eq!(decode_utf8_hex("").unwrap(), "");
        assert!(decode_utf8_hex("ABC").is_err());
        assert!(decode_utf8_hex("ZZZZ").is_err());
    }

    #[test]
    fn strip_workbench_block_handles_crlf_and_bom() {
        let original = "\u{feff}Set-Alias ll Get-ChildItem\r\n";
        let block = build_shell_block(
            "Windows User PATH + PowerShell",
            Path::new(r"C:\Users\Alice\AppData\Local\Workbench\shims"),
        )
        .unwrap()
        .replace('\n', "\r\n");
        let combined = format!("{}\r\n{}", original, block);

        let (stripped, changed) = strip_workbench_block(&combined);
        assert!(changed);
        assert_eq!(stripped, original);
    }

    #[test]
    fn build_probe_path_prioritizes_bin_parent_and_excludes_shims() {
        let shims = PathBuf::from("/Users/alice/.workbench/shims");
        let brew = PathBuf::from("/opt/homebrew/bin");
        let usr = PathBuf::from("/usr/bin");
        let built = build_probe_path(Some(&brew), &[shims.clone(), usr.clone(), brew.clone()], &shims)
            .expect("should build PATH");
        let parts: Vec<PathBuf> = std::env::split_paths(&built).collect();
        assert_eq!(parts, vec![brew, usr]);

        assert_eq!(classify_source(Path::new("/Users/alice/Library/pnpm/pnpm")), "pnpm");
        assert_eq!(classify_source(Path::new("/home/alice/.local/share/pnpm/pnpm")), "pnpm");
        assert_eq!(
            classify_source(Path::new(r"C:\Users\Alice\AppData\Local\pnpm\pnpm.exe")),
            "pnpm"
        );
    }
}
