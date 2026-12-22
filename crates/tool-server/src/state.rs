use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use chrono::Local;
use serde_json::{Value, json};
use tokio::{
    fs,
    sync::{Mutex, RwLock, watch},
    time::sleep,
};
use tracing::{info, warn};

use crate::{
    error::AppError,
    models::{
        AppSettings, BuildStatusResponse, BuildTaskStatusDto, Engine, GitConfig, PackageTask,
        PackageTaskRuntime, PackageTaskStatus, ParamDefinition, ParamKind, Project, RuntimeState,
        TaskGroup,
    },
    services::settings::normalize_integral_number,
};
use cocos_build_lan_core::{RestartBlocker, RestartGuard, RestartProtection, RestartRegistry};

const RUNTIME_FLUSH_INTERVAL: Duration = Duration::from_secs(5);
static GENERATED_PROJECT_FIELD_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeFlushMode {
    Deferred,
    Immediate,
}

struct BuildControl {
    id: uuid::Uuid,
    cancel: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct AppState {
    data_dir: PathBuf,
    settings_path: PathBuf,
    runtime_path: PathBuf,
    settings: Arc<RwLock<AppSettings>>,
    git_config: Arc<RwLock<GitConfig>>,
    workspace_root: Arc<std::sync::RwLock<Option<PathBuf>>>,
    runtime_state: Arc<RwLock<RuntimeState>>,
    runtime_revision: Arc<AtomicU64>,
    persisted_runtime_revision: Arc<AtomicU64>,
    build_in_progress: Arc<Mutex<bool>>,
    restart_registry: RestartRegistry,
    control: Arc<Mutex<Option<BuildControl>>>,
    active_task_id: Arc<RwLock<Option<String>>>,
    pub operations: Arc<RwLock<()>>,
    pub settings_edit: Arc<Mutex<()>>,
    pub preview: Arc<crate::services::preview::Preview>,
    queued_task_ids: Arc<RwLock<Vec<String>>>,
    runtime_finalized: Arc<std::sync::atomic::AtomicBool>,
    pub shutting_down: Arc<std::sync::atomic::AtomicBool>,
}

impl AppState {
    #[cfg(test)]
    pub async fn load(data_dir: PathBuf) -> Self {
        Self::try_load(data_dir).await.expect("load test settings")
    }

    pub async fn try_load(data_dir: PathBuf) -> Result<Self, AppError> {
        let settings_path = data_dir.join("settings.json");
        let runtime_path = data_dir.join("runtime_state.json");
        // Normalization may write back immediately. Never normalize a fallback over existing data.
        let loaded_settings = load_settings(&settings_path).await?;
        let (mut normalized_settings, mut normalized_settings_changed) =
            normalize_settings(loaded_settings);
        match crate::services::parameters::normalize_identifiers(&mut normalized_settings) {
            Ok(changed) => normalized_settings_changed |= changed,
            Err(error) => {
                warn!(%error, "参数规范化失败，保留原始参数，请在 Web 设置修正");
            }
        }
        if normalized_settings_changed {
            let static_settings = strip_runtime_from_settings(normalized_settings.clone());
            if let Err(error) = persist_settings(&settings_path, &static_settings).await {
                warn!(
                    error = %error,
                    path = %settings_path.display(),
                    "启动时回写规范化设置失败"
                );
            }
        }
        let runtime_state = if runtime_path.exists() {
            load_runtime_state(&runtime_path)
                .await
                .unwrap_or_else(|error| {
                    warn!(
                        error = %error,
                        path = %runtime_path.display(),
                        "加载运行态失败，将从设置文件恢复默认运行态"
                    );
                    extract_runtime_state(&normalized_settings)
                })
        } else {
            extract_runtime_state(&normalized_settings)
        };
        let (runtime_state, normalized_stale_builds) =
            normalize_runtime_state_on_startup(runtime_state);
        if normalized_stale_builds
            && let Err(error) = persist_runtime_state(&runtime_path, &runtime_state).await
        {
            warn!(
                error = %error,
                path = %runtime_path.display(),
                "启动时回写运行态失败，已在内存中清理残留打包状态"
            );
        }
        let imported_git_config = normalized_settings.git_config.clone();
        let settings = strip_runtime_from_settings(normalized_settings);

        let state = Self {
            data_dir,
            settings_path,
            runtime_path,
            settings: Arc::new(RwLock::new(settings)),
            git_config: Arc::new(RwLock::new(imported_git_config)),
            workspace_root: Arc::new(std::sync::RwLock::new(None)),
            runtime_state: Arc::new(RwLock::new(runtime_state)),
            runtime_revision: Arc::new(AtomicU64::new(0)),
            persisted_runtime_revision: Arc::new(AtomicU64::new(0)),
            build_in_progress: Arc::new(Mutex::new(false)),
            restart_registry: RestartRegistry::default(),
            control: Arc::new(Mutex::new(None)),
            active_task_id: Arc::new(RwLock::new(None)),
            operations: Arc::new(RwLock::new(())),
            settings_edit: Arc::default(),
            preview: Arc::default(),
            queued_task_ids: Arc::default(),
            runtime_finalized: Arc::default(),
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        state.spawn_runtime_flush_task();
        info!(
            settings_path = %state.settings_path.display(),
            runtime_path = %state.runtime_path.display(),
            normalized_settings_changed,
            normalized_stale_builds,
            "应用状态加载完成"
        );
        Ok(state)
    }

    pub async fn operation(&self) -> Result<tokio::sync::OwnedRwLockReadGuard<()>, AppError> {
        let guard = self.operations.clone().read_owned().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(AppError::conflict("服务正在退出，无法开始新任务"));
        }
        Ok(guard)
    }

    pub async fn stop_all(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        if let Err(error) = crate::services::preview::cancel_waiting(self).await {
            warn!(%error,"取消预览等待队列失败");
        }
        if let Some(sender) = self.control.lock().await.as_ref() {
            sender.cancel.send_replace(true);
        }
    }

    pub async fn finish_shutdown(&self) -> Result<(), AppError> {
        let queued = self.queued_task_ids.read().await.clone();
        {
            let mut runtime = self.runtime_state.write().await;
            self.runtime_finalized.store(true, Ordering::SeqCst);
            for item in &mut runtime.package_tasks {
                if matches!(
                    item.status,
                    PackageTaskStatus::Running | PackageTaskStatus::Canceling
                ) || (item.status == PackageTaskStatus::Pending
                    && queued.contains(&item.task_id))
                {
                    item.status = PackageTaskStatus::Canceled;
                    item.step_label = "服务退出，任务已取消".to_owned();
                    item.finished_at =
                        Some(chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
                }
            }
        }
        self.mark_runtime_updated();
        self.flush_runtime_state().await
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn preps_dir(&self) -> PathBuf {
        self.data_dir.join("preps")
    }

    /// 设置工作区根目录；留空使用默认数据目录下的 workspaces。
    /// 短路径可避免 Cocos Creator 因路径过长在自动图集步骤崩溃。
    pub async fn set_workspace_root(&self, root: Option<PathBuf>) {
        let root = root.filter(|root| !root.as_os_str().is_empty());
        if let Ok(mut guard) = self.workspace_root.write() {
            *guard = root.clone();
        }
        if let Some(root) = root {
            info!(workspace_root = %root.display(), "工作区目录已设置为自定义路径");
        }
    }

    pub fn workspaces_dir(&self) -> PathBuf {
        match self.workspace_root.read() {
            Ok(guard) => guard
                .as_ref()
                .filter(|root| !root.as_os_str().is_empty())
                .cloned()
                .unwrap_or_else(|| self.data_dir.join("workspaces")),
            Err(_) => self.data_dir.join("workspaces"),
        }
    }

    pub fn workspace_main_repo_dir(&self, project: &Project) -> PathBuf {
        self.workspace_project_dir(project).join("main-repo")
    }

    pub fn is_project_initialized(&self, project: &Project) -> bool {
        self.workspace_main_repo_dir(project).join(".git").exists()
    }

    pub async fn get_settings(&self) -> AppSettings {
        let mut settings = self.settings.read().await.clone();
        settings.git_config = self.git_config.read().await.clone();
        let runtime_state = self.runtime_state.read().await.clone();
        apply_runtime_state(settings, &runtime_state)
    }

    pub async fn get_build_status(&self) -> BuildStatusResponse {
        let task_ids = self
            .settings
            .read()
            .await
            .package_tasks
            .iter()
            .map(|task| task.id.clone())
            .collect::<HashSet<_>>();
        let runtime_state = self.runtime_state.read().await.clone();

        // Use the queue flag as the lifecycle lock, matching finish_build.
        let in_progress = self.build_in_progress.lock().await;
        BuildStatusResponse {
            build_in_progress: *in_progress,
            active_task_id: self.active_task_id.read().await.clone(),
            queued_task_ids: self.queued_task_ids.read().await.clone(),
            cancel_requested: self
                .control
                .lock()
                .await
                .as_ref()
                .is_some_and(|control| *control.cancel.borrow()),
            package_tasks: runtime_state
                .package_tasks
                .into_iter()
                .filter(|runtime| task_ids.contains(&runtime.task_id))
                .map(|runtime| BuildTaskStatusDto {
                    task_id: runtime.task_id,
                    progress: runtime.progress,
                    step_label: runtime.step_label,
                    status: runtime.status,
                    last_error: runtime.last_error,
                    started_at: runtime.started_at,
                    finished_at: runtime.finished_at,
                })
                .collect(),
        }
    }

    pub async fn save_settings(&self, settings: AppSettings) -> Result<(), AppError> {
        let (mut normalized_settings, _) = normalize_settings(settings);
        crate::services::parameters::normalize_identifiers(&mut normalized_settings)?;
        let static_settings = strip_runtime_from_settings(normalized_settings);

        let filtered_runtime = {
            let task_ids = static_settings
                .package_tasks
                .iter()
                .map(|task| task.id.as_str())
                .collect::<HashSet<_>>();
            let mut runtime_state = self.runtime_state.write().await;
            runtime_state
                .package_tasks
                .retain(|runtime| task_ids.contains(runtime.task_id.as_str()));
            runtime_state.clone()
        };
        self.persist_runtime_snapshot(&filtered_runtime).await?;
        persist_settings(&self.settings_path, &static_settings).await?;

        let mut current = self.settings.write().await;
        *current = static_settings;
        info!("设置与运行态保存完成");
        Ok(())
    }

    pub async fn set_git_config(&self, git_config: GitConfig) -> Result<(), AppError> {
        *self.git_config.write().await = git_config;
        Ok(())
    }

    pub async fn find_task_group(&self, group_id: &str) -> Result<TaskGroup, AppError> {
        self.settings
            .read()
            .await
            .task_groups
            .iter()
            .find(|group| group.id == group_id)
            .cloned()
            .ok_or_else(|| AppError::not_found(format!("未找到任务组 {group_id}")))
    }

    /// 将任务组覆盖到项目的旧构建字段，保证旧 Cocos 执行代码仍可使用同一套
    /// Project 结构，同时新参数可以通过 PlaceholderContext 访问。
    pub async fn resolve_task_context(
        &self,
        task: &PackageTask,
    ) -> Result<(Project, TaskGroup), AppError> {
        if !task.task_group_id.trim().is_empty() {
            let group = self.find_task_group(&task.task_group_id).await?;
            let mut project = self.find_project(&group.project_id).await?;
            apply_group_params(&mut project, &group.params);
            return Ok((project, group));
        }

        let legacy = task
            .project
            .clone()
            .ok_or_else(|| AppError::validation(format!("任务 {} 未绑定项目", task.name)))?;
        let project = self.find_project(&legacy.project_id).await?;
        Ok((
            project,
            TaskGroup {
                id: String::new(),
                project_id: legacy.project_id,
                name: task.group.clone(),
                description: String::new(),
                branch: legacy.branch,
                params: BTreeMap::new(),
                presets: Vec::new(),
                schemes: None,
                hidden_params: Vec::new(),
                order: 0,
            },
        ))
    }

    pub fn restart_guard(&self, task_name: &str) -> RestartGuard {
        self.restart_registry.protect(
            RestartProtection::Blocked,
            RestartBlocker {
                code: "build_queue_running".to_owned(),
                summary: format!("构建队列正在执行：{task_name}"),
                started_at_unix_secs: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                cancellable: true,
            },
        )
    }

    pub async fn find_project(&self, project_ref: &str) -> Result<Project, AppError> {
        self.get_settings()
            .await
            .projects
            .into_iter()
            .find(|project| project.id == project_ref || project.name == project_ref)
            .ok_or_else(|| AppError::not_found(format!("未找到项目 {project_ref}")))
    }

    pub async fn find_engine(&self, engine_name: &str) -> Result<Engine, AppError> {
        self.get_settings()
            .await
            .engines
            .into_iter()
            .find(|engine| engine.name == engine_name)
            .ok_or_else(|| AppError::not_found(format!("未找到引擎 {engine_name}")))
    }

    pub async fn find_task(&self, task_id: &str) -> Result<PackageTask, AppError> {
        self.get_settings()
            .await
            .package_tasks
            .into_iter()
            .find(|task| task.id == task_id)
            .ok_or_else(|| AppError::not_found(format!("未找到任务 {task_id}")))
    }

    pub async fn update_task_runtime<F>(
        &self,
        task_id: &str,
        flush_mode: RuntimeFlushMode,
        updater: F,
    ) -> Result<PackageTaskRuntime, AppError>
    where
        F: FnOnce(&mut PackageTaskRuntime),
    {
        self.ensure_task_exists(task_id).await?;

        let updated = {
            let mut runtime_state = self.runtime_state.write().await;
            let runtime = ensure_runtime_entry(&mut runtime_state.package_tasks, task_id);
            if self.runtime_finalized.load(Ordering::SeqCst) {
                return Ok(runtime.clone());
            }
            let previous_label = runtime.step_label.clone();
            let previous_status = runtime.status.clone();
            updater(runtime);
            if runtime.step_label != previous_label || runtime.status != previous_status {
                info!(task_id, stage = %runtime.step_label, status = ?runtime.status, "任务进度");
            }
            runtime.clone()
        };

        self.mark_runtime_updated();
        if flush_mode == RuntimeFlushMode::Immediate {
            self.flush_runtime_state().await?;
        }
        Ok(updated)
    }

    pub async fn get_task_runtime(&self, task_id: &str) -> Result<PackageTaskRuntime, AppError> {
        self.ensure_task_exists(task_id).await?;
        let runtime_state = self.runtime_state.read().await;
        Ok(runtime_state
            .package_tasks
            .iter()
            .find(|runtime| runtime.task_id == task_id)
            .cloned()
            .unwrap_or_else(|| PackageTaskRuntime {
                task_id: task_id.to_string(),
                ..PackageTaskRuntime::default()
            }))
    }

    pub async fn prepare_tasks_for_build(&self, task_ids: &[String]) -> Result<(), AppError> {
        *self.queued_task_ids.write().await = task_ids.to_vec();
        {
            let settings = self.settings.read().await;
            let mut runtime_state = self.runtime_state.write().await;
            for task_id in task_ids {
                settings
                    .package_tasks
                    .iter()
                    .find(|task| task.id == *task_id)
                    .ok_or_else(|| AppError::not_found(format!("未找到任务 {task_id}")))?;
                let runtime = ensure_runtime_entry(&mut runtime_state.package_tasks, task_id);
                runtime.progress = 0;
                runtime.step_label = "等待执行".into();
                runtime.canceling_at_unix_secs = None;
                runtime.status = PackageTaskStatus::Pending;
                runtime.last_error = None;
                runtime.last_log_path = None;
                runtime.started_at = None;
                runtime.finished_at = None;
            }
        }

        self.mark_runtime_updated();
        self.flush_runtime_state().await?;
        Ok(())
    }

    pub async fn idle_queue(&self) -> Result<tokio::sync::MutexGuard<'_, bool>, AppError> {
        let flag = self.build_in_progress.lock().await;
        if *flag {
            return Err(AppError::conflict("全局队列占用，无法保存或应用方案"));
        }
        Ok(flag)
    }

    #[cfg(target_os = "macos")]
    pub fn scheme_snapshot(&self, settings: AppSettings) -> Self {
        // Only the immutable build inputs differ. Runtime, queue and cancellation stay shared.
        Self {
            settings: Arc::new(RwLock::new(strip_runtime_from_settings(settings))),
            ..self.clone()
        }
    }

    pub async fn try_start_build(&self) -> Result<uuid::Uuid, AppError> {
        let id = uuid::Uuid::new_v4();
        self.reserve_build(id).await?;
        Ok(id)
    }

    pub async fn reserve_build(&self, id: uuid::Uuid) -> Result<(), AppError> {
        let mut flag = self.build_in_progress.lock().await;
        if *flag {
            return Err(AppError::conflict("已有打包任务在进行中"));
        }
        let mut control = self.control.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(AppError::conflict("服务正在退出"));
        }
        *flag = true;
        let (cancel, _) = watch::channel(false);
        *control = Some(BuildControl { id, cancel });
        Ok(())
    }

    pub async fn cancel_active_build(&self, task_id: &str) -> Result<(), AppError> {
        let _queue = self.build_in_progress.lock().await;
        let active = self.active_task_id.read().await.clone();
        if active.as_deref() != Some(task_id) {
            return Err(AppError::conflict("该任务不是当前正在执行的构建任务"));
        }
        let sender_guard = self.control.lock().await;
        let Some(sender) = sender_guard.as_ref() else {
            return Err(AppError::conflict("当前没有可终止的打包任务"));
        };
        self.update_task_runtime(task_id, RuntimeFlushMode::Immediate, |runtime| {
            runtime.status = PackageTaskStatus::Canceling;
            runtime.step_label = "正在终止子进程…".to_owned();
            runtime.canceling_at_unix_secs = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            );
        })
        .await?;
        // Publish cancellation after the state write so a fast worker cannot be
        // changed back from Canceled to Canceling by this request.
        sender.cancel.send_replace(true);
        Ok(())
    }

    pub async fn cancel_execution(&self, id: uuid::Uuid) -> Result<(), AppError> {
        let guard = self.control.lock().await;
        let active = guard
            .as_ref()
            .filter(|c| c.id == id)
            .ok_or_else(|| AppError::conflict("该执行已结束或不在运行"))?;
        active.cancel.send_replace(true);
        Ok(())
    }

    pub async fn cancellation_receiver(&self) -> Option<watch::Receiver<bool>> {
        self.control
            .lock()
            .await
            .as_ref()
            .map(|c| c.cancel.subscribe())
    }

    pub async fn remove_queued_tasks(&self, ids: &[String]) {
        self.queued_task_ids
            .write()
            .await
            .retain(|id| !ids.contains(id));
    }

    pub async fn set_active_task(&self, task_id: Option<String>) {
        if let Some(id) = &task_id {
            self.queued_task_ids
                .write()
                .await
                .retain(|queued| queued != id);
        }
        *self.active_task_id.write().await = task_id;
    }

    pub async fn finish_build(&self) {
        let mut flag = self.build_in_progress.lock().await;
        *flag = false;
        *self.control.lock().await = None;
        *self.active_task_id.write().await = None;
        self.queued_task_ids.write().await.clear();
    }

    pub async fn is_build_in_progress(&self) -> bool {
        *self.build_in_progress.lock().await
    }

    pub async fn all_task_runtimes(&self) -> Vec<PackageTaskRuntime> {
        self.runtime_state.read().await.package_tasks.clone()
    }

    pub async fn flush_runtime_state(&self) -> Result<(), AppError> {
        let revision = self.runtime_revision.load(Ordering::SeqCst);
        if revision == self.persisted_runtime_revision.load(Ordering::SeqCst) {
            return Ok(());
        }

        let runtime_state = self.runtime_state.read().await.clone();
        self.persist_runtime_snapshot(&runtime_state).await?;
        info!(revision, "运行态已刷盘");
        Ok(())
    }

    pub async fn create_log_path(&self, task_name: &str) -> Result<PathBuf, AppError> {
        let logs_dir = self.logs_dir();
        fs::create_dir_all(&logs_dir).await?;

        let timestamp = Local::now().format("%Y%m%d_%H%M%S");
        let safe_name = slugify(task_name);
        Ok(logs_dir.join(format!("build_log_{timestamp}_{safe_name}.log")))
    }

    pub fn workspace_project_dir(&self, project: &Project) -> PathBuf {
        self.workspaces_dir().join(&project.workspace_dir_key)
    }

    pub async fn with_task_repos<T>(
        &self,
        id: &str,
        work: impl Future<Output = Result<T, AppError>>,
    ) -> Result<T, AppError> {
        let task = self.find_task(id).await?;
        let (project, _) = self.resolve_task_context(&task).await?;
        let dir = self.workspace_project_dir(&project).join("tasks").join(id);
        crate::process::with_private_repos(&dir, work).await
    }

    fn spawn_runtime_flush_task(&self) {
        let state = self.clone();
        tokio::spawn(async move {
            loop {
                sleep(RUNTIME_FLUSH_INTERVAL).await;
                let runtime_revision = state.runtime_revision.load(Ordering::SeqCst);
                let persisted_revision = state.persisted_runtime_revision.load(Ordering::SeqCst);
                if runtime_revision == persisted_revision {
                    continue;
                }
                if let Err(error) = state.flush_runtime_state().await {
                    warn!(error = %error, "后台运行态刷盘失败");
                }
            }
        });
    }

    async fn ensure_task_exists(&self, task_id: &str) -> Result<(), AppError> {
        let settings = self.settings.read().await;
        settings
            .package_tasks
            .iter()
            .find(|task| task.id == task_id)
            .ok_or_else(|| AppError::not_found(format!("未找到任务 {task_id}")))?;
        Ok(())
    }

    fn mark_runtime_updated(&self) {
        self.runtime_revision.fetch_add(1, Ordering::SeqCst);
    }

    async fn persist_runtime_snapshot(&self, runtime_state: &RuntimeState) -> Result<(), AppError> {
        persist_runtime_state(&self.runtime_path, runtime_state).await?;
        let revision = self.runtime_revision.load(Ordering::SeqCst);
        self.persisted_runtime_revision
            .store(revision, Ordering::SeqCst);
        Ok(())
    }
}

pub async fn load_settings(path: &Path) -> Result<AppSettings, AppError> {
    let raw = match fs::read(path).await {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
            return Ok(AppSettings::default());
        }
        Err(e) => {
            return Err(AppError::internal(format!(
                "无法读取 {}，{e}",
                path.display()
            )));
        }
    };
    serde_json::from_slice(&raw).map_err(|e| {
        AppError::validation(format!(
            "业务配置 {} 第 {} 行第 {} 列格式错误，已保留原文件",
            path.display(),
            e.line(),
            e.column()
        ))
    })
}

pub async fn persist_settings(path: &Path, settings: &AppSettings) -> Result<(), AppError> {
    persist_json(path, settings).await
}

pub async fn persist_json(path: &Path, settings: &impl serde::Serialize) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }

    use tokio::io::AsyncWriteExt;
    let content = serde_json::to_vec_pretty(settings)?;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let result: Result<(), std::io::Error> = async {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&temporary).await?;
        file.write_all(&content).await?;
        file.sync_all().await?;
        drop(file);
        fs::rename(&temporary, path).await
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&temporary).await;
    }
    result?;
    Ok(())
}

pub async fn load_runtime_state(path: &Path) -> Result<RuntimeState, AppError> {
    if !path.exists() {
        return Ok(RuntimeState::default());
    }

    let raw = fs::read(path).await?;
    Ok(serde_json::from_slice(&raw)?)
}

pub async fn persist_runtime_state(
    path: &Path,
    runtime_state: &RuntimeState,
) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }

    let content = serde_json::to_vec_pretty(runtime_state)?;
    fs::write(path, content).await?;
    Ok(())
}

fn extract_runtime_state(settings: &AppSettings) -> RuntimeState {
    RuntimeState {
        package_tasks: settings
            .package_tasks
            .iter()
            .map(task_runtime_from_task)
            .collect(),
    }
}

pub fn strip_runtime_from_settings(mut settings: AppSettings) -> AppSettings {
    // 凭据只由桌面控制端的 config/tool-settings.json 保存。旧 settings.json
    // 在读取时仍支持该字段，以便一次性迁移，但绝不再写回业务数据目录。
    settings.git_config = GitConfig::default();
    settings.package_tasks = settings
        .package_tasks
        .into_iter()
        .map(strip_runtime_from_task)
        .collect();
    settings
}

fn strip_runtime_from_task(mut task: PackageTask) -> PackageTask {
    task.progress = 0;
    task.status = PackageTaskStatus::Pending;
    task.last_log_path = None;
    task.last_error = None;
    task.started_at = None;
    task.finished_at = None;
    task
}

fn apply_runtime_state(mut settings: AppSettings, runtime_state: &RuntimeState) -> AppSettings {
    let runtime_map = runtime_state
        .package_tasks
        .iter()
        .map(|runtime| (runtime.task_id.as_str(), runtime))
        .collect::<HashMap<_, _>>();

    for task in &mut settings.package_tasks {
        if let Some(runtime) = runtime_map.get(task.id.as_str()) {
            task.progress = runtime.progress;
            task.status = runtime.status.clone();
            task.last_log_path = runtime.last_log_path.clone();
            task.last_error = runtime.last_error.clone();
            task.started_at = runtime.started_at.clone();
            task.finished_at = runtime.finished_at.clone();
        }
    }

    settings
}

fn normalize_runtime_state_on_startup(mut runtime_state: RuntimeState) -> (RuntimeState, bool) {
    let mut changed = false;
    let finished_at = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    for runtime in &mut runtime_state.package_tasks {
        if runtime.status != PackageTaskStatus::Running
            && runtime.status != PackageTaskStatus::Canceling
        {
            continue;
        }

        runtime.status = PackageTaskStatus::Failed;
        runtime.last_error = Some("后端已重启，上一次打包被中断".to_string());
        runtime.finished_at = Some(finished_at.clone());
        changed = true;
    }

    (runtime_state, changed)
}

fn normalize_settings(mut settings: AppSettings) -> (AppSettings, bool) {
    let mut changed = false;
    let mut used_project_ids = HashSet::new();
    let mut used_workspace_keys = HashSet::new();

    for project in &mut settings.projects {
        let normalized_project_id =
            normalize_project_field(&project.id, &mut used_project_ids, generate_project_id);
        if project.id != normalized_project_id {
            project.id = normalized_project_id;
            changed = true;
        }

        let normalized_workspace_key = normalize_project_field(
            &project.workspace_dir_key,
            &mut used_workspace_keys,
            generate_workspace_dir_key,
        );
        if project.workspace_dir_key != normalized_workspace_key {
            project.workspace_dir_key = normalized_workspace_key;
            changed = true;
        }
    }

    let project_ids = settings
        .projects
        .iter()
        .map(|project| project.id.clone())
        .collect::<HashSet<_>>();
    let project_name_to_id = settings
        .projects
        .iter()
        .map(|project| (project.name.clone(), project.id.clone()))
        .collect::<HashMap<_, _>>();

    for task in &mut settings.package_tasks {
        let Some(task_project) = task.project.as_mut() else {
            continue;
        };

        let project_ref = task_project.project_id.trim().to_string();
        if project_ref.is_empty() {
            task.project = None;
            changed = true;
            continue;
        }

        if project_ids.contains(&project_ref) {
            if task_project.project_id != project_ref {
                task_project.project_id = project_ref;
                changed = true;
            }
            continue;
        }

        if let Some(project_id) = project_name_to_id.get(&project_ref) {
            if &task_project.project_id != project_id {
                task_project.project_id = project_id.clone();
                changed = true;
            }
            continue;
        }

        task.project = None;
        changed = true;
    }

    if settings.param_definitions.is_empty() && !settings.package_tasks.is_empty() {
        settings.param_definitions = legacy_param_definitions();
        changed = true;
    }

    let numeric_keys = settings
        .param_definitions
        .iter_mut()
        .filter_map(|definition| {
            (definition.kind == ParamKind::Number).then(|| {
                if normalize_integral_number(&mut definition.default_value) {
                    changed = true;
                }
                definition.key.clone()
            })
        })
        .collect::<HashSet<_>>();
    let definition_keys = settings
        .param_definitions
        .iter()
        .map(|definition| definition.key.clone())
        .collect::<HashSet<_>>();
    for group in &mut settings.task_groups {
        for key in &numeric_keys {
            if let Some(value) = group.params.get_mut(key)
                && normalize_integral_number(value)
            {
                changed = true;
            }
            for preset in &mut group.presets {
                if let Some(value) = preset.params.get_mut(key)
                    && normalize_integral_number(value)
                {
                    changed = true;
                }
            }
        }
        let hidden_before = group.hidden_params.len();
        let mut hidden_seen = HashSet::new();
        group
            .hidden_params
            .retain(|key| definition_keys.contains(key) && hidden_seen.insert(key.clone()));
        if group.hidden_params.len() != hidden_before {
            changed = true;
        }
    }

    let project_by_id = settings
        .projects
        .iter()
        .map(|project| (project.id.clone(), project.clone()))
        .collect::<HashMap<_, _>>();
    let mut group_by_legacy_binding = settings
        .task_groups
        .iter()
        .map(|group| {
            (
                (
                    group.project_id.clone(),
                    group.name.clone(),
                    group.branch.clone(),
                ),
                group.id.clone(),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut used_group_ids = settings
        .task_groups
        .iter()
        .map(|group| group.id.clone())
        .collect::<HashSet<_>>();
    let mut next_order = settings
        .task_groups
        .iter()
        .map(|group| group.order)
        .max()
        .unwrap_or(0)
        .saturating_add(1);

    for (task_index, task) in settings.package_tasks.iter_mut().enumerate() {
        if !task.task_group_id.trim().is_empty() {
            continue;
        }
        let Some(task_project) = task.project.as_ref() else {
            continue;
        };
        let project_id = task_project.project_id.clone();
        let name = if task.group.trim().is_empty() {
            "未分组".to_owned()
        } else {
            task.group.trim().to_owned()
        };
        let branch = task_project.branch.trim().to_owned();
        let key = (project_id.clone(), name.clone(), branch.clone());
        let group_id = if let Some(existing) = group_by_legacy_binding.get(&key) {
            existing.clone()
        } else {
            let id = loop {
                let candidate = format!("group_{}", generate_short_internal_id());
                if used_group_ids.insert(candidate.clone()) {
                    break candidate;
                }
            };
            let params = project_by_id
                .get(&project_id)
                .map(legacy_project_params)
                .unwrap_or_default();
            settings.task_groups.push(TaskGroup {
                id: id.clone(),
                project_id,
                name,
                description: String::new(),
                branch,
                params,
                presets: Vec::new(),
                schemes: None,
                hidden_params: Vec::new(),
                order: next_order,
            });
            next_order = next_order.saturating_add(1);
            group_by_legacy_binding.insert(key, id.clone());
            id
        };
        task.task_group_id = group_id;
        task.order = task_index as u32;
        changed = true;
    }

    for group in &mut settings.task_groups {
        if group.params.is_empty()
            && let Some(project) = project_by_id.get(&group.project_id)
        {
            group.params = legacy_project_params(project);
            changed = true;
        }
    }

    (settings, changed)
}

fn legacy_param_definitions() -> Vec<ParamDefinition> {
    vec![
        ParamDefinition {
            key: "version".to_owned(),
            label: "版本号".to_owned(),
            kind: ParamKind::Text,
            default_value: json!("1.0.0"),
            required: true,
            order: 0,
            description: "主版本号".to_owned(),
            ..ParamDefinition::default()
        },
        ParamDefinition {
            key: "minor_version".to_owned(),
            label: "小版本".to_owned(),
            kind: ParamKind::Number,
            default_value: json!(0),
            required: true,
            order: 1,
            description: String::new(),
            ..ParamDefinition::default()
        },
        ParamDefinition {
            key: "build_mode".to_owned(),
            label: "构建模式".to_owned(),
            kind: ParamKind::Identifier,
            options: vec!["test".to_owned(), "pre".to_owned(), "release".to_owned()],
            default_value: json!("release"),
            required: true,
            order: 2,
            description: String::new(),
        },
        ParamDefinition {
            key: "is_hot_update".to_owned(),
            label: "热更新".to_owned(),
            kind: ParamKind::Switch,
            default_value: json!(false),
            required: false,
            order: 3,
            description: String::new(),
            ..ParamDefinition::default()
        },
        ParamDefinition {
            key: "enable_pay".to_owned(),
            label: "支付".to_owned(),
            kind: ParamKind::Switch,
            default_value: json!(false),
            required: false,
            order: 4,
            description: String::new(),
            ..ParamDefinition::default()
        },
        ParamDefinition {
            key: "review_mode".to_owned(),
            label: "审核模式".to_owned(),
            kind: ParamKind::Switch,
            default_value: json!(false),
            required: false,
            order: 5,
            description: String::new(),
            ..ParamDefinition::default()
        },
    ]
}

fn legacy_project_params(project: &Project) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("version".to_owned(), json!(project.version)),
        ("minor_version".to_owned(), json!(project.minor_version)),
        ("build_mode".to_owned(), json!(project.build_mode.as_str())),
        ("is_hot_update".to_owned(), json!(project.is_hot_update)),
        ("enable_pay".to_owned(), json!(project.enable_pay)),
        ("review_mode".to_owned(), json!(project.review_mode)),
    ])
}

fn apply_group_params(project: &mut Project, params: &BTreeMap<String, Value>) {
    if let Some(value) = params.get("version").and_then(Value::as_str) {
        project.version = value.to_owned();
    }
    if let Some(value) = params.get("minor_version").and_then(Value::as_u64) {
        project.minor_version = value as u32;
    }
    if let Some(value) = params.get("is_hot_update").and_then(Value::as_bool) {
        project.is_hot_update = value;
    }
    if let Some(value) = params.get("enable_pay").and_then(Value::as_bool) {
        project.enable_pay = value;
    }
    if let Some(value) = params.get("review_mode").and_then(Value::as_bool) {
        project.review_mode = value;
    }
}

fn normalize_project_field(
    raw: &str,
    used: &mut HashSet<String>,
    fallback: fn() -> String,
) -> String {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && used.insert(trimmed.to_string()) {
        return trimmed.to_string();
    }

    loop {
        let candidate = fallback();
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
}

fn generate_project_id() -> String {
    generate_short_internal_id()
}

fn generate_workspace_dir_key() -> String {
    generate_short_internal_id()
}

fn generate_short_internal_id() -> String {
    let counter = GENERATED_PROJECT_FIELD_COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let raw = format!("{nanos:x}{counter:x}");
    if raw.len() <= 12 {
        raw
    } else {
        raw[raw.len() - 12..].to_string()
    }
}

#[cfg(test)]
fn filter_runtime_state_for_settings(
    settings: &AppSettings,
    runtime_state: RuntimeState,
) -> RuntimeState {
    let task_ids = settings
        .package_tasks
        .iter()
        .map(|task| task.id.as_str())
        .collect::<HashSet<_>>();

    RuntimeState {
        package_tasks: runtime_state
            .package_tasks
            .into_iter()
            .filter(|runtime| task_ids.contains(runtime.task_id.as_str()))
            .collect(),
    }
}

fn task_runtime_from_task(task: &PackageTask) -> PackageTaskRuntime {
    PackageTaskRuntime {
        task_id: task.id.clone(),
        progress: task.progress,
        step_label: String::new(),
        status: task.status.clone(),
        last_log_path: task.last_log_path.clone(),
        last_error: task.last_error.clone(),
        started_at: task.started_at.clone(),
        finished_at: task.finished_at.clone(),
        canceling_at_unix_secs: None,
    }
}

fn ensure_runtime_entry<'a>(
    entries: &'a mut Vec<PackageTaskRuntime>,
    task_id: &str,
) -> &'a mut PackageTaskRuntime {
    if let Some(index) = entries.iter().position(|item| item.task_id == task_id) {
        &mut entries[index]
    } else {
        entries.push(PackageTaskRuntime {
            task_id: task_id.to_string(),
            ..PackageTaskRuntime::default()
        });
        entries
            .last_mut()
            .expect("runtime entry should exist immediately after push")
    }
}

pub fn slugify(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut last_was_underscore = false;

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            result.push(ch.to_ascii_lowercase());
            last_was_underscore = false;
        } else if !last_was_underscore {
            result.push('_');
            last_was_underscore = true;
        }
    }

    let trimmed = result.trim_matches('_');
    if trimmed.is_empty() {
        "workspace".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::models::{
        GroupParamPreset, ObfuscationMode, Project, TaskPrepAction, TaskProjectConfig,
    };

    fn sample_task() -> PackageTask {
        PackageTask {
            id: "task_1".to_string(),
            name: "demo".to_string(),
            group: "group".to_string(),
            task_group_id: String::new(),
            order: 0,
            progress: 80,
            status: PackageTaskStatus::Running,
            checked: true,
            project: None,
            code_repo_url: String::new(),
            asset_repo_url: String::new(),
            build_args_json: "{}".to_string(),
            enable_obfuscation: false,
            obfuscation_mode: ObfuscationMode::Classic,
            obfuscation_seed: None,
            enable_dead_code_injection: false,
            dead_code_injection_count: 200,
            pre_build_actions: Vec::<TaskPrepAction>::new(),
            post_build_actions: Vec::<TaskPrepAction>::new(),
            last_log_path: Some("/tmp/log".to_string()),
            last_error: Some("boom".to_string()),
            started_at: Some("start".to_string()),
            finished_at: Some("end".to_string()),
        }
    }

    fn temp_data_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time should move forward")
            .as_nanos();
        std::env::temp_dir().join(format!("cocos_build_state_test_{name}_{unique}"))
    }

    #[test]
    fn strip_runtime_should_keep_static_fields() {
        let task = sample_task();
        let stripped = strip_runtime_from_task(task.clone());

        assert_eq!(stripped.id, task.id);
        assert_eq!(stripped.name, task.name);
        assert_eq!(stripped.checked, task.checked);
        assert_eq!(stripped.status, PackageTaskStatus::Pending);
        assert_eq!(stripped.progress, 0);
        assert_eq!(stripped.last_log_path, None);
        assert_eq!(stripped.last_error, None);
    }

    #[tokio::test]
    async fn invalid_settings_stop_startup_without_overwriting_or_disclosing_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        for raw in [
            r#"{"gitConfig":{}}"#,
            r#"{"packageTasks":"sensitive-value"}"#,
            "{",
        ] {
            fs::write(&path, raw).await.unwrap();
            let Err(error) = AppState::try_load(dir.path().to_owned()).await else {
                panic!("invalid settings must stop startup");
            };
            assert!(error.message().contains("settings.json"));
            assert!(!error.message().contains("sensitive-value"));
            assert_eq!(fs::read_to_string(&path).await.unwrap(), raw);
        }
    }

    #[tokio::test]
    async fn workspace_root_override_should_shorten_workspaces_dir() {
        let state = AppState::load(std::env::temp_dir().join(format!(
            "cocos_build_workspace_root_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        )))
        .await;
        let default_dir = state.workspaces_dir();
        assert!(default_dir.ends_with("workspaces"));

        state
            .set_workspace_root(Some(PathBuf::from("E:\\lan-workspaces")))
            .await;
        assert_eq!(state.workspaces_dir(), PathBuf::from("E:\\lan-workspaces"));

        state.set_workspace_root(Some(PathBuf::new())).await;
        assert_eq!(state.workspaces_dir(), default_dir);
    }

    #[test]
    fn apply_runtime_should_override_task_runtime_fields() {
        let settings = AppSettings {
            package_tasks: vec![strip_runtime_from_task(sample_task())],
            ..AppSettings::default()
        };
        let runtime_state = RuntimeState {
            package_tasks: vec![PackageTaskRuntime {
                task_id: "task_1".to_string(),
                progress: 66,
                step_label: String::new(),
                status: PackageTaskStatus::Failed,
                last_log_path: Some("/tmp/runtime.log".to_string()),
                last_error: Some("runtime".to_string()),
                started_at: Some("s".to_string()),
                finished_at: Some("f".to_string()),
                canceling_at_unix_secs: None,
            }],
        };

        let merged = apply_runtime_state(settings, &runtime_state);
        let task = &merged.package_tasks[0];
        assert_eq!(task.progress, 66);
        assert_eq!(task.status, PackageTaskStatus::Failed);
        assert_eq!(task.last_log_path.as_deref(), Some("/tmp/runtime.log"));
        assert_eq!(task.last_error.as_deref(), Some("runtime"));
    }

    #[test]
    fn filter_runtime_should_drop_deleted_tasks() {
        let settings = AppSettings {
            package_tasks: vec![PackageTask {
                id: "task_2".to_string(),
                ..PackageTask::default()
            }],
            ..AppSettings::default()
        };
        let runtime_state = RuntimeState {
            package_tasks: vec![
                PackageTaskRuntime {
                    task_id: "task_1".to_string(),
                    ..PackageTaskRuntime::default()
                },
                PackageTaskRuntime {
                    task_id: "task_2".to_string(),
                    ..PackageTaskRuntime::default()
                },
            ],
        };

        let filtered = filter_runtime_state_for_settings(&settings, runtime_state);
        assert_eq!(filtered.package_tasks.len(), 1);
        assert_eq!(filtered.package_tasks[0].task_id, "task_2");
    }

    #[test]
    fn normalize_runtime_state_on_startup_should_mark_running_tasks_as_failed() {
        let runtime_state = RuntimeState {
            package_tasks: vec![
                PackageTaskRuntime {
                    task_id: "task_1".to_string(),
                    progress: 60,
                    status: PackageTaskStatus::Running,
                    started_at: Some("2026-03-24 10:00:00".to_string()),
                    ..PackageTaskRuntime::default()
                },
                PackageTaskRuntime {
                    task_id: "task_2".to_string(),
                    progress: 10,
                    status: PackageTaskStatus::Pending,
                    ..PackageTaskRuntime::default()
                },
            ],
        };

        let (normalized, changed) = normalize_runtime_state_on_startup(runtime_state);

        assert!(changed);
        assert_eq!(
            normalized.package_tasks[0].status,
            PackageTaskStatus::Failed
        );
        assert_eq!(
            normalized.package_tasks[0].last_error.as_deref(),
            Some("后端已重启，上一次打包被中断")
        );
        assert!(normalized.package_tasks[0].finished_at.is_some());
        assert_eq!(normalized.package_tasks[0].progress, 60);
        assert_eq!(
            normalized.package_tasks[1].status,
            PackageTaskStatus::Pending
        );
    }

    #[test]
    fn normalize_settings_should_convert_integral_float_params_to_integers() {
        let settings = AppSettings {
            param_definitions: vec![ParamDefinition {
                key: "minor_version".to_owned(),
                kind: ParamKind::Number,
                default_value: json!(0.0),
                ..ParamDefinition::default()
            }],
            task_groups: vec![TaskGroup {
                params: BTreeMap::from([("minor_version".to_owned(), json!(7.0))]),
                ..TaskGroup::default()
            }],
            ..AppSettings::default()
        };

        let (normalized, changed) = normalize_settings(settings);

        assert!(changed);
        assert_eq!(normalized.param_definitions[0].default_value, json!(0));
        assert_eq!(
            normalized.task_groups[0].params.get("minor_version"),
            Some(&json!(7))
        );
    }

    #[test]
    fn normalize_settings_should_prune_stale_hidden_params_and_normalize_preset_numbers() {
        let settings = AppSettings {
            param_definitions: vec![ParamDefinition {
                key: "count".to_owned(),
                kind: ParamKind::Number,
                default_value: json!(0),
                ..ParamDefinition::default()
            }],
            task_groups: vec![TaskGroup {
                hidden_params: vec!["count".to_owned(), "stale".to_owned(), "count".to_owned()],
                presets: vec![GroupParamPreset {
                    id: "preset_1".to_owned(),
                    name: "线上".to_owned(),
                    params: BTreeMap::from([("count".to_owned(), json!(7.0))]),
                }],
                ..TaskGroup::default()
            }],
            ..AppSettings::default()
        };

        let (normalized, changed) = normalize_settings(settings);

        assert!(changed);
        assert_eq!(
            normalized.task_groups[0].hidden_params,
            vec!["count".to_owned()]
        );
        assert_eq!(
            normalized.task_groups[0].presets[0].params["count"],
            json!(7)
        );
    }

    #[test]
    fn normalize_settings_should_generate_unique_project_identity_fields_and_migrate_legacy_task_binding()
     {
        let settings = AppSettings {
            projects: vec![
                Project {
                    name: "演示项目一".to_string(),
                    git_url: "https://example.com/a.git".to_string(),
                    engine_name: "cocos".to_string(),
                    ..Project::default()
                },
                Project {
                    name: "演示项目二".to_string(),
                    git_url: "https://example.com/b.git".to_string(),
                    engine_name: "cocos".to_string(),
                    ..Project::default()
                },
            ],
            package_tasks: vec![PackageTask {
                id: "task_1".to_string(),
                project: Some(TaskProjectConfig {
                    project_id: "演示项目一".to_string(),
                    branch: "main".to_string(),
                }),
                ..PackageTask::default()
            }],
            ..AppSettings::default()
        };

        let (normalized, changed) = normalize_settings(settings);

        assert!(changed);
        assert_eq!(normalized.projects.len(), 2);
        assert!(!normalized.projects[0].id.is_empty());
        assert!(!normalized.projects[0].workspace_dir_key.is_empty());
        assert_ne!(normalized.projects[0].id, normalized.projects[1].id);
        assert_ne!(
            normalized.projects[0].workspace_dir_key,
            normalized.projects[1].workspace_dir_key
        );
        assert_eq!(
            normalized.package_tasks[0]
                .project
                .as_ref()
                .expect("task project should exist")
                .project_id,
            normalized.projects[0].id
        );
    }

    #[test]
    fn normalize_settings_should_preserve_existing_workspace_key_for_renamed_project() {
        let settings = AppSettings {
            projects: vec![Project {
                id: "project_1".to_string(),
                name: "新的展示名".to_string(),
                workspace_dir_key: "fixed_workspace".to_string(),
                git_url: "https://example.com/demo.git".to_string(),
                engine_name: "cocos".to_string(),
                ..Project::default()
            }],
            package_tasks: vec![PackageTask {
                id: "task_1".to_string(),
                project: Some(TaskProjectConfig {
                    project_id: "project_1".to_string(),
                    branch: "main".to_string(),
                }),
                ..PackageTask::default()
            }],
            ..AppSettings::default()
        };

        let (normalized, changed) = normalize_settings(settings);

        assert!(changed, "旧任务绑定应迁移为任务组与动态参数");
        assert_eq!(normalized.projects[0].workspace_dir_key, "fixed_workspace");
        assert_eq!(normalized.projects[0].name, "新的展示名");
        assert_eq!(normalized.task_groups.len(), 1);
        assert_eq!(
            normalized.package_tasks[0].task_group_id,
            normalized.task_groups[0].id
        );
    }

    #[test]
    fn legacy_group_migration_splits_same_group_name_by_branch() {
        let settings = AppSettings {
            projects: vec![Project {
                id: "project_1".to_owned(),
                workspace_dir_key: "workspace_1".to_owned(),
                name: "项目".to_owned(),
                ..Project::default()
            }],
            package_tasks: vec![
                PackageTask {
                    id: "task_main".to_owned(),
                    group: "发布包".to_owned(),
                    project: Some(TaskProjectConfig {
                        project_id: "project_1".to_owned(),
                        branch: "main".to_owned(),
                    }),
                    ..PackageTask::default()
                },
                PackageTask {
                    id: "task_hotfix".to_owned(),
                    group: "发布包".to_owned(),
                    project: Some(TaskProjectConfig {
                        project_id: "project_1".to_owned(),
                        branch: "hotfix/1.0.1".to_owned(),
                    }),
                    ..PackageTask::default()
                },
            ],
            ..AppSettings::default()
        };

        let (normalized, changed) = normalize_settings(settings);

        assert!(changed);
        assert_eq!(normalized.task_groups.len(), 2);
        assert_ne!(
            normalized.package_tasks[0].task_group_id,
            normalized.package_tasks[1].task_group_id
        );
        assert!(
            normalized
                .task_groups
                .iter()
                .any(|group| group.branch == "main")
        );
        assert!(
            normalized
                .task_groups
                .iter()
                .any(|group| group.branch == "hotfix/1.0.1")
        );
    }

    #[tokio::test]
    async fn shutdown_cancels_only_submitted_tasks_and_ignores_late_completion() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::load(dir.path().to_owned()).await;
        state
            .save_settings(AppSettings {
                package_tasks: ["active", "queued", "idle"]
                    .into_iter()
                    .map(|id| PackageTask {
                        id: id.to_owned(),
                        ..PackageTask::default()
                    })
                    .collect(),
                ..AppSettings::default()
            })
            .await
            .unwrap();
        state
            .prepare_tasks_for_build(&["active".into(), "queued".into()])
            .await
            .unwrap();
        state
            .update_task_runtime("active", RuntimeFlushMode::Immediate, |task| {
                task.status = PackageTaskStatus::Running
            })
            .await
            .unwrap();
        state.stop_all().await;
        assert!(state.operation().await.is_err());
        state.finish_shutdown().await.unwrap();
        state
            .update_task_runtime("active", RuntimeFlushMode::Immediate, |task| {
                task.status = PackageTaskStatus::Success
            })
            .await
            .unwrap();
        let restarted = AppState::load(dir.path().to_owned()).await;
        assert_eq!(
            restarted.get_task_runtime("active").await.unwrap().status,
            PackageTaskStatus::Canceled
        );
        assert_eq!(
            restarted.get_task_runtime("queued").await.unwrap().status,
            PackageTaskStatus::Canceled
        );
        assert_eq!(
            restarted.get_task_runtime("idle").await.unwrap().status,
            PackageTaskStatus::Pending
        );
    }

    #[tokio::test]
    async fn load_should_recover_stale_running_runtime_after_restart() {
        let data_dir = temp_data_dir("restart_recovery");
        let state = AppState::load(data_dir.clone()).await;
        state
            .save_settings(AppSettings {
                package_tasks: vec![PackageTask {
                    id: "task_1".to_string(),
                    ..PackageTask::default()
                }],
                ..AppSettings::default()
            })
            .await
            .expect("save settings");
        state
            .update_task_runtime("task_1", RuntimeFlushMode::Immediate, |runtime| {
                runtime.progress = 45;
                runtime.status = PackageTaskStatus::Running;
                runtime.started_at = Some("2026-03-24 11:00:00".to_string());
            })
            .await
            .expect("update runtime");

        let restarted = AppState::load(data_dir.clone()).await;
        let runtime = restarted
            .get_task_runtime("task_1")
            .await
            .expect("get task runtime");

        assert_eq!(runtime.status, PackageTaskStatus::Failed);
        assert_eq!(runtime.progress, 45);
        assert_eq!(
            runtime.last_error.as_deref(),
            Some("后端已重启，上一次打包被中断")
        );
        assert!(runtime.finished_at.is_some());

        let _ = fs::remove_dir_all(data_dir).await;
    }

    #[tokio::test]
    async fn stop_request_marks_only_active_task_canceling_and_signals_queue() {
        let data_dir = temp_data_dir("stop_queue");
        let state = AppState::load(data_dir.clone()).await;
        state
            .save_settings(AppSettings {
                package_tasks: vec![PackageTask {
                    id: "task_1".to_owned(),
                    ..PackageTask::default()
                }],
                ..AppSettings::default()
            })
            .await
            .expect("settings");
        state.try_start_build().await.expect("start build");
        state.set_active_task(Some("task_1".to_owned())).await;
        let receiver = state.cancellation_receiver().await.expect("receiver");

        state
            .cancel_active_build("task_1")
            .await
            .expect("cancel active task");

        assert!(*receiver.borrow());
        assert_eq!(
            state
                .get_task_runtime("task_1")
                .await
                .expect("runtime")
                .status,
            PackageTaskStatus::Canceling
        );
        state.finish_build().await;
        let _ = tokio::fs::remove_dir_all(data_dir).await;
    }

    #[tokio::test]
    async fn flush_runtime_state_should_persist_latest_runtime() {
        let data_dir = temp_data_dir("flush");
        let state = AppState::load(data_dir.clone()).await;
        state
            .save_settings(AppSettings {
                package_tasks: vec![PackageTask {
                    id: "task_1".to_string(),
                    ..PackageTask::default()
                }],
                ..AppSettings::default()
            })
            .await
            .expect("save settings");

        state
            .update_task_runtime("task_1", RuntimeFlushMode::Deferred, |runtime| {
                runtime.progress = 42;
                runtime.status = PackageTaskStatus::Running;
            })
            .await
            .expect("update runtime");
        state.flush_runtime_state().await.expect("flush runtime");

        let runtime = load_runtime_state(&data_dir.join("runtime_state.json"))
            .await
            .expect("load runtime");
        assert_eq!(runtime.package_tasks[0].progress, 42);

        let _ = fs::remove_dir_all(data_dir).await;
    }

    #[tokio::test]
    async fn save_settings_should_drop_removed_runtime_entries() {
        let data_dir = temp_data_dir("filter");
        let state = AppState::load(data_dir.clone()).await;
        state
            .save_settings(AppSettings {
                package_tasks: vec![
                    PackageTask {
                        id: "task_1".to_string(),
                        ..PackageTask::default()
                    },
                    PackageTask {
                        id: "task_2".to_string(),
                        ..PackageTask::default()
                    },
                ],
                ..AppSettings::default()
            })
            .await
            .expect("save initial settings");
        state
            .update_task_runtime("task_1", RuntimeFlushMode::Immediate, |runtime| {
                runtime.progress = 10;
            })
            .await
            .expect("update task_1");
        state
            .update_task_runtime("task_2", RuntimeFlushMode::Immediate, |runtime| {
                runtime.progress = 20;
            })
            .await
            .expect("update task_2");

        state
            .save_settings(AppSettings {
                package_tasks: vec![PackageTask {
                    id: "task_2".to_string(),
                    ..PackageTask::default()
                }],
                ..AppSettings::default()
            })
            .await
            .expect("save filtered settings");

        let runtime = load_runtime_state(&data_dir.join("runtime_state.json"))
            .await
            .expect("load filtered runtime");
        assert_eq!(runtime.package_tasks.len(), 1);
        assert_eq!(runtime.package_tasks[0].task_id, "task_2");

        let _ = fs::remove_dir_all(data_dir).await;
    }

    #[tokio::test]
    async fn save_settings_should_preserve_runtime_for_existing_tasks() {
        let data_dir = temp_data_dir("preserve_runtime");
        let state = AppState::load(data_dir.clone()).await;
        state
            .save_settings(AppSettings {
                package_tasks: vec![PackageTask {
                    id: "task_1".to_string(),
                    name: "demo".to_string(),
                    ..PackageTask::default()
                }],
                ..AppSettings::default()
            })
            .await
            .expect("save initial settings");

        state
            .update_task_runtime("task_1", RuntimeFlushMode::Immediate, |runtime| {
                runtime.progress = 55;
                runtime.status = PackageTaskStatus::Running;
                runtime.last_error = Some("still running".to_string());
            })
            .await
            .expect("update runtime");

        state
            .save_settings(AppSettings {
                package_tasks: vec![PackageTask {
                    id: "task_1".to_string(),
                    name: "demo-updated".to_string(),
                    ..PackageTask::default()
                }],
                ..AppSettings::default()
            })
            .await
            .expect("save updated settings");

        let merged = state.get_settings().await;
        let task = merged
            .package_tasks
            .into_iter()
            .find(|task| task.id == "task_1")
            .expect("task should exist");
        assert_eq!(task.name, "demo-updated");
        assert_eq!(task.progress, 55);
        assert_eq!(task.status, PackageTaskStatus::Running);
        assert_eq!(task.last_error.as_deref(), Some("still running"));

        let runtime = state
            .get_task_runtime("task_1")
            .await
            .expect("get runtime after save");
        assert_eq!(runtime.progress, 55);
        assert_eq!(runtime.status, PackageTaskStatus::Running);

        let _ = fs::remove_dir_all(data_dir).await;
    }

    #[tokio::test]
    async fn update_task_runtime_should_preserve_existing_fields_when_only_progress_changes() {
        let data_dir = temp_data_dir("preserve_fields_on_progress");
        let state = AppState::load(data_dir.clone()).await;
        state
            .save_settings(AppSettings {
                package_tasks: vec![PackageTask {
                    id: "task_1".to_string(),
                    ..PackageTask::default()
                }],
                ..AppSettings::default()
            })
            .await
            .expect("save settings");

        state
            .update_task_runtime("task_1", RuntimeFlushMode::Immediate, |runtime| {
                runtime.progress = 5;
                runtime.status = PackageTaskStatus::Running;
                runtime.started_at = Some("2026-03-23 15:00:00".to_string());
                runtime.last_log_path = Some("/tmp/demo.log".to_string());
            })
            .await
            .expect("set initial runtime");

        state
            .update_task_runtime("task_1", RuntimeFlushMode::Immediate, |runtime| {
                runtime.progress = 20;
            })
            .await
            .expect("update progress only");

        let runtime = state
            .get_task_runtime("task_1")
            .await
            .expect("get updated runtime");
        assert_eq!(runtime.progress, 20);
        assert_eq!(runtime.status, PackageTaskStatus::Running);
        assert_eq!(runtime.started_at.as_deref(), Some("2026-03-23 15:00:00"));
        assert_eq!(runtime.last_log_path.as_deref(), Some("/tmp/demo.log"));

        let _ = fs::remove_dir_all(data_dir).await;
    }

    #[tokio::test]
    async fn update_task_runtime_should_preserve_existing_fields_when_only_error_changes() {
        let data_dir = temp_data_dir("preserve_fields_on_error");
        let state = AppState::load(data_dir.clone()).await;
        state
            .save_settings(AppSettings {
                package_tasks: vec![PackageTask {
                    id: "task_1".to_string(),
                    ..PackageTask::default()
                }],
                ..AppSettings::default()
            })
            .await
            .expect("save settings");

        state
            .update_task_runtime("task_1", RuntimeFlushMode::Immediate, |runtime| {
                runtime.progress = 66;
                runtime.status = PackageTaskStatus::Running;
                runtime.started_at = Some("2026-03-23 15:05:00".to_string());
            })
            .await
            .expect("set initial runtime");

        state
            .update_task_runtime("task_1", RuntimeFlushMode::Immediate, |runtime| {
                runtime.last_error = Some("boom".to_string());
                runtime.finished_at = Some("2026-03-23 15:06:00".to_string());
            })
            .await
            .expect("update error only");

        let runtime = state
            .get_task_runtime("task_1")
            .await
            .expect("get updated runtime");
        assert_eq!(runtime.progress, 66);
        assert_eq!(runtime.status, PackageTaskStatus::Running);
        assert_eq!(runtime.started_at.as_deref(), Some("2026-03-23 15:05:00"));
        assert_eq!(runtime.last_error.as_deref(), Some("boom"));
        assert_eq!(runtime.finished_at.as_deref(), Some("2026-03-23 15:06:00"));

        let _ = fs::remove_dir_all(data_dir).await;
    }
}
