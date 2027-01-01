use crate::config::workbench_home;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

static SHARED_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// Returns a shared, connection-pooled `reqwest::Client` (reusing TLS root certs and HTTP/2 pools).
pub fn shared_http_client() -> Result<&'static reqwest::Client, String> {
    if let Some(c) = SHARED_HTTP_CLIENT.get() {
        return Ok(c);
    }
    let client = reqwest::Client::builder()
        .user_agent(format!("Workbench/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;
    Ok(SHARED_HTTP_CLIENT.get_or_init(|| client))
}

pub const MAX_SUPPORTED_SCHEMA_VERSION: u32 = 2;

const DEFAULT_MANIFEST_BASE_URL: &str = match option_env!("WORKBENCH_MANIFEST_BASE_URL") {
    Some(u) => u,
    None => "https://raw.githubusercontent.com/aquinasm/workbench/manifests",
};

/// 64-character hex-encoded Ed25519 public key used to verify signed remote manifests.
/// Set at build time via `WORKBENCH_MANIFEST_PUBKEY=<64-hex-chars>`.
const EMBEDDED_MANIFEST_PUBKEY_HEX: Option<&str> = option_env!("WORKBENCH_MANIFEST_PUBKEY");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimesManifestFile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub runtimes: Vec<ManifestRuntime>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestRuntime {
    pub tool: String,
    #[serde(default)]
    pub series: Option<String>,
    pub version: String,
    pub label: String,
    pub channel: String,
    pub size_hint_mb: u64,
    pub targets: HashMap<String, ManifestTarget>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestTarget {
    pub url: String,
    pub format: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub strip_components: usize,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServicesManifestFile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub services: Vec<ManifestService>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestService {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub series: Option<String>,
    pub version: String,
    pub description: String,
    pub default_port: u16,
    pub size_hint_mb: u64,
    pub targets: HashMap<String, ServiceTarget>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceTarget {
    pub url: String,
    pub format: String,
    #[serde(default)]
    pub strip_components: usize,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogSyncStatus {
    pub synced: bool,
    pub runtimes_count: usize,
    pub services_count: usize,
    pub generated_at: Option<String>,
    pub signature_verified: bool,
    pub error: Option<String>,
}

fn default_schema_version() -> u32 {
    1
}

/// Static display metadata for built-in services so offline startup still shows
/// disk-installed and host-detected services without bundling any version/URL manifest.
pub struct BuiltinServiceMeta {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub default_port: u16,
}

pub const BUILTIN_SERVICES: &[BuiltinServiceMeta] = &[
    BuiltinServiceMeta {
        id: "caddy",
        name: "Caddy",
        description: "Modern web server with automatic local HTTPS & reverse proxy",
        default_port: 8080,
    },
    BuiltinServiceMeta {
        id: "phpmyadmin",
        name: "phpMyAdmin",
        description: "Web administration interface for all running MariaDB instances",
        default_port: 8088,
    },
    BuiltinServiceMeta {
        id: "mariadb",
        name: "MariaDB",
        description: "MariaDB relational database with isolated per-series data directory",
        default_port: 3306,
    },
    BuiltinServiceMeta {
        id: "postgresql",
        name: "PostgreSQL",
        description: "PostgreSQL object-relational database with isolated per-major data directory",
        default_port: 5432,
    },
    BuiltinServiceMeta {
        id: "redis",
        name: "Redis",
        description: "In-memory cache & queue broker for Laravel Horizon / queues",
        default_port: 6379,
    },
    BuiltinServiceMeta {
        id: "apache",
        name: "Apache HTTP",
        description: "Apache HTTP Server with full .htaccess support for PHP/Laravel apps",
        default_port: 8081,
    },
];

pub fn manifests_cache_dir() -> PathBuf {
    workbench_home().join("cache").join("manifests")
}

pub fn manifest_base_url() -> String {
    #[cfg(any(debug_assertions, test))]
    if let Ok(custom) = std::env::var("WORKBENCH_MANIFEST_BASE_URL") {
        let trimmed = custom.trim().trim_end_matches('/');
        if trimmed.starts_with("https://") {
            return trimmed.to_string();
        }
    }
    DEFAULT_MANIFEST_BASE_URL.trim_end_matches('/').to_string()
}

/// Computes the release line ("series") for a runtime or service version.
/// - `node` / `caddy` / `redis` / `postgresql` -> major (`24.22.3` -> `24`, `17.12` -> `17`)
/// - `php` / `composer` / `flutter` / `mariadb` / `apache` / `phpmyadmin` -> major.minor (`8.4.23` -> `8.4`)
pub fn series_of(kind: &str, version: &str) -> String {
    let clean = version.trim().trim_start_matches(['v', 'V']);
    let mut parts = clean.split('.');
    let major = parts.next().unwrap_or(clean);
    let minor = parts.next();
    match kind {
        "node" | "pnpm" | "caddy" | "redis" | "postgresql" => major.to_string(),
        _ => match minor {
            Some(m) if !m.is_empty() => format!("{}.{}", major, m),
            _ => major.to_string(),
        },
    }
}

pub fn compare_semver(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches(['v', 'V'])
            .split('.')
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

fn decode_hex(hex: &str) -> Result<Vec<u8>, String> {
    let cleaned = hex.trim();
    if !cleaned.len().is_multiple_of(2) {
        return Err("Invalid hex length".to_string());
    }
    let mut bytes = Vec::with_capacity(cleaned.len() / 2);
    for chunk in cleaned.as_bytes().as_chunks::<2>().0 {
        let s = std::str::from_utf8(chunk).map_err(|_| "Invalid UTF-8 in hex".to_string())?;
        let val = u8::from_str_radix(s, 16).map_err(|_| "Invalid hex character".to_string())?;
        bytes.push(val);
    }
    Ok(bytes)
}

/// Verifies an Ed25519 detached hex signature against `payload` using `pubkey_hex`.
pub fn verify_ed25519_hex(payload: &[u8], sig_hex: &str, pubkey_hex: &str) -> Result<(), String> {
    let pk_bytes = decode_hex(pubkey_hex).map_err(|e| format!("Invalid public key hex: {}", e))?;
    let pk_arr: [u8; 32] = pk_bytes
        .try_into()
        .map_err(|_| "Ed25519 public key must be 32 bytes (64 hex chars)".to_string())?;
    let verifying_key = VerifyingKey::from_bytes(&pk_arr)
        .map_err(|e| format!("Invalid Ed25519 public key: {}", e))?;

    let sig_bytes = decode_hex(sig_hex).map_err(|e| format!("Invalid signature hex: {}", e))?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "Ed25519 signature must be 64 bytes (128 hex chars)".to_string())?;
    let signature = Signature::from_bytes(&sig_arr);

    verifying_key
        .verify(payload, &signature)
        .map_err(|_| "Manifest Ed25519 signature verification failed".to_string())
}

fn active_pubkey_hex() -> Option<String> {
    #[cfg(any(debug_assertions, test))]
    if let Ok(env_pk) = std::env::var("WORKBENCH_MANIFEST_PUBKEY") {
        let trimmed = env_pk.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    EMBEDDED_MANIFEST_PUBKEY_HEX
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn validate_runtimes_manifest_bytes(bytes: &[u8]) -> Result<RuntimesManifestFile, String> {
    let parsed: RuntimesManifestFile = serde_json::from_slice(bytes)
        .map_err(|e| format!("Invalid remote manifest JSON: {}", e))?;
    if parsed.schema_version > MAX_SUPPORTED_SCHEMA_VERSION {
        return Err(
            "Remote manifest requires a newer version of Workbench. Please update Workbench."
                .to_string(),
        );
    }
    Ok(parsed)
}

fn validate_services_manifest_bytes(bytes: &[u8]) -> Result<ServicesManifestFile, String> {
    let parsed: ServicesManifestFile = serde_json::from_slice(bytes)
        .map_err(|e| format!("Invalid remote manifest JSON: {}", e))?;
    if parsed.schema_version > MAX_SUPPORTED_SCHEMA_VERSION {
        return Err(
            "Remote manifest requires a newer version of Workbench. Please update Workbench."
                .to_string(),
        );
    }
    Ok(parsed)
}

fn write_atomic_file(dir: &std::path::Path, prefix: &str, dest: &std::path::Path, data: &[u8]) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.{}.{}.tmp", prefix, std::process::id(), seq));
    if let Err(e) = fs::write(&tmp, data) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed writing temp manifest cache: {}", e));
    }
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed committing cached {}: {}", prefix, e));
    }
    Ok(())
}

async fn fetch_and_cache_manifest(
    client: &reqwest::Client,
    name: &str,
    validate: fn(&[u8]) -> Result<(), String>,
) -> Result<(Vec<u8>, bool), String> {
    let base = manifest_base_url();
    let json_url = format!("{}/{}.json", base, name);
    let sig_url = format!("{}/{}.json.sig", base, name);

    let cache_dir = manifests_cache_dir();
    fs::create_dir_all(&cache_dir)
        .map_err(|e| format!("Failed creating manifest cache dir: {}", e))?;

    let json_path = cache_dir.join(format!("{}.json", name));
    let sig_path = cache_dir.join(format!("{}.json.sig", name));
    let etag_path = cache_dir.join(format!("{}.etag", name));

    let pubkey_opt = active_pubkey_hex();

    for attempt in 0..2 {
        let mut req = client.get(&json_url).timeout(Duration::from_secs(45));
        let can_use_etag =
            attempt == 0 && json_path.is_file() && (pubkey_opt.is_none() || sig_path.is_file());
        if can_use_etag {
            if let Ok(etag) = fs::read_to_string(&etag_path) {
                let trimmed = etag.trim();
                if !trimmed.is_empty() {
                    req = req.header("If-None-Match", trimmed);
                }
            }
        }

        let resp = req
            .send()
            .await
            .map_err(|e| format!("Failed fetching {}: {}", json_url, e))?;

        if resp.status() == reqwest::StatusCode::NOT_MODIFIED && json_path.is_file() {
            let cached_res: Result<(Vec<u8>, bool), String> = (|| {
                let cached = fs::read(&json_path)
                    .map_err(|e| format!("Failed reading cached {}.json: {}", name, e))?;
                let mut verified = false;
                if let Some(ref pk) = pubkey_opt {
                    let sig_hex = fs::read_to_string(&sig_path)
                        .map_err(|_| format!("Missing cached signature for {}.json", name))?;
                    verify_ed25519_hex(&cached, &sig_hex, pk)?;
                    verified = true;
                }
                validate(&cached)?;
                Ok((cached, verified))
            })();
            match cached_res {
                Ok(pair) => return Ok(pair),
                Err(_) if attempt == 0 => {
                    let _ = fs::remove_file(&etag_path);
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        if !resp.status().is_success() {
            return Err(format!("Manifest {} returned HTTP {}", json_url, resp.status()));
        }

        let new_etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let payload = resp
            .bytes()
            .await
            .map_err(|e| format!("Failed reading {} body: {}", json_url, e))?
            .to_vec();

        let mut sig_hex_opt: Option<String> = None;
        let mut verified = false;

        if let Some(ref pk) = pubkey_opt {
            let sig_resp = client
                .get(&sig_url)
                .timeout(Duration::from_secs(45))
                .send()
                .await
                .map_err(|e| format!("Failed fetching signature {}: {}", sig_url, e))?;
            if !sig_resp.status().is_success() {
                return Err(format!(
                    "Manifest signature {} returned HTTP {}",
                    sig_url,
                    sig_resp.status()
                ));
            }
            let sig_hex = sig_resp
                .text()
                .await
                .map_err(|e| format!("Failed reading signature {}: {}", sig_url, e))?;
            verify_ed25519_hex(&payload, &sig_hex, pk)?;
            sig_hex_opt = Some(sig_hex);
            verified = true;
        }

        // Validate JSON and schema_version before touching the cached manifest on disk.
        validate(&payload)?;

        if let Some(sig_hex) = sig_hex_opt {
            write_atomic_file(&cache_dir, &format!("{}.sig", name), &sig_path, sig_hex.as_bytes())?;
        }
        write_atomic_file(&cache_dir, name, &json_path, &payload)?;
        if let Some(etag) = new_etag {
            let _ = write_atomic_file(&cache_dir, &format!("{}.etag", name), &etag_path, etag.as_bytes());
        }

        return Ok((payload, verified));
    }

    Err(format!("Failed fetching {}", json_url))
}

/// Fetches and verifies both remote manifests (`runtimes.json` and `services.json`),
/// updating `~/.workbench/cache/manifests/`.
pub async fn refresh_remote_manifests() -> CatalogSyncStatus {
    let client = match shared_http_client() {
        Ok(c) => c,
        Err(e) => {
            return CatalogSyncStatus {
                synced: false,
                runtimes_count: 0,
                services_count: 0,
                generated_at: None,
                signature_verified: false,
                error: Some(e),
            };
        }
    };

    let rt_res = fetch_and_cache_manifest(client, "runtimes", |b| {
        validate_runtimes_manifest_bytes(b).map(|_| ())
    })
    .await;
    let svc_res = fetch_and_cache_manifest(client, "services", |b| {
        validate_services_manifest_bytes(b).map(|_| ())
    })
    .await;

    match (rt_res, svc_res) {
        (Ok((rt_bytes, rt_ver)), Ok((svc_bytes, svc_ver))) => {
            let rt_parsed = validate_runtimes_manifest_bytes(&rt_bytes);
            let svc_parsed = validate_services_manifest_bytes(&svc_bytes);
            match (rt_parsed, svc_parsed) {
                (Ok(rt), Ok(svc)) => CatalogSyncStatus {
                    synced: true,
                    runtimes_count: rt.runtimes.len(),
                    services_count: svc.services.len(),
                    generated_at: rt.generated_at.or(svc.generated_at),
                    signature_verified: rt_ver && svc_ver,
                    error: None,
                },
                (Err(e), _) | (_, Err(e)) => CatalogSyncStatus {
                    synced: false,
                    runtimes_count: 0,
                    services_count: 0,
                    generated_at: None,
                    signature_verified: false,
                    error: Some(e),
                },
            }
        }
        (Err(e), _) | (_, Err(e)) => {
            let cached_rt = load_cached_runtimes_manifest();
            let cached_svc = load_cached_services_manifest();
            CatalogSyncStatus {
                synced: false,
                runtimes_count: cached_rt.runtimes.len(),
                services_count: cached_svc.services.len(),
                generated_at: cached_rt.generated_at.or(cached_svc.generated_at),
                signature_verified: false,
                error: Some(e),
            }
        }
    }
}

/// Loads the verified local cache of `runtimes.json` from an explicit cache directory.
pub(crate) fn load_cached_runtimes_manifest_from_dir(cache_dir: &Path) -> RuntimesManifestFile {
    let path = cache_dir.join("runtimes.json");
    let Ok(bytes) = fs::read(&path) else {
        return RuntimesManifestFile::default();
    };
    if let Some(pk) = active_pubkey_hex() {
        let sig_path = cache_dir.join("runtimes.json.sig");
        let Ok(sig_hex) = fs::read_to_string(&sig_path) else {
            return RuntimesManifestFile::default();
        };
        if verify_ed25519_hex(&bytes, &sig_hex, &pk).is_err() {
            return RuntimesManifestFile::default();
        }
    }
    match serde_json::from_slice::<RuntimesManifestFile>(&bytes) {
        Ok(m) if m.schema_version <= MAX_SUPPORTED_SCHEMA_VERSION => m,
        _ => RuntimesManifestFile::default(),
    }
}

/// Loads the verified local cache of `runtimes.json` (no bundled fallback).
/// Returns an empty manifest when offline with no prior cache so disk-installed runtimes still work.
pub fn load_cached_runtimes_manifest() -> RuntimesManifestFile {
    load_cached_runtimes_manifest_from_dir(&manifests_cache_dir())
}

/// Loads the verified local cache of `services.json` from an explicit cache directory.
pub(crate) fn load_cached_services_manifest_from_dir(cache_dir: &Path) -> ServicesManifestFile {
    let path = cache_dir.join("services.json");
    let Ok(bytes) = fs::read(&path) else {
        return ServicesManifestFile::default();
    };
    if let Some(pk) = active_pubkey_hex() {
        let sig_path = cache_dir.join("services.json.sig");
        let Ok(sig_hex) = fs::read_to_string(&sig_path) else {
            return ServicesManifestFile::default();
        };
        if verify_ed25519_hex(&bytes, &sig_hex, &pk).is_err() {
            return ServicesManifestFile::default();
        }
    }
    match serde_json::from_slice::<ServicesManifestFile>(&bytes) {
        Ok(m) if m.schema_version <= MAX_SUPPORTED_SCHEMA_VERSION => m,
        _ => ServicesManifestFile::default(),
    }
}

/// Loads the verified local cache of `services.json` (no bundled fallback).
/// Returns an empty manifest when offline with no prior cache so disk-installed services still work.
pub fn load_cached_services_manifest() -> ServicesManifestFile {
    load_cached_services_manifest_from_dir(&manifests_cache_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn ed25519_manifest_signature_verifies_and_rejects_tampering() {
        let secret_bytes: [u8; 32] = [7u8; 32];
        let signing_key = SigningKey::from_bytes(&secret_bytes);
        let pubkey_hex: String = signing_key
            .verifying_key()
            .to_bytes()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();

        let payload = br#"{"schema_version":2,"runtimes":[]}"#;
        let sig = signing_key.sign(payload);
        let sig_hex: String = sig.to_bytes().iter().map(|b| format!("{:02x}", b)).collect();

        assert!(verify_ed25519_hex(payload, &sig_hex, &pubkey_hex).is_ok());
        assert!(verify_ed25519_hex(b"tampered", &sig_hex, &pubkey_hex).is_err());
    }

    #[test]
    fn computes_series_and_compares_semver() {
        assert_eq!(series_of("php", "8.4.23"), "8.4");
        assert_eq!(series_of("mariadb", "12.3.4"), "12.3");
        assert_eq!(series_of("postgresql", "17.12"), "17");
        assert_eq!(series_of("node", "24.22.3"), "24");
        assert_eq!(series_of("pnpm", "12.31.0"), "12");
        assert_eq!(series_of("caddy", "2.11.9"), "2");
        assert_eq!(
            compare_semver("8.4.24", "8.4.23"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_semver("12.3.10", "12.3.4"),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn validates_manifest_schema_version_and_decode_hex() {
        let too_new = br#"{"schema_version":99,"runtimes":[]}"#;
        assert!(validate_runtimes_manifest_bytes(too_new).is_err());

        let too_new_svc = br#"{"schema_version":99,"services":[]}"#;
        assert!(validate_services_manifest_bytes(too_new_svc).is_err());

        let valid = br#"{"schema_version":2,"runtimes":[]}"#;
        assert!(validate_runtimes_manifest_bytes(valid).is_ok());

        assert!(decode_hex("abc").is_err());
        assert!(decode_hex("zzzz").is_err());
        assert_eq!(decode_hex("0aFF").unwrap(), vec![0x0a, 0xff]);
    }

    #[test]
    fn manifest_loader_from_dir_handles_missing_corrupt_and_future_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = load_cached_runtimes_manifest_from_dir(tmp.path());
        assert!(empty.runtimes.is_empty());

        fs::write(tmp.path().join("runtimes.json"), b"{not valid json").unwrap();
        assert!(load_cached_runtimes_manifest_from_dir(tmp.path())
            .runtimes
            .is_empty());

        fs::write(
            tmp.path().join("runtimes.json"),
            br#"{"schema_version":99,"runtimes":[]}"#,
        )
        .unwrap();
        let rejected = load_cached_runtimes_manifest_from_dir(tmp.path());
        assert!(rejected.schema_version <= MAX_SUPPORTED_SCHEMA_VERSION);
    }
}
