use crate::config::{load_config, workbench_home};
use crate::manifests::compare_semver;
use crate::shell::{classify_source, find_binary_anywhere};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct ResolvedGit {
    pub binary: PathBuf,
    pub managed_base: Option<PathBuf>,
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitGlobalConfig {
    #[serde(default)]
    pub user_name: String,
    #[serde(default)]
    pub user_email: String,
    #[serde(default)]
    pub default_branch: String,
    #[serde(default)]
    pub pull_rebase: String,
    #[serde(default)]
    pub push_auto_setup_remote: bool,
    #[serde(default)]
    pub fetch_prune: bool,
    #[serde(default)]
    pub core_autocrlf: String,
    #[serde(default)]
    pub core_editor: String,
    #[serde(default)]
    pub credential_helper: String,
    #[serde(default)]
    pub commit_gpgsign: bool,
    #[serde(default)]
    pub gpg_format: String,
    #[serde(default)]
    pub user_signingkey: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitConfigEntry {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitStatus {
    pub installed: bool,
    pub version: Option<String>,
    pub binary_path: Option<String>,
    pub source: Option<String>,
    pub config_path: String,
    pub config: GitGlobalConfig,
    pub entries: Vec<GitConfigEntry>,
}

pub fn find_managed_git_binary(base: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let candidates = [
        base.join("cmd/git.exe"),
        base.join("mingw64/bin/git.exe"),
        base.join("bin/git.exe"),
        base.join("git.exe"),
    ];
    #[cfg(not(target_os = "windows"))]
    let candidates = [base.join("bin/git"), base.join("git")];

    candidates.into_iter().find(|p| p.is_file())
}

pub fn build_git_command(resolved: &ResolvedGit) -> Command {
    let mut cmd = Command::new(&resolved.binary);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    let mut extra_path_dirs: Vec<PathBuf> = Vec::new();
    if let Some(parent) = resolved.binary.parent() {
        extra_path_dirs.push(parent.to_path_buf());
    }

    if let Some(ref base) = resolved.managed_base {
        let exec_path = base.join("libexec/git-core");
        if exec_path.is_dir() && std::env::var_os("GIT_EXEC_PATH").is_none() {
            cmd.env("GIT_EXEC_PATH", &exec_path);
        }
        let template_dir = base.join("share/git-core/templates");
        if template_dir.is_dir() && std::env::var_os("GIT_TEMPLATE_DIR").is_none() {
            cmd.env("GIT_TEMPLATE_DIR", &template_dir);
        }
        for sub in ["cmd", "mingw64/bin", "usr/bin", "bin"] {
            let dir = base.join(sub);
            if dir.is_dir() && !extra_path_dirs.contains(&dir) {
                extra_path_dirs.push(dir);
            }
        }
    }

    if !extra_path_dirs.is_empty() {
        let sep = if cfg!(target_os = "windows") { ";" } else { ":" };
        let prefix = extra_path_dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(sep);
        let existing = std::env::var("PATH").unwrap_or_default();
        if existing.is_empty() {
            cmd.env("PATH", prefix);
        } else {
            cmd.env("PATH", format!("{}{}{}", prefix, sep, existing));
        }
    }

    cmd
}

fn parse_git_version_output(raw: &str) -> Option<String> {
    for token in raw.split_whitespace() {
        let cleaned = token.trim_start_matches('v');
        let parts: Vec<&str> = cleaned.split('.').collect();
        if parts.len() >= 2 && !parts[0].is_empty() && parts[0].chars().all(|c| c.is_ascii_digit()) {
            // Normalize `2.56.1.windows.2` -> `2.56.1` while keeping standard semver tokens
            let numeric_prefix: Vec<&str> = parts
                .iter()
                .take(3)
                .copied()
                .take_while(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
                .collect();
            if numeric_prefix.len() >= 2 {
                return Some(numeric_prefix.join("."));
            }
            return Some(cleaned.to_string());
        }
    }
    None
}

pub fn probe_git_version(resolved: &ResolvedGit) -> Option<String> {
    let out = build_git_command(resolved).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().next().unwrap_or("").trim();
    parse_git_version_output(line).or_else(|| {
        if line.is_empty() {
            None
        } else {
            Some(line.to_string())
        }
    })
}

pub fn resolve_git_binary() -> Option<ResolvedGit> {
    let cfg = load_config().unwrap_or_default();
    let wb_home = workbench_home();

    // 1. Check user's configured default Git in Workbench
    if let Some(def_ver) = cfg.defaults.get("git") {
        if def_ver.starts_with("ext-") {
            let key = format!("git:{}", def_ver);
            if let Some(path_str) = cfg.external_paths.get(&key) {
                let p = PathBuf::from(path_str);
                if p.is_file() {
                    let cand = ResolvedGit {
                        source: classify_source(&p),
                        binary: p,
                        managed_base: None,
                    };
                    if probe_git_version(&cand).is_some() {
                        return Some(cand);
                    }
                }
            }
        } else {
            let base = wb_home.join("runtimes").join("git").join(def_ver);
            if let Some(bin) = find_managed_git_binary(&base) {
                let cand = ResolvedGit {
                    binary: bin,
                    managed_base: Some(base),
                    source: "Workbench".to_string(),
                };
                if probe_git_version(&cand).is_some() {
                    return Some(cand);
                }
            }
        }
    }

    // 2. Check any Workbench-managed Git versions on disk (highest semver first)
    let git_root = wb_home.join("runtimes").join("git");
    if let Ok(entries) = fs::read_dir(&git_root) {
        let mut versions: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|v| !v.starts_with('.'))
            .collect();
        versions.sort_by(|a, b| compare_semver(b, a));
        for ver in versions {
            let base = git_root.join(&ver);
            if let Some(bin) = find_managed_git_binary(&base) {
                let cand = ResolvedGit {
                    binary: bin,
                    managed_base: Some(base),
                    source: "Workbench".to_string(),
                };
                if probe_git_version(&cand).is_some() {
                    return Some(cand);
                }
            }
        }
    }

    // 3. Fallback to host system PATH / standard OS locations (e.g. C:\Program Files\Git\cmd)
    if let Some(host_bin) = find_binary_anywhere(&["git"]) {
        let cand = ResolvedGit {
            source: classify_source(&host_bin),
            binary: host_bin,
            managed_base: None,
        };
        if probe_git_version(&cand).is_some() {
            return Some(cand);
        }
    }

    None
}

pub fn resolve_git_command() -> Result<Command, String> {
    let resolved = resolve_git_binary().ok_or_else(|| {
        "Git is not installed. Install Git from Workbench → Runtimes → Git, then try again."
            .to_string()
    })?;
    Ok(build_git_command(&resolved))
}

pub fn global_gitconfig_path() -> PathBuf {
    if let Ok(custom) = std::env::var("GIT_CONFIG_GLOBAL") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".gitconfig")
}

fn parse_null_config_list(bytes: &[u8]) -> Vec<GitConfigEntry> {
    let mut entries = Vec::new();
    for record in bytes.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        let (key, value) = match text.split_once('\n') {
            Some((k, v)) => (k.trim().to_string(), v.to_string()),
            None => (text.trim().to_string(), "true".to_string()),
        };
        if !key.is_empty() {
            entries.push(GitConfigEntry { key, value });
        }
    }
    entries
}

fn is_git_truthy(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "on" | "1"
    )
}

fn build_global_config_from_entries(entries: &[GitConfigEntry]) -> GitGlobalConfig {
    // Git uses last-value-wins when a key appears multiple times
    let mut map: HashMap<String, String> = HashMap::new();
    for entry in entries {
        map.insert(entry.key.to_ascii_lowercase(), entry.value.clone());
    }

    let get_str = |k: &str| map.get(k).cloned().unwrap_or_default();
    let get_bool = |k: &str| map.get(k).map(|v| is_git_truthy(v)).unwrap_or(false);

    GitGlobalConfig {
        user_name: get_str("user.name"),
        user_email: get_str("user.email"),
        default_branch: get_str("init.defaultbranch"),
        pull_rebase: get_str("pull.rebase"),
        push_auto_setup_remote: get_bool("push.autosetupremote"),
        fetch_prune: get_bool("fetch.prune"),
        core_autocrlf: get_str("core.autocrlf"),
        core_editor: get_str("core.editor"),
        credential_helper: get_str("credential.helper"),
        commit_gpgsign: get_bool("commit.gpgsign"),
        gpg_format: get_str("gpg.format"),
        user_signingkey: get_str("user.signingkey"),
    }
}

fn read_global_entries_with_git(resolved: &ResolvedGit) -> Vec<GitConfigEntry> {
    let out = build_git_command(resolved)
        .args(["config", "--global", "--list", "--null"])
        .output();
    match out {
        Ok(o) if o.status.success() => parse_null_config_list(&o.stdout),
        _ => Vec::new(),
    }
}

pub fn validate_git_config_key(raw: &str) -> Result<String, String> {
    let key = raw.trim();
    if key.is_empty()
        || key.len() > 256
        || key.starts_with('-')
        || key.chars().any(|c| c.is_control() || c == '\0')
    {
        return Err(format!("Invalid Git config key: '{}'", raw));
    }
    let Some((section, rest)) = key.split_once('.') else {
        return Err("Git config key must include a section and name (e.g. user.name).".to_string());
    };
    let (subsection, var_name) = match rest.rsplit_once('.') {
        Some((sub, var)) => (Some(sub), var),
        None => (None, rest),
    };
    if section.is_empty()
        || !section
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
    {
        return Err(format!("Invalid Git config section in '{}'", raw));
    }
    if let Some(sub) = subsection {
        if sub.is_empty() {
            return Err(format!("Empty subsection in Git config key '{}'", raw));
        }
    }
    let mut var_chars = var_name.chars();
    let Some(first) = var_chars.next() else {
        return Err(format!("Missing variable name in Git config key '{}'", raw));
    };
    if !first.is_ascii_alphabetic()
        || !var_chars.all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(format!("Invalid Git config variable name in '{}'", raw));
    }
    Ok(key.to_string())
}

fn validate_git_config_value(val: &str) -> Result<String, String> {
    if val.contains(['\0', '\r', '\n']) {
        return Err("Git config values cannot contain newlines or null bytes.".to_string());
    }
    Ok(val.trim().to_string())
}

fn apply_git_config_key(
    resolved: &ResolvedGit,
    key: &str,
    value: Option<&str>,
) -> Result<(), String> {
    let mut cmd = build_git_command(resolved);
    if let Some(val) = value {
        let out = cmd
            .args(["config", "--global", "--", key, val])
            .output()
            .map_err(|e| format!("Failed running git config: {}", e))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                format!("Failed setting git config '{}'", key)
            } else {
                stderr
            });
        }
    } else {
        let out = cmd
            .args(["config", "--global", "--unset-all", "--", key])
            .output()
            .map_err(|e| format!("Failed running git config: {}", e))?;
        // Exit code 5 means key was not present in the config file, which is fine for unset.
        if !out.status.success() && out.status.code() != Some(5) {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                format!("Failed unsetting git config '{}'", key)
            } else {
                stderr
            });
        }
    }
    Ok(())
}

pub fn get_git_status() -> Result<GitStatus, String> {
    let config_path = global_gitconfig_path().to_string_lossy().to_string();
    let Some(resolved) = resolve_git_binary() else {
        return Ok(GitStatus {
            installed: false,
            version: None,
            binary_path: None,
            source: None,
            config_path,
            config: GitGlobalConfig::default(),
            entries: Vec::new(),
        });
    };

    let version = probe_git_version(&resolved);
    let entries = read_global_entries_with_git(&resolved);
    let config = build_global_config_from_entries(&entries);

    Ok(GitStatus {
        installed: true,
        version,
        binary_path: Some(resolved.binary.to_string_lossy().to_string()),
        source: Some(resolved.source),
        config_path,
        config,
        entries,
    })
}

pub fn update_git_config(next: GitGlobalConfig) -> Result<GitStatus, String> {
    let resolved = resolve_git_binary().ok_or_else(|| {
        "Git is not installed. Install Git from Workbench → Runtimes → Git first.".to_string()
    })?;

    let existing_entries = read_global_entries_with_git(&resolved);
    let existing_keys: std::collections::HashSet<String> = existing_entries
        .iter()
        .map(|e| e.key.to_ascii_lowercase())
        .collect();
    let current = build_global_config_from_entries(&existing_entries);

    let string_fields: [(&str, &str, &str); 9] = [
        ("user.name", &current.user_name, &next.user_name),
        ("user.email", &current.user_email, &next.user_email),
        ("init.defaultBranch", &current.default_branch, &next.default_branch),
        ("pull.rebase", &current.pull_rebase, &next.pull_rebase),
        ("core.autocrlf", &current.core_autocrlf, &next.core_autocrlf),
        ("core.editor", &current.core_editor, &next.core_editor),
        ("credential.helper", &current.credential_helper, &next.credential_helper),
        ("gpg.format", &current.gpg_format, &next.gpg_format),
        ("user.signingkey", &current.user_signingkey, &next.user_signingkey),
    ];

    for (key, prev_val, new_raw) in string_fields {
        let cleaned = validate_git_config_value(new_raw)?;
        if cleaned == prev_val.trim() {
            continue;
        }
        if cleaned.is_empty() {
            if existing_keys.contains(&key.to_ascii_lowercase()) {
                apply_git_config_key(&resolved, key, None)?;
            }
        } else {
            apply_git_config_key(&resolved, key, Some(&cleaned))?;
        }
    }

    let bool_fields: [(&str, bool, bool); 3] = [
        ("push.autoSetupRemote", current.push_auto_setup_remote, next.push_auto_setup_remote),
        ("fetch.prune", current.fetch_prune, next.fetch_prune),
        ("commit.gpgsign", current.commit_gpgsign, next.commit_gpgsign),
    ];

    for (key, prev_val, new_val) in bool_fields {
        if new_val == prev_val {
            continue;
        }
        if new_val {
            apply_git_config_key(&resolved, key, Some("true"))?;
        } else if existing_keys.contains(&key.to_ascii_lowercase()) {
            apply_git_config_key(&resolved, key, None)?;
        }
    }

    get_git_status()
}

pub fn set_git_config_entry(key: String, value: Option<String>) -> Result<GitStatus, String> {
    let resolved = resolve_git_binary().ok_or_else(|| {
        "Git is not installed. Install Git from Workbench → Runtimes → Git first.".to_string()
    })?;
    let valid_key = validate_git_config_key(&key)?;
    match value {
        Some(raw) => {
            let cleaned = validate_git_config_value(&raw)?;
            if cleaned.is_empty() {
                apply_git_config_key(&resolved, &valid_key, None)?;
            } else {
                apply_git_config_key(&resolved, &valid_key, Some(&cleaned))?;
            }
        }
        None => {
            apply_git_config_key(&resolved, &valid_key, None)?;
        }
    }
    get_git_status()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_git_version_and_null_config_list() {
        assert_eq!(
            parse_git_version_output("git version 2.56.1.windows.2"),
            Some("2.56.1".to_string())
        );
        assert_eq!(
            parse_git_version_output("git version 2.43.0"),
            Some("2.43.0".to_string())
        );

        let raw = b"user.name\nAquinas Marydasan\0user.email\ndev@example.com\0init.defaultbranch\nmain\0push.autosetupremote\ntrue\0core.autocrlf\ninput\0";
        let entries = parse_null_config_list(raw);
        assert_eq!(entries.len(), 5);
        let cfg = build_global_config_from_entries(&entries);
        assert_eq!(cfg.user_name, "Aquinas Marydasan");
        assert_eq!(cfg.user_email, "dev@example.com");
        assert_eq!(cfg.default_branch, "main");
        assert!(cfg.push_auto_setup_remote);
        assert_eq!(cfg.core_autocrlf, "input");
    }

    #[test]
    fn validates_git_config_keys_and_values() {
        assert!(validate_git_config_key("user.name").is_ok());
        assert!(validate_git_config_key("init.defaultBranch").is_ok());
        assert!(validate_git_config_key("url.https://github.com/.insteadOf").is_ok());
        assert!(validate_git_config_key("-evil.key").is_err());
        assert!(validate_git_config_key("nodot").is_err());
        assert!(validate_git_config_key("user.123bad").is_err());
        assert!(validate_git_config_key("user.\nbad").is_err());

        assert!(validate_git_config_value("Aquinas").is_ok());
        assert!(validate_git_config_value("line1\nline2").is_err());
    }

    #[test]
    fn roundtrips_real_git_config_with_isolated_file() {
        let Some(resolved) = resolve_git_binary() else {
            return;
        };
        let tmp = tempdir().unwrap();
        let cfg_file = tmp.path().join(".gitconfig");

        // Use explicit --file so we never mutate the test runner's real ~/.gitconfig
        let run = |args: &[&str]| {
            let mut cmd = build_git_command(&resolved);
            cmd.args(["config", "--file"])
                .arg(&cfg_file)
                .args(args)
                .output()
                .unwrap()
        };

        assert!(run(&["--", "user.name", "Test Developer"]).status.success());
        assert!(run(&["--", "user.email", "test@example.com"]).status.success());
        assert!(run(&["--", "push.autoSetupRemote", "true"]).status.success());

        let list_out = run(&["--list", "--null"]);
        assert!(list_out.status.success());
        let entries = parse_null_config_list(&list_out.stdout);
        let parsed = build_global_config_from_entries(&entries);
        assert_eq!(parsed.user_name, "Test Developer");
        assert_eq!(parsed.user_email, "test@example.com");
        assert!(parsed.push_auto_setup_remote);
    }
}
