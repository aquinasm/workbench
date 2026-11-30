use crate::config::{load_config, modify_config};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubStatus {
    pub connected: bool,
    pub user_login: Option<String>,
    pub user_name: Option<String>,
    pub user_avatar: Option<String>,
    pub auth_source: Option<String>, // "gh-cli" | "token"
    pub total_repos_count: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubRepo {
    pub id: u64,
    pub name: String,
    pub full_name: String,
    pub owner: String,
    pub description: Option<String>,
    pub html_url: String,
    pub clone_url: String,
    pub ssh_url: String,
    pub default_branch: String,
    pub language: Option<String>,
    pub is_private: bool,
    pub is_fork: bool,
    pub stars_count: u32,
    pub updated_at: String,
    pub is_cloned: bool,
    pub local_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneRepoPayload {
    pub repo_full_name: String,
    pub clone_url: String,
    pub ssh_url: String,
    pub target_parent_dir: String,
    #[serde(default)]
    pub custom_folder_name: Option<String>,
    #[serde(default)]
    pub use_ssh: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneResult {
    pub success: bool,
    pub project_path: String,
    pub repo_name: String,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubUserApiResp {
    login: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    public_repos: Option<u32>,
    #[serde(default)]
    total_private_repos: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct GitHubRepoApiOwner {
    login: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRepoApiResp {
    id: u64,
    name: String,
    full_name: String,
    owner: GitHubRepoApiOwner,
    #[serde(default)]
    description: Option<String>,
    html_url: String,
    clone_url: String,
    #[serde(default)]
    ssh_url: Option<String>,
    #[serde(default = "default_branch_name")]
    default_branch: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    fork: bool,
    #[serde(default)]
    stargazers_count: u32,
    #[serde(default)]
    updated_at: String,
}

fn default_branch_name() -> String {
    "main".to_string()
}

pub fn resolve_github_token() -> Option<(String, String)> {
    // 1. Saved Workbench config token
    if let Ok(cfg) = load_config() {
        if let Some(t) = cfg.github_token {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                return Some((trimmed.to_string(), "token".to_string()));
            }
        }
    }

    // 2. GitHub CLI (gh auth token)
    let mut cmd = std::process::Command::new("gh");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    if let Ok(out) = cmd.args(["auth", "token"]).output() {
        if out.status.success() {
            let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !tok.is_empty() {
                return Some((tok, "gh-cli".to_string()));
            }
        }
    }

    // 3. Environment variables GITHUB_TOKEN or GH_TOKEN
    if let Ok(env_tok) = std::env::var("GITHUB_TOKEN").or_else(|_| std::env::var("GH_TOKEN")) {
        let trimmed = env_tok.trim();
        if !trimmed.is_empty() {
            return Some((trimmed.to_string(), "token".to_string()));
        }
    }

    None
}

async fn resolve_github_token_async() -> Option<(String, String)> {
    tokio::task::spawn_blocking(resolve_github_token)
        .await
        .ok()
        .flatten()
}

pub async fn get_github_status() -> Result<GitHubStatus, String> {
    let Some((token, source)) = resolve_github_token_async().await else {
        return Ok(GitHubStatus {
            connected: false,
            user_login: None,
            user_name: None,
            user_avatar: None,
            auth_source: None,
            total_repos_count: None,
        });
    };

    let client = reqwest::Client::builder()
        .user_agent("Workbench-Desktop")
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| format!("Failed creating HTTP client: {}", e))?;

    let resp = client
        .get("https://api.github.com/user")
        .header("Authorization", format!("Bearer {}", token))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Failed connecting to GitHub: {}", e))?;

    if !resp.status().is_success() {
        return Ok(GitHubStatus {
            connected: false,
            user_login: None,
            user_name: None,
            user_avatar: None,
            auth_source: None,
            total_repos_count: None,
        });
    }

    let text = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading GitHub response: {}", e))?;

    let user: GitHubUserApiResp = serde_json::from_str(&text)
        .map_err(|e| format!("Failed parsing GitHub user profile: {}", e))?;

    let total = user.public_repos.unwrap_or(0) + user.total_private_repos.unwrap_or(0);

    Ok(GitHubStatus {
        connected: true,
        user_login: Some(user.login),
        user_name: user.name,
        user_avatar: user.avatar_url,
        auth_source: Some(source),
        total_repos_count: Some(total),
    })
}

struct LocalRepoIndex {
    /// Immediate subdirectories across all scan_roots: (folder_name_lower, full_path, git_config_lower)
    entries: Vec<(String, String, Option<String>)>,
}

impl LocalRepoIndex {
    fn build(scan_roots: &[String]) -> Self {
        let mut entries = Vec::new();
        for root in scan_roots {
            let root_dir = Path::new(root);
            if !root_dir.is_dir() {
                continue;
            }
            if let Ok(read_dir) = fs::read_dir(root_dir) {
                for entry in read_dir.flatten() {
                    let p = entry.path();
                    if !p.is_dir() {
                        continue;
                    }
                    let folder_lower = entry.file_name().to_string_lossy().to_lowercase();
                    let git_config = p.join(".git").join("config");
                    let cfg_lower = if git_config.is_file() {
                        fs::read_to_string(&git_config).ok().map(|s| s.to_lowercase())
                    } else {
                        None
                    };
                    entries.push((folder_lower, p.to_string_lossy().to_string(), cfg_lower));
                }
            }
        }
        Self { entries }
    }

    fn find_local_clone(&self, full_name: &str, repo_name: &str) -> Option<String> {
        let lower_full = full_name.to_lowercase();
        let lower_name = repo_name.to_lowercase();

        // 1. Exact remote match in .git/config (owner/repo)
        for (_, path, cfg_opt) in &self.entries {
            if let Some(cfg) = cfg_opt {
                if cfg.contains(&lower_full) {
                    return Some(path.clone());
                }
            }
        }
        // 2. Direct folder matching repository name
        for (folder, path, _) in &self.entries {
            if folder == &lower_name {
                return Some(path.clone());
            }
        }
        None
    }
}

pub async fn list_github_repos(search: Option<String>) -> Result<Vec<GitHubRepo>, String> {
    let (token, _) = resolve_github_token_async().await.ok_or_else(|| {
        "GitHub is not connected. Authenticate with GitHub CLI ('gh auth login') or enter a Personal Access Token in Settings."
            .to_string()
    })?;

    let cfg = load_config().unwrap_or_default();
    let client = reqwest::Client::builder()
        .user_agent("Workbench-Desktop")
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| format!("Failed creating HTTP client: {}", e))?;

    let mut raw_repos: Vec<GitHubRepoApiResp> = Vec::new();
    for page in 1..=5u32 {
        let url = format!(
            "https://api.github.com/user/repos?sort=updated&per_page=100&type=all&page={}",
            page
        );
        let resp = client
            .get(&url)
            .header("Authorization", format!("Bearer {}", token))
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| format!("Failed fetching GitHub repositories: {}", e))?;

        if !resp.status().is_success() {
            let err_txt = resp.text().await.unwrap_or_default();
            return Err(format!("GitHub API returned error: {}", err_txt));
        }

        let text = resp
            .text()
            .await
            .map_err(|e| format!("Failed reading GitHub response: {}", e))?;

        let batch: Vec<GitHubRepoApiResp> = serde_json::from_str(&text)
            .map_err(|e| format!("Failed parsing GitHub repositories response: {}", e))?;
        let count = batch.len();
        raw_repos.extend(batch);
        if count < 100 {
            break;
        }
    }

    let scan_roots = cfg.scan_roots;
    let local_index = tokio::task::spawn_blocking(move || LocalRepoIndex::build(&scan_roots))
        .await
        .map_err(|e| format!("Failed indexing local repositories: {}", e))?;

    let q = search.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());

    let mut repos: Vec<GitHubRepo> = Vec::with_capacity(raw_repos.len());

    for r in raw_repos {
        if let Some(ref query) = q {
            let name_match = r.name.to_lowercase().contains(query);
            let full_match = r.full_name.to_lowercase().contains(query);
            let desc_match = r
                .description
                .as_ref()
                .map(|d| d.to_lowercase().contains(query))
                .unwrap_or(false);
            let lang_match = r
                .language
                .as_ref()
                .map(|l| l.to_lowercase().contains(query))
                .unwrap_or(false);

            if !name_match && !full_match && !desc_match && !lang_match {
                continue;
            }
        }

        let local_match = local_index.find_local_clone(&r.full_name, &r.name);
        let is_cloned = local_match.is_some();
        let fallback_ssh = format!("git@github.com:{}.git", r.full_name);

        repos.push(GitHubRepo {
            id: r.id,
            name: r.name,
            full_name: r.full_name,
            owner: r.owner.login,
            description: r.description,
            html_url: r.html_url,
            clone_url: r.clone_url,
            ssh_url: r.ssh_url.unwrap_or(fallback_ssh),
            default_branch: r.default_branch,
            language: r.language,
            is_private: r.private,
            is_fork: r.fork,
            stars_count: r.stargazers_count,
            updated_at: r.updated_at,
            is_cloned,
            local_path: local_match,
        });
    }

    Ok(repos)
}

fn validate_folder_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.starts_with('-')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\', '\0'])
    {
        return Err(format!("Invalid destination folder name: '{}'", raw));
    }
    let mut comps = Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed.to_string()),
        _ => Err(format!("Invalid destination folder name: '{}'", raw)),
    }
}

fn validate_github_repo_full_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let Some((owner, repo)) = trimmed.split_once('/') else {
        return Err(format!("Invalid GitHub repository name: '{}'", raw));
    };
    let valid_part = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && !s.starts_with('-')
            && !s.contains("..")
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    if !valid_part(owner) || !valid_part(repo) {
        return Err(format!("Invalid GitHub repository name: '{}'", raw));
    }
    Ok(trimmed.to_string())
}

fn validate_github_clone_url(url: &str, use_ssh: bool) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.chars().any(|c| c.is_whitespace() || c == '\0')
    {
        return Err("Invalid repository clone URL.".to_string());
    }
    let allowed = if use_ssh {
        trimmed.starts_with("git@github.com:") || trimmed.starts_with("ssh://git@github.com/")
    } else {
        trimmed.starts_with("https://github.com/")
    };
    if !allowed {
        return Err(format!("Refusing untrusted clone URL: {}", trimmed));
    }
    Ok(trimmed.to_string())
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub async fn clone_github_repo(payload: CloneRepoPayload) -> Result<CloneResult, String> {
    let cfg = load_config()?;
    let repo_full_name = validate_github_repo_full_name(&payload.repo_full_name)?;

    let target_parent = if payload.target_parent_dir.trim().is_empty() {
        cfg.scan_roots
            .first()
            .cloned()
            .ok_or_else(|| "No workspace folder found. Please add a workspace folder in Settings before cloning.".to_string())?
    } else {
        payload.target_parent_dir.clone()
    };

    let parent_path = Path::new(&target_parent);
    if !parent_path.is_dir() {
        fs::create_dir_all(parent_path)
            .map_err(|e| format!("Failed creating workspace directory {}: {}", target_parent, e))?;
    }

    let default_folder = repo_full_name
        .split('/')
        .next_back()
        .unwrap_or(&repo_full_name)
        .to_string();

    let raw_folder_name = payload
        .custom_folder_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_folder);
    let folder_name = validate_folder_name(&raw_folder_name)?;

    let dest = parent_path.join(&folder_name);
    if dest.exists() {
        return Err(format!(
            "Destination folder already exists at: {}",
            dest.display()
        ));
    }

    let clone_url = validate_github_clone_url(
        if payload.use_ssh {
            &payload.ssh_url
        } else {
            &payload.clone_url
        },
        payload.use_ssh,
    )?;

    let dest_str = dest.to_string_lossy().to_string();
    let repo_full_name_clone = repo_full_name.clone();
    let use_ssh = payload.use_ssh;
    let auth_token = if !use_ssh {
        resolve_github_token_async().await.map(|(t, _)| t)
    } else {
        None
    };

    let clone_status = tokio::task::spawn_blocking(move || {
        // Check if gh CLI is available and authenticated
        let has_gh = {
            let mut cmd = std::process::Command::new("gh");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            cmd.args(["auth", "status"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };

        if !use_ssh && has_gh {
            let mut cmd = std::process::Command::new("gh");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            cmd.args(["repo", "clone", &repo_full_name_clone, &dest_str])
                .output()
        } else {
            let mut cmd = std::process::Command::new("git");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            cmd.env("GIT_TERMINAL_PROMPT", "0");
            // Pass PAT via Git's env-scoped extraheader (never in argv or .git/config) for private HTTPS clones
            if let Some(tok) = auth_token {
                let basic = encode_base64(format!("x-access-token:{}", tok).as_bytes());
                cmd.env("GIT_CONFIG_COUNT", "1")
                    .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader")
                    .env("GIT_CONFIG_VALUE_0", format!("AUTHORIZATION: basic {}", basic));
            }
            cmd.args(["clone", "--", &clone_url, &dest_str]).output()
        }
    })
    .await
    .map_err(|e| format!("Clone task panicked: {}", e))?
    .map_err(|e| format!("Failed executing git clone: {}", e))?;

    if !clone_status.status.success() {
        let stderr = String::from_utf8_lossy(&clone_status.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&clone_status.stdout).trim().to_string();
        let err = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if err.is_empty() {
            format!("Git clone exited with status {}", clone_status.status)
        } else {
            err
        });
    }

    Ok(CloneResult {
        success: true,
        project_path: dest.to_string_lossy().to_string(),
        repo_name: repo_full_name,
        error: None,
    })
}

pub async fn save_github_token(token: String) -> Result<GitHubStatus, String> {
    let trimmed = token.trim().to_string();
    if trimmed.is_empty() {
        return Err("GitHub token cannot be empty.".to_string());
    }

    // Verify token validity with GitHub API
    let client = reqwest::Client::builder()
        .user_agent("Workbench-Desktop")
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| format!("Failed creating HTTP client: {}", e))?;

    let resp = client
        .get("https://api.github.com/user")
        .header("Authorization", format!("Bearer {}", trimmed))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Failed verifying token with GitHub: {}", e))?;

    if !resp.status().is_success() {
        return Err("Invalid GitHub Personal Access Token. Please check token permissions and try again.".to_string());
    }

    let text = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading GitHub response: {}", e))?;

    let user: GitHubUserApiResp = serde_json::from_str(&text)
        .map_err(|e| format!("Failed parsing GitHub user profile: {}", e))?;

    modify_config(|cfg| {
        cfg.github_token = Some(trimmed);
        Ok(((), true))
    })?;

    let total = user.public_repos.unwrap_or(0) + user.total_private_repos.unwrap_or(0);

    Ok(GitHubStatus {
        connected: true,
        user_login: Some(user.login),
        user_name: user.name,
        user_avatar: user.avatar_url,
        auth_source: Some("token".to_string()),
        total_repos_count: Some(total),
    })
}

pub async fn disconnect_github() -> Result<(), String> {
    modify_config(|cfg| {
        cfg.github_token = None;
        Ok(((), true))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn validates_folder_names_and_blocks_traversal() {
        assert_eq!(validate_folder_name("my-app").unwrap(), "my-app");
        assert!(validate_folder_name("../escape").is_err());
        assert!(validate_folder_name("a/b").is_err());
        assert!(validate_folder_name("a\\b").is_err());
        assert!(validate_folder_name("-flag").is_err());
        assert!(validate_folder_name(".").is_err());
        assert!(validate_folder_name("..").is_err());
        assert!(validate_folder_name("").is_err());
    }

    #[test]
    fn validates_repo_names_and_clone_urls() {
        assert_eq!(
            validate_github_repo_full_name("aquinasm/workbench").unwrap(),
            "aquinasm/workbench"
        );
        assert!(validate_github_repo_full_name("-evil/repo").is_err());
        assert!(validate_github_repo_full_name("owner/..").is_err());
        assert!(validate_github_repo_full_name("no-slash").is_err());

        assert!(validate_github_clone_url("https://github.com/aquinasm/workbench.git", false).is_ok());
        assert!(validate_github_clone_url("git@github.com:aquinasm/workbench.git", true).is_ok());
        assert!(validate_github_clone_url("--upload-pack=evil", false).is_err());
        assert!(validate_github_clone_url("https://evil.example.com/a/b.git", false).is_err());
        assert!(validate_github_clone_url("file:///etc/passwd", false).is_err());
    }

    #[test]
    fn encodes_base64_and_indexes_local_git_repos() {
        assert_eq!(encode_base64(b"x-access-token:abc"), "eC1hY2Nlc3MtdG9rZW46YWJj");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");

        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("custom-folder");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/aquinasm/workbench.git\n",
        )
        .unwrap();

        let idx = LocalRepoIndex::build(&[tmp.path().to_string_lossy().to_string()]);
        assert_eq!(
            idx.find_local_clone("aquinasm/workbench", "workbench"),
            Some(repo_dir.to_string_lossy().to_string())
        );
        assert!(idx.find_local_clone("other/missing", "missing").is_none());
    }
}
