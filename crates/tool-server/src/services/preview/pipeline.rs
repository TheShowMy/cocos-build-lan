use super::{worker::Prepared, *};
use crate::{
    git,
    services::build::{
        cocos::{self, BuildTarget},
        write_log_line,
    },
};
use preview_store::{Publication, Release};
use serde_json::{Value, json};
use std::path::Path;
use tokio::fs;

pub(super) async fn append(state: &AppState, id: &str, text: &str) -> Result<(), AppError> {
    fs::create_dir_all(state.logs_dir()).await?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(state, id)?)
        .await?;
    let text = crate::services::redact(state, text).await;
    write_log_line(
        &mut file,
        &format!("{} {text}", Local::now().format("%H:%M:%S")),
    )
    .await
}

async fn phase(state: &AppState, id: &str, pct: u8, name: &str) -> Result<(), AppError> {
    progress(state, id, pct, name).await?;
    append(state, id, name).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Template {
    build: Value,
    injection: Option<Injection>,
}
#[derive(Deserialize)]
struct Injection {
    #[serde(rename = "type")]
    kind: String,
    target: String,
    field: String,
}
impl Template {
    async fn load(state: &AppState, project: &str) -> Result<Self, AppError> {
        let path = state
            .data_dir()
            .join("preview-templates")
            .join(format!("{}.json", export::repo_key(project)));
        if path.exists() {
            return Ok(serde_json::from_slice(&fs::read(path).await?)?);
        }
        Ok(Self {
            build: serde_json::from_str(include_str!("../preview-template.json"))?,
            injection: None,
        })
    }
    async fn render(
        mut self,
        repo: &Path,
        version: &str,
        resource: u32,
        url: &str,
    ) -> Result<Value, AppError> {
        if let Some(inject) = self.injection {
            if inject.kind != "file_json"
                || !preview_store::valid_key(&inject.target)
                || inject.field.is_empty()
            {
                return Err(AppError::validation("在线配置注入格式无效"));
            }
            let target = repo.join(inject.target).canonicalize()?;
            if !target.starts_with(repo.canonicalize()?)
                || target.extension().is_none_or(|e| e != "json")
            {
                return Err(AppError::validation("注入目标必须为项目内的 JSON 文件"));
            }
            let mut document: Value = serde_json::from_slice(&fs::read(&target).await?)?;
            let mut cursor = &mut document;
            let mut parts = inject.field.split('.').peekable();
            while let Some(part) = parts.next() {
                let object = cursor
                    .as_object_mut()
                    .ok_or_else(|| AppError::validation("注入字段的父级不是对象"))?;
                if parts.peek().is_none() {
                    object.insert(part.into(), json!(url));
                    break;
                }
                cursor = object
                    .get_mut(part)
                    .ok_or_else(|| AppError::validation("注入字段的父级不存在"))?;
            }
            fs::write(target, serde_json::to_vec_pretty(&document)?).await?;
        }
        if self.build["platform"] != "web-mobile"
            || !self.build["buildPath"].is_string()
            || !self.build["packages"]["web-mobile-build"].is_object()
        {
            return Err(AppError::validation(
                "预览构建模板缺少 web-mobile-build 或 buildPath",
            ));
        }
        // Creator extensions resolve project:// paths relative to the checkout.
        self.build["buildPath"] = json!("project://build");
        self.build["outputName"] = json!("web-mobile");
        let options = &mut self.build["packages"]["web-mobile-build"];
        // The game extension may publish to Git if a formal publishPath leaks into this template.
        options["publishPath"] = json!("");
        let descriptor = repo.join("extensions/web-mobile-build/settingOption.json");
        if descriptor.is_file() {
            let descriptor: Value = serde_json::from_slice(&fs::read(descriptor).await?)?;
            if let Some([only]) = descriptor["channel"]["items"].as_array().map(Vec::as_slice)
                && only["value"].is_string()
            {
                options["channel"] = only["value"].clone();
            }
        }
        patch(options, version, resource, url)?;
        Ok(self.build)
    }
}
fn patch(settings: &mut Value, version: &str, resource: u32, url: &str) -> Result<(), AppError> {
    if !settings.is_object() {
        return Err(AppError::validation("无效的运行时设置"));
    }
    settings["version"] = json!(version);
    settings["resVersion"] = json!(resource.to_string());
    settings["onlineConfigUrl"] = json!(url);
    Ok(())
}
fn stage_db(repo: &Path, db: &Path) -> Result<(), AppError> {
    let mut tables = Vec::new();
    for (src, prefix) in [("assets/db", ""), ("assets/resources/i18n", "i18n")] {
        let from = repo.join(src);
        if !from.canonicalize()?.starts_with(repo.canonicalize()?) {
            return Err(AppError::validation("配置目录超出项目"));
        }
        let count = tables.len();
        for entry in walkdir::WalkDir::new(&from) {
            let entry = entry.map_err(std::io::Error::from)?;
            if entry.file_type().is_dir() {
                continue;
            }
            if !entry.file_type().is_file() {
                return Err(AppError::validation("配置目录不允许链接"));
            }
            let path = entry.path();
            let rel = Path::new(prefix).join(path.strip_prefix(&from).unwrap());
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("meta"))
                || rel == Path::new("db-manifest.json")
            {
                continue;
            }
            if path.extension().is_some_and(|e| e == "json") {
                serde_json::from_slice::<Value>(&std::fs::read(path)?).map_err(|e| {
                    AppError::validation(format!("配置 {} 无效: {e}", rel.display()))
                })?;
                tables.push(rel.with_extension("").to_string_lossy().replace('\\', "/"));
            }
            let dest = db.join(rel);
            std::fs::create_dir_all(dest.parent().unwrap())?;
            std::fs::copy(path, dest)?;
        }
        if count == tables.len() {
            return Err(AppError::validation(format!("{src} 未导出有效 JSON")));
        }
    }
    tables.sort();
    std::fs::write(
        db.join("db-manifest.json"),
        serde_json::to_vec(
            &json!({"version":Local::now().format("%Y%m%d-%H%M%S").to_string(),"tables":tables}),
        )?,
    )?;
    Ok(())
}

fn run_dir(state: &AppState, id: &str) -> Result<PathBuf, AppError> {
    let id = Uuid::parse_str(id).map_err(|_| AppError::validation("任务 ID 无效"))?;
    Ok(state
        .workspaces_dir()
        .join("preview/runs")
        .join(id.simple().to_string()))
}
pub(super) async fn cleanup(state: &AppState, task: &Execution) {
    let Ok(root) = run_dir(state, &task.id) else {
        return;
    };
    if root.is_symlink()
        || fs::read_to_string(root.join(".owner"))
            .await
            .as_deref()
            .ok()
            != Some(&task.id)
    {
        return;
    }
    let repo = root.join("project");
    if repo.join(".git/index.lock").exists() {
        return;
    }
    let expected = data(state).await.ok().and_then(|d| {
        d.tasks.iter().find(|t| t.id == task.id).map(|t| {
            if t.merged.is_empty() {
                t.upstream.clone()
            } else {
                t.merged.clone()
            }
        })
    });
    if expected.is_none() || git::current_commit(&repo).await.ok() != expected {
        return;
    }
    if let Err(e) = fs::remove_dir_all(&root).await {
        tracing::warn!(%e,"清理独立预览副本失败")
    }
}

pub(super) async fn remove_branch_runs(state: &AppState, env_id: &str) -> Result<(), AppError> {
    let preview = state.workspaces_dir().join("preview");
    let runs = preview.join("runs");
    if preview.is_symlink() || runs.is_symlink() {
        return Err(AppError::conflict("预览工作区路径异常，已保留原件"));
    }
    if !runs.try_exists()? {
        return Ok(());
    }
    let known = data(state)
        .await?
        .tasks
        .iter()
        .filter(|t| t.env_id == env_id)
        .map(|t| t.id.clone())
        .collect::<HashSet<_>>();
    let mut entries = fs::read_dir(runs).await?;
    while let Some(entry) = entries.next_entry().await? {
        let Ok(uuid) = Uuid::parse_str(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        let id = uuid.to_string();
        let root = entry.path();
        if root != run_dir(state, &id)? {
            continue;
        }
        if !entry.file_type().await?.is_dir() {
            if known.contains(&id) {
                return Err(AppError::conflict("预览副本目录异常，已保留原件"));
            }
            continue;
        }
        // The extra marker also covers failed runs older than the history limit.
        let marker = root.join(".branch");
        let belongs = if marker.try_exists()? && !marker.is_symlink() {
            fs::read_to_string(&marker).await? == env_id
        } else {
            known.contains(&id)
        };
        if !belongs && !known.contains(&id) {
            continue;
        }
        let owner = root.join(".owner");
        let repo = root.join("project");
        if !belongs
            || owner.is_symlink()
            || fs::read_to_string(&owner).await?.trim() != id
            || repo.is_symlink()
            || repo.join(".git").is_symlink()
            || repo.join(".git/index.lock").try_exists()?
            || repo.join(".git/HEAD.lock").try_exists()?
        {
            return Err(AppError::conflict(format!(
                "预览副本 {id} 正被占用或归属不明，已保留原件"
            )));
        }
        fs::remove_dir_all(&root).await?;
    }
    Ok(())
}

pub(super) async fn prepare(
    state: &AppState,
    task: &Execution,
    input: &Inputs,
) -> Result<Prepared, AppError> {
    let id = &task.id;
    let env = &input.env;
    let creds = state.get_settings().await.git_config;
    let full = task.kind == Kind::Build;
    phase(state, id, 5, "检查项目分支").await?;
    let heads = repository::heads(input, &creds, full).await?;
    change(state, |d| {
        let t = d.task(id)?;
        t.upstream.clone_from(&heads.upstream);
        t.infra.clone_from(&heads.infra);
        Ok(())
    })
    .await?;
    if task.scheduled
        && data(state).await?.published.iter().any(|p| {
            p.scope == input.scope
                && p.identity == input.identity()
                && p.upstream == heads.upstream
                && p.infra == heads.infra
        })
    {
        append(state, id, "业务及基础分支均无变化").await?;
        return Ok(Prepared::Skipped);
    }
    let mut publish = None;
    if task.kind != Kind::ConfigPull {
        let storage = store(state).await?;
        let prior = storage.manifest(&input.scope).await?;
        let previous = prior.current();
        if !full && previous.is_none() {
            return Err(AppError::validation("该分支尚未发布，请先完整构建"));
        }
        let local = {
            let doc = data(state).await?;
            doc.published
                .iter()
                .find(|p| p.scope == input.scope)
                .map(|p| p.resource)
                .or_else(|| doc.resource_seeds.get(&input.scope).copied())
                .unwrap_or(0)
        };
        let resource = local
            .max(previous.map_or(0, |p| p.resource))
            .checked_add(1)
            .ok_or_else(|| AppError::validation("资源版本溢出"))?;
        publish = Some((storage, prior, resource));
    }
    let engine = if full {
        Some(state.find_engine(&input.engine).await?)
    } else {
        None
    };
    if full {
        worker::notify(state, input, id, "开始").await;
    }
    let root = run_dir(state, id)?;
    fs::create_dir_all(root.parent().unwrap()).await?;
    fs::create_dir(&root).await?;
    fs::write(root.join(".owner"), id).await?;
    fs::write(root.join(".branch"), &env.id).await?;
    let repo = root.join("project");
    phase(state, id, 10, "创建预览工作区").await?;
    repository::checkout(state, input, &creds, &heads, &repo).await?;
    if full {
        phase(state, id, 20, "合并基础分支并校验子模块").await?;
        let (target, merged) = repository::merge(&repo, input, &creds, &heads).await?;
        change(state, |d| {
            let t = d.task(id)?;
            t.target.clone_from(&target);
            t.merged.clone_from(&merged);
            Ok(())
        })
        .await?;
        // Validate the selected configuration against the merged revision
        // before the first externally visible operation.
        let channel: Value =
            serde_json::from_slice(&fs::read(repo.join("python/config/channel.json")).await?)?;
        let url = export::channel_url(&channel, &env.config_name)?;
        export::branch_head(url, &env.config_branch, &creds).await?;
        phase(state, id, 25, &format!("推送 origin/{target} · {merged}")).await?;
        repository::push(&repo, &input.project.origin, &creds, &target, &merged).await?;
    }
    phase(state, id, 30, "Rust 导出配置").await?;
    let (config, output) = export::Export {
        root: &repo,
        cache: &state.workspaces_dir().join("preview/config"),
        channel: &env.config_name,
        branch: &env.config_branch,
        credentials: &creds,
    }
    .run()
    .await?;
    append(state, id, &format!("{}\n{}", output.stdout, output.stderr)).await?;
    if !output.success {
        return Err(AppError::internal(format!(
            "配置导出失败，退出码 {}",
            output.exit_code
        )));
    }
    change(state, |d| {
        d.task(id)?.config.clone_from(&config);
        Ok(())
    })
    .await?;
    let Some((storage, prior, resource)) = publish else {
        return Ok(Prepared::Pulled);
    };
    let db = root.join("db");
    phase(state, id, 36, "校验数据表和多语言").await?;
    let (source, stage) = (repo.clone(), db.clone());
    tokio::task::spawn_blocking(move || stage_db(&source, &stage))
        .await
        .map_err(|_| AppError::internal("配置校验中断"))??;
    let online = format!("{PUBLIC_BASE}/{}/db", input.scope);
    let execution = Uuid::parse_str(id).unwrap();
    let (game, mut settings, release) = if let Some(engine) = engine {
        let output = repo.join("build");
        fs::create_dir_all(&output).await?;
        let template = Template::load(state, &input.project.project_id).await?;
        let build = template
            .render(&repo, &env.version, resource, &online)
            .await?;
        let config_path = root.join("build.json");
        fs::write(&config_path, serde_json::to_vec_pretty(&build)?).await?;
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(log_path(state, id)?)
            .await?;
        cocos::execute_cocos_build(
            state,
            BuildTarget::Preview(id),
            &input.scope,
            &engine,
            &repo,
            &config_path,
            &mut log,
        )
        .await?;
        let game = if output.join("web-mobile").is_dir() {
            output.join("web-mobile")
        } else {
            output
        };
        let settings: Value =
            serde_json::from_slice(&fs::read(game.join("src/settings.json")).await?)?;
        let project: Value = serde_json::from_slice(
            &fs::read(repo.join("settings/v2/packages/project.json"))
                .await
                .unwrap_or_default(),
        )
        .unwrap_or_default();
        let size = |key: &str, fallback| {
            project["general"]["designResolution"][key]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0)
                .unwrap_or(fallback)
        };
        let release = Release {
            execution,
            game: execution,
            version: env.version.clone(),
            resource,
            upstream: heads.upstream,
            infra: heads.infra,
            config,
            width: size("width", 1280),
            height: size("height", 720),
        };
        (Some(game), settings, release)
    } else {
        let prior_release = prior.current().unwrap();
        let key = prior.object(&input.scope, "entry", "src/settings.json")?;
        let bytes = storage
            .read(&key, None)
            .await?
            .ok_or_else(|| AppError::validation("缺少上次发布的运行时设置"))?
            .bytes()
            .await
            .map_err(|_| AppError::internal("读取运行时设置失败"))?;
        let release = Release {
            execution,
            version: env.version.clone(),
            resource,
            config,
            ..prior_release.clone()
        };
        (None, serde_json::from_slice(&bytes)?, release)
    };
    patch(&mut settings, &env.version, resource, &online)?;
    phase(state, id, 96, "上传并回读校验").await?;
    let p = Publication {
        scope: input.scope.clone(),
        prior,
        release,
    };
    storage
        .stage(&p, game.as_deref(), &db, serde_json::to_vec(&settings)?)
        .await?;
    branches::sync_directory(state).await?;
    Ok(Prepared::Staged(Box::new((storage, p))))
}

#[cfg(test)]
#[tokio::test]
async fn preview_output_stays_in_the_run_checkout_and_disables_formal_publish()
-> Result<(), AppError> {
    let root = tempfile::tempdir()?;
    let repo = root.path().join("project");
    fs::create_dir(&repo).await?;
    let template = Template {
        build: json!({
            "platform": "web-mobile",
            "buildPath": "E:/old",
            "packages": {"web-mobile-build": {"publishPath": "E:/delivery"}}
        }),
        injection: None,
    };
    let build = template.render(&repo, "1.0.0", 7, "/db").await?;
    // cc-obfuscated-3_x computes the path by stripping this prefix and
    // concatenating the rest to the project root, even when disabled.
    let relative = build["buildPath"]
        .as_str()
        .unwrap()
        .strip_prefix("project://")
        .unwrap();
    assert_eq!(repo.join(relative), repo.join("build"));
    assert_eq!(build["outputName"], "web-mobile");
    let options = &build["packages"]["web-mobile-build"];
    assert_eq!(options["publishPath"], "");
    assert_eq!(options["resVersion"], "7");
    Ok(())
}
