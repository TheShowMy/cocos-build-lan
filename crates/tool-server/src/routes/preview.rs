use crate::{error::AppError, services::preview as service, state::AppState};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{delete, get, post},
};
use cocos_build_lan_contract::preview::*;
use serde::Deserialize;
use serde_json::{Value, json};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/preview", get(dashboard).put(configure))
        .route("/api/preview/branches", get(branches).post(add_branch))
        .route("/api/preview/branches/{id}", delete(delete_branch))
        .route("/api/preview/channels", get(channels))
        .route("/api/preview/runs", post(enqueue))
        .route("/api/preview/runs/{id}/cancel", post(cancel))
        .route("/api/preview/runs/{id}/log", get(log))
        .route(
            "/api/preview/access/{project}/{line}/{env}/{action}",
            get(status).post(action),
        )
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Start {
    env_id: String,
    kind: Kind,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Discovery {
    project_id: String,
    #[serde(default)]
    branch: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    revision: u64,
}

async fn add_branch(
    State(s): State<AppState>,
    Json(q): Json<AddBranch>,
) -> Result<Json<Dashboard>, AppError> {
    let _guard = s.restart_guard("添加预览分支");
    service::add_branch(&s, q).await.map(Json)
}
async fn delete_branch(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<Revision>,
) -> Result<(), AppError> {
    // Finish the confirmed cleanup even if the browser disconnects.
    let active = s.operation().await?;
    tokio::spawn(async move {
        let _active = active;
        let _guard = s.restart_guard("删除预览分支");
        service::delete_branch(&s, &id, q.revision).await
    })
    .await
    .map_err(|_| AppError::internal("预览清理中断，请重试删除"))?
}

async fn dashboard(State(s): State<AppState>) -> Result<Json<Dashboard>, AppError> {
    service::dashboard(&s).await.map(Json)
}
async fn configure(
    State(s): State<AppState>,
    Json(c): Json<Catalog>,
) -> Result<Json<Dashboard>, AppError> {
    let _guard = s.restart_guard("保存预览配置");
    service::configure(&s, c).await.map(Json)
}
async fn branches(
    State(s): State<AppState>,
    Query(q): Query<Discovery>,
) -> Result<Json<Vec<String>>, AppError> {
    let _guard = s.restart_guard("读取项目分支");
    service::branches(&s, &q.project_id).await.map(Json)
}
async fn channels(
    State(s): State<AppState>,
    Query(q): Query<Discovery>,
) -> Result<Json<Vec<Channel>>, AppError> {
    let _guard = s.restart_guard("读取配置分支");
    service::channels(&s, &q.project_id, &q.branch)
        .await
        .map(Json)
}
async fn enqueue(
    State(s): State<AppState>,
    Json(q): Json<Start>,
) -> Result<Json<Execution>, AppError> {
    service::enqueue(&s, &q.env_id, q.kind).await.map(Json)
}
async fn cancel(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    service::cancel(&s, &id).await?;
    Ok(Json(json!({"id":id})))
}
async fn log(State(s): State<AppState>, Path(id): Path<String>) -> Result<String, AppError> {
    service::tail(&s, &id).await
}

type Scope = (String, String, String, String);
fn environment<'a>(doc: &'a Dashboard, scope: &str) -> Result<&'a Environment, AppError> {
    doc.catalog
        .environments
        .iter()
        .find(|e| doc.catalog.scope(e).as_deref() == Some(scope))
        .filter(|e| !doc.deleting.contains(&e.id))
        .ok_or_else(|| AppError::not_found("预览分支不存在"))
}
/// Compare the most recently observed revisions, never infer commit counts
/// from unequal Git IDs. Missing observations stay unknown.
fn sync_status(doc: &Dashboard, env: &Environment, scope: &str) -> Value {
    let Some(p) = doc.published.iter().find(|p| p.scope == scope) else {
        return Value::Null;
    };
    let runs = || {
        doc.tasks
            .iter()
            .filter(|t| t.env_id == env.id && t.scope == scope)
    };
    let upstream = runs().find(|t| t.branch == env.branch && !t.upstream.is_empty());
    let infra = runs().find(|t| t.branch == env.branch && !t.infra.is_empty());
    let config = runs().find(|t| {
        t.branch == env.branch
            && t.config_name == env.config_name
            && t.config_branch == env.config_branch
            && !t.config.is_empty()
    });
    let code_stale = if runs().any(|t| t.id == p.game && t.branch != env.branch)
        || upstream.is_some_and(|t| t.upstream != p.upstream)
        || infra.is_some_and(|t| t.infra != p.infra)
    {
        Some(true)
    } else if upstream.is_some() && infra.is_some() {
        Some(false)
    } else {
        None
    };
    let config_stale = if runs().any(|t| {
        t.id == p.execution
            && (t.config_name != env.config_name || t.config_branch != env.config_branch)
    }) {
        Some(true)
    } else {
        config.map(|t| t.config != p.config)
    };
    json!({"codeStale":code_stale,"configStale":config_stale})
}
async fn status(
    State(s): State<AppState>,
    Path((p, l, e, action)): Path<Scope>,
) -> Result<Json<Value>, AppError> {
    let doc = service::dashboard(&s).await?;
    let scope = format!("{p}/{l}/{e}");
    let env = environment(&doc, &scope)?;
    match action.as_str(){
        "tasks"=>Ok(Json(Value::Array(doc.tasks.iter().filter(|t|t.env_id==env.id).take(40)
            .map(|t|json!({"id":t.id,"createdAt":t.created_at,"kind":t.kind,"status":t.status,"phase":t.phase,"progress":t.progress})).collect()))),
        "status"=>Ok(Json(json!({"frozen":doc.catalog.parents(env).unwrap().1.frozen,
            "published":doc.published.iter().any(|r|r.scope == scope),
            "syncStatus":sync_status(&doc,env,&scope)}))),
        _=>Err(AppError::not_found("未知请求"))
    }
}
async fn action(
    State(s): State<AppState>,
    Path((p, l, e, action)): Path<Scope>,
) -> Result<Json<Value>, AppError> {
    let doc = service::dashboard(&s).await?;
    let env = environment(&doc, &format!("{p}/{l}/{e}"))?;
    let kind = match action.as_str() {
        "build" => Kind::Build,
        "pull" => Kind::ConfigPull,
        "update" => Kind::ConfigUpdate,
        _ => return Err(AppError::not_found("未知请求")),
    };
    let task = service::enqueue(&s, &env.id, kind).await?;
    Ok(Json(json!({"id":task.id})))
}
