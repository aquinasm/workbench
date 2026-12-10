use crate::config::workbench_home;
use crate::runtimes::safe_runtime_install_dir;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const LARAVEL_CORE_EXTENSIONS: &[&str] = &[
    "bcmath",
    "ctype",
    "curl",
    "dom",
    "fileinfo",
    "filter",
    "gd",
    "hash",
    "intl",
    "json",
    "mbstring",
    "openssl",
    "pcre",
    "pdo",
    "pdo_mysql",
    "redis",
    "session",
    "tokenizer",
    "xml",
    "zip",
];

/// Extensions auto-enabled when bootstrapping a fresh Windows/dynamic `php.ini`
/// so Composer (`openssl`, `curl`, `mbstring`, `zip`) and Laravel (`fileinfo`, `intl`, `pdo_mysql`, `gd`, etc.)
/// work immediately out of the box.
const DEFAULT_AUTO_EXTENSIONS: &[&str] = &[
    "openssl",
    "curl",
    "mbstring",
    "fileinfo",
    "intl",
    "pdo_mysql",
    "pdo_sqlite",
    "mysqli",
    "sqlite3",
    "zip",
    "gd",
    "exif",
    "sodium",
];

const ZEND_EXTENSIONS: &[&str] = &["opcache", "xdebug"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhpExtensionInfo {
    pub name: String,
    pub loaded: bool,
    pub built_in: bool,
    pub available_dynamic: bool,
    pub enabled_in_ini: bool,
    pub is_laravel_core: bool,
    pub is_zend: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhpIniSettings {
    pub memory_limit: String,
    pub upload_max_filesize: String,
    pub post_max_size: String,
    pub max_execution_time: String,
    pub opcache_enable: bool,
}

impl Default for PhpIniSettings {
    fn default() -> Self {
        Self {
            memory_limit: "512M".to_string(),
            upload_max_filesize: "64M".to_string(),
            post_max_size: "64M".to_string(),
            max_execution_time: "120".to_string(),
            opcache_enable: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhpVersionDetails {
    pub version: String,
    pub ini_path: String,
    pub extensions: Vec<PhpExtensionInfo>,
    pub settings: PhpIniSettings,
}

fn find_php_binary(base: &Path) -> Option<PathBuf> {
    let candidates = [
        base.join("php.exe"),
        base.join("bin/php.exe"),
        base.join("bin/php"),
        base.join("php"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

pub fn php_ca_bundle_path() -> PathBuf {
    workbench_home().join("certs").join("cacert.pem")
}

/// Ensures a Mozilla CA bundle (`cacert.pem`) is cached under `~/.workbench/certs/` for Windows PHP `curl`/`openssl`.
pub async fn ensure_php_ca_bundle() -> Option<PathBuf> {
    let dest = php_ca_bundle_path();
    if dest.is_file() && fs::metadata(&dest).map(|m| m.len() > 10_000).unwrap_or(false) {
        return Some(dest);
    }

    let client = reqwest::Client::builder()
        .user_agent(format!("Workbench/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(10))
        .read_timeout(std::time::Duration::from_secs(20))
        .build()
        .ok()?;

    let resp = client.get("https://curl.se/ca/cacert.pem").send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.text().await.ok()?;
    if !body.contains("-----BEGIN CERTIFICATE-----") {
        return None;
    }
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = dest.with_extension("pem.tmp");
    if fs::write(&tmp, body).is_ok() && fs::rename(&tmp, &dest).is_ok() {
        Some(dest)
    } else {
        let _ = fs::remove_file(&tmp);
        None
    }
}

fn has_active_directive(content: &str, key: &str) -> bool {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(';') || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                let val = v.split(';').next().unwrap_or("").trim().trim_matches('"');
                if !val.is_empty() {
                    return true;
                }
            }
        }
    }
    false
}

fn set_ini_directive(content: &str, key: &str, value: &str) -> String {
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let mut active_matches: Vec<usize> = Vec::new();
    let mut commented_matches: Vec<usize> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let is_comment = trimmed.starts_with(';') || trimmed.starts_with('#');
        let uncommented = trimmed.trim_start_matches([';', '#']).trim();
        if let Some((k, _)) = uncommented.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                if is_comment {
                    commented_matches.push(idx);
                } else {
                    active_matches.push(idx);
                }
            }
        }
    }

    if let Some(&keep_idx) = active_matches.last() {
        for &idx in &active_matches {
            if idx == keep_idx {
                lines[idx] = format!("{} = {}", key, value);
            } else {
                lines[idx] = format!(";{}", lines[idx].trim_start());
            }
        }
    } else if let Some(&comment_idx) = commented_matches.last() {
        lines[comment_idx] = format!("{} = {}", key, value);
    } else {
        lines.push(format!("{} = {}", key, value));
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn write_ini_atomic(ini_path: &Path, content: &str) -> Result<(), String> {
    let Some(parent) = ini_path.parent() else {
        return Err(format!("Invalid php.ini path: {}", ini_path.display()));
    };
    let tmp = parent.join(format!(".php.ini.{}.tmp", std::process::id()));
    fs::write(&tmp, content)
        .map_err(|e| format!("Failed writing {}: {}", tmp.display(), e))?;
    fs::rename(&tmp, ini_path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed replacing {}: {}", ini_path.display(), e)
    })
}

fn apply_windows_php_defaults(base: &Path, mut content: String, is_new: bool) -> (String, bool) {
    let mut changed = is_new;
    let ext_dir = base.join("ext");

    if ext_dir.is_dir() {
        let missing_ext_dir = !has_active_directive(&content, "extension_dir");
        if missing_ext_dir {
            let ext_quoted = format!("\"{}\"", ext_dir.to_string_lossy());
            content = set_ini_directive(&content, "extension_dir", &ext_quoted);
            changed = true;
        }

        // Enable essential Composer + Laravel extensions when bootstrapping a new php.ini
        // or repairing a legacy unbootstrapped php.ini that lacked extension_dir and had 0 extensions.
        // Preserve user intent if extension_dir is already configured and the user disabled all extensions.
        if is_new || (missing_ext_dir && parse_ini_enabled_extensions(&content).is_empty()) {
            let available = scan_dynamic_extensions(base);
            for ext in DEFAULT_AUTO_EXTENSIONS {
                if available.contains(*ext) {
                    content = toggle_extension_in_ini_str(&content, ext, true);
                    changed = true;
                }
            }
        }
    }

    let ca_bundle = php_ca_bundle_path();
    if ca_bundle.is_file() {
        let ca_quoted = format!("\"{}\"", ca_bundle.to_string_lossy());
        if !has_active_directive(&content, "curl.cainfo") {
            content = set_ini_directive(&content, "curl.cainfo", &ca_quoted);
            changed = true;
        }
        if !has_active_directive(&content, "openssl.cafile") {
            content = set_ini_directive(&content, "openssl.cafile", &ca_quoted);
            changed = true;
        }
    }

    (content, changed)
}

pub fn ensure_php_ini(base: &Path) -> Result<PathBuf, String> {
    if !base.is_dir() {
        return Err(format!("PHP directory does not exist: {}", base.display()));
    }
    let ini = base.join("php.ini");
    if ini.is_file() {
        if let Ok(existing) = fs::read_to_string(&ini) {
            let (mut repaired, mut changed) = apply_windows_php_defaults(base, existing, false);
            // Repair ini files with the same extension enabled more than once.
            for ext in parse_ini_enabled_extensions(&repaired) {
                let active = repaired
                    .lines()
                    .filter(|l| {
                        let t = l.trim();
                        !t.starts_with(';')
                            && (t.starts_with("extension") || t.starts_with("zend_extension"))
                            && t.split_once('=')
                                .map(|(_, v)| {
                                    normalize_ext_name(
                                        v.split(';').next().unwrap_or("").trim().trim_matches('"').trim_matches('\''),
                                    ) == ext
                                })
                                .unwrap_or(false)
                    })
                    .count();
                if active > 1 {
                    repaired = toggle_extension_in_ini_str(&repaired, &ext, true);
                    changed = true;
                }
            }
            if changed {
                let _ = write_ini_atomic(&ini, &repaired);
            }
        }
        return Ok(ini);
    }

    // On Windows zips, php.ini-development is bundled — use it as a base if present
    let dev_template = base.join("php.ini-development");
    let mut content = if dev_template.is_file() {
        fs::read_to_string(&dev_template).unwrap_or_default()
    } else {
        "; Managed by Workbench\n".to_string()
    };

    let (bootstrapped, _) = apply_windows_php_defaults(base, content, true);
    content = bootstrapped;

    // Apply sensible local Laravel defaults
    let defaults = PhpIniSettings::default();
    content = apply_ini_settings_to_str(&content, &defaults);

    write_ini_atomic(&ini, &content)?;
    Ok(ini)
}

/// Ensures every Workbench-managed PHP version on disk has an initialized `php.ini`
/// with active `extension_dir` and essential extensions (e.g. `openssl`, `curl`, `mbstring`).
pub fn ensure_all_managed_php_inis() {
    let php_root = workbench_home().join("runtimes").join("php");
    let Ok(entries) = fs::read_dir(&php_root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let _ = ensure_php_ini(&entry.path());
    }
}

fn query_loaded_modules(php_bin: &Path, php_dir: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    let mut cmd = Command::new(php_bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd
        .arg("-m")
        .env("PHPRC", php_dir)
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            let stdout = String::from_utf8_lossy(&o.stdout);
            for line in stdout.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('[') {
                    continue;
                }
                let normalized = normalize_ext_name(trimmed);
                set.insert(normalized);
            }
        }
    }
    set
}

fn normalize_ext_name(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    let leaf = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = leaf.to_ascii_lowercase();
    if lower == "zend opcache" {
        return "opcache".to_string();
    }
    let without_prefix = lower.strip_prefix("php_").unwrap_or(&lower);
    without_prefix
        .strip_suffix(".dll")
        .or_else(|| without_prefix.strip_suffix(".so"))
        .unwrap_or(without_prefix)
        .to_string()
}

fn scan_dynamic_extensions(base: &Path) -> HashSet<String> {
    let mut found = HashSet::new();
    let ext_dirs = [
        base.join("ext"),
        base.join("lib/php/extensions"),
        base.join("modules"),
    ];
    for dir in ext_dirs {
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let fname = entry.file_name().to_string_lossy().to_string();
                if fname.ends_with(".dll") || fname.ends_with(".so") {
                    found.insert(normalize_ext_name(&fname));
                }
            }
        }
    }
    found
}

pub fn parse_ini_enabled_extensions(content: &str) -> HashSet<String> {
    let mut enabled = HashSet::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(';') || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("extension=")
            .or_else(|| trimmed.strip_prefix("extension ="))
            .or_else(|| trimmed.strip_prefix("zend_extension="))
            .or_else(|| trimmed.strip_prefix("zend_extension ="))
        {
            let val = rest
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if !val.is_empty() {
                enabled.insert(normalize_ext_name(val));
            }
        }
    }
    enabled
}

pub fn toggle_extension_in_ini_str(content: &str, ext_name: &str, enable: bool) -> String {
    let target = normalize_ext_name(ext_name);
    let directive = if ZEND_EXTENSIONS.contains(&target.as_str()) {
        "zend_extension"
    } else {
        "extension"
    };

    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let mut matches: Vec<usize> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let uncommented = trimmed.trim_start_matches(';').trim();
        let is_ext_line = uncommented.starts_with("extension=")
            || uncommented.starts_with("extension =")
            || uncommented.starts_with("zend_extension=")
            || uncommented.starts_with("zend_extension =");
        if !is_ext_line {
            continue;
        }
        if let Some((_, rhs)) = uncommented.split_once('=') {
            let val = rhs
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if normalize_ext_name(val) == target {
                matches.push(idx);
            }
        }
    }

    // php.ini-development mentions e.g. `;extension=mysqli` in its docs comment as well as
    // in the real list. Enabling every match would load the module twice
    // ("Module already loaded"), so exactly one line (the last, i.e. the real list entry) is active.
    let matched = !matches.is_empty();
    let keep = matches.last().copied();
    for &idx in &matches {
        lines[idx] = if enable && Some(idx) == keep {
            format!("{}={}", directive, target)
        } else {
            format!(";{}={}", directive, target)
        };
    }

    if enable && !matched {
        lines.push(format!("{}={}", directive, target));
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn parse_ini_settings(content: &str) -> PhpIniSettings {
    let mut settings = PhpIniSettings::default();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(';') || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        match key.as_str() {
            "memory_limit" => settings.memory_limit = val,
            "upload_max_filesize" => settings.upload_max_filesize = val,
            "post_max_size" => settings.post_max_size = val,
            "max_execution_time" => settings.max_execution_time = val,
            "opcache.enable" => {
                settings.opcache_enable = matches!(val.to_ascii_lowercase().as_str(), "1" | "on" | "true");
            }
            _ => {}
        }
    }
    settings
}

pub fn apply_ini_settings_to_str(content: &str, settings: &PhpIniSettings) -> String {
    let updates: Vec<(&str, String)> = vec![
        ("memory_limit", settings.memory_limit.clone()),
        ("upload_max_filesize", settings.upload_max_filesize.clone()),
        ("post_max_size", settings.post_max_size.clone()),
        ("max_execution_time", settings.max_execution_time.clone()),
        (
            "opcache.enable",
            if settings.opcache_enable { "1" } else { "0" }.to_string(),
        ),
    ];

    let mut out = content.to_string();
    for (key, val) in updates {
        out = set_ini_directive(&out, key, &val);
    }
    out
}

fn validate_ext_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.contains(['/', '\\', '\0']) || trimmed.contains("..") {
        return Err(format!("Invalid PHP extension name: {}", raw));
    }
    let normalized = normalize_ext_name(trimmed);
    if normalized.is_empty()
        || normalized.len() > 64
        || !normalized
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(format!("Invalid PHP extension name: {}", raw));
    }
    Ok(normalized)
}

fn validate_php_size(raw: &str, label: &str, allow_minus_one: bool) -> Result<String, String> {
    let v = raw.trim();
    if allow_minus_one && v == "-1" {
        return Ok("-1".to_string());
    }
    if v.is_empty() || v.len() > 16 {
        return Err(format!("Invalid {} value: {}", label, raw));
    }
    let bytes = v.as_bytes();
    let (digits, suffix_ok) = if matches!(bytes.last(), Some(b'K' | b'M' | b'G' | b'k' | b'm' | b'g')) {
        (&v[..v.len() - 1], true)
    } else {
        (v, true)
    };
    if !suffix_ok || digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("Invalid {} value: {}", label, raw));
    }
    Ok(v.to_string())
}

fn validate_php_ini_settings(settings: &PhpIniSettings) -> Result<PhpIniSettings, String> {
    let memory_limit = validate_php_size(&settings.memory_limit, "memory_limit", true)?;
    let upload_max_filesize =
        validate_php_size(&settings.upload_max_filesize, "upload_max_filesize", false)?;
    let post_max_size = validate_php_size(&settings.post_max_size, "post_max_size", false)?;
    let max_exec = settings.max_execution_time.trim();
    if max_exec.is_empty() || max_exec.len() > 8 || !max_exec.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!(
            "Invalid max_execution_time value: {}",
            settings.max_execution_time
        ));
    }
    Ok(PhpIniSettings {
        memory_limit,
        upload_max_filesize,
        post_max_size,
        max_execution_time: max_exec.to_string(),
        opcache_enable: settings.opcache_enable,
    })
}

pub fn inspect_php_version(version: &str) -> Result<PhpVersionDetails, String> {
    let base = safe_runtime_install_dir("php", version)?;
    if !base.is_dir() {
        return Err(format!("PHP {} is not installed in Workbench", version));
    }
    let ini_path = ensure_php_ini(&base)?;
    let ini_content = fs::read_to_string(&ini_path).unwrap_or_default();

    let loaded = find_php_binary(&base)
        .map(|bin| query_loaded_modules(&bin, &base))
        .unwrap_or_default();
    let dynamic = scan_dynamic_extensions(&base);
    let ini_enabled = parse_ini_enabled_extensions(&ini_content);

    let mut all_names: BTreeMap<String, ()> = BTreeMap::new();
    for &core in LARAVEL_CORE_EXTENSIONS {
        all_names.insert(core.to_string(), ());
    }
    for name in &loaded {
        all_names.insert(name.clone(), ());
    }
    for name in &dynamic {
        all_names.insert(name.clone(), ());
    }

    let mut extensions: Vec<PhpExtensionInfo> = all_names
        .into_keys()
        .map(|name| {
            let is_loaded = loaded.contains(&name);
            let is_dynamic = dynamic.contains(&name);
            let is_enabled_ini = ini_enabled.contains(&name);
            let built_in = is_loaded && !is_dynamic && !is_enabled_ini;
            PhpExtensionInfo {
                is_laravel_core: LARAVEL_CORE_EXTENSIONS.contains(&name.as_str()),
                is_zend: ZEND_EXTENSIONS.contains(&name.as_str()),
                name,
                loaded: is_loaded,
                built_in,
                available_dynamic: is_dynamic,
                enabled_in_ini: is_enabled_ini,
            }
        })
        .collect();

    // Sort Laravel core extensions first, then alphabetically
    extensions.sort_by(|a, b| {
        b.is_laravel_core
            .cmp(&a.is_laravel_core)
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(PhpVersionDetails {
        version: version.to_string(),
        ini_path: ini_path.to_string_lossy().to_string(),
        extensions,
        settings: parse_ini_settings(&ini_content),
    })
}

pub fn toggle_php_extension(
    version: &str,
    ext_name: &str,
    enable: bool,
) -> Result<PhpVersionDetails, String> {
    let clean_ext = validate_ext_name(ext_name)?;
    let base = safe_runtime_install_dir("php", version)?;
    if !base.is_dir() {
        return Err(format!("PHP {} is not installed", version));
    }
    let ini_path = ensure_php_ini(&base)?;
    let content = fs::read_to_string(&ini_path).unwrap_or_default();
    let updated = toggle_extension_in_ini_str(&content, &clean_ext, enable);
    write_ini_atomic(&ini_path, &updated)?;
    inspect_php_version(version)
}

pub fn update_php_ini_settings(
    version: &str,
    settings: PhpIniSettings,
) -> Result<PhpVersionDetails, String> {
    let clean_settings = validate_php_ini_settings(&settings)?;
    let base = safe_runtime_install_dir("php", version)?;
    if !base.is_dir() {
        return Err(format!("PHP {} is not installed", version));
    }
    let ini_path = ensure_php_ini(&base)?;
    let content = fs::read_to_string(&ini_path).unwrap_or_default();
    let updated = apply_ini_settings_to_str(&content, &clean_settings);
    write_ini_atomic(&ini_path, &updated)?;
    inspect_php_version(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_extensions_and_zend_extensions_in_ini() {
        let initial = ";extension=pdo_mysql\n;extension=gd\n";
        let enabled = toggle_extension_in_ini_str(initial, "pdo_mysql", true);
        assert!(enabled.contains("extension=pdo_mysql"));
        assert!(parse_ini_enabled_extensions(&enabled).contains("pdo_mysql"));

        let with_xdebug = toggle_extension_in_ini_str(&enabled, "xdebug", true);
        assert!(with_xdebug.contains("zend_extension=xdebug"));

        let disabled = toggle_extension_in_ini_str(&with_xdebug, "pdo_mysql", false);
        assert!(!parse_ini_enabled_extensions(&disabled).contains("pdo_mysql"));
    }

    #[test]
    fn updates_and_parses_php_ini_directives() {
        let initial = "memory_limit = 128M\n;upload_max_filesize = 2M\n";
        let next = PhpIniSettings {
            memory_limit: "1G".to_string(),
            upload_max_filesize: "128M".to_string(),
            post_max_size: "128M".to_string(),
            max_execution_time: "300".to_string(),
            opcache_enable: false,
        };
        let updated = apply_ini_settings_to_str(initial, &next);
        let parsed = parse_ini_settings(&updated);
        assert_eq!(parsed.memory_limit, "1G");
        assert_eq!(parsed.upload_max_filesize, "128M");
        assert_eq!(parsed.post_max_size, "128M");
        assert_eq!(parsed.max_execution_time, "300");
        assert!(!parsed.opcache_enable);
    }

    #[test]
    fn validates_php_extension_names_and_ini_values() {
        assert_eq!(validate_ext_name("php_pdo_mysql.dll").unwrap(), "pdo_mysql");
        assert!(validate_ext_name("bad\nmemory_limit=9G").is_err());
        assert!(validate_ext_name("../evil.so").is_err());

        let valid = PhpIniSettings {
            memory_limit: "-1".to_string(),
            upload_max_filesize: "64M".to_string(),
            post_max_size: "64M".to_string(),
            max_execution_time: "120".to_string(),
            opcache_enable: true,
        };
        assert!(validate_php_ini_settings(&valid).is_ok());

        let mut bad_upload = valid.clone();
        bad_upload.upload_max_filesize = "-1".to_string();
        assert!(validate_php_ini_settings(&bad_upload).is_err());

        let mut bad_exec = valid;
        bad_exec.max_execution_time = "30\nextension=evil".to_string();
        assert!(validate_php_ini_settings(&bad_exec).is_err());
    }

    #[test]
    fn bootstraps_and_repairs_windows_php_ini_with_openssl_and_ext_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let php_dir = tmp.path();
        let ext_dir = php_dir.join("ext");
        fs::create_dir_all(&ext_dir).unwrap();
        fs::write(ext_dir.join("php_openssl.dll"), b"").unwrap();
        fs::write(ext_dir.join("php_curl.dll"), b"").unwrap();
        fs::write(ext_dir.join("php_mbstring.dll"), b"").unwrap();
        fs::write(ext_dir.join("php_pdo_mysql.dll"), b"").unwrap();

        // Simulate official Windows php.ini-development where extension_dir & extensions are commented out
        let dev_ini = "; On windows:\n;extension_dir = \"ext\"\n;extension=curl\n;extension=mbstring\n;extension=openssl\n;extension=pdo_mysql\n;memory_limit = 128M\n";
        fs::write(php_dir.join("php.ini-development"), dev_ini).unwrap();

        let ini_path = ensure_php_ini(php_dir).unwrap();
        let content = fs::read_to_string(&ini_path).unwrap();
        assert!(has_active_directive(&content, "extension_dir"));
        let enabled = parse_ini_enabled_extensions(&content);
        assert!(enabled.contains("openssl"));
        assert!(enabled.contains("curl"));
        assert!(enabled.contains("mbstring"));
        assert!(enabled.contains("pdo_mysql"));

        // Simulate a previously broken php.ini generated before this fix (commented extension_dir, 0 extensions)
        fs::write(&ini_path, dev_ini).unwrap();
        ensure_php_ini(php_dir).unwrap();
        let repaired = fs::read_to_string(&ini_path).unwrap();
        assert!(has_active_directive(&repaired, "extension_dir"));
        assert!(parse_ini_enabled_extensions(&repaired).contains("openssl"));
    }

    #[test]
    fn normalize_ext_name_handles_so_prefix_and_paths() {
        assert_eq!(normalize_ext_name("php_xdebug.so"), "xdebug");
        assert_eq!(normalize_ext_name("php_opcache"), "opcache");
        assert_eq!(normalize_ext_name("php_pdo_mysql.dll"), "pdo_mysql");
        assert_eq!(normalize_ext_name("/ext/php_redis.so"), "redis");
        assert_eq!(normalize_ext_name(r#"C:\php\ext\php_gd.dll"#), "gd");
        assert_eq!(normalize_ext_name("Zend OPcache"), "opcache");
    }

    #[test]
    fn dedupes_php_ini_development_mysqli_and_respects_user_disable_all() {
        let tmp = tempfile::tempdir().unwrap();
        let php_dir = tmp.path();
        let ext_dir = php_dir.join("ext");
        fs::create_dir_all(&ext_dir).unwrap();
        fs::write(ext_dir.join("php_mysqli.dll"), b"").unwrap();
        fs::write(ext_dir.join("php_openssl.dll"), b"").unwrap();

        // Real php.ini-development layout: both extension_dir (Unix & Windows) and extension=mysqli appear twice
        let dev_ini = "\
;extension_dir = \"./\"
; On windows:
;extension_dir = \"ext\"
; If you wish to use mysqli:
;extension=mysqli
; ...
;extension=openssl
;extension=mysqli
";
        fs::write(php_dir.join("php.ini-development"), dev_ini).unwrap();
        let ini_path = ensure_php_ini(php_dir).unwrap();
        let content = fs::read_to_string(&ini_path).unwrap();

        // Only one extension=mysqli and one extension_dir should be active
        assert_eq!(
            content
                .lines()
                .filter(|l| l.trim() == "extension=mysqli")
                .count(),
            1
        );
        assert_eq!(
            content
                .lines()
                .filter(|l| !l.trim().starts_with(';') && l.trim().starts_with("extension_dir"))
                .count(),
            1
        );

        // User explicitly disables all extensions -> ensure_php_ini must NOT re-enable them
        let user_disabled = toggle_extension_in_ini_str(&content, "mysqli", false);
        let user_disabled = toggle_extension_in_ini_str(&user_disabled, "openssl", false);
        fs::write(&ini_path, &user_disabled).unwrap();
        ensure_php_ini(php_dir).unwrap();
        let after = fs::read_to_string(&ini_path).unwrap();
        assert!(parse_ini_enabled_extensions(&after).is_empty());

        // Duplicate active extension lines get repaired cleanly on launch
        let dup_broken = format!("{}\nextension=mysqli\nextension=mysqli\n", user_disabled);
        fs::write(&ini_path, dup_broken).unwrap();
        ensure_php_ini(php_dir).unwrap();
        let repaired = fs::read_to_string(&ini_path).unwrap();
        assert_eq!(
            repaired
                .lines()
                .filter(|l| l.trim() == "extension=mysqli")
                .count(),
            1
        );
    }

    #[test]
    fn apply_ini_settings_overrides_duplicate_directives() {
        let initial = "\
;memory_limit = 128M
memory_limit = 64M
memory_limit = 256M
;opcache.enable = 0
opcache.enable = \"1\"
";
        let next = PhpIniSettings {
            memory_limit: "512M".to_string(),
            upload_max_filesize: "128M".to_string(),
            post_max_size: "128M".to_string(),
            max_execution_time: "300".to_string(),
            opcache_enable: false,
        };
        let updated = apply_ini_settings_to_str(initial, &next);
        let parsed = parse_ini_settings(&updated);
        assert_eq!(parsed.memory_limit, "512M");
        assert!(!parsed.opcache_enable);
        assert_eq!(
            updated
                .lines()
                .filter(|l| !l.trim().starts_with(';') && l.trim().starts_with("memory_limit"))
                .count(),
            1
        );
    }
}
