mod branches;
mod pipeline;
mod repository;
mod worker;

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::atomic::Ordering,
};

use chrono::{Local, NaiveTime};
use cocos_build_lan_contract::preview::*;
use preview_store::{DirectoryEntry, Store, valid_name};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, MutexGuard, Notify, OnceCell};
use uuid::Uuid;

use super::export;
use crate::{
    error::AppError,
    models::{AppSettings, PublicSettingsUpdate},
    state::{AppState, persist_json},
};
pub use branches::{add_branch, delete_branch};
#[cfg(target_os = "macos")]
pub(crate) use repository::repair_missing;
pub use repository::{branches, channels};
pub use worker::start;

const COMMITTING: &str = "切换发布清单";
const VERIFYING: &str = "等待核实发布清单";
const CANCELING: &str = "正在取消";

#[derive(Default)]
pub struct Preview {
    data: OnceCell<Mutex<Document>>,
    wakeup: Notify,
    discovery: Mutex<()>,
    directory: Mutex<Option<Vec<DirectoryEntry>>>,
    maintenance: Mutex<()>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Document {
    catalog: Catalog,
    tasks: Vec<Execution>,
    /// Only unfinished runs need their parameter snapshot.
    inputs: BTreeMap<String, Inputs>,
    published: Vec<Published>,
    deleting: Vec<String>,
    resource_seeds: BTreeMap<String, u32>,
    last_schedule: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Inputs {
    project: PreviewProject,
    upstream: String,
    engine: String,
    env: Environment,
    scope: String,
    bots: Vec<String>,
}
impl Inputs {
    fn identity(&self) -> String {
        export::repo_key(
            &[
                &self.upstream,
                &self.project.origin,
                &self.project.infra_branch,
                &self.env.branch,
            ]
            .map(String::as_str)
            .join("\n"),
        )
    }
}
impl Document {
    fn task(&mut self, id: &str) -> Result<&mut Execution, AppError> {
        self.tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| AppError::not_found("预览执行记录不存在"))
    }
    fn finish(&mut self, id: &str, status: Status, error: Option<String>) -> Result<(), AppError> {
        let task = self.task(id)?;
        task.status = status;
        if status == Status::Success {
            task.progress = 100
        }
        task.phase = status.label().to_string();
        task.finished_at = Some(Local::now().to_rfc3339());
        task.error = error;
        self.inputs.remove(id);
        Ok(())
    }
    fn enqueue(
        &mut self,
        settings: &AppSettings,
        env_id: &str,
        kind: Kind,
        scheduled: bool,
    ) -> Result<Execution, AppError> {
        if self.deleting.iter().any(|id| id == env_id) {
            return Err(AppError::conflict("该分支正在删除，请完成清理后再添加"));
        }
        let env = self
            .catalog
            .environments
            .iter()
            .find(|e| e.id == env_id)
            .ok_or_else(|| AppError::not_found("预览分支不存在"))?;
        let (project, line) = self
            .catalog
            .parents(env)
            .ok_or_else(|| AppError::validation("预览分支缺少对应的项目"))?;
        if line.frozen {
            return Err(AppError::conflict("该预览已冻结"));
        }
        let cfg = settings
            .projects
            .iter()
            .find(|p| p.id == project.project_id)
            .ok_or_else(|| AppError::not_found("项目不存在"))?;
        let scope = self.catalog.scope(env).unwrap();
        let task = Execution {
            id: Uuid::new_v4().to_string(),
            env_id: env.id.clone(),
            scope: scope.clone(),
            kind,
            scheduled,
            status: Status::Pending,
            phase: "等待执行".into(),
            progress: 0,
            created_at: Local::now().to_rfc3339(),
            finished_at: None,
            branch: env.branch.clone(),
            config_name: env.config_name.clone(),
            config_branch: env.config_branch.clone(),
            upstream: String::new(),
            infra: String::new(),
            config: String::new(),
            merged: String::new(),
            target: String::new(),
            error: None,
        };
        self.inputs.insert(
            task.id.clone(),
            Inputs {
                project: project.clone(),
                upstream: cfg.git_url.clone(),
                engine: cfg.engine_name.clone(),
                env: env.clone(),
                scope,
                bots: self.catalog.bot_ids.clone(),
            },
        );
        self.tasks.push(task.clone());
        let mut keep = 0;
        self.tasks.reverse();
        self.tasks.retain(|t| {
            t.status.active() || {
                keep += 1;
                keep <= 300
            }
        });
        self.tasks.reverse();
        Ok(task)
    }
}

fn path(state: &AppState) -> PathBuf {
    state.data_dir().join("preview.json")
}
fn store_path(state: &AppState) -> PathBuf {
    state.data_dir().join("preview-store.json")
}
async fn store(state: &AppState) -> Result<Store, AppError> {
    let config = tokio::fs::read(store_path(state))
        .await
        .map_err(|_| AppError::validation("请先在构建机安装预览存储凭据并连接 OSS"))?;
    Ok(Store::new(serde_json::from_slice(&config)?)?)
}
impl From<preview_store::Error> for AppError {
    fn from(e: preview_store::Error) -> Self {
        Self::internal(e.to_string())
    }
}

async fn data(state: &AppState) -> Result<MutexGuard<'_, Document>, AppError> {
    let lock = state
        .preview
        .data
        .get_or_try_init(|| async {
            let doc = match tokio::fs::read(path(state)).await {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Document::default(),
                Err(err) => return Err(AppError::from(err)),
            };
            Ok::<_, AppError>(Mutex::new(doc))
        })
        .await?;
    Ok(lock.lock().await)
}

async fn save(state: &AppState, current: &mut Document, next: Document) -> Result<(), AppError> {
    persist_json(&path(state), &next).await?;
    *current = next;
    Ok(())
}
async fn change<T>(
    state: &AppState,
    apply: impl FnOnce(&mut Document) -> Result<T, AppError>,
) -> Result<T, AppError> {
    let mut current = data(state).await?;
    let mut next = current.clone();
    let result = apply(&mut next)?;
    save(state, &mut current, next).await?;
    Ok(result)
}

pub async fn progress(
    state: &AppState,
    id: &str,
    progress: u8,
    label: &str,
) -> Result<(), AppError> {
    let mut d = data(state).await?;
    let t = d.task(id)?;
    if t.phase == CANCELING {
        return Err(AppError::canceled("构建已取消"));
    }
    t.phase = label.into();
    t.progress = t.progress.max(progress);
    Ok(())
}

pub async fn dashboard(state: &AppState) -> Result<Dashboard, AppError> {
    let d = data(state).await?;
    Ok(Dashboard {
        catalog: d.catalog.clone(),
        tasks: d.tasks.iter().rev().cloned().collect(),
        published: d.published.clone(),
        deleting: d.deleting.clone(),
        last_schedule: d.last_schedule.clone(),
        store_configured: store_path(state).is_file(),
    })
}

pub async fn validate_links(
    state: &AppState,
    update: &PublicSettingsUpdate,
) -> Result<(), AppError> {
    let d = data(state).await?;
    for p in &d.catalog.projects {
        if !update.projects.iter().any(|q| q.id == p.project_id) {
            return Err(AppError::conflict("项目仍被游戏预览引用"));
        }
    }
    if d.catalog
        .bot_ids
        .iter()
        .any(|id| !update.feishu_bots.iter().any(|b| &b.id == id))
    {
        return Err(AppError::conflict("机器人仍被游戏预览引用"));
    }
    Ok(())
}
fn check_branch(name: &str) -> Result<(), AppError> {
    if name.is_empty()
        || name.starts_with(['-', '/'])
        || name.ends_with(['.', '/'])
        || name.contains("..")
        || name.contains("@{")
        || name.contains([' ', ':', '~', '^', '?', '*', '[', '\\'])
        || name.chars().any(char::is_control)
        || name
            .split('/')
            .any(|p| p.is_empty() || p.starts_with('.') || p.ends_with(".lock"))
    {
        return Err(AppError::validation("请重新选择有效分支"));
    }
    Ok(())
}

fn validate_catalog(c: &mut Catalog, old: &Catalog, s: &AppSettings) -> Result<(), AppError> {
    if c.revision != old.revision {
        return Err(AppError::conflict("预览配置已变更，请刷新后再试"));
    }
    if (c.enabled || !c.time.is_empty())
        && (c.time.len() != 5 || NaiveTime::parse_from_str(&c.time, "%H:%M").is_err())
    {
        return Err(AppError::validation("每日检查时间需为 HH:MM"));
    }
    if c.bot_ids
        .iter()
        .any(|id| !s.feishu_bots.iter().any(|b| &b.id == id))
    {
        return Err(AppError::validation("飞书机器人不存在"));
    }
    let mut distinct = HashSet::new();
    let mut projects = HashSet::new();
    for p in &c.projects {
        let Some(main) = s.projects.iter().find(|x| x.id == p.project_id) else {
            return Err(AppError::validation("请选择已有项目"));
        };
        export::validate_repo(&main.git_url)?;
        export::validate_repo(&p.origin)?;
        check_branch(&p.infra_branch)?;
        if !valid_name(&p.slug)
            || p.slug == "_preview"
            || !projects.insert(&p.project_id)
            || !distinct.insert(p.slug.to_lowercase())
        {
            return Err(AppError::validation("项目或预览路径无效、重复"));
        }
    }
    let mut line_ids = HashSet::new();
    for line in &mut c.lines {
        if line.id.is_empty() {
            line.id = Uuid::new_v4().to_string()
        }
        if !projects.contains(&line.project_id)
            || !valid_name(&line.name)
            || !valid_name(&line.base_version)
            || !line_ids.insert(line.id.clone())
            || !distinct.insert(format!("{}/{}", line.project_id, line.name.to_lowercase()))
        {
            return Err(AppError::validation("版本线无效、重复或项目不存在"));
        }
    }
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for env in &mut c.environments {
        if env.id.is_empty() {
            env.id = Uuid::new_v4().to_string()
        }
        check_branch(&env.branch)?;
        check_branch(&env.config_branch)?;
        if !ids.insert(env.id.clone())
            || !valid_name(&env.name)
            || !valid_name(&env.version)
            || env.config_name.trim().is_empty()
            || !line_ids.contains(&env.version_line_id)
            || !names.insert((&env.version_line_id, env.name.to_lowercase()))
        {
            return Err(AppError::validation("预览路径重复或分支参数无效"));
        }
    }
    for line in old.lines.iter().filter(|l| l.frozen) {
        let unchanged = c.lines.iter().any(|l| {
            l.id == line.id
                && l.project_id == line.project_id
                && l.name == line.name
                && l.base_version == line.base_version
        }) && old
            .projects
            .iter()
            .find(|p| p.project_id == line.project_id)
            == c.projects.iter().find(|p| p.project_id == line.project_id)
            && old
                .environments
                .iter()
                .filter(|e| e.version_line_id == line.id)
                .eq(c
                    .environments
                    .iter()
                    .filter(|e| e.version_line_id == line.id));
        if !unchanged {
            return Err(AppError::conflict("请先解冻版本线，再修改配置"));
        }
    }
    Ok(())
}

pub async fn configure(state: &AppState, mut c: Catalog) -> Result<Dashboard, AppError> {
    let previous = data(state).await?.catalog.clone();
    let settings = state.get_settings().await;
    validate_catalog(&mut c, &previous, &settings)?;
    branches::check_edit(&previous, &c)?;
    for e in &c.environments {
        if previous.environments.iter().any(|old| old == e) {
            continue;
        }
        let (project, _) = c.parents(e).unwrap();
        let groups = channels(state, &project.project_id, &e.branch).await?;
        if !groups
            .iter()
            .any(|g| g.name == e.config_name && g.branches.contains(&e.config_branch))
        {
            return Err(AppError::validation("配置分支已失效，请重新选择渠道和分支"));
        }
    }
    let _edit = state.settings_edit.lock().await;
    let settings = state.get_settings().await;
    change(state, |next| {
        validate_catalog(&mut c, &next.catalog, &settings)?;
        for task in next.tasks.iter().filter(|t| t.status.active()) {
            let env = c.environments.iter().find(|e| e.id == task.env_id);
            if env.and_then(|e| c.scope(e)).as_ref() != Some(&task.scope)
                || env
                    != next
                        .catalog
                        .environments
                        .iter()
                        .find(|e| e.id == task.env_id)
                || (task.status == Status::Running
                    && env
                        .and_then(|e| c.parents(e))
                        .is_some_and(|(_, l)| l.frozen))
            {
                return Err(AppError::conflict("预览分支仍有任务，请先等待完成或取消"));
            }
        }
        for id in &next.deleting {
            if c.environments.iter().find(|e| &e.id == id)
                != next.catalog.environments.iter().find(|e| &e.id == id)
            {
                return Err(AppError::conflict("分支正在删除，无法编辑"));
            }
        }
        c.revision += 1;
        next.catalog = c;
        Ok(())
    })
    .await?;
    dashboard(state).await
}

pub async fn enqueue(state: &AppState, env_id: &str, kind: Kind) -> Result<Execution, AppError> {
    let settings = state.get_settings().await;
    let result = change(state, |next| {
        if state.shutting_down.load(Ordering::SeqCst) {
            return Err(AppError::conflict("构建机正在退出"));
        }
        next.enqueue(&settings, env_id, kind, false)
    })
    .await?;
    state.preview.wakeup.notify_one();
    Ok(result)
}
pub async fn cancel(state: &AppState, id: &str) -> Result<(), AppError> {
    let mut d = data(state).await?;
    let mut next = d.clone();
    let task = next.task(id)?;
    match task.status {
        Status::Pending => {
            next.finish(id, Status::Canceled, None)?;
            save(state, &mut d, next).await?;
        }
        Status::Running if !matches!(task.phase.as_str(), COMMITTING | VERIFYING) => {
            task.phase = CANCELING.into();
            save(state, &mut d, next).await?;
            state
                .cancel_execution(
                    Uuid::parse_str(id).map_err(|_| AppError::validation("预览执行 ID 无效"))?,
                )
                .await?;
        }
        _ => return Err(AppError::conflict("任务已结束或已进入清单切换阶段")),
    }
    Ok(())
}

pub async fn cancel_waiting(state: &AppState) -> Result<(), AppError> {
    if state.preview.data.get().is_none() {
        return Ok(());
    }
    let mut d = data(state).await?;
    let waiting = d
        .tasks
        .iter()
        .filter(|t| t.status == Status::Pending)
        .map(|t| t.id.clone())
        .collect::<Vec<_>>();
    if waiting.is_empty() {
        return Ok(());
    }
    let mut next = d.clone();
    for id in waiting {
        next.finish(&id, Status::Canceled, Some("服务退出".into()))?;
    }
    save(state, &mut d, next).await
}

pub fn log_path(state: &AppState, id: &str) -> Result<PathBuf, AppError> {
    let safe = Uuid::parse_str(id).map_err(|_| AppError::validation("预览执行 ID 不合法"))?;
    Ok(state.logs_dir().join(format!("preview-{safe}.log")))
}
pub async fn tail(state: &AppState, id: &str) -> Result<String, AppError> {
    read_tail(state, &log_path(state, id)?).await
}
pub(crate) async fn read_tail(
    state: &AppState,
    path: &std::path::Path,
) -> Result<String, AppError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let file = tokio::fs::canonicalize(path).await?;
    if file.parent() != Some(tokio::fs::canonicalize(state.logs_dir()).await?.as_path())
        || !file.is_file()
        || path.is_symlink()
    {
        return Err(AppError::forbidden("日志文件不在工具目录内"));
    }
    let mut f = tokio::fs::File::open(&file).await?;
    let len = f.metadata().await?.len();
    f.seek(std::io::SeekFrom::Start(len.saturating_sub(128 * 1024)))
        .await?;
    let mut bytes = Vec::new();
    f.take(128 * 1024).read_to_end(&mut bytes).await?;
    Ok(crate::services::redact(state, &String::from_utf8_lossy(&bytes)).await)
}
