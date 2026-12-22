use crate::{
    error::AppError,
    models::AppSettings,
    process::Command,
    services::{export::repo_key, preview},
    state::AppState,
};
use cocos_build_lan_contract::preview::Dashboard;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::timeout,
};
use uuid::Uuid;

pub(super) fn workspaces(
    state: &AppState,
    settings: &AppSettings,
    doc: &Dashboard,
) -> BTreeMap<String, PathBuf> {
    let mut dirs = BTreeMap::new();
    let mut add = |id: String, dir: PathBuf| {
        if dir.is_dir() {
            dirs.insert(id, dir);
        }
    };
    for p in &settings.projects {
        if !preview_store::valid_name(&p.workspace_dir_key) {
            continue;
        }
        add(format!("main:{}", p.id), state.workspace_main_repo_dir(p));
        for t in &settings.package_tasks {
            let project = settings
                .task_groups
                .iter()
                .find(|g| g.id == t.task_group_id)
                .map(|g| g.project_id.as_str())
                .or_else(|| t.project.as_ref().map(|q| q.project_id.as_str()));
            if project != Some(&p.id) || !preview_store::valid_name(&t.id) {
                continue;
            }
            for kind in ["code", "asset"] {
                add(
                    format!("{kind}:{}", t.id),
                    state
                        .workspace_project_dir(p)
                        .join("tasks")
                        .join(&t.id)
                        .join(format!("{kind}-repo")),
                );
            }
        }
    }
    for t in &doc.tasks {
        if let Ok(id) = Uuid::parse_str(&t.id) {
            let dir = state
                .workspaces_dir()
                .join("preview/runs")
                .join(id.simple().to_string());
            add(format!("preview:{}", t.id), dir.join("project"));
        }
    }
    dirs
}

pub(super) async fn resolve(state: &AppState, id: &str) -> Result<PathBuf, AppError> {
    let settings = state.get_settings().await;
    let doc = preview::dashboard(state).await?;
    let root = state.workspaces_dir();
    let path = workspaces(state, &settings, &doc)
        .remove(id)
        .ok_or_else(|| AppError::not_found("未找到该受管工作目录"))?;
    let relative = path
        .strip_prefix(&root)
        .map_err(|_| AppError::forbidden("非法工作区"))?;
    let expected = root.canonicalize()?.join(relative);
    if path.canonicalize()? != expected || expected.join(".git").is_symlink() {
        return Err(AppError::forbidden("工作目录包含重定向"));
    }
    Ok(expected)
}

fn automatic(program: &str, args: &[String]) -> bool {
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    matches!(
        (program, args.as_slice()),
        ("pwd", [])
            | ("ls", [] | ["-la"] | ["-lan"])
            | ("du", ["-sh", "."])
            | (
                "git",
                ["status"]
                    | ["status", "--short"]
                    | ["status", "--short", "--branch"]
                    | ["rev-parse", "HEAD"]
                    | ["branch", "--show-current"]
                    | ["fsck"]
                    | ["fsck", "--connectivity-only"]
                    | ["fsck", "--full"]
                    | ["submodule", "status"]
                    | ["submodule", "status", "--recursive"]
                    | ["diff", "--stat"]
                    | ["diff", "--cached", "--stat"]
                    | ["log", "-1", "--oneline"]
            )
    ) || matches!((program,args.as_slice()),("lsof",[path]) if preview_store::valid_key(path) && !path.starts_with('-'))
}

async fn developer_dir() -> Result<PathBuf, AppError> {
    let result = timeout(
        Duration::from_secs(5),
        Command::new("/usr/bin/xcode-select").arg("-p").output(),
    )
    .await
    .map_err(|_| AppError::conflict("获取 Git 工具目录超时"))??;
    let dir = Path::new(String::from_utf8_lossy(&result.stdout).trim()).canonicalize()?;
    if !result.status.success()
        || !(dir == Path::new("/Library/Developer/CommandLineTools")
            || dir.starts_with("/Applications") && dir.ends_with("Contents/Developer"))
    {
        return Err(AppError::conflict("需要 macOS 开发者命令行工具"));
    }
    Ok(dir)
}

fn executable(program: &str, tools: &Path) -> Result<PathBuf, AppError> {
    if program.is_empty()
        || !program
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        || program.starts_with(['-', '.'])
    {
        return Err(AppError::validation("仅接受程序名称"));
    }
    if program == "git" {
        return Ok(tools.join("usr/bin/git"));
    }
    ["/bin", "/usr/bin", "/usr/sbin"]
        .iter()
        .map(|bin| Path::new(bin).join(program))
        .find(|p| p.is_file() && !p.is_symlink())
        .ok_or_else(|| AppError::validation("未找到系统工具"))
}

async fn confirm(dir: &Path, bin: &Path, args: &[String]) -> Result<(), AppError> {
    // Pass untrusted strings as argv, never as AppleScript source or a shell command.
    let prompt = format!(
        "工作目录\n{}\n程序\n{}\n完整参数\n{}\n\n该命令可能更改或删除项目文件，包括 Git 内容。仅允许本次执行吗？",
        dir.display(),
        bin.display(),
        serde_json::to_string(args)?
    );
    let script = r#"on run argv
set decision to display dialog (item 1 of argv) buttons {"拒绝", "允许这一次"} default button "拒绝" cancel button "拒绝" with title "构建机 MCP 命令确认" with icon caution giving up after 60
if (not gave up of decision) and (button returned of decision is "允许这一次") then return "allow"
end run"#;
    let answer = timeout(
        Duration::from_secs(65),
        Command::new("/usr/bin/osascript")
            .args(["-e", script, "--", &prompt])
            .output(),
    )
    .await;
    if matches!(answer,Ok(Ok(ref out)) if out.status.success() && out.stdout==b"allow\n") {
        Ok(())
    } else {
        Err(AppError::forbidden("用户未批准或确认已超时"))
    }
}

const PROFILE: &str = include_str!("command.sb");
const LIMIT: usize = 32 * 1024;
async fn capture(mut stream: impl AsyncRead + Unpin) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    (&mut stream)
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > LIMIT {
        tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
        bytes.truncate(LIMIT);
        bytes.extend_from_slice("\n[截断]".as_bytes());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn execute(
    dir: &Path,
    tools: &Path,
    bin: &Path,
    args: &[String],
    allow_write: bool,
) -> Result<Value, AppError> {
    let mut profile = PROFILE.to_owned();
    if allow_write {
        profile.push_str("\n(allow file-write* (subpath (param \"ROOT\")))")
    }
    if bin == Path::new("/usr/sbin/lsof") && !allow_write {
        profile.push_str("\n(allow process-info*)")
    }
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.current_dir(dir)
        .env_clear()
        .env(
            "PATH",
            format!("{}/usr/bin:/bin:/usr/bin:/usr/sbin", tools.display()),
        )
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .args([
            "-D",
            &format!("ROOT={}", dir.display()),
            "-D",
            &format!("TOOLS={}", tools.display()),
            "-p",
            &profile,
        ])
        .arg(bin);
    if bin.ends_with("git") {
        cmd.args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.untrackedCache=false",
        ]);
    }
    if bin.ends_with("lsof") && !allow_write {
        // lsof may inspect other processes only for this one verified workspace file.
        let path = dir.join(&args[0]);
        if path.canonicalize()? != path || !path.is_file() {
            return Err(AppError::forbidden("只能查看工作目录内普通文件的占用"));
        }
        cmd.args(["-nP", "-Fpc", "--"]);
    }
    let mut child = cmd
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (status, out, err) = tokio::try_join!(child.wait(), capture(stdout), capture(stderr))?;
    Ok(json!({"exitCode":status.code(),"success":status.success(),"stdout":out,"stderr":err}))
}

fn identity(dir: &Path) -> std::io::Result<(u64, u64)> {
    let meta = dir.symlink_metadata()?;
    Ok((meta.dev(), meta.ino()))
}

pub(super) async fn run(
    state: &AppState,
    id: &str,
    program: &str,
    args: &[String],
) -> Result<Value, AppError> {
    let dir = resolve(state, id).await?;
    let tools = developer_dir().await?;
    let bin = executable(program, &tools)?;
    if args.len() > 40
        || serde_json::to_vec(args)?.len() > 1024
        || args.iter().any(|a| {
            a.chars().any(|c| {
                c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
        })
    {
        return Err(AppError::validation("参数过长或包含控制字符"));
    }
    let direct = automatic(program, args);
    let request = Uuid::new_v4();
    let audit = repo_key(&serde_json::to_string(&(id, program, args))?);
    tracing::info!(%request, %audit, %program, direct, "MCP 命令请求");
    let result = async {
        let original = identity(&dir)?;
        if !direct {
            confirm(&dir, &bin, args).await?
        }
        let _edit = state.settings_edit.lock().await;
        let _idle = if direct {
            None
        } else {
            Some(state.idle_queue().await?)
        };
        if resolve(state, id).await? != dir
            || identity(&dir)? != original
            || executable(program, &tools)? != bin
        {
            return Err(AppError::conflict("工作目录或程序已变化，请重新请求"));
        }
        timeout(
            Duration::from_secs(30),
            execute(&dir, &tools, &bin, args, !direct),
        )
        .await
        .map_err(|_| AppError::conflict("命令超时，已停止进程组"))?
    }
    .await;
    tracing::info!(%request, %audit, code=?result.as_ref().ok().and_then(|v|v["exitCode"].as_i64()),"MCP 命令结束");
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn command_policy_checks_complete_arguments() {
        let policy = |bin, args: &[&str]| {
            automatic(bin, &args.iter().map(|a| (*a).into()).collect::<Vec<_>>())
        };
        assert!(policy("git", &["status", "--short", "--branch"]));
        assert!(policy("lsof", &[".git/index.lock"]));
        for (bin, args) in [
            ("git", vec!["-c", "alias.status=ls", "status"]),
            ("git", vec!["status", "--ignored"]),
            ("git", vec!["checkout", "master"]),
            ("git", vec!["fsck", "--lost-found"]),
            ("/bin/ls", vec![]),
            ("ls", vec!["/"]),
            ("lsof", vec!["../file"]),
            ("lsof", vec!["-i"]),
            ("sh", vec!["-c", "ls"]),
        ] {
            assert!(!policy(bin, &args));
        }
    }
    #[tokio::test]
    async fn sandbox_enforces_filesystem_scope_and_observes_open_file() -> Result<(), AppError> {
        let tools = developer_dir().await?;
        let dir = tempfile::tempdir()?;
        let repo = dir.path().canonicalize()?.join("work");
        fs::create_dir(&repo)?;
        let secret = dir.path().join("outside");
        fs::write(&secret, "hidden-value")?;
        std::os::unix::fs::symlink(&secret, repo.join("redirect"))?;
        fs::write(repo.join("read"), "inside")?;
        let exec = |name: &str| executable(name, &tools).unwrap();
        let read = execute(&repo, &tools, &exec("cat"), &["read".to_owned()], false).await?;
        assert_eq!(read["stdout"], "inside");
        for write in [false, true] {
            let read =
                execute(&repo, &tools, &exec("cat"), &["redirect".to_owned()], write).await?;
            assert_eq!(read["success"], false);
            assert!(!read.to_string().contains("hidden-value"));
            let write_result = execute(
                &repo,
                &tools,
                &exec("touch"),
                &["../deny".to_owned()],
                write,
            )
            .await?;
            assert_eq!(write_result["success"], false);
            assert!(!dir.path().join("deny").exists());
            let own = execute(&repo, &tools, &exec("touch"), &["edit".to_owned()], write).await?;
            assert_eq!(own["success"], write);
        }
        let _file = fs::File::open(repo.join("read"))?;
        assert!(
            execute(
                &repo,
                &tools,
                &exec("lsof"),
                &["redirect".to_owned()],
                false
            )
            .await
            .is_err()
        );
        let owners = execute(&repo, &tools, &exec("lsof"), &["read".to_owned()], false).await?;
        assert!(
            owners["stdout"]
                .as_str()
                .unwrap()
                .contains(&format!("p{}", std::process::id()))
        );
        crate::git::run_git_in_repo(&repo, ["init", "-q"]).await?;
        let git = execute(
            &repo,
            &tools,
            &exec("git"),
            &["status".to_owned(), "--short".to_owned()],
            false,
        )
        .await?;
        assert_eq!(git["success"], true, "{git}");
        Ok(())
    }
    #[tokio::test]
    async fn workspace_id_rejects_paths_and_symlinks() -> Result<(), AppError> {
        let temp = tempfile::tempdir()?;
        let s = AppState::load(temp.path().to_owned()).await;
        let p = crate::models::Project {
            id: "p".into(),
            name: "proj".into(),
            workspace_dir_key: "key".into(),
            ..Default::default()
        };
        let dir = s.workspace_main_repo_dir(&p);
        s.save_settings(AppSettings {
            projects: vec![p],
            ..Default::default()
        })
        .await?;
        fs::create_dir_all(&dir)?;
        assert_eq!(resolve(&s, "main:p").await?, dir.canonicalize()?);
        assert!(resolve(&s, "../../").await.is_err());
        fs::remove_dir(&dir)?;
        std::os::unix::fs::symlink(temp.path(), &dir)?;
        assert!(resolve(&s, "main:p").await.is_err());
        Ok(())
    }
    #[tokio::test]
    async fn output_limit_does_not_block_producer() {
        let data = vec![b'x'; LIMIT * 3];
        let result = capture(&data[..]).await.unwrap();
        assert!(result.ends_with("[截断]"));
        assert!(result.len() < LIMIT + 20);
    }
}
