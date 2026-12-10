use crate::config::workbench_home;
use crate::manifests::compare_semver;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
#[cfg(target_os = "windows")]
use std::fs::{self, File};
#[cfg(target_os = "windows")]
use std::io::Write;
#[cfg(target_os = "windows")]
use std::process::Command;

/// Minimum Visual C++ 2015–2022 Redistributable (x64) version required by VS17 PHP 8.3–8.6 builds on Windows.
pub const REQUIRED_VC_REDIST_VERSION: &str = "14.44";

/// Official Microsoft evergreen download URL for the Visual C++ 2015–2022 Redistributable (x64).
pub const VC_REDIST_X64_URL: &str = "https://aka.ms/vs/17/release/vc_redist.x64.exe";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VcRedistStatus {
    pub applicable: bool,
    pub installed: bool,
    pub compatible: bool,
    pub installed_version: Option<String>,
    pub required_version: String,
    pub download_url: String,
}

/// Normalizes Windows DLL / Registry version strings such as:
/// - `"v14.44.35211.00"` -> `Some("14.44.35211")`
/// - `"14.29.30133.0 built by: vcwrkspc"` -> `Some("14.29.30133")`
/// - `"14, 44, 35211, 0"` -> `Some("14.44.35211")`
pub fn parse_vc_version(raw: &str) -> Option<String> {
    let mut normalized = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ',' {
            while normalized.ends_with([' ', '\t']) {
                normalized.pop();
            }
            normalized.push('.');
            while chars.peek().is_some_and(|n| *n == ' ' || *n == '\t') {
                chars.next();
            }
        } else {
            normalized.push(c);
        }
    }
    for token in normalized.split_whitespace() {
        let cleaned = token
            .trim()
            .trim_start_matches(['v', 'V'])
            .trim_end_matches('.');
        let parts: Vec<&str> = cleaned
            .split('.')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() >= 2
            && parts[0].chars().all(|c| c.is_ascii_digit())
            && parts[1].chars().all(|c| c.is_ascii_digit())
        {
            let numeric: Vec<u64> = parts
                .iter()
                .take(3)
                .map_while(|p| p.parse::<u64>().ok())
                .collect();
            if numeric.len() >= 2 {
                return Some(
                    numeric
                        .iter()
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join("."),
                );
            }
        }
    }
    None
}

pub fn is_vc_version_compatible(installed: Option<&str>) -> bool {
    let Some(ver) = installed else {
        return false;
    };
    compare_semver(ver, REQUIRED_VC_REDIST_VERSION) != Ordering::Less
}

#[cfg(target_os = "windows")]
fn probe_windows_vcruntime_version() -> Option<String> {
    use std::os::windows::process::CommandExt;

    // 1. Primary ground truth: check the actual System32\VCRUNTIME140.dll FileVersion (what PHP checks at startup)
    let dll_path = std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("C:\\Windows"))
        .join("System32\\VCRUNTIME140.dll");

    if dll_path.is_file() {
        let mut ps = Command::new("powershell");
        ps.creation_flags(0x08000000);
        ps.env("WB_VC_DLL", &dll_path);
        if let Ok(out) = ps
            .args([
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-Command",
                "(Get-Item -LiteralPath $env:WB_VC_DLL).VersionInfo.FileVersion",
            ])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(ver) = parse_vc_version(&text) {
                    return Some(ver);
                }
            }
        }
    }

    // 2. Fallback: query the Visual C++ Redistributable x64 registry key
    let mut reg = Command::new("reg");
    reg.creation_flags(0x08000000);
    if let Ok(out) = reg
        .args([
            "query",
            "HKLM\\SOFTWARE\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64",
            "/v",
            "Version",
        ])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if line.to_ascii_lowercase().contains("version") {
                    if let Some(ver) = parse_vc_version(line) {
                        return Some(ver);
                    }
                }
            }
        }
    }

    None
}

pub fn get_vc_redist_status() -> VcRedistStatus {
    #[cfg(target_os = "windows")]
    {
        let installed_version = probe_windows_vcruntime_version();
        let installed = installed_version.is_some();
        let compatible = is_vc_version_compatible(installed_version.as_deref());
        VcRedistStatus {
            applicable: true,
            installed,
            compatible,
            installed_version,
            required_version: REQUIRED_VC_REDIST_VERSION.to_string(),
            download_url: VC_REDIST_X64_URL.to_string(),
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        VcRedistStatus {
            applicable: false,
            installed: true,
            compatible: true,
            installed_version: None,
            required_version: REQUIRED_VC_REDIST_VERSION.to_string(),
            download_url: VC_REDIST_X64_URL.to_string(),
        }
    }
}

pub async fn install_vc_redist() -> Result<VcRedistStatus, String> {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = workbench_home();
        Ok(get_vc_redist_status())
    }

    #[cfg(target_os = "windows")]
    {
        use futures_util::StreamExt;
        use std::os::windows::process::CommandExt;

        let cache_dir = workbench_home().join("cache");
        fs::create_dir_all(&cache_dir)
            .map_err(|e| format!("Failed creating cache dir: {}", e))?;
        let installer_path = cache_dir.join("vc_redist.x64.exe");

        let client = reqwest::Client::builder()
            .user_agent(format!("Workbench/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| format!("HTTP client error: {}", e))?;

        let resp = client
            .get(VC_REDIST_X64_URL)
            .send()
            .await
            .map_err(|e| format!("Failed downloading Visual C++ Redistributable: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!(
                "Microsoft VC++ Redistributable download returned HTTP {}",
                resp.status()
            ));
        }

        let mut file = File::create(&installer_path)
            .map_err(|e| format!("Failed creating installer file: {}", e))?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| format!("Download stream error: {}", e))?;
            file.write_all(&chunk)
                .map_err(|e| format!("Disk write error: {}", e))?;
        }
        drop(file);

        let ps_runner = "$exe = $env:WB_VC_EXE; \
             $sig = Get-AuthenticodeSignature -FilePath $exe; \
             if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notmatch 'Microsoft Corporation') { exit 91 }; \
             try { \
               $p = Start-Process -FilePath $exe -ArgumentList @('/install', '/passive', '/norestart') -Verb RunAs -Wait -PassThru; \
               exit $p.ExitCode \
             } catch { exit 1223 }";

        let installer_for_cleanup = installer_path.clone();
        let exit_code = tokio::task::spawn_blocking(move || -> Result<i32, String> {
            let mut cmd = Command::new("powershell");
            cmd.creation_flags(0x08000000);
            cmd.env("WB_VC_EXE", &installer_for_cleanup);
            let out = cmd
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", ps_runner])
                .output()
                .map_err(|e| format!("Failed launching VC++ Redistributable installer: {}", e))?;
            let _ = fs::remove_file(&installer_for_cleanup);
            Ok(out.status.code().unwrap_or(1))
        })
        .await
        .map_err(|e| format!("VC++ Redistributable install task failed: {}", e))??;

        match exit_code {
            // 0 = success, 3010 = success (reboot recommended), 1638 = newer version already installed
            0 | 3010 | 1638 => {
                let status = tokio::task::spawn_blocking(get_vc_redist_status)
                    .await
                    .map_err(|e| format!("Failed verifying VC++ runtime: {}", e))?;
                Ok(status)
            }
            91 => Err(
                "Downloaded Visual C++ Redistributable failed Microsoft signature verification."
                    .to_string(),
            ),
            1223 | 1602 => {
                Err("Administrator permission was cancelled or installation was aborted.".to_string())
            }
            other => Err(format!(
                "Microsoft Visual C++ Redistributable installer exited with code {}.",
                other
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_vcruntime_versions() {
        assert_eq!(
            parse_vc_version("v14.44.35211.00"),
            Some("14.44.35211".to_string())
        );
        assert_eq!(
            parse_vc_version("14.29.30133.0 built by: vcwrkspc"),
            Some("14.29.30133".to_string())
        );
        assert_eq!(
            parse_vc_version("    Version    REG_SZ    v14.44.35211.00"),
            Some("14.44.35211".to_string())
        );
        assert_eq!(
            parse_vc_version("14, 44, 35211, 0"),
            Some("14.44.35211".to_string())
        );
        assert_eq!(
            parse_vc_version("14,44,35211,0"),
            Some("14.44.35211".to_string())
        );
        assert_eq!(
            parse_vc_version("14 , 44 , 35211 , 0"),
            Some("14.44.35211".to_string())
        );
        assert_eq!(parse_vc_version("not a version"), None);
    }

    #[test]
    fn evaluates_vcruntime_compatibility() {
        assert!(!is_vc_version_compatible(None));
        assert!(!is_vc_version_compatible(Some("14.29.30133")));
        assert!(!is_vc_version_compatible(Some("14.40.33810")));
        assert!(is_vc_version_compatible(Some("14.44")));
        assert!(is_vc_version_compatible(Some("14.44.35211")));
        assert!(is_vc_version_compatible(Some("14.50.0")));
    }
}
