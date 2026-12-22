use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use preview_store::{Release, Store, StoreConfig, valid_key, valid_scope};
use serde::Deserialize;
use serde_json::json;
use std::{net::SocketAddr, time::Duration};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Config {
    store: StoreConfig,
    public_origin: String,
    builder: Option<SocketAddr>,
}
#[derive(Clone)]
struct App {
    store: Store,
    client: reqwest::Client,
    origin: String,
    builder: Option<SocketAddr>,
}
type Scope = (String, String, String);
type Action = (String, String, String, String);
type Asset = (String, String, String, String, String);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("health") {
        reqwest::get("http://127.0.0.1:43148/healthz")
            .await?
            .error_for_status()?;
        return Ok(());
    }
    let config: Config = serde_json::from_slice(&std::fs::read("/run/gateway.json")?)?;
    let app = App {
        store: Store::new(config.store)?,
        origin: config.public_origin,
        builder: config.builder,
        client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(4))
            .build()?,
    };
    let router = Router::new()
        .route("/healthz", get(health))
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .route(
            "/_preview/{project}/{line}/{env}/{action}",
            get(proxy).merge(post(proxy)),
        )
        .route("/{project}/{line}/{env}/", get(landing))
        .route("/{project}/{line}/{env}/{area}/", get(index))
        .route("/{project}/{line}/{env}/{area}/{*file}", get(asset))
        .with_state(app);
    axum::serve(
        tokio::net::TcpListener::bind("0.0.0.0:43148").await?,
        router,
    )
    .await?;
    Ok(())
}

async fn health(State(app): State<App>) -> StatusCode {
    match app.store.read("_health/object", None).await {
        Ok(_) => StatusCode::OK,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn allowed(method: &Method, action: &str) -> bool {
    matches!(
        (method, action),
        (&Method::GET, "tasks" | "status") | (&Method::POST, "build" | "update" | "pull")
    )
}
fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        axum::Json(json!({"success":false,"error":{"message":message}})),
    )
        .into_response()
}

/// A fixed list of methods and path components, never a generic reverse proxy.
/// User-supplied headers, parameters, cookies, bodies and redirects stop here.
async fn proxy(
    State(app): State<App>,
    Path((project, line, env, action)): Path<Action>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let scope = format!("{project}/{line}/{env}");
    if !valid_scope(&scope) || !allowed(&method, &action) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if method == Method::POST
        && (headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(&app.origin)
            || headers.get(header::HOST).and_then(|v| v.to_str().ok())
                != app.origin.strip_prefix("http://"))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let offline_status = if method == Method::GET {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let offline = || error(offline_status, "构建机离线");
    let Some(addr) = app.builder else {
        return offline();
    };
    let url = format!("http://{addr}/api/preview/access/{scope}/{action}");
    let Ok(response) = app.client.request(method, url).send().await else {
        return offline();
    };
    if !response.status().is_success() {
        return error(response.status(), "环境不可用或已冻结");
    }
    let Ok(data) = response.json::<serde_json::Value>().await else {
        return offline();
    };
    axum::Json(json!({"success":true,"data":data})).into_response()
}
async fn landing(
    State(app): State<App>,
    Path((p, l, e)): Path<Scope>,
) -> Result<Response, StatusCode> {
    serve(&app, &format!("{p}/{l}/{e}"), "home", "", None).await
}
async fn index(
    State(app): State<App>,
    Path((p, l, e, a)): Path<Action>,
) -> Result<Response, StatusCode> {
    serve(&app, &format!("{p}/{l}/{e}"), &a, "", None).await
}
async fn asset(
    State(app): State<App>,
    Path((p, l, e, a, f)): Path<Asset>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    if !valid_key(&f) {
        return Err(StatusCode::NOT_FOUND);
    }
    let range = headers.get(header::RANGE).and_then(|r| r.to_str().ok());
    serve(&app, &format!("{p}/{l}/{e}"), &a, &f, range).await
}

fn page(scope: &str, area: &str, release: &Release) -> Html<String> {
    let template = if area == "view" {
        include_str!("../assets/preview-page.html")
    } else {
        include_str!("../assets/redirect-page.html")
    };
    Html(
        template
            .replace("{{ENV_NAME}}", scope.rsplit('/').next().unwrap_or_default())
            .replace("{{ENV_ID}}", scope)
            .replace("{{GAME_URL}}", &format!("/{scope}/entry/"))
            .replace("{{VIEW_URL}}", &format!("/{scope}/view/"))
            .replace("{{DESIGN_WIDTH}}", &release.width.to_string())
            .replace("{{DESIGN_HEIGHT}}", &release.height.to_string())
            .replace("{{API_BASE_URL}}", &format!("/_preview/{scope}"))
            .replace("{{VERSION}}", &release.version),
    )
}

async fn serve(
    app: &App,
    scope: &str,
    area: &str,
    file: &str,
    range: Option<&str>,
) -> Result<Response, StatusCode> {
    let missing = StatusCode::NOT_FOUND;
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    if !valid_scope(scope) {
        return Err(missing);
    }
    let file = match (area, file) {
        ("entry", "") => "index.html",
        ("db", "") => "db-manifest.json",
        ("entry" | "db", f) => f,
        ("view" | "home", "") => "",
        _ => return Err(missing),
    };
    let manifest = app.store.manifest(scope).await.map_err(|_| unavailable)?;
    let Some(release) = manifest.current() else {
        if file.is_empty() || (area == "entry" && file == "index.html") {
            return Ok((missing, [(header::CACHE_CONTROL, "no-store")],
                Html("<!doctype html><meta charset=utf-8><title>尚未发布</title><p>此预览地址尚未发布，请确认链接或联系构建机管理员完成首次构建。</p>")).into_response());
        }
        return Err(missing);
    };
    if file.is_empty() {
        return Ok((
            [(header::CACHE_CONTROL, "no-store")],
            page(scope, area, release),
        )
            .into_response());
    }
    let key = manifest.object(scope, area, file).map_err(|_| missing)?;
    let is_index = area == "entry" && file == "index.html";
    let upstream = app
        .store
        .read(&key, if is_index { None } else { range })
        .await
        .map_err(|err| match err {
            preview_store::Error::Status(StatusCode::RANGE_NOT_SATISFIABLE) => {
                StatusCode::RANGE_NOT_SATISFIABLE
            }
            _ => unavailable,
        })?
        .ok_or(missing)?;
    let mime = mime_guess::from_path(file).first_or_octet_stream();
    let mut response = Response::builder()
        .status(upstream.status())
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    let body = if is_index {
        let mut html = upstream.text().await.map_err(|_| unavailable)?;
        let index = html.rfind("</body>").unwrap_or(html.len());
        html.insert_str(
            index,
            concat!(
                "<script>\n",
                include_str!("../assets/game-bridge.js"),
                "\n</script>"
            ),
        );
        Body::from(html)
    } else {
        for name in [
            header::CONTENT_LENGTH,
            header::CONTENT_RANGE,
            header::ACCEPT_RANGES,
            header::ETAG,
        ] {
            if let Some(v) = upstream.headers().get(&name) {
                response = response.header(name, v);
            }
        }
        Body::from_stream(upstream.bytes_stream())
    };
    response.body(body).map_err(|_| unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn builder_proxy_enforces_origin_and_never_forwards_client_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Router::new().route(
            "/api/preview/access/red/1/dev/pull",
            post(|headers: HeaderMap, body: String| async move {
                assert!(!headers.contains_key(header::AUTHORIZATION));
                assert!(!headers.contains_key(header::COOKIE));
                assert!(body.is_empty());
                axum::Json(json!({"id":"job"}))
            }),
        );
        let service = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let app = App {
            store: Store::new(StoreConfig {
                endpoint: "http://127.0.0.1:1".into(),
                bucket: "test".into(),
                access_key: "unused".into(),
                secret_key: "unused".into(),
            })
            .unwrap(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            origin: "http://localhost:43148".into(),
            builder: Some(addr),
        };
        let req = |action: &str| Path(("red".into(), "1".into(), "dev".into(), action.to_owned()));
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "localhost:43148".parse().unwrap());
        headers.insert(header::COOKIE, "ignored".parse().unwrap());
        headers.insert(header::AUTHORIZATION, "ignored".parse().unwrap());
        headers.insert(header::ORIGIN, "http://other".parse().unwrap());
        let post = |app: &App, action: &str, headers: &HeaderMap| {
            proxy(
                State(app.clone()),
                req(action),
                Method::POST,
                headers.clone(),
            )
        };
        assert_eq!(post(&app, "pull", &headers).await.status(), 403);
        headers.insert(header::ORIGIN, "http://localhost:43148".parse().unwrap());
        assert_eq!(post(&app, "pull", &headers).await.status(), 200);
        assert_eq!(post(&app, "settings", &headers).await.status(), 404);
        assert_eq!(post(&app, "mcp", &headers).await.status(), 404);
        service.abort();
        let offline = App {
            builder: None,
            ..app
        };
        assert_eq!(post(&offline, "pull", &headers).await.status(), 503);
        let reply = proxy(State(offline), req("status"), Method::GET, headers).await;
        let data = axum::body::to_bytes(reply.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&data).unwrap()["error"]["message"],
            "构建机离线"
        );
    }

    #[test]
    fn only_preview_actions_are_exposed() {
        for action in [
            "settings",
            "mcp",
            "command",
            "../build",
            "build?cmd=1",
            "stop",
            "cancel",
        ] {
            assert!(!allowed(&Method::POST, action));
            assert!(!allowed(&Method::GET, action));
        }
        assert!(!allowed(&Method::GET, "build"));
        assert!(!allowed(&Method::POST, "status"));
        assert!(allowed(&Method::POST, "update"));
    }
}
