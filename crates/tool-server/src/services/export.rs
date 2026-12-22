//! Configuration export always runs in a managed native process. Git is kept
//! outside the exporter so we can pin a commit and use the service credentials.
use std::path::{Path, PathBuf};

use crate::{
    error::AppError,
    git,
    models::{GitConfig, PrepProjectRunResponse},
    process::Command,
    state::AppState,
};
use serde_json::Value;

pub fn repo_key(s: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(s.as_bytes()))[..24].to_owned()
}

pub fn binary() -> Result<PathBuf, AppError> {
    let name = if cfg!(windows) {
        "export_config.exe"
    } else {
        "export_config"
    };
    let path = std::env::current_exe()?.with_file_name(name);
    if path.is_file() {
        return Ok(path);
    }
    #[cfg(debug_assertions)]
    {
        let dev = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/release")
            .join(name);
        if dev.is_file() {
            return Ok(dev);
        }
    }
    Err(AppError::not_found(
        "缺少 Rust 配置导出器，请安装完整平台包",
    ))
}

pub fn channel_url<'a>(channels: &'a Value, channel: &str) -> Result<&'a str, AppError> {
    let url = channels
        .get(channel)
        .and_then(|v| v.get("configGit"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::validation("配置渠道不存在或缺少 configGit"))?;
    validate_repo(url)?;
    Ok(url)
}

pub fn validate_repo(url: &str) -> Result<(), AppError> {
    if !url.is_empty() && !url.starts_with('-') && !url.chars().any(char::is_control) {
        if let Ok(parsed) = reqwest::Url::parse(url)
            && matches!(parsed.scheme(), "http" | "https" | "ssh")
            && parsed.host_str().is_some()
            && (parsed.username().is_empty() || parsed.scheme() == "ssh")
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none()
        {
            return Ok(());
        }
        if url.starts_with("git@") && url.contains(':') && !url.contains(char::is_whitespace) {
            return Ok(());
        }
        #[cfg(test)]
        if Path::new(url).is_absolute() {
            return Ok(());
        }
    }
    Err(AppError::validation(
        "请使用不含凭据的 HTTP(S) 或 SSH 仓库地址",
    ))
}

pub async fn branch_head(
    url: &str,
    branch: &str,
    git_config: &GitConfig,
) -> Result<String, AppError> {
    let reference = format!("refs/heads/{branch}");
    let check = Command::new("git")
        .args(["check-ref-format", &reference])
        .output()
        .await?;
    if !check.status.success() || branch.starts_with('-') {
        return Err(AppError::validation("分支名称不合法"));
    }
    let out = git::run_git_with_auth(
        url,
        git_config,
        None,
        ["ls-remote", "--heads", "--", url, &reference],
    )
    .await?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .find(|(_, name)| *name == reference)
        .map(|(sha, _)| sha.to_string())
        .ok_or_else(|| AppError::validation(format!("分支已失效，请重新选择 {branch}")))
}

pub struct Export<'a> {
    pub root: &'a Path,
    pub cache: &'a Path,
    pub channel: &'a str,
    pub branch: &'a str,
    pub credentials: &'a GitConfig,
}

impl Export<'_> {
    pub async fn run(&self) -> Result<(String, PrepProjectRunResponse), AppError> {
        let channel_file = self.root.join("python/config/channel.json");
        let channels: Value = serde_json::from_slice(&tokio::fs::read(&channel_file).await?)?;
        let url = channel_url(&channels, self.channel)?;
        let sha = branch_head(url, self.branch, self.credentials).await?;
        let key = repo_key(url);
        let dir = self.cache.join(key);
        let repo = dir.join("source");
        crate::process::with_private_repos(&dir, async {
            let fresh = !repo.exists();
            if fresh {
                tokio::fs::create_dir_all(&repo).await?;
                git::run_git_in_repo(&repo, ["init", "--quiet"]).await?;
                git::run_git_in_repo(&repo, ["remote", "add", "origin", url]).await?;
            }
            if repo.is_symlink()
                || repo.join(".git").is_symlink()
                || !repo.join(".git").is_dir()
                || repo.join(".git/index.lock").exists()
                || git::has_uncommitted_changes(&repo).await?
            {
                return Err(AppError::conflict(
                    "配置缓存包含未保存文件或不是独立仓库，已保留原目录",
                ));
            }
            if !fresh {
                git::ensure_no_local_commits(&repo).await?;
            }
            let current = git::run_git_in_repo(&repo, ["remote", "get-url", "origin"]).await?;
            if String::from_utf8_lossy(&current.stdout).trim() != url {
                return Err(AppError::conflict("配置缓存仓库不匹配"));
            }
            git::run_git_with_auth(
                url,
                self.credentials,
                Some(&repo),
                [
                    "fetch",
                    "--no-tags",
                    "origin",
                    &format!("refs/heads/{}", self.branch),
                ],
            )
            .await?;
            if git::current_commit_of(&repo, "FETCH_HEAD").await? != sha {
                return Err(AppError::conflict("配置分支在拉取期间变化，请重试"));
            }
            git::run_git_in_repo(&repo, ["checkout", "--detach", &sha]).await?;
            let output = Command::new(binary()?)
                .current_dir(&dir)
                .arg("--project-root")
                .arg(self.root)
                .arg("--runtime-dir")
                .arg(dir.join("runtime"))
                .arg("--channel-config")
                .arg(channel_file)
                .arg("-p")
                .arg(&repo)
                .args(["-c", self.channel, "-g", "0", "--force-export"])
                .output()
                .await?;
            let resp = PrepProjectRunResponse {
                success: output.status.success(),
                exit_code: output.status.code().unwrap_or(-1),
                command: format!("export_config -c {} -g 0 ({})", self.channel, self.branch),
                project_path: self.root.to_string_lossy().into_owned(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            };
            Ok((sha, resp))
        })
        .await
    }
}

fn value<'a>(args: &'a [String], key: &str) -> &'a str {
    args.chunks_exact(2)
        .find(|pair| pair[0] == key)
        .map(|p| p[1].trim())
        .unwrap_or("")
}

fn prep_branch(args: &[String]) -> &str {
    let field = if value(args, "--censor_switch") == "true" {
        "--censor_branch"
    } else if value(args, "--build_mode") == "release" {
        "--release_branch"
    } else {
        "--test_branch"
    };
    match value(args, field) {
        "" => "master",
        other => other,
    }
}

pub async fn run_prep(
    state: &AppState,
    dir: &Path,
    args: &[String],
) -> Result<PrepProjectRunResponse, AppError> {
    let root = Path::new(value(args, "--project_path"));
    let cache = dir.join("data").join(repo_key(&root.to_string_lossy()));
    let creds = state.get_settings().await.git_config;
    Export {
        root,
        cache: &cache,
        channel: value(args, "--config_name"),
        branch: prep_branch(args),
        credentials: &creds,
    }
    .run()
    .await
    .map(|(_, r)| r)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn branch_precedence_is_compatible() {
        let mut args="--build_mode release --test_branch t --release_branch r --censor_switch false --censor_branch c".split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(prep_branch(&args), "r");
        args[1] = "prod".into();
        assert_eq!(prep_branch(&args), "t");
        args[7] = "true".into();
        assert_eq!(prep_branch(&args), "c");
        args[9].clear();
        assert_eq!(prep_branch(&args), "master");
    }
    #[test]
    fn credentials_and_local_transports_rejected() {
        for url in [
            "https://me:pass@example.org/s",
            "ext::command",
            "file:///etc/passwd",
            "-c",
        ] {
            assert!(validate_repo(url).is_err());
        }
    }
}
