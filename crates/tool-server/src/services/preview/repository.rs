//! Discovery only fetches into an object cache. Every build starts in an
//! independent clone; an infrastructure branch never becomes the worktree.
use super::*;
use crate::{
    git::{self, run_git_in_repo as git_in, run_git_with_auth as authenticated},
    models::GitConfig,
};
use serde_json::Value;
use std::path::Path;

async fn source(state: &AppState, id: &str) -> Result<(String, GitConfig), AppError> {
    let cfg = state.get_settings().await;
    let p = cfg
        .projects
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| AppError::not_found("项目不存在"))?;
    export::validate_repo(&p.git_url)?;
    Ok((p.git_url, cfg.git_config))
}
pub async fn branches(state: &AppState, id: &str) -> Result<Vec<String>, AppError> {
    let (url, credentials) = source(state, id).await?;
    git::list_remote_branches(&url, &credentials).await
}
async fn fetch(
    state: &AppState,
    url: &str,
    branch: &str,
    credentials: &GitConfig,
) -> Result<(PathBuf, String), AppError> {
    check_branch(branch)?;
    export::validate_repo(url)?;
    let cache = state
        .workspaces_dir()
        .join("preview/sources")
        .join(export::repo_key(url));
    if !cache.exists() {
        tokio::fs::create_dir_all(&cache).await?;
        git_in(&cache, ["init", "--bare", "--quiet"]).await?;
    }
    if cache.is_symlink()
        || !cache.join("HEAD").is_file()
        || chars(
            &git_in(&cache, ["rev-parse", "--is-bare-repository"])
                .await?
                .stdout,
        ) != "true"
    {
        return Err(AppError::conflict(
            "预览对象缓存损坏，已保留原件，请检查后另建副本",
        ));
    }
    let destination = format!("refs/heads/cache-{}", export::repo_key(branch));
    authenticated(
        url,
        credentials,
        Some(&cache),
        [
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--",
            url,
            &format!("+refs/heads/{branch}:{destination}"),
        ],
    )
    .await?;
    let commit = git::current_commit_of(&cache, &destination).await?;
    Ok((cache, commit))
}
fn chars(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

pub async fn channels(state: &AppState, id: &str, branch: &str) -> Result<Vec<Channel>, AppError> {
    let (url, credentials) = source(state, id).await?;
    let doc: Value = {
        let _read = state.preview.discovery.lock().await;
        let (cache, sha) = fetch(state, &url, branch, &credentials).await?;
        let file = git_in(
            &cache,
            ["show", &format!("{sha}:python/config/channel.json")],
        )
        .await?;
        serde_json::from_slice(&file.stdout)?
    };
    let mut result = Vec::new();
    let mut cache = BTreeMap::new();
    for name in doc
        .as_object()
        .ok_or_else(|| AppError::validation("channel.json 格式错误"))?
        .keys()
    {
        let entry = match export::channel_url(&doc, name) {
            Ok(repo) => {
                if !cache.contains_key(repo) {
                    cache.insert(repo, git::list_remote_branches(repo, &credentials).await);
                }
                cache[repo].clone()
            }
            Err(e) => Err(e),
        };
        let (branches, error) = match entry {
            Ok(v) => (v, None),
            Err(_) => (Vec::new(), Some("仓库不可用或没有权限".to_owned())),
        };
        result.push(Channel {
            name: name.clone(),
            branches,
            error,
        });
    }
    Ok(result)
}

pub(super) fn target(branch: &str, refs: &[String]) -> String {
    if refs.iter().any(|s| s == "test") {
        format!("test-{}", branch.replace('/', "-"))
    } else {
        format!("test/{branch}")
    }
}
pub(super) struct Heads {
    pub upstream: String,
    pub infra: String,
}
pub(super) async fn heads(
    input: &Inputs,
    creds: &GitConfig,
    full: bool,
) -> Result<Heads, AppError> {
    export::validate_repo(&input.upstream)?;
    export::validate_repo(&input.project.origin)?;
    let upstream = export::branch_head(&input.upstream, &input.env.branch, creds).await?;
    let infra = if full {
        export::branch_head(&input.project.origin, &input.project.infra_branch, creds).await?
    } else {
        String::new()
    };
    Ok(Heads { upstream, infra })
}

pub(super) async fn checkout(
    state: &AppState,
    input: &Inputs,
    creds: &GitConfig,
    heads: &Heads,
    dir: &Path,
) -> Result<(), AppError> {
    let _read = state.preview.discovery.lock().await;
    let (cache, sha) = fetch(state, &input.upstream, &input.env.branch, creds).await?;
    if sha != heads.upstream {
        return Err(AppError::conflict("项目分支拉取期间发生变化，请重试"));
    }
    if dir.exists() {
        return Err(AppError::conflict("目标工作区已存在，保留原目录"));
    }
    let parent = dir.parent().unwrap();
    tokio::fs::create_dir_all(parent).await?;
    git_in(
        parent,
        [
            "clone",
            "--local",
            "--no-checkout",
            "--origin",
            "upstream",
            "--",
            &cache.to_string_lossy(),
            &dir.to_string_lossy(),
        ],
    )
    .await?;
    git_in(dir, ["remote", "set-url", "upstream", &input.upstream]).await?;
    git_in(dir, ["remote", "add", "origin", &input.project.origin]).await?;
    if heads.infra.is_empty() {
        git_in(dir, ["checkout", "--detach", &sha]).await?;
    }
    Ok(())
}

pub(super) async fn merge(
    dir: &Path,
    input: &Inputs,
    creds: &GitConfig,
    heads: &Heads,
) -> Result<(String, String), AppError> {
    let origin = &input.project.origin;
    let branches = git::list_remote_branches(origin, creds).await?;
    let branch = target(&input.env.branch, &branches);
    if branch == input.project.infra_branch {
        return Err(AppError::conflict("测试分支不能覆盖基础分支"));
    }
    let fetch = |name: String| async move {
        let dest = format!("refs/remotes/origin/{name}");
        authenticated(
            origin,
            creds,
            Some(dir),
            [
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "origin",
                &format!("refs/heads/{name}:{dest}"),
            ],
        )
        .await?;
        git::current_commit_of(dir, &dest).await
    };
    let infra = fetch(input.project.infra_branch.clone()).await?;
    if infra != heads.infra {
        return Err(AppError::conflict("基础分支拉取期间发生变化，请重试"));
    }
    git::ensure_commit_identity(dir, creds).await?;
    if branches.contains(&branch) {
        let previous = fetch(branch.clone()).await?;
        git_in(dir, ["checkout", "--detach", &previous]).await?;
        git_in(dir, ["merge", "--no-edit", &heads.upstream]).await?;
    } else {
        git_in(dir, ["checkout", "--detach", &heads.upstream]).await?;
    }
    git_in(dir, ["merge", "--no-edit", &infra]).await?;
    let sha = git::current_commit(dir).await?;
    sync_modules(dir, creds).await?;
    Ok((branch, sha))
}
pub(super) async fn push(
    dir: &Path,
    origin: &str,
    creds: &GitConfig,
    branch: &str,
    sha: &str,
) -> Result<(), AppError> {
    authenticated(
        origin,
        creds,
        Some(dir),
        ["push", "origin", &format!("{sha}:refs/heads/{branch}")],
    )
    .await?;
    Ok(())
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) async fn repair_missing(dir: &Path, creds: &GitConfig) -> Result<(), AppError> {
    let meta = dir.join(".git");
    if !meta.is_dir()
        || meta.is_symlink()
        || [
            "index.lock",
            "HEAD.lock",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "rebase-merge",
            "rebase-apply",
        ]
        .iter()
        .any(|p| meta.join(p).exists())
    {
        return Err(AppError::conflict(
            "仓库正在使用或状态异常，请先检查占用，未清除锁",
        ));
    }
    git_in(dir, ["fsck", "--connectivity-only", "--no-dangling"])
        .await
        .map_err(|_| {
            AppError::conflict("仓库完整性检查失败，已保留原件，请在独立目录核验新副本")
        })?;
    git::ensure_no_local_commits(dir).await?;
    // A missing checkout of a gitlink can appear as deleted. Allow only
    // unstaged deletions of gitlinks at HEAD, never ordinary file deletions.
    git_in(dir, ["diff-index", "--cached", "--quiet", "HEAD", "--"])
        .await
        .map_err(|_| AppError::conflict("暂存区有改动，保留原件"))?;
    let status = git_in(
        dir,
        [
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--ignore-submodules=none",
        ],
    )
    .await?;
    for row in status.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let path = std::str::from_utf8(row)
            .ok()
            .and_then(|s| s.strip_prefix(" D "))
            .filter(|s| preview_store::valid_key(s))
            .ok_or_else(|| AppError::conflict("仓库有本地改动，已停止"))?;
        if dir.join(path).exists()
            || !git_in(dir, ["--literal-pathspecs", "ls-tree", "HEAD", "--", path])
                .await?
                .stdout
                .starts_with(b"160000 ")
        {
            return Err(AppError::conflict("仓库有本地改动，已停止"));
        }
    }
    sync_modules(dir, creds).await
}

/// A missing gitlink is recoverable. A dirty existing checkout or a different
/// commit is not: the existing files may be the only copy of someone's work.
pub(crate) async fn sync_modules(dir: &Path, creds: &GitConfig) -> Result<(), AppError> {
    let mut stack = vec![dir.to_owned()];
    while let Some(root) = stack.pop() {
        let repo = root.as_path();
        if root
            .components()
            .count()
            .saturating_sub(dir.components().count())
            > 64
        {
            return Err(AppError::validation("子模块嵌套过深"));
        }
        let tree = git_in(repo, ["ls-tree", "-rz", "HEAD"]).await?;
        let mut links = BTreeMap::new();
        for line in tree
            .stdout
            .split(|b| *b == 0)
            .filter(|l| l.starts_with(b"160000 "))
        {
            let (info, path) = std::str::from_utf8(line)
                .ok()
                .and_then(|s| s.split_once('\t'))
                .ok_or_else(|| AppError::validation("子模块路径无效"))?;
            if !preview_store::valid_key(path) || path.starts_with('-') || path.contains(':') {
                return Err(AppError::validation("不安全的子模块路径"));
            }
            links.insert(
                path.to_owned(),
                info.split_whitespace().next_back().unwrap().to_owned(),
            );
        }
        if links.is_empty() {
            continue;
        }
        let spec = repo.join(".gitmodules");
        if spec.is_symlink() || !spec.is_file() {
            return Err(AppError::conflict("存在未声明的子模块，请检查 .gitmodules"));
        }
        let config = git_in(
            repo,
            [
                "config",
                "--file",
                ".gitmodules",
                "--get-regexp",
                r"^submodule\..*\.path$",
            ],
        )
        .await?;
        let mut names = BTreeMap::new();
        for line in String::from_utf8_lossy(&config.stdout).lines() {
            if let Some((key, path)) = line.split_once(' ')
                && let Some(key) = key.strip_suffix(".path")
            {
                names.insert(path.to_string(), key.to_owned());
            }
        }
        for (path, sha) in &links {
            let sub = repo.join(path);
            if !names.contains_key(path)
                || sub.is_symlink()
                || sub
                    .ancestors()
                    .take_while(|d| *d != repo)
                    .any(Path::is_symlink)
            {
                return Err(AppError::conflict("子模块路径有链接或缺少声明，已停止"));
            }
            let name = names[path]
                .strip_prefix("submodule.")
                .filter(|name| preview_store::valid_key(name) && !name.contains(':'))
                .ok_or_else(|| AppError::validation("子模块名称无效"))?;
            let git_dir = PathBuf::from(chars(
                &git_in(repo, ["rev-parse", "--absolute-git-dir"])
                    .await?
                    .stdout,
            ));
            let metadata = git_dir.join("modules").join(name);
            if metadata
                .ancestors()
                .take_while(|p| *p != git_dir)
                .any(Path::is_symlink)
                || metadata.join("index.lock").exists()
                || sub.join(".git").is_symlink()
            {
                return Err(AppError::conflict("子模块存在锁或目录链接，已停止"));
            }
            if metadata.exists() {
                // A deleted worktree can still have local commits under .git/modules.
                let ref_info = git_in(
                    repo,
                    [
                        format!("--git-dir={}", metadata.display()).as_str(),
                        "--work-tree=.",
                        "rev-list",
                        "--max-count=1",
                        "HEAD",
                        "--branches",
                        "--not",
                        "--remotes",
                    ],
                )
                .await?;
                if !ref_info.stdout.is_empty() {
                    return Err(AppError::conflict("子模块有未推送的提交，保留原件"));
                }
            }
            if sub.exists()
                && std::fs::read_dir(&sub)?.next().is_some()
                && (!sub.join(".git").exists()
                    || git::current_commit(&sub).await? != *sha
                    || git::has_uncommitted_changes(&sub).await?)
            {
                return Err(AppError::conflict(format!(
                    "子模块 {path} 有本地文件或提交不一致，保留原件"
                )));
            }
        }
        git_in(repo, ["submodule", "init"]).await?;
        git_in(repo, ["submodule", "sync"]).await?;
        for (path, sha) in links {
            let key = &names[&path];
            let url = chars(
                &git_in(repo, ["config", "--get", &format!("{key}.url")])
                    .await?
                    .stdout,
            );
            export::validate_repo(&url)?;
            authenticated(
                &url,
                creds,
                Some(repo),
                ["submodule", "update", "--init", "--checkout", "--", &path],
            )
            .await?;
            let sub = repo.join(&path);
            let files = git_in(&sub, ["ls-files", "-z"]).await?;
            if !sub.join(".git").exists()
                || git::current_commit(&sub).await? != sha
                || files.stdout.is_empty()
                || git::has_uncommitted_changes(&sub).await?
                || (path == "assets/script/channel-sdk" && !sub.join("ChannelFactory.ts").is_file())
            {
                return Err(AppError::conflict(format!(
                    "子模块 {path} 的提交或文件校验失败"
                )));
            }
            stack.push(sub);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const SDK: &str = "assets/script/channel-sdk";

    async fn setup() -> Result<(tempfile::TempDir, PathBuf), AppError> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for name in ["sdk", "main"] {
            let d = root.join(name);
            fs::create_dir(&d)?;
            git_in(&d, ["init", "--quiet", "--initial-branch=master"]).await?;
            git_in(&d, ["config", "user.name", "Fixture"]).await?;
            git_in(&d, ["config", "user.email", "fixture@example.invalid"]).await?;
            fs::write(d.join("ChannelFactory.ts"), "export {}")?;
            git_in(&d, ["add", "."]).await?;
            git_in(&d, ["commit", "-qm", "initial"]).await?;
        }
        let main = root.join("main");
        git_in(&main, ["branch", "test-infra"]).await?;
        git_in(
            &main,
            [
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                root.join("sdk").to_str().unwrap(),
                SDK,
            ],
        )
        .await?;
        git_in(&main, ["commit", "-qm", "declare sdk"]).await?;
        git_in(root, ["clone", "--quiet", "--no-local", "main", "work"]).await?;
        let work = root.join("work");
        Ok((temp, work))
    }
    #[test]
    fn target_names_match_legacy_conflict_rule() {
        assert_eq!(target("a/b", &[]), "test/a/b");
        assert_eq!(target("a/b", &["test".into()]), "test-a-b");
    }
    #[tokio::test]
    async fn missing_module_follows_final_gitlink_and_protects_dirty_content()
    -> Result<(), AppError> {
        let (_temp, work) = setup().await?;
        let auth = GitConfig::default();
        git_in(&work, ["checkout", "--detach", "origin/test-infra"]).await?;
        sync_modules(&work, &auth).await?;
        assert!(!work.join(SDK).join("ChannelFactory.ts").exists());
        git_in(&work, ["checkout", "--detach", "origin/master"]).await?;
        repair_missing(&work, &auth).await?;
        let dir = work.join(SDK);
        let file = dir.join("ChannelFactory.ts");
        assert!(file.is_file());
        let pinned = git::current_commit(&dir).await?;
        fs::write(&file, b"local changes")?;
        assert!(repair_missing(&work, &auth).await.is_err());
        assert_eq!(fs::read(&file)?, b"local changes");
        git_in(
            &dir,
            [
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qam",
                "private change",
            ],
        )
        .await?;
        assert_ne!(git::current_commit(&dir).await?, pinned);
        fs::rename(&dir, work.parent().unwrap().join("protected"))?;
        assert!(repair_missing(&work, &auth).await.is_err());
        assert!(!file.exists());
        assert_eq!(
            fs::read(work.parent().unwrap().join("protected/ChannelFactory.ts"))?,
            b"local changes"
        );
        Ok(())
    }
    #[tokio::test]
    async fn repair_refuses_lock_unpushed_work_and_corruption() -> Result<(), AppError> {
        let (_temp, work) = setup().await?;
        let creds = GitConfig::default();
        let lock = work.join(".git/index.lock");
        let file = fs::File::create(&lock)?;
        assert!(repair_missing(&work, &creds).await.is_err());
        assert!(lock.exists());
        drop(file);
        fs::remove_file(&lock)?;
        fs::write(work.join("mine"), "value")?;
        assert!(repair_missing(&work, &creds).await.is_err());
        git_in(&work, ["add", "mine"]).await?;
        git_in(
            &work,
            [
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "local",
            ],
        )
        .await?;
        assert!(
            repair_missing(&work, &creds)
                .await
                .unwrap_err()
                .message()
                .contains("未推送")
        );
        fs::write(work.join(".git/HEAD"), "corrupt")?;
        assert!(repair_missing(&work, &creds).await.is_err());
        assert_eq!(fs::read_to_string(work.join("mine"))?, "value");
        assert_eq!(fs::read_to_string(work.join(".git/HEAD"))?, "corrupt");
        Ok(())
    }
}
