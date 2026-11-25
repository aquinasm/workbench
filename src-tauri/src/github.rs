use crate::config::{load_config, save_config};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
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

pub async fn get_github_status() -> Result<GitHubStatus, String> {
    let Some((token, source)) = resolve_github_token() else {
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

fn check_is_cloned_locally(full_name: &str, repo_name: &str, scan_roots: &[String]) -> Option<String> {
    let lower_full = full_name.to_lowercase();
    let lower_name = repo_name.to_lowercase();

    for root in scan_roots {
        let root_dir = Path::new(root);
        if !root_dir.is_dir() {
            continue;
        }

        // 1. Direct folder matching repository name
        let direct = root_dir.join(repo_name);
        if direct.is_dir() {
            let git_config = direct.join(".git").join("config");
            if git_config.is_file() {
                if let Ok(content) = fs::read_to_string(&git_config) {
                    let lower_content = content.to_lowercase();
                    if lower_content.contains(&lower_full) || lower_content.contains(&lower_name) {
                        return Some(direct.to_string_lossy().to_string());
                    }
                }
            }
            return Some(direct.to_string_lossy().to_string());
        }

        // 2. Scan immediate subdirectories in scan root
        if let Ok(entries) = fs::read_dir(root_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let git_config = p.join(".git").join("config");
                    if git_config.is_file() {
                        if let Ok(content) = fs::read_to_string(&git_config) {
                            let lower_content = content.to_lowercase();
                            if lower_content.contains(&lower_full) {
                                return Some(p.to_string_lossy().to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

pub async fn list_github_repos(search: Option<String>) -> Result<Vec<GitHubRepo>, String> {
    let (token, _) = resolve_github_token().ok_or_else(|| {
        "GitHub is not connected. Authenticate with GitHub CLI ('gh auth login') or enter a Personal Access Token in Settings."
            .to_string()
    })?;

    let cfg = load_config().unwrap_or_default();
    let client = reqwest::Client::builder()
        .user_agent("Workbench-Desktop")
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| format!("Failed creating HTTP client: {}", e))?;

    let url = "https://api.github.com/user/repos?sort=updated&per_page=100&type=all";
    let resp = client
        .get(url)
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

    let raw_repos: Vec<GitHubRepoApiResp> = serde_json::from_str(&text)
        .map_err(|e| format!("Failed parsing GitHub repositories response: {}", e))?;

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

        let local_match = check_is_cloned_locally(&r.full_name, &r.name, &cfg.scan_roots);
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

pub async fn clone_github_repo(payload: CloneRepoPayload) -> Result<CloneResult, String> {
    let cfg = load_config()?;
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

    let default_folder = payload
        .repo_full_name
        .split('/')
        .next_back()
        .unwrap_or(&payload.repo_full_name)
        .to_string();

    let folder_name = payload
        .custom_folder_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_folder);

    let dest = parent_path.join(&folder_name);
    if dest.exists() {
        return Err(format!(
            "Destination folder already exists at: {}",
            dest.display()
        ));
    }

    let dest_str = dest.to_string_lossy().to_string();
    let repo_full_name = payload.repo_full_name.clone();

    // Check if gh CLI is available and authenticated
    let has_gh = {
        let mut cmd = std::process::Command::new("gh");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        cmd.args(["auth", "status"]).output().map(|o| o.status.success()).unwrap_or(false)
    };

    let clone_status = tokio::task::spawn_blocking(move || {
        if has_gh {
            let mut cmd = std::process::Command::new("gh");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            cmd.args(["repo", "clone", &repo_full_name, &dest_str])
                .output()
        } else {
            let url = if payload.use_ssh {
                &payload.ssh_url
            } else {
                &payload.clone_url
            };
            let mut cmd = std::process::Command::new("git");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            cmd.args(["clone", url, &dest_str]).output()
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
        repo_name: payload.repo_full_name,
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

    let mut cfg = load_config()?;
    cfg.github_token = Some(trimmed);
    save_config(&cfg)?;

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
    let mut cfg = load_config()?;
    cfg.github_token = None;
    save_config(&cfg)?;
    Ok(())
}
