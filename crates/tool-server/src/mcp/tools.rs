use super::commands;
use crate::{
    error::AppError,
    models::BuildStartRequest,
    routes::task_groups,
    services::{build, preview},
    state::AppState,
};
use cocos_build_lan_contract::preview::Kind;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(super) enum Tool {
    Status {},
    Logs {
        source: Source,
        id: String,
    },
    RunScheme {
        group: String,
        scheme: String,
    },
    RunPreview {
        environment: String,
        kind: Kind,
    },
    Cancel {
        execution: Uuid,
    },
    RepairMissingModules {
        workspace: String,
    },
    Command {
        workspace: String,
        program: String,
        args: Vec<String>,
    },
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Source {
    Preview,
    Formal,
}

pub(super) fn list() -> Vec<Value> {
    let string = json!({"type":"string","minLength":1});
    let tool = |name: &str, description: &str, properties: Value| {
        let required: Vec<_> = properties.as_object().unwrap().keys().collect();
        json!({"name":name,"description":description,"inputSchema":{
            "type":"object","properties":properties,"required":required,"additionalProperties":false}})
    };
    vec![
        tool(
            "status",
            "查看已保存方案、预览分支、队列和受管工作目录 ID。",
            json!({}),
        ),
        tool(
            "logs",
            "按预览执行 ID 或正式任务 ID 查询最近的脱敏日志。",
            json!({"source":{"type":"string","enum":["preview","formal"]},"id":string}),
        ),
        tool(
            "run_scheme",
            "启动已保存的正式方案，可能构建、推送 Git 并发送通知。",
            json!({"group":string,"scheme":string}),
        ),
        tool(
            "run_preview",
            "按已保存预览分支的 ID 入队。完整构建可能推送 Git、发送通知及发布资源。",
            json!({"environment":string,"kind":{"type":"string","enum":["build","config_pull","config_update"]}}),
        ),
        tool(
            "cancel",
            "仅取消指定预览执行或整个指定正式方案批次。",
            json!({"execution":{"type":"string","format":"uuid"}}),
        ),
        tool(
            "repair_missing_modules",
            "在空闲且没有本地改动和未推送提交的受管目录补齐 HEAD 声明的缺失子模块。",
            json!({"workspace":string}),
        ),
        tool(
            "command",
            "仅限工作目录 ID 和命令名称、参数数组。常用只读诊断可直接执行，其他命令需由构建机用户逐次确认。",
            json!({"workspace":string,"program":string,"args":{"type":"array","items":{"type":"string"}}}),
        ),
    ]
}

pub(super) async fn invoke(state: &AppState, tool: Tool) -> Result<Value, AppError> {
    let _guard = state.operation().await?;
    let _restart = state.restart_guard("MCP 操作");
    match tool {
        Tool::Status {} => {
            let settings = state.get_settings().await;
            let doc = preview::dashboard(state).await?;
            let mut schemes = Vec::new();
            for g in &settings.task_groups {
                for s in g.schemes.iter().flatten() {
                    schemes.push(json!({"group":g.id,"groupName":g.name,"scheme":s.id,"name":s.name,"branch":s.branch,"tasks":s.task_ids}));
                }
            }
            let environments = doc
                .catalog
                .environments
                .iter()
                .filter(|e| !doc.deleting.contains(&e.id))
                .map(|e| {
                    json!({"id":e.id,"scope":doc.catalog.scope(e),
                "branch":e.branch,"frozen":doc.catalog.parents(e).is_none_or(|(_,l)|l.frozen)})
                })
                .collect::<Vec<_>>();
            let runs=doc.tasks.iter().enumerate().filter(|(i,t)|*i<20||t.status.active()).map(|(_,t)|json!({
                "execution":t.id,"environment":t.env_id,"kind":t.kind,"scope":t.scope,"status":t.status,"phase":t.phase,"progress":t.progress})).collect::<Vec<_>>();
            let workspaces = commands::workspaces(state, &settings, &doc)
                .into_keys()
                .collect::<Vec<_>>();
            Ok(
                json!({"version":env!("CARGO_PKG_VERSION"),"queue":state.get_build_status().await,
                "schemes":schemes,"environments":environments,"runs":runs,"workspaces":workspaces}),
            )
        }
        Tool::Logs { source, id } => {
            let text = match source {
                Source::Preview => preview::tail(state, &id).await?,
                Source::Formal => {
                    let path = state
                        .get_task_runtime(&id)
                        .await?
                        .last_log_path
                        .ok_or_else(|| AppError::not_found("任务没有可用日志"))?;
                    preview::read_tail(state, Path::new(&path)).await?
                }
            };
            Ok(json!({"id":id,"text":text}))
        }
        Tool::RunScheme { group, scheme } => {
            let _edit = state.settings_edit.lock().await;
            let mut settings = state.get_settings().await;
            let saved = task_groups::select_scheme(&mut settings, &group, &scheme)?;
            let task_ids = saved.task_ids;
            let id = build::start_build(
                state.scheme_snapshot(settings),
                BuildStartRequest {
                    task_ids: task_ids.clone(),
                },
            )
            .await?;
            tracing::info!(execution=%id,"MCP 启动已保存方案");
            Ok(json!({"execution":id,"tasks":task_ids}))
        }
        Tool::RunPreview { environment, kind } => {
            let task = preview::enqueue(state, &environment, kind).await?;
            tracing::info!(execution=%task.id,"MCP 启动预览");
            Ok(json!({"execution":task.id,"status":task.status}))
        }
        Tool::Cancel { execution } => {
            let id = execution.to_string();
            if preview::dashboard(state)
                .await?
                .tasks
                .iter()
                .any(|t| t.id == id)
            {
                preview::cancel(state, &id).await?;
            } else {
                state.cancel_execution(execution).await?;
            }
            tracing::info!(%execution,"MCP 已请求取消");
            Ok(json!({"execution":execution,"cancelRequested":true}))
        }
        Tool::RepairMissingModules { workspace } => {
            let _edit = state.settings_edit.lock().await;
            let _idle = state.idle_queue().await?;
            let dir = commands::resolve(state, &workspace).await?;
            let settings = state.get_settings().await;
            let result = tokio::time::timeout(
                Duration::from_secs(180),
                preview::repair_missing(&dir, &settings.git_config),
            )
            .await;
            tracing::info!(workspace=%crate::services::export::repo_key(&workspace),ok=matches!(result,Ok(Ok(()))),"MCP 检查并补齐子模块");
            result.map_err(|_| AppError::conflict("子模块同步超时，已保留现场"))??;
            Ok(json!({"workspace":workspace,"verified":true}))
        }
        Tool::Command {
            workspace,
            program,
            args,
        } => commands::run(state, &workspace, &program, &args).await,
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires a migrated machine and local game.git + assets.git with no remotes"]
async fn live_migrated_formal() -> Result<(), AppError> {
    use crate::{git::run_git_in_repo, models::PackageTaskStatus};
    use std::{fs, path::PathBuf};
    let source = PathBuf::from(std::env::var("CBL_MIGRATED_ROOT").unwrap()).canonicalize()?;
    let base = PathBuf::from(std::env::var("CBL_ACCEPTANCE_ROOT").unwrap())
        .canonicalize()?
        .join("formal-check");
    let (group, scheme): (String, String) =
        serde_json::from_slice(&fs::read(base.join("selection.json"))?)?;
    let config: cocos_build_lan_contract::ToolSettings =
        serde_json::from_slice(&fs::read(source.join("config/tool-settings.json"))?)?;
    let src = source.join("data/cocos-build");
    let mut settings = crate::state::load_settings(&src.join("settings.json")).await?;
    let mut original = settings.clone();
    let selection = task_groups::select_scheme(&mut original, &group, &scheme)?;
    assert_eq!(selection.task_ids.len(), 1);
    let task_id = selection.task_ids[0].clone();
    let game = base.join("game.git");
    let assets = base.join("assets.git");
    for repo in [&game, &assets] {
        assert!(repo.join("HEAD").exists() && repo.canonicalize()? == *repo);
        assert!(run_git_in_repo(repo, ["remote"]).await?.stdout.is_empty());
    }
    settings.feishu_bots.clear();
    for project in &mut settings.projects {
        project.git_url = game.to_string_lossy().to_string()
    }
    for task in &mut settings.package_tasks {
        task.code_repo_url.clear();
        task.asset_repo_url = assets.to_string_lossy().to_string();
        if task.id == task_id {
            assert!(task.build_args_json.contains("${remote_package_path}"));
            assert!(task.post_build_actions.is_empty());
        }
    }
    let temp = tempfile::tempdir_in(&base)?;
    let state = AppState::load(temp.path().to_owned()).await;
    state
        .set_git_config(config.business.git_config().into())
        .await?;
    state.save_settings(settings).await?;
    std::os::unix::fs::symlink(src.join("preps"), state.preps_dir())?;
    let start = state.find_task_group(&group).await?;
    let info = invoke(
        &state,
        Tool::RunScheme {
            group: group.clone(),
            scheme,
        },
    )
    .await?;
    eprintln!("formal execution {}", info["execution"]);
    let mut previous = 0;
    while state.is_build_in_progress().await {
        let runtime = state.get_task_runtime(&task_id).await?;
        if previous != runtime.progress {
            previous = runtime.progress;
            eprintln!("progress {previous}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let result = state.get_task_runtime(&task_id).await?;
    if let Some(log) = result.last_log_path {
        fs::copy(log, base.join("acceptance.log"))?;
    }
    if result.status != PackageTaskStatus::Success {
        return Err(AppError::internal(
            crate::services::redact(&state, &result.last_error.unwrap_or_default()).await,
        ));
    }
    let end = state.find_task_group(&group).await?;
    assert_eq!(start.branch, end.branch);
    assert_eq!(start.params, end.params);
    let version = selection.params["version"].as_str().unwrap();
    let branch = crate::services::parameters::version_prefix(version);
    let tree = run_git_in_repo(&assets, ["ls-tree", "-r", "--name-only", branch]).await?;
    let files = String::from_utf8_lossy(&tree.stdout);
    assert!(files.lines().any(|name| name.ends_with("index.html")));
    eprintln!("formal delivered {} files", files.lines().count());
    Ok(())
}
