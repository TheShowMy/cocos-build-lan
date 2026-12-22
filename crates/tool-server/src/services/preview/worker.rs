use super::*;
use crate::services::{build, feishu};
use chrono::DateTime;
use preview_store::Publication;
use serde_json::json;
use std::time::Duration;
use tracing::{error, warn};

pub(super) enum Prepared {
    Skipped,
    Pulled,
    Staged(Box<(Store, Publication)>),
}

pub async fn start(state: AppState) -> Result<(), AppError> {
    recover(&state).await?;
    let scheduler = state.clone();
    tokio::spawn(async move {
        while !scheduler.shutting_down.load(Ordering::SeqCst) {
            if let Err(e) = schedule(&scheduler, Local::now()).await {
                warn!(%e,"预览自动检查调度失败");
            }
            if let Err(e) = reconcile(&scheduler).await {
                warn!(%e,"核实预览清单失败");
            }
            if store_path(&scheduler).is_file()
                && let Ok(_operation) = scheduler.operation().await
                && let Err(e) = branches::sync_directory(&scheduler).await
            {
                warn!(%e,"同步预览目录失败");
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    });
    tokio::spawn(async move {
        while !state.shutting_down.load(Ordering::SeqCst) {
            match run_next(&state).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => error!(%e,"预览队列执行失败"),
            }
            tokio::select! {
                _=state.preview.wakeup.notified()=>{},
                _=tokio::time::sleep(Duration::from_secs(1))=>{}
            }
        }
    });
    Ok(())
}

async fn recover(state: &AppState) -> Result<(), AppError> {
    if !data(state)
        .await?
        .tasks
        .iter()
        .any(|t| t.status == Status::Running)
    {
        return Ok(());
    }
    change(state, |d| {
        let stale = d
            .tasks
            .iter()
            .filter(|t| t.status == Status::Running)
            .map(|t| (t.id.clone(), t.phase.clone()))
            .collect::<Vec<_>>();
        for (id, phase) in stale {
            match phase.as_str() {
                COMMITTING | VERIFYING => d.task(&id)?.phase = VERIFYING.into(),
                CANCELING => d.finish(&id, Status::Canceled, None)?,
                _ => d.finish(
                    &id,
                    Status::Failed,
                    Some("上一次构建被中断，请检查独立工作区".into()),
                )?,
            }
        }
        Ok(())
    })
    .await
}

// A lost PUT response or a crash between S3 and local persistence is ambiguous.
// Only block the affected scope. Other environments and formal jobs can proceed.
async fn reconcile(state: &AppState) -> Result<(), AppError> {
    let pending = data(state)
        .await?
        .tasks
        .iter()
        .filter(|t| t.status == Status::Running && t.phase == VERIFYING)
        .map(|t| (t.id.clone(), t.scope.clone()))
        .collect::<Vec<_>>();
    if pending.is_empty() {
        return Ok(());
    }
    let _operation = state.operation().await?;
    let storage = store(state).await?;
    for (id, scope) in pending {
        let Ok(Ok(m)) =
            tokio::time::timeout(Duration::from_secs(5), storage.manifest(&scope)).await
        else {
            continue;
        };
        change(state, |d| {
            if let Some(release) = m.current().filter(|r| r.execution.to_string() == id)
                && let Some(inputs) = d.inputs.get(&id).cloned()
            {
                record(d, &inputs, release);
                d.finish(&id, Status::Success, None)
            } else {
                d.finish(
                    &id,
                    Status::Failed,
                    Some("未切换到本次发布清单，已保留现场".into()),
                )
            }
        })
        .await?;
        state.preview.wakeup.notify_one();
    }
    Ok(())
}

async fn schedule(state: &AppState, now: DateTime<Local>) -> Result<(), AppError> {
    let daily = now.format("%Y-%m-%d %H:%M").to_string();
    let mut current = data(state).await?;
    if !current.catalog.enabled
        || current.catalog.time != now.format("%H:%M").to_string()
        || current.last_schedule.as_ref().is_some_and(|s| s >= &daily)
    {
        return Ok(());
    }
    let _operation = state.operation().await?;
    let settings = state.get_settings().await;
    let mut next = current.clone();
    next.last_schedule = Some(daily);
    for p in &current.catalog.projects {
        for l in current
            .catalog
            .lines
            .iter()
            .filter(|l| !l.frozen && l.project_id == p.project_id)
        {
            for e in current.catalog.environments.iter().filter(|e| {
                e.version_line_id == l.id
                    && e.branch == "master"
                    && !current.deleting.contains(&e.id)
            }) {
                if next
                    .tasks
                    .iter()
                    .any(|t| t.env_id == e.id && t.kind == Kind::Build && t.status.active())
                {
                    continue;
                }
                if let Err(err) = next.enqueue(&settings, &e.id, Kind::Build, true) {
                    warn!(%err,"跳过未配置的预览分支")
                }
            }
        }
    }
    save(state, &mut current, next).await?;
    state.preview.wakeup.notify_one();
    Ok(())
}

async fn run_next(state: &AppState) -> Result<bool, AppError> {
    let id = {
        let d = data(state).await?;
        let blocked = d
            .tasks
            .iter()
            .filter(|t| t.status == Status::Running)
            .map(|t| t.scope.as_str())
            .collect::<HashSet<_>>();
        d.tasks
            .iter()
            .find(|t| t.status == Status::Pending && !blocked.contains(t.scope.as_str()))
            .map(|t| t.id.clone())
    };
    let Some(id) = id else { return Ok(false) };
    let execution = Uuid::parse_str(&id).map_err(|_| AppError::validation("预览执行 ID 无效"))?;
    let _operation = state.operation().await?;
    if state.reserve_build(execution).await.is_err() {
        return Ok(false);
    }
    let _guard = state.restart_guard("游戏预览");
    let result = run_claimed(state, &id).await;
    state.finish_build().await;
    result.map(|_| true)
}

async fn run_claimed(state: &AppState, id: &str) -> Result<(), AppError> {
    let run = change(state, |d| {
        let Some(task) = d
            .tasks
            .iter_mut()
            .find(|t| t.id == id && t.status == Status::Pending)
        else {
            return Ok(None);
        };
        let id = task.id.clone();
        let inputs = d
            .inputs
            .get(&id)
            .cloned()
            .ok_or_else(|| AppError::internal("预览任务缺少入队快照"))?;
        if state.shutting_down.load(Ordering::SeqCst)
            || d.catalog.parents(&inputs.env).is_none_or(|(_, l)| l.frozen)
        {
            d.finish(&id, Status::Skipped, Some("服务退出或版本线已冻结".into()))?;
            return Ok(None);
        }
        task.status = Status::Running;
        task.phase = "检查提交".into();
        Ok(Some((task.clone(), inputs)))
    })
    .await?;
    let Some((task, inputs)) = run else {
        return Ok(());
    };
    let id = &task.id;
    let worker = state.clone();
    let job = task.clone();
    let snapshot = inputs.clone();
    let result = tokio::spawn(async move {
        let work = pipeline::prepare(&worker, &job, &snapshot);
        match build::cancel_on_request(&worker, work).await? {
            Prepared::Skipped => Ok((Status::Skipped, None)),
            Prepared::Pulled => Ok((Status::Success, None)),
            Prepared::Staged(staged) => {
                let (storage, p) = *staged;
                // The same lock serializes cancel/freeze and entry into commit.
                change(&worker, |d| {
                    let t = d.task(&job.id)?;
                    if t.phase == CANCELING || worker.shutting_down.load(Ordering::SeqCst) {
                        return Err(AppError::canceled("已取消发布"));
                    }
                    t.phase = COMMITTING.into();
                    t.progress = 99;
                    Ok(())
                })
                .await?;
                match storage.commit(&p).await {
                    Ok(()) => Ok((Status::Success, Some((storage, p)))),
                    Err(preview_store::Error::CommitUnconfirmed) => Ok((Status::Running, None)),
                    Err(error) => Err(error.into()),
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| Err(AppError::internal("预览工作线程异常退出")));
    let (status, reason, published) = match result {
        Ok((s, p)) => (s, None, p),
        Err(AppError::Canceled(_)) => (Status::Canceled, None, None),
        Err(e) => (
            Status::Failed,
            Some(crate::services::redact(state, e.message()).await),
            None,
        ),
    };
    if status == Status::Running {
        change(state, |d| {
            d.task(id)?.phase = VERIFYING.into();
            Ok(())
        })
        .await?;
        return pipeline::append(state, id, VERIFYING).await;
    }
    let maintenance = state.preview.maintenance.lock().await;
    let mut status = status;
    change(state, |d| {
        if let Some((_, p)) = &published {
            record(d, &inputs, &p.release)
        } else if d.task(id)?.phase == CANCELING {
            status = Status::Canceled;
        }
        d.finish(id, status, reason.clone())
    })
    .await?;
    let message = reason.as_deref().unwrap_or(status.label());
    if let Err(e) = pipeline::append(state, id, message).await {
        warn!(%e,"写入预览结果失败")
    }
    if let Some((storage, p)) = published {
        // Serial cleanup cannot race a subsequent staging operation.
        if !matches!(
            tokio::time::timeout(Duration::from_secs(60), storage.collect(&p)).await,
            Ok(Ok(_))
        ) {
            warn!(execution = id, "旧预览清理未完成，下次发布重试");
        }
    }
    if status == Status::Success || status == Status::Skipped {
        pipeline::cleanup(state, &task).await;
    }
    drop(maintenance);
    if task.kind == Kind::Build && status != Status::Skipped {
        notify(state, &inputs, id, status.label()).await;
    }
    Ok(())
}
fn record(d: &mut Document, inputs: &Inputs, r: &preview_store::Release) {
    let old = d.published.iter().find(|p| p.scope == inputs.scope);
    let identity = if r.execution == r.game {
        inputs.identity()
    } else {
        old.map(|p| p.identity.clone()).unwrap_or_default()
    };
    d.published.retain(|p| p.scope != inputs.scope);
    d.published.push(Published {
        scope: inputs.scope.clone(),
        version: r.version.clone(),
        resource: r.resource,
        game: r.game.to_string(),
        execution: r.execution.to_string(),
        upstream: r.upstream.clone(),
        infra: r.infra.clone(),
        config: r.config.clone(),
        identity,
    });
}

pub(super) async fn notify(state: &AppState, input: &Inputs, id: &str, label: &str) {
    if input.bots.is_empty() {
        return;
    }
    let bots = state
        .get_settings()
        .await
        .feishu_bots
        .into_iter()
        .filter(|b| input.bots.contains(&b.id))
        .collect::<Vec<_>>();
    let url = format!("{PUBLIC_BASE}/{}/view/", input.scope);
    let card = json!({"header":{"title":{"tag":"plain_text","content":format!("预览构建 · {label}")}},
        "elements":[{"tag":"div","text":{"tag":"plain_text","content":format!("{}\n分支 {} · {} / {}\n执行 ID {}\n{}",input.scope,input.env.branch,input.env.config_name,input.env.config_branch,id,url)}}]});
    if !matches!(tokio::time::timeout(Duration::from_secs(10),feishu::send_card_to_bots(&bots,card)).await,Ok(ref items) if items.iter().all(|b|b.success))
    {
        let _ = pipeline::append(state, id, "飞书通知未全部送达").await;
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::models::Project;
    pub(crate) async fn fixture() -> (tempfile::TempDir, AppState) {
        let temp = tempfile::tempdir().unwrap();
        let state = AppState::load(temp.path().to_path_buf()).await;
        state
            .save_settings(AppSettings {
                projects: vec![Project {
                    id: "p".into(),
                    name: "红包".into(),
                    git_url: "/missing".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .await
            .unwrap();
        change(&state, |d| {
            d.catalog = Catalog {
                enabled: true,
                time: Local::now().format("%H:%M").to_string(),
                projects: vec![PreviewProject {
                    project_id: "p".into(),
                    slug: "red".into(),
                    origin: "/missing".into(),
                    infra_branch: "test-infra".into(),
                }],
                lines: vec![VersionLine {
                    id: "l".into(),
                    project_id: "p".into(),
                    name: "1".into(),
                    base_version: "1".into(),
                    frozen: false,
                }],
                environments: vec![Environment {
                    id: "e".into(),
                    version_line_id: "l".into(),
                    name: "test".into(),
                    branch: "master".into(),
                    config_name: "dev".into(),
                    config_branch: "main".into(),
                    version: "1".into(),
                    remark: String::new(),
                }],
                ..Default::default()
            };
            Ok(())
        })
        .await
        .unwrap();
        (temp, state)
    }
    #[tokio::test]
    async fn unresolved_publication_survives_offline_restart_and_blocks_only_its_scope() {
        let (tmp, s) = fixture().await;
        let job = enqueue(&s, "e", Kind::Build).await.unwrap();
        change(&s, |d| {
            let task = d.task(&job.id)?;
            task.status = Status::Running;
            task.phase = COMMITTING.into();
            let mut other = d.catalog.environments[0].clone();
            other.name = "other".into();
            other.id = "other".into();
            d.catalog.environments.push(other);
            Ok(())
        })
        .await
        .unwrap();
        let s = AppState::load(tmp.path().to_path_buf()).await;
        recover(&s).await.unwrap();
        assert!(reconcile(&s).await.is_err());
        assert!(cancel(&s, &job.id).await.is_err());
        let next = enqueue(&s, "e", Kind::Build).await.unwrap();
        assert!(!run_next(&s).await.unwrap());
        let other = enqueue(&s, "other", Kind::ConfigPull).await.unwrap();
        assert!(run_next(&s).await.unwrap());
        let mut doc = data(&s).await.unwrap();
        assert_eq!(doc.task(&other.id).unwrap().status, Status::Failed);
        assert_eq!(doc.task(&job.id).unwrap().phase, VERIFYING);
        assert_eq!(doc.task(&next.id).unwrap().status, Status::Pending);
        assert!(doc.inputs.contains_key(&job.id));
    }

    #[tokio::test]
    async fn cancel_running_id_then_resume_without_canceling_next_batch() {
        let (_tmp, s) = fixture().await;
        let task = enqueue(&s, "e", Kind::Build).await.unwrap();
        let id = Uuid::parse_str(&task.id).unwrap();
        s.reserve_build(id).await.unwrap();
        change(&s, |d| {
            d.task(&task.id)?.status = Status::Running;
            Ok(())
        })
        .await
        .unwrap();
        cancel(&s, &task.id).await.unwrap();
        let waiting = std::future::pending::<Result<(), AppError>>();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            build::cancel_on_request(&s, waiting),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(AppError::Canceled(_))));
        s.finish_build().await;
        let next = s.try_start_build().await.unwrap();
        assert_ne!(next, id);
        assert!(s.cancel_execution(id).await.is_err());
        assert!(!*s.cancellation_receiver().await.unwrap().borrow());
        s.finish_build().await;
    }

    #[tokio::test]
    async fn daily_run_only_schedules_master_once_and_skips_frozen_lines() {
        let (_tmp, s) = fixture().await;
        change(&s, |d| {
            let mut temp = d.catalog.environments[0].clone();
            temp.branch = "release/临时".into();
            temp.id = "temp".into();
            d.catalog.environments.push(temp);
            Ok(())
        })
        .await
        .unwrap();
        let now = Local::now();
        schedule(&s, now).await.unwrap();
        schedule(&s, now).await.unwrap();
        assert_eq!(dashboard(&s).await.unwrap().tasks.len(), 1);
        assert_eq!(dashboard(&s).await.unwrap().tasks[0].branch, "master");
        change(&s, |d| {
            d.catalog.lines[0].frozen = true;
            Ok(())
        })
        .await
        .unwrap();
        assert!(run_next(&s).await.unwrap());
        assert_eq!(
            dashboard(&s).await.unwrap().tasks[0].status,
            Status::Skipped
        );
        assert!(enqueue(&s, "e", Kind::Build).await.is_err());
    }
    #[tokio::test]
    async fn waiting_ids_survive_restart_and_cancel_does_not_stop_formal_build() {
        let (tmp, s) = fixture().await;
        s.try_start_build().await.unwrap();
        let receiver = s.cancellation_receiver().await.unwrap();
        let first = enqueue(&s, "e", Kind::ConfigPull).await.unwrap();
        let last = enqueue(&s, "e", Kind::ConfigPull).await.unwrap();
        assert!(!run_next(&s).await.unwrap());
        cancel(&s, &first.id).await.unwrap();
        assert!(!*receiver.borrow());
        let s = AppState::load(tmp.path().to_path_buf()).await;
        assert!(run_next(&s).await.unwrap());
        let list = dashboard(&s).await.unwrap().tasks;
        assert_eq!(list[0].id, last.id);
        assert_eq!(list[0].status, Status::Failed);
        assert_eq!(list[1].status, Status::Canceled);
        assert!(s.try_start_build().await.is_ok());
    }
}

#[cfg(all(test, target_os = "macos"))]
#[tokio::test]
#[ignore = "requires a private local Git fixture, Creator and the scratch preview bucket"]
async fn live_red_preview() -> Result<(), AppError> {
    let root =
        std::path::PathBuf::from(std::env::var("CBL_RED_FIXTURE").unwrap()).canonicalize()?;
    let config = std::env::var("CBL_TEST_SECRETS").unwrap();
    let target = root.join("origin.git").canonicalize()?;
    assert!(target.starts_with(&root) && target.join("HEAD").is_file());
    let dir = root.join("service");
    tokio::fs::create_dir_all(&dir).await?;
    let state = AppState::load(dir.clone()).await;
    if !store_path(&state).exists() {
        std::os::unix::fs::symlink(
            std::path::Path::new(&config).join("builder.json"),
            store_path(&state),
        )?;
    }
    let settings = AppSettings {
        engines: vec![crate::models::Engine {
            name: "3.8.8".into(),
            path: std::env::var("CBL_RED_CREATOR").unwrap(),
        }],
        projects: vec![crate::models::Project {
            id: "red".into(),
            name: "红包".into(),
            git_url: root.join("upstream").to_string_lossy().into_owned(),
            engine_name: "3.8.8".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    state.save_settings(settings).await?;
    let upstream = branches(&state, "red").await?;
    assert!(upstream.contains(&"test/mobile".to_owned()));
    let groups = channels(&state, "red", "master").await?;
    assert!(
        groups.len() >= 2
            && groups
                .iter()
                .all(|g| g.branches.contains(&"develop".to_owned()))
    );
    let mut c = dashboard(&state).await?.catalog;
    c.projects = vec![PreviewProject {
        project_id: "red".into(),
        slug: "red-check".into(),
        origin: target.to_string_lossy().to_string(),
        infra_branch: "test-infra".into(),
    }];
    c.lines = vec![VersionLine {
        id: "l".into(),
        project_id: "red".into(),
        name: "1.0.0".into(),
        base_version: "1.0.0".into(),
        frozen: false,
    }];
    c.environments = vec![Environment {
        id: "e".into(),
        version_line_id: "l".into(),
        name: "red".into(),
        branch: "master".into(),
        config_name: "dev158".into(),
        config_branch: "text-normalize".into(),
        version: "1.0.0".into(),
        remark: String::new(),
    }];
    change(&state, |d| {
        d.catalog = c;
        Ok(())
    })
    .await?;
    let mut game = None;
    for kind in [Kind::Build, Kind::ConfigPull, Kind::ConfigUpdate] {
        let task = enqueue(&state, "e", kind).await?;
        eprintln!("start {:?} {}", kind, task.id);
        assert!(run_next(&state).await?);
        let doc = dashboard(&state).await?;
        let t = &doc.tasks[0];
        eprintln!("{:?} {:?} {:?}", kind, t.status, t.error);
        assert_eq!(t.status, Status::Success);
        let published = &doc.published[0];
        if kind == Kind::Build {
            game = Some(published.game.clone());
        }
        assert_eq!(game.as_ref(), Some(&published.game));
        eprintln!("published {} v{}", published.scope, published.resource);
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[tokio::test]
#[ignore = "requires a migrated machine, local bare origin mirrors and an isolated output prefix"]
async fn live_migrated_previews() -> Result<(), AppError> {
    let source = PathBuf::from(std::env::var("CBL_MIGRATED_ROOT").unwrap()).canonicalize()?;
    let base = PathBuf::from(std::env::var("CBL_ACCEPTANCE_ROOT").unwrap()).canonicalize()?;
    let config: cocos_build_lan_contract::ToolSettings =
        serde_json::from_slice(&std::fs::read(source.join("config/tool-settings.json"))?)?;
    let data_dir = source.join("data/cocos-build");
    let mut settings = crate::state::load_settings(&data_dir.join("settings.json")).await?;
    settings.feishu_bots.clear();
    let mut doc: Document = serde_json::from_slice(&std::fs::read(data_dir.join("preview.json"))?)?;
    doc.catalog.bot_ids.clear();
    doc.catalog.enabled = false;
    let env = std::env::var("CBL_ACCEPTANCE_ENV").unwrap();
    assert!(preview_store::valid_name(&env));
    let test_root = base.join(format!("accept-{env}"));
    std::fs::create_dir_all(&test_root)?;
    assert_eq!(test_root.canonicalize()?, test_root);
    let state = AppState::load(test_root.clone()).await;
    state
        .set_workspace_root(Some(config.business.workspace_root.clone().into()))
        .await;
    state
        .set_git_config(config.business.git_config().into())
        .await?;
    state.save_settings(settings).await?;
    for p in &mut doc.catalog.projects {
        assert!(preview_store::valid_name(&p.slug));
        let mirror = base
            .join("mirrors")
            .join(format!("{}.git", p.slug))
            .canonicalize()?;
        assert!(mirror.starts_with(&base) && mirror.join("HEAD").is_file());
        p.origin = mirror.to_string_lossy().into_owned();
        p.slug.push_str("-mini-check");
        assert!(
            crate::git::run_git_in_repo(&mirror, ["remote"])
                .await?
                .stdout
                .is_empty()
        );
    }
    // The public directory belongs to a bucket, not an individual scope.
    // A test prefix alone cannot isolate this test from the production index.
    let test_store = PathBuf::from(std::env::var("CBL_TEST_SECRETS").unwrap())
        .join("builder.json")
        .canonicalize()?;
    assert_ne!(
        test_store,
        data_dir.join("preview-store.json").canonicalize()?
    );
    let local_store = test_root.join("preview-store.json");
    if !local_store.exists() {
        std::os::unix::fs::symlink(&test_store, &local_store)?;
    }
    assert_eq!(local_store.canonicalize()?, test_store);
    if !test_root.join("preview-templates").exists() {
        std::os::unix::fs::symlink(
            data_dir.join("preview-templates"),
            test_root.join("preview-templates"),
        )?;
    }
    let e = doc
        .catalog
        .environments
        .iter()
        .find(|e| e.name == env)
        .unwrap()
        .clone();
    change(&state, |d| {
        d.catalog = doc.catalog;
        d.resource_seeds = doc
            .resource_seeds
            .into_iter()
            .map(|(scope, resource)| (scope.replacen('/', "-mini-check/", 1), resource))
            .collect();
        Ok(())
    })
    .await?;
    recover(&state).await?;
    let mut game = None;
    for kind in [Kind::Build, Kind::ConfigPull, Kind::ConfigUpdate] {
        let job = enqueue(&state, &e.id, kind).await?;
        eprintln!("start {:?} {}", kind, job.id);
        assert!(run_next(&state).await?);
        let report = dashboard(&state).await?;
        let task = &report.tasks[0];
        eprintln!("{:?} {:?}", kind, task.status);
        assert_eq!(task.status, Status::Success, "see redacted execution log");
        let published = &report.published[0];
        if kind == Kind::Build {
            game = Some(published.game.clone())
        }
        assert_eq!(game.as_ref(), Some(&published.game));
        eprintln!("published {} v{}", published.scope, published.resource);
    }
    Ok(())
}
