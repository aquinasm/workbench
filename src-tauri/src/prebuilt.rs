use flate2::read::GzDecoder;
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use tar::Archive;

#[derive(Debug, Default, Deserialize)]
struct BrewFormulaVariation {
    #[serde(default)]
    dependencies: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct BrewFormulaApi {
    name: String,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    variations: HashMap<String, BrewFormulaVariation>,
    bottle: Option<BrewBottleWrapper>,
}

#[derive(Debug, Deserialize)]
struct BrewBottleWrapper {
    stable: Option<BrewBottleStable>,
}

#[derive(Debug, Deserialize)]
struct BrewBottleStable {
    files: HashMap<String, BrewBottleFile>,
}

#[derive(Debug, Clone, Deserialize)]
struct BrewBottleFile {
    url: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
struct GhcrTokenResp {
    token: String,
}

/// Pure-Rust live resolver for `dl.static-php.dev` so PHP downloads never 404 when point releases change.
pub async fn resolve_static_php_url(
    client: &reqwest::Client,
    primary_url: &str,
    version: &str,
    platform_key: &str,
) -> Result<String, String> {
    if let Ok(resp) = client.head(primary_url).send().await {
        if resp.status().is_success() {
            return Ok(primary_url.to_string());
        }
    }

    let arch_suffix = match platform_key {
        "macos-aarch64" => "macos-aarch64",
        "linux-x86_64" => "linux-x86_64",
        _ => return Ok(primary_url.to_string()),
    };

    let mut parts = version.split('.');
    let major = parts.next().unwrap_or("8");
    let minor = parts.next().unwrap_or("4");
    let prefix = format!("php-{}.{}.", major, minor);
    let suffix = format!("-cli-{}.tar.gz", arch_suffix);

    let index_url = "https://dl.static-php.dev/static-php-cli/bulk/";
    let html = client
        .get(index_url)
        .send()
        .await
        .map_err(|e| format!("Failed querying static-php index: {}", e))?
        .text()
        .await
        .map_err(|e| format!("Failed reading static-php index: {}", e))?;

    let mut best_patch: Option<(u64, String)> = None;
    for token in html.split('"') {
        let name = token.trim_start_matches("./");
        if name.starts_with(&prefix) && name.ends_with(&suffix) {
            let patch_str = &name[prefix.len()..name.len() - suffix.len()];
            if let Ok(patch_num) = patch_str.parse::<u64>() {
                if best_patch.as_ref().map(|(p, _)| patch_num > *p).unwrap_or(true) {
                    best_patch = Some((patch_num, name.to_string()));
                }
            }
        }
    }

    if let Some((_, filename)) = best_patch {
        return Ok(format!("{}{}", index_url, filename));
    }

    Err(format!(
        "No prebuilt static PHP {}.{} archive found for {}",
        major, minor, platform_key
    ))
}

fn windows_php_url_candidates(primary_url: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut push_unique = |u: String| {
        if !u.is_empty() && !candidates.contains(&u) {
            candidates.push(u);
        }
    };
    let swap_archive = |u: &str| -> String {
        if u.contains("/releases/archives/") {
            u.replace("/releases/archives/", "/releases/")
        } else if u.contains("/releases/") {
            u.replace("/releases/", "/releases/archives/")
        } else {
            u.to_string()
        }
    };

    push_unique(primary_url.to_string());
    push_unique(swap_archive(primary_url));

    let alt_toolset = if primary_url.contains("-vs17-") {
        Some(primary_url.replace("-vs17-", "-vs16-"))
    } else if primary_url.contains("-vs16-") {
        Some(primary_url.replace("-vs16-", "-vs17-"))
    } else {
        None
    };
    if let Some(alt) = alt_toolset {
        push_unique(alt.clone());
        push_unique(swap_archive(&alt));
    }

    candidates
}

/// Pure-Rust fallback for Windows PHP archives (checks `/releases/`, `/releases/archives/`, and vs16/vs17 toolsets).
pub async fn resolve_windows_php_url(client: &reqwest::Client, primary_url: &str) -> String {
    for candidate in windows_php_url_candidates(primary_url) {
        if let Ok(resp) = client.head(&candidate).send().await {
            if resp.status().is_success() {
                return candidate;
            }
        }
    }
    primary_url.to_string()
}

const MACOS_ARM64_TAGS: &[(u32, &str)] = &[
    (27, "arm64_golden_gate"),
    (26, "arm64_tahoe"),
    (15, "arm64_sequoia"),
    (14, "arm64_sonoma"),
    (13, "arm64_ventura"),
    (12, "arm64_monterey"),
];

#[cfg(target_os = "macos")]
fn detect_macos_major_version() -> Option<u32> {
    static MACOS_MAJOR: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *MACOS_MAJOR.get_or_init(|| {
        let out = std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .split('.')
            .next()
            .and_then(|s| s.parse::<u32>().ok())
    })
}

fn select_bottle_file_for_macos_major(
    files: &HashMap<String, BrewBottleFile>,
    platform_key: &str,
    macos_major: Option<u32>,
) -> Option<(String, BrewBottleFile)> {
    match platform_key {
        "macos-aarch64" => {
            if let Some(host) = macos_major {
                for &(ver, tag) in MACOS_ARM64_TAGS {
                    if ver <= host {
                        if let Some(f) = files.get(tag) {
                            return Some((tag.to_string(), f.clone()));
                        }
                    }
                }
                if let Some(f) = files.get("all") {
                    return Some(("all".to_string(), f.clone()));
                }
                for &(ver, tag) in MACOS_ARM64_TAGS.iter().rev() {
                    if ver > host {
                        if let Some(f) = files.get(tag) {
                            return Some((tag.to_string(), f.clone()));
                        }
                    }
                }
            } else {
                for tag in [
                    "arm64_sequoia",
                    "arm64_sonoma",
                    "arm64_ventura",
                    "arm64_monterey",
                    "arm64_tahoe",
                    "arm64_golden_gate",
                    "all",
                ] {
                    if let Some(f) = files.get(tag) {
                        return Some((tag.to_string(), f.clone()));
                    }
                }
            }
            files
                .iter()
                .find(|(k, _)| k.starts_with("arm64_"))
                .map(|(k, v)| (k.clone(), v.clone()))
        }
        "linux-x86_64" => {
            for tag in ["x86_64_linux", "all"] {
                if let Some(f) = files.get(tag) {
                    return Some((tag.to_string(), f.clone()));
                }
            }
            files
                .iter()
                .find(|(k, _)| k.ends_with("_linux"))
                .map(|(k, v)| (k.clone(), v.clone()))
        }
        _ => None,
    }
}

fn select_bottle_file(
    files: &HashMap<String, BrewBottleFile>,
    platform_key: &str,
) -> Option<(String, BrewBottleFile)> {
    #[cfg(target_os = "macos")]
    let macos_major = detect_macos_major_version();
    #[cfg(not(target_os = "macos"))]
    let macos_major = None;
    select_bottle_file_for_macos_major(files, platform_key, macos_major)
}

fn effective_formula_dependencies<'a>(
    meta: &'a BrewFormulaApi,
    selected_tag: &str,
    platform_key: &str,
) -> &'a [String] {
    if let Some(deps) = meta
        .variations
        .get(selected_tag)
        .and_then(|v| v.dependencies.as_deref())
    {
        return deps;
    }
    if selected_tag == "all" && platform_key == "linux-x86_64" {
        if let Some(deps) = meta
            .variations
            .get("x86_64_linux")
            .and_then(|v| v.dependencies.as_deref())
        {
            return deps;
        }
    }
    &meta.dependencies
}

fn formula_name_from_api_url(url: &str) -> String {
    url.rsplit('/')
        .next()
        .unwrap_or("formula")
        .trim_end_matches(".json")
        .to_string()
}

fn ghcr_repo_from_blob_url(blob_url: &str) -> Option<String> {
    // e.g. https://ghcr.io/v2/homebrew/core/redis/blobs/sha256:... -> homebrew/core/redis
    let after_v2 = blob_url.strip_prefix("https://ghcr.io/v2/")?;
    let (repo, _) = after_v2.split_once("/blobs/")?;
    Some(repo.to_string())
}

async fn fetch_formula_meta(
    client: &reqwest::Client,
    formula: &str,
) -> Result<BrewFormulaApi, String> {
    let url = if formula.starts_with("https://") {
        formula.to_string()
    } else {
        format!("https://formulae.brew.sh/api/formula/{}.json", formula)
    };
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Failed fetching metadata for {}: {}", formula, e))?;
    if !resp.status().is_success() {
        return Err(format!(
            "Metadata request for {} returned HTTP {}",
            formula,
            resp.status()
        ));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading metadata for {}: {}", formula, e))?;
    serde_json::from_str::<BrewFormulaApi>(&body)
        .map_err(|e| format!("Invalid formula metadata for {}: {}", formula, e))
}

/// Resolves the transitive bottle dependency tree in topological order (dependencies first, root formula last).
async fn resolve_bottle_tree(
    client: &reqwest::Client,
    root_api_url: &str,
    platform_key: &str,
) -> Result<Vec<(String, BrewBottleFile)>, String> {
    let root_name = formula_name_from_api_url(root_api_url);
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root_name);

    let mut meta_map: HashMap<String, BrewBottleFile> = HashMap::new();

    while let Some(curr) = queue.pop_front() {
        if !visited.insert(curr.clone()) {
            continue;
        }
        let meta = fetch_formula_meta(client, &curr).await?;
        let files = meta
            .bottle
            .as_ref()
            .and_then(|b| b.stable.as_ref())
            .map(|s| &s.files)
            .ok_or_else(|| format!("No prebuilt bottle table found for {}", meta.name))?;
        let (selected_tag, bottle) = select_bottle_file(files, platform_key).ok_or_else(|| {
            format!(
                "No prebuilt {} binary bottle available for {}",
                meta.name, platform_key
            )
        })?;
        for dep in effective_formula_dependencies(&meta, &selected_tag, platform_key) {
            if !visited.contains(dep) {
                queue.push_back(dep.clone());
            }
        }
        order.push(curr.clone());
        meta_map.insert(curr, bottle);
    }

    // Reverse BFS queue so leaf dependencies unpack first and the root formula unpacks last
    order.reverse();
    let mut result = Vec::with_capacity(order.len());
    for name in order {
        if let Some(bottle) = meta_map.remove(&name) {
            result.push((name, bottle));
        }
    }
    Ok(result)
}

fn sanitize_bottle_rel(path: &Path) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    let mut skipped = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                if skipped < 2 {
                    skipped += 1;
                    continue;
                }
                clean.push(part);
            }
            Component::CurDir => {}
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

fn unpack_bottle_tar_gz(archive_path: &Path, dest: &Path) -> Result<(), String> {
    let file = File::open(archive_path)
        .map_err(|e| format!("Failed opening bottle {}: {}", archive_path.display(), e))?;
    let mut archive = Archive::new(GzDecoder::new(file));

    for entry_res in archive
        .entries()
        .map_err(|e| format!("Failed reading bottle entries: {}", e))?
    {
        let mut entry = entry_res.map_err(|e| format!("Invalid bottle entry: {}", e))?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_character_special()
            || entry_type.is_block_special()
            || entry_type.is_fifo()
        {
            continue;
        }
        let raw_path = entry
            .path()
            .map_err(|e| format!("Invalid path in bottle: {}", e))?
            .into_owned();
        let Some(rel) = sanitize_bottle_rel(&raw_path) else {
            continue;
        };
        // Skip internal .brew formula recipe metadata
        if rel.starts_with(".brew") {
            continue;
        }
        if let Some(parent_rel) = rel.parent() {
            if has_symlink_ancestor(dest, parent_rel) {
                return Err(format!(
                    "Blocked bottle extraction through symlinked parent directory: {}",
                    rel.display()
                ));
            }
        }

        let out_path = dest.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed creating dir {}: {}", parent.display(), e))?;
        }

        if entry_type.is_symlink() || entry_type.is_hard_link() {
            // Replace existing file/symlink if a dependency already placed one
            let _ = fs::remove_file(&out_path);
            if let Ok(Some(link_target)) = entry.link_name() {
                let target_owned = link_target.into_owned();
                if !link_target_stays_within_dest(&target_owned, &rel, entry_type.is_hard_link()) {
                    if entry_type.is_hard_link() {
                        return Err(format!(
                            "Blocked unsafe bottle hard link escaping archive root: {} -> {}",
                            rel.display(),
                            target_owned.display()
                        ));
                    }
                    // Safely skip Cellar-relative symlinks that point outside the bottle root
                    // (e.g. Homebrew mariadb@11.x `bin/rcmysql -> ../../../../etc/init.d/mysql`)
                    // without creating them on disk.
                    continue;
                }
                if entry_type.is_hard_link() {
                    if let Some(clean_target) = sanitize_bottle_rel(&target_owned) {
                        if !has_symlink_ancestor(dest, &clean_target) {
                            let target_abs = dest.join(&clean_target);
                            if target_abs.is_file() && fs::hard_link(&target_abs, &out_path).is_err() {
                                let _ = fs::copy(&target_abs, &out_path);
                            }
                        }
                    }
                } else {
                    #[cfg(unix)]
                    {
                        let _ = std::os::unix::fs::symlink(&target_owned, &out_path);
                    }
                }
            }
            continue;
        }

        if out_path.exists() && !entry_type.is_dir() {
            let _ = fs::remove_file(&out_path);
        }
        if entry_type.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("Failed creating dir {}: {}", out_path.display(), e))?;
            let _ = entry.unpack(&out_path);
        } else {
            entry
                .unpack(&out_path)
                .map_err(|e| format!("Failed unpacking {}: {}", out_path.display(), e))?;
        }
    }
    Ok(())
}

/// Rewrites `@@HOMEBREW_PREFIX@@` / `@@HOMEBREW_CELLAR@@` placeholders in extracted configs and Mach-O headers
/// so they point to `final_dir` (the permanent install location) rather than the temporary staging directory.
fn relocate_extracted_prefix(extract_dir: &Path, final_dir: &Path) -> Result<(), String> {
    let final_str = final_dir.to_string_lossy().to_string();

    // 1. Rewrite text config & wrapper script placeholders in bin/, sbin/, etc/, lib/pkgconfig/, libexec/
    for sub in ["bin", "sbin", "etc", "lib/pkgconfig", "libexec"] {
        let dir = extract_dir.join(sub);
        if !dir.is_dir() {
            continue;
        }
        for entry in jwalk::WalkDir::new(&dir).max_depth(3).into_iter().flatten() {
            let path = entry.path();
            if !path.is_file() || entry.path_is_symlink() {
                continue;
            }
            let Ok(meta) = path.metadata() else {
                continue;
            };
            if meta.len() > 2 * 1024 * 1024 {
                continue;
            }
            if let Ok(text) = fs::read_to_string(&path) {
                if text.contains("@@HOMEBREW_") {
                    let mut patched = text.replace("@@HOMEBREW_PREFIX@@", &final_str);
                    // Also replace @@HOMEBREW_CELLAR@@/<pkg>/<ver> with final_str
                    while let Some(idx) = patched.find("@@HOMEBREW_CELLAR@@/") {
                        let rest = &patched[idx + "@@HOMEBREW_CELLAR@@/".len()..];
                        let mut slash_count = 0;
                        let mut end_offset = 0;
                        for (i, ch) in rest.char_indices() {
                            if ch == '/' {
                                slash_count += 1;
                                if slash_count == 2 {
                                    end_offset = i;
                                    break;
                                }
                            } else if ch.is_whitespace() || ch == '"' || ch == '\'' {
                                end_offset = i;
                                break;
                            }
                        }
                        if end_offset > 0 {
                            let to_replace =
                                &patched[idx..idx + "@@HOMEBREW_CELLAR@@/".len() + end_offset];
                            patched = patched.replace(to_replace, &final_str);
                        } else {
                            patched = patched.replace("@@HOMEBREW_CELLAR@@", &final_str);
                            break;
                        }
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let orig_mode = meta.permissions().mode();
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o755));
                        let _ = fs::write(&path, patched);
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(orig_mode));
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = fs::write(&path, patched);
                    }
                }
            }
        }
    }

    // 2. On macOS, patch Mach-O load commands and LC_RPATH entries referencing Homebrew or @rpath to point to final_dir/lib/...
    #[cfg(target_os = "macos")]
    {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        fn is_macho_file(path: &Path) -> bool {
            let mut magic = [0u8; 4];
            let Ok(mut f) = File::open(path) else {
                return false;
            };
            if f.read_exact(&mut magic).is_err() {
                return false;
            }
            matches!(
                u32::from_be_bytes(magic),
                0xfeed_face | 0xcefa_edfe | 0xfeed_facf | 0xcffa_edfe | 0xcafe_babe | 0xbeba_feca
            )
        }

        let has_clt = Command::new("xcode-select")
            .arg("-p")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !has_clt {
            return Err(
                "macOS Command Line Tools are required to relocate prebuilt binaries. Run `xcode-select --install` in Terminal and retry."
                    .to_string(),
            );
        }

        let extract_lib_dir = extract_dir.join("lib");
        let final_lib_dir = final_dir.join("lib");
        let final_lib_str = final_lib_dir.to_string_lossy().to_string();

        // Index all dylib/so filenames under extract_dir/lib so nested libraries resolve to their exact final path
        let mut lib_index: HashMap<String, PathBuf> = HashMap::new();
        if extract_lib_dir.is_dir() {
            for entry in jwalk::WalkDir::new(&extract_lib_dir)
                .max_depth(4)
                .into_iter()
                .flatten()
            {
                let p = entry.path();
                if let (Some(name), Ok(rel)) = (
                    p.file_name().and_then(|n| n.to_str()),
                    p.strip_prefix(extract_dir),
                ) {
                    if name.ends_with(".dylib") || name.ends_with(".so") {
                        lib_index
                            .entry(name.to_string())
                            .or_insert_with(|| final_dir.join(rel));
                    }
                }
            }
        }

        for sub in ["bin", "sbin", "lib", "libexec"] {
            let dir = extract_dir.join(sub);
            if !dir.is_dir() {
                continue;
            }
            for entry in jwalk::WalkDir::new(&dir).max_depth(4).into_iter().flatten() {
                let path = entry.path();
                if !path.is_file() || entry.path_is_symlink() || !is_macho_file(&path) {
                    continue;
                }
                let Ok(out) = Command::new("otool").arg("-L").arg(&path).output() else {
                    continue;
                };
                if !out.status.success() {
                    continue;
                }
                let text = String::from_utf8_lossy(&out.stdout);
                let mut changes: Vec<(String, String)> = Vec::new();
                for line in text.lines().skip(1) {
                    let dep = line
                        .trim()
                        .split(" (compatibility ")
                        .next()
                        .unwrap_or("")
                        .trim();
                    let rewrite_brew = dep.starts_with("@@HOMEBREW_")
                        || dep.starts_with("/opt/homebrew/")
                        || dep.starts_with("/usr/local/opt/")
                        || dep.starts_with("/usr/local/Cellar/");
                    let rewrite_rpath = dep.starts_with("@rpath/");
                    if rewrite_brew || rewrite_rpath {
                        if let Some(leaf) = dep.rsplit('/').next() {
                            let resolved_opt = if extract_lib_dir.join(leaf).exists() {
                                Some(final_lib_dir.join(leaf).to_string_lossy().to_string())
                            } else if let Some(indexed) = lib_index.get(leaf) {
                                Some(indexed.to_string_lossy().to_string())
                            } else if rewrite_brew {
                                Some(final_lib_dir.join(leaf).to_string_lossy().to_string())
                            } else {
                                None
                            };
                            if let Some(resolved) = resolved_opt {
                                if resolved != dep && !changes.iter().any(|(old, _)| old == dep) {
                                    changes.push((dep.to_string(), resolved));
                                }
                            }
                        }
                    }
                }

                let mut rpath_ops: Vec<(&'static str, Vec<String>)> = Vec::new();
                if let Ok(rpath_out) = Command::new("otool").arg("-l").arg(&path).output() {
                    if rpath_out.status.success() {
                        let rpath_text = String::from_utf8_lossy(&rpath_out.stdout);
                        let mut existing_rpaths: Vec<String> = Vec::new();
                        let mut in_rpath_cmd = false;
                        for line in rpath_text.lines() {
                            let trimmed = line.trim();
                            if trimmed.starts_with("cmd ") {
                                in_rpath_cmd = trimmed == "cmd LC_RPATH";
                            } else if in_rpath_cmd && trimmed.starts_with("path ") {
                                let val = trimmed
                                    .trim_start_matches("path ")
                                    .split(" (offset ")
                                    .next()
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if !val.is_empty() {
                                    existing_rpaths.push(val);
                                }
                                in_rpath_cmd = false;
                            }
                        }
                        let mut has_final_rpath =
                            existing_rpaths.iter().any(|r| r == &final_lib_str);
                        let mut seen_old: HashSet<String> = HashSet::new();
                        for old in existing_rpaths {
                            let needs_rewrite = old.starts_with("@@HOMEBREW_")
                                || old.starts_with("/opt/homebrew/")
                                || old.starts_with("/usr/local/opt/")
                                || old.starts_with("/usr/local/Cellar/");
                            if needs_rewrite && old != final_lib_str && seen_old.insert(old.clone())
                            {
                                if has_final_rpath {
                                    rpath_ops.push(("-delete_rpath", vec![old]));
                                } else {
                                    rpath_ops.push(("-rpath", vec![old, final_lib_str.clone()]));
                                    has_final_rpath = true;
                                }
                            }
                        }
                    }
                }

                let is_dylib = matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("dylib") | Some("so")
                );
                if !changes.is_empty() || !rpath_ops.is_empty() || is_dylib {
                    let orig_mode = path.metadata().ok().map(|m| m.permissions().mode());
                    if let Some(mode) = orig_mode {
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode | 0o200));
                    }
                    let mut cmd = Command::new("install_name_tool");
                    if is_dylib {
                        if let Ok(rel) = path.strip_prefix(extract_dir) {
                            cmd.arg("-id").arg(final_dir.join(rel));
                        }
                    }
                    for (old, new) in &changes {
                        cmd.arg("-change").arg(old).arg(new);
                    }
                    for (flag, args) in &rpath_ops {
                        cmd.arg(flag);
                        for a in args {
                            cmd.arg(a);
                        }
                    }
                    cmd.arg(&path);
                    let int_out = cmd.output().map_err(|e| {
                        format!(
                            "Failed running install_name_tool on {}: {}",
                            path.display(),
                            e
                        )
                    })?;
                    if !int_out.status.success() {
                        if let Some(mode) = orig_mode {
                            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
                        }
                        return Err(format!(
                            "install_name_tool failed for {}: {}",
                            path.display(),
                            String::from_utf8_lossy(&int_out.stderr).trim()
                        ));
                    }
                    let sign_out = Command::new("codesign")
                        .args(["--force", "--sign", "-"])
                        .arg(&path)
                        .output()
                        .map_err(|e| {
                            format!("Failed running codesign on {}: {}", path.display(), e)
                        })?;
                    if let Some(mode) = orig_mode {
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
                    }
                    if !sign_out.status.success() {
                        return Err(format!(
                            "codesign failed for {}: {}",
                            path.display(),
                            String::from_utf8_lossy(&sign_out.stderr).trim()
                        ));
                    }
                }
            }
        }
    }

    // 3. On Linux, patch ELF RPATH & dynamic linker for Homebrew Linux bottles using patchelf
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        fn detect_linux_dynamic_linker() -> Option<String> {
            if let Ok(out) = Command::new("patchelf")
                .args(["--print-interpreter", "/proc/self/exe"])
                .output()
            {
                if out.status.success() {
                    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !p.is_empty() && Path::new(&p).exists() {
                        return Some(p);
                    }
                }
            }
            for candidate in [
                "/lib64/ld-linux-x86-64.so.2",
                "/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
                "/usr/lib64/ld-linux-x86-64.so.2",
                "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
            ] {
                if Path::new(candidate).exists() {
                    return Some(candidate.to_string());
                }
            }
            None
        }

        let has_patchelf = Command::new("patchelf")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !has_patchelf {
            return Err(
                "`patchelf` is required on Linux to relocate prebuilt binaries. Install it via your package manager (e.g. `sudo apt install patchelf`, `sudo dnf install patchelf`, or `sudo pacman -S patchelf`) and retry."
                    .to_string(),
            );
        }

        let detected_linker = detect_linux_dynamic_linker();
        let mut rpath_parts: Vec<String> = vec![final_dir.join("lib").to_string_lossy().to_string()];
        if extract_dir.join("lib64").is_dir() {
            rpath_parts.push(final_dir.join("lib64").to_string_lossy().to_string());
        }
        let extract_lib = extract_dir.join("lib");
        if extract_lib.is_dir() {
            if let Ok(entries) = fs::read_dir(&extract_lib) {
                for entry in entries.flatten() {
                    let sub_path = entry.path();
                    if !sub_path.is_dir() {
                        continue;
                    }
                    let has_so = fs::read_dir(&sub_path).ok().is_some_and(|mut it| {
                        it.any(|f| {
                            f.ok().is_some_and(|fe| {
                                let n = fe.file_name().to_string_lossy().to_string();
                                n.ends_with(".so") || n.contains(".so.")
                            })
                        })
                    });
                    if has_so {
                        if let Ok(rel) = sub_path.strip_prefix(extract_dir) {
                            let p = final_dir.join(rel).to_string_lossy().to_string();
                            if !rpath_parts.contains(&p) {
                                rpath_parts.push(p);
                            }
                        }
                    }
                }
            }
        }
        let rpath = rpath_parts.join(":");

        for sub in ["bin", "sbin", "lib", "libexec"] {
            let dir = extract_dir.join(sub);
            if !dir.is_dir() {
                continue;
            }
            for entry in jwalk::WalkDir::new(&dir).max_depth(4).into_iter().flatten() {
                let path = entry.path();
                if !path.is_file() || entry.path_is_symlink() {
                    continue;
                }
                let mut hdr = [0u8; 18];
                let is_elf_exec_or_dyn = fs::File::open(&path)
                    .and_then(|mut f| f.read_exact(&mut hdr))
                    .is_ok()
                    && hdr[..4] == [0x7f, b'E', b'L', b'F']
                    && matches!(u16::from_le_bytes([hdr[16], hdr[17]]), 2 | 3);
                if !is_elf_exec_or_dyn {
                    continue;
                }
                let orig_mode = path.metadata().ok().map(|m| m.permissions().mode());
                if let Some(mode) = orig_mode {
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode | 0o200));
                }
                let rpath_res = Command::new("patchelf")
                    .args(["--force-rpath", "--set-rpath", &rpath])
                    .arg(&path)
                    .output()
                    .map_err(|e| format!("Failed running patchelf on {}: {}", path.display(), e))?;
                if !rpath_res.status.success() {
                    let err_txt = String::from_utf8_lossy(&rpath_res.stderr);
                    let lower = err_txt.to_ascii_lowercase();
                    if !lower.contains("cannot find section '.dynamic'")
                        && !lower.contains("not a dynamic executable")
                    {
                        if let Some(mode) = orig_mode {
                            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
                        }
                        return Err(format!(
                            "patchelf --set-rpath failed for {}: {}",
                            path.display(),
                            err_txt.trim()
                        ));
                    }
                }
                if let Ok(interp_out) = Command::new("patchelf")
                    .arg("--print-interpreter")
                    .arg(&path)
                    .output()
                {
                    if interp_out.status.success() {
                        let interp = String::from_utf8_lossy(&interp_out.stdout);
                        if interp.contains("@@HOMEBREW_")
                            || interp.contains("linuxbrew")
                            || interp.contains("/home/linuxbrew")
                        {
                            let Some(ref linker) = detected_linker else {
                                if let Some(mode) = orig_mode {
                                    let _ = fs::set_permissions(
                                        &path,
                                        fs::Permissions::from_mode(mode),
                                    );
                                }
                                return Err(format!(
                                    "Could not detect host Linux dynamic linker (ld-linux-x86-64.so.2) to relocate {}.",
                                    path.display()
                                ));
                            };
                            let interp_set = Command::new("patchelf")
                                .args(["--set-interpreter", linker])
                                .arg(&path)
                                .output()
                                .map_err(|e| {
                                    format!(
                                        "Failed running patchelf --set-interpreter on {}: {}",
                                        path.display(),
                                        e
                                    )
                                })?;
                            if !interp_set.status.success() {
                                if let Some(mode) = orig_mode {
                                    let _ = fs::set_permissions(
                                        &path,
                                        fs::Permissions::from_mode(mode),
                                    );
                                }
                                return Err(format!(
                                    "patchelf --set-interpreter failed for {}: {}",
                                    path.display(),
                                    String::from_utf8_lossy(&interp_set.stderr).trim()
                                ));
                            }
                        }
                    }
                }
                if let Some(mode) = orig_mode {
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }

    Ok(())
}

/// Pure-Rust installer that resolves a prebuilt bottle and its dependencies from `formulae.brew.sh` + `ghcr.io`,
/// verifies every SHA-256 checksum, extracts into `extract_dir`, and relocates shared library paths to `final_dir`.
pub async fn install_homebrew_bottle_tree<F>(
    client: &reqwest::Client,
    formula_api_url: &str,
    platform_key: &str,
    staging_dir: &Path,
    extract_dir: &Path,
    final_dir: &Path,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(u8, u64, u64),
{
    on_progress(2, 0, 0);
    let tree = resolve_bottle_tree(client, formula_api_url, platform_key).await?;
    let total_bottles = tree.len().max(1);
    let mut token_cache: HashMap<String, String> = HashMap::new();

    for (idx, (formula_name, bottle)) in tree.into_iter().enumerate() {
        let repo = ghcr_repo_from_blob_url(&bottle.url)
            .ok_or_else(|| format!("Invalid GHCR bottle URL for {}: {}", formula_name, bottle.url))?;

        let token = if let Some(t) = token_cache.get(&repo) {
            t.clone()
        } else {
            let token_url = format!(
                "https://ghcr.io/token?service=ghcr.io&scope=repository:{}:pull",
                repo
            );
            let t_body = client
                .get(&token_url)
                .send()
                .await
                .map_err(|e| format!("Failed requesting GHCR token for {}: {}", formula_name, e))?
                .text()
                .await
                .map_err(|e| format!("Failed reading GHCR token for {}: {}", formula_name, e))?;
            let t_resp: GhcrTokenResp = serde_json::from_str(&t_body)
                .map_err(|e| format!("Invalid GHCR token response for {}: {}", formula_name, e))?;
            token_cache.insert(repo, t_resp.token.clone());
            t_resp.token
        };

        let resp = client
            .get(&bottle.url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|e| format!("Failed downloading bottle for {}: {}", formula_name, e))?;

        if !resp.status().is_success() {
            return Err(format!(
                "Bottle download for {} returned HTTP {}",
                formula_name,
                resp.status()
            ));
        }

        let content_len = resp.content_length().unwrap_or(0);
        let safe_name = formula_name.replace(['/', '@'], "_");
        let tar_path = staging_dir.join(format!("bottle-{}-{}.tar.gz", idx, safe_name));
        let mut file = File::create(&tar_path)
            .map_err(|e| format!("Failed creating temp bottle file: {}", e))?;

        let mut stream = resp.bytes_stream();
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;

        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| format!("Stream read error: {}", e))?;
            hasher.update(&chunk);
            file.write_all(&chunk)
                .map_err(|e| format!("Disk write error: {}", e))?;
            downloaded += chunk.len() as u64;

            let bottle_frac = if content_len > 0 {
                (downloaded as f64 / content_len as f64).min(1.0)
            } else {
                0.5
            };
            let overall_pct = (((idx as f64 + bottle_frac) / total_bottles as f64) * 92.0) as u8;
            on_progress(overall_pct.clamp(3, 95), downloaded, content_len);
        }
        drop(file);

        let actual_sha: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();
        if !actual_sha.eq_ignore_ascii_case(bottle.sha256.trim()) {
            return Err(format!(
                "SHA-256 mismatch for {} bottle (expected {}, got {})",
                formula_name, bottle.sha256, actual_sha
            ));
        }

        let tp = tar_path.clone();
        let ed = extract_dir.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            unpack_bottle_tar_gz(&tp, &ed)?;
            let _ = fs::remove_file(&tp);
            Ok(())
        })
        .await
        .map_err(|e| format!("Bottle unpack task error: {}", e))??;
    }

    on_progress(97, 0, 0);
    let ed_reloc = extract_dir.to_path_buf();
    let fd_reloc = final_dir.to_path_buf();
    tokio::task::spawn_blocking(move || relocate_extracted_prefix(&ed_reloc, &fd_reloc))
        .await
        .map_err(|e| format!("Bottle relocation task error: {}", e))??;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use tempfile::tempdir;

    #[test]
    fn sanitizes_bottle_paths_and_blocks_escaping_symlinks() {
        assert_eq!(
            sanitize_bottle_rel(Path::new("redis/8.0.0/bin/redis-server")),
            Some(PathBuf::from("bin/redis-server"))
        );
        assert!(sanitize_bottle_rel(Path::new("redis/8.0.0/../../etc/passwd")).is_none());

        assert!(link_target_stays_within_dest(
            Path::new("../lib/libfoo.dylib"),
            Path::new("bin/tool"),
            false
        ));
        assert!(!link_target_stays_within_dest(
            Path::new("../../../../etc/passwd"),
            Path::new("bin/tool"),
            false
        ));
        assert!(!link_target_stays_within_dest(
            Path::new("/etc/passwd"),
            Path::new("bin/tool"),
            false
        ));
    }

    #[test]
    fn unpack_bottle_skips_escaping_symlink_and_blocks_escaping_hard_link() {
        let tmp = tempdir().unwrap();
        let tar_gz = tmp.path().join("cellar-symlink.tar.gz");
        let dest = tmp.path().join("out");
        fs::create_dir_all(&dest).unwrap();

        {
            let file = File::create(&tar_gz).unwrap();
            let enc = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(enc);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_cksum();
            builder
                .append_link(
                    &mut header,
                    "mariadb@11.4/11.4.14/bin/rcmysql",
                    "../../../../etc/init.d/mysql",
                )
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }

        // Escaping symlinks (common in Homebrew Cellar bottles) must be safely skipped, never created
        unpack_bottle_tar_gz(&tar_gz, &dest).unwrap();
        assert!(dest.join("bin/rcmysql").symlink_metadata().is_err());

        // Escaping hard links must still be rejected
        let hard_tar = tmp.path().join("malicious-hardlink.tar.gz");
        {
            let file = File::create(&hard_tar).unwrap();
            let enc = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(enc);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Link);
            header.set_size(0);
            header.set_cksum();
            builder
                .append_link(&mut header, "pkg/1.0/bin/evil", "../../../etc/passwd")
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let res = unpack_bottle_tar_gz(&hard_tar, &dest);
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("Blocked unsafe bottle hard link"));
    }

    #[test]
    fn parses_ghcr_repo_from_blob_url() {
        assert_eq!(
            ghcr_repo_from_blob_url("https://ghcr.io/v2/homebrew/core/redis/blobs/sha256:abc"),
            Some("homebrew/core/redis".to_string())
        );
        assert!(ghcr_repo_from_blob_url("https://example.com/file.tar.gz").is_none());
    }

    #[test]
    fn unpack_bottle_extracts_valid_internal_hard_link() {
        let tmp = tempdir().unwrap();
        let tar_gz = tmp.path().join("git-hardlink.tar.gz");
        let dest = tmp.path().join("out");
        fs::create_dir_all(&dest).unwrap();

        {
            let file = File::create(&tar_gz).unwrap();
            let enc = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(enc);

            let data = b"#!/bin/sh\necho git\n";
            let mut file_hdr = tar::Header::new_gnu();
            file_hdr.set_entry_type(tar::EntryType::Regular);
            file_hdr.set_size(data.len() as u64);
            file_hdr.set_mode(0o755);
            file_hdr.set_cksum();
            builder
                .append_data(&mut file_hdr, "git/2.56.1/bin/git", &data[..])
                .unwrap();

            let mut link_hdr = tar::Header::new_gnu();
            link_hdr.set_entry_type(tar::EntryType::Link);
            link_hdr.set_size(0);
            link_hdr.set_cksum();
            builder
                .append_link(
                    &mut link_hdr,
                    "git/2.56.1/libexec/git-core/git-upload-pack",
                    "git/2.56.1/bin/git",
                )
                .unwrap();

            builder.into_inner().unwrap().finish().unwrap();
        }

        unpack_bottle_tar_gz(&tar_gz, &dest).unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("libexec/git-core/git-upload-pack")).unwrap(),
            "#!/bin/sh\necho git\n"
        );
    }

    #[test]
    fn selects_compatible_macos_bottle_for_host_version() {
        let mk = |tag: &str| BrewBottleFile {
            url: format!("https://ghcr.io/v2/homebrew/core/php/blobs/sha256:{}", tag),
            sha256: "0".repeat(64),
        };
        let files = HashMap::from([
            ("arm64_tahoe".to_string(), mk("tahoe")),
            ("arm64_sequoia".to_string(), mk("sequoia")),
            ("arm64_sonoma".to_string(), mk("sonoma")),
            ("arm64_monterey".to_string(), mk("monterey")),
            ("x86_64_linux".to_string(), mk("linux")),
        ]);

        assert_eq!(
            select_bottle_file_for_macos_major(&files, "macos-aarch64", Some(14))
                .map(|(t, _)| t),
            Some("arm64_sonoma".to_string())
        );
        assert_eq!(
            select_bottle_file_for_macos_major(&files, "macos-aarch64", Some(13))
                .map(|(t, _)| t),
            Some("arm64_monterey".to_string())
        );
        assert_eq!(
            select_bottle_file_for_macos_major(&files, "macos-aarch64", Some(15))
                .map(|(t, _)| t),
            Some("arm64_sequoia".to_string())
        );
        // Only newer bottles available: falls back to closest newer tag (arm64_monterey=12 before 13/14)
        let newer_only = HashMap::from([
            ("arm64_tahoe".to_string(), mk("tahoe")),
            ("arm64_sonoma".to_string(), mk("sonoma")),
        ]);
        assert_eq!(
            select_bottle_file_for_macos_major(&newer_only, "macos-aarch64", Some(13))
                .map(|(t, _)| t),
            Some("arm64_sonoma".to_string())
        );
    }

    #[test]
    fn uses_variation_dependencies_for_linux_bottles() {
        let json = r#"{
            "name": "php",
            "dependencies": ["openssl@3"],
            "variations": {
                "x86_64_linux": {
                    "dependencies": ["openssl@3", "zlib", "libxml2"]
                }
            }
        }"#;
        let meta: BrewFormulaApi = serde_json::from_str(json).unwrap();
        assert_eq!(
            effective_formula_dependencies(&meta, "x86_64_linux", "linux-x86_64"),
            &["openssl@3".to_string(), "zlib".to_string(), "libxml2".to_string()]
        );
        assert_eq!(
            effective_formula_dependencies(&meta, "all", "linux-x86_64"),
            &["openssl@3".to_string(), "zlib".to_string(), "libxml2".to_string()]
        );
        assert_eq!(
            effective_formula_dependencies(&meta, "arm64_sonoma", "macos-aarch64"),
            &["openssl@3".to_string()]
        );
    }

    #[test]
    fn windows_php_url_candidates_include_vs16_and_archives() {
        let candidates = windows_php_url_candidates(
            "https://windows.php.net/downloads/releases/php-8.3.32-nts-Win32-vs17-x64.zip",
        );
        assert!(candidates.contains(
            &"https://windows.php.net/downloads/releases/archives/php-8.3.32-nts-Win32-vs17-x64.zip"
                .to_string()
        ));
        assert!(candidates.contains(
            &"https://windows.php.net/downloads/releases/php-8.3.32-nts-Win32-vs16-x64.zip"
                .to_string()
        ));
        assert!(candidates.contains(
            &"https://windows.php.net/downloads/releases/archives/php-8.3.32-nts-Win32-vs16-x64.zip"
                .to_string()
        ));
    }
}
