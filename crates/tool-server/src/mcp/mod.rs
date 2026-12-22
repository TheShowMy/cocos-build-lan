//! The SSH forced command only bridges stdio to the running login user's socket.
//! No MCP method is registered with the LAN HTTP router.
mod commands;
mod tools;

use crate::{services::export::repo_key, state::AppState};
use cocos_build_lan_core::{ToolIdentity, ToolPaths};
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::PathBuf,
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
};

fn uid() -> u32 {
    // SAFETY: geteuid takes no pointers and never fails.
    unsafe { libc::geteuid() }
}

fn socket(paths: &ToolPaths) -> io::Result<PathBuf> {
    // macOS sockaddr_un cannot fit a typical Application Support + tool UUID path.
    let key = repo_key(&paths.root().canonicalize()?.to_string_lossy());
    let dir = PathBuf::from(format!("/private/tmp/cbl-{}-{key}", uid()));
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("MCP 目录权限不安全"));
    }
    Ok(dir.join("service.sock"))
}

pub async fn stdio() -> Result<(), Box<dyn std::error::Error>> {
    let identity: ToolIdentity = serde_json::from_str(include_str!("../../../../tool.json"))?;
    let path = socket(&ToolPaths::for_tool(identity.tool_id)?)?;
    let stream = UnixStream::connect(path).await?;
    if stream.peer_cred()?.uid() != uid() {
        return Err("MCP 服务账号不匹配".into());
    }
    let (mut reader, mut writer) = stream.into_split();
    let input = tokio::spawn(async move {
        tokio::io::copy(&mut tokio::io::stdin(), &mut writer).await?;
        writer.shutdown().await
    });
    let mut stdout = tokio::io::stdout();
    tokio::io::copy(&mut reader, &mut stdout).await?;
    stdout.flush().await?;
    input.abort();
    Ok(())
}

pub struct Socket {
    path: PathBuf,
    listener: tokio::task::JoinHandle<()>,
}
impl Drop for Socket {
    fn drop(&mut self) {
        self.listener.abort();
        let _ = fs::remove_file(&self.path);
    }
}

pub fn start(paths: &ToolPaths, state: AppState) -> io::Result<Socket> {
    if uid() == 0 {
        return Err(io::Error::other("禁止以 root 运行 MCP"));
    }
    let path = socket(paths)?;
    if let Ok(meta) = path.symlink_metadata() {
        if !meta.file_type().is_socket() || meta.uid() != uid() {
            return Err(io::Error::other("MCP 入口已被占用"));
        }
        // The instance lock for this data root is already held.
        fs::remove_file(&path)?;
    }
    let socket = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let link = paths.root().join("mcp-stdio");
    if link.exists() && !link.is_symlink() {
        return Err(io::Error::other("MCP 程序路径已被占用"));
    }
    let tmp = paths.root().join(format!("mcp-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::symlink(std::env::current_exe()?, &tmp)?;
    fs::rename(tmp, link)?;
    let listener = tokio::spawn(async move {
        let slots = Arc::new(Semaphore::new(8));
        while let Ok((stream, _)) = socket.accept().await {
            if stream.peer_cred().map(|c| c.uid()).ok() != Some(uid()) {
                continue;
            }
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let state = state.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let _ = serve(stream, &state).await;
            });
        }
    });
    Ok(Socket { path, listener })
}

const MAX_FRAME: u64 = 64 * 1024;
async fn serve(stream: UnixStream, state: &AppState) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut initialized = false;
    loop {
        line.clear();
        let n = (&mut reader)
            .take(MAX_FRAME + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if n == 0 {
            return Ok(());
        }
        if n as u64 > MAX_FRAME || !line.ends_with(b"\n") {
            return Err(io::Error::other("MCP 请求过长或缺少换行"));
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(req) => handle(state, req, &mut initialized).await,
            Err(_) => Some(error(Value::Null, -32700, "Parse error")),
        };
        if let Some(value) = reply {
            let mut b = serde_json::to_vec(&value)?;
            b.push(b'\n');
            writer.write_all(&b).await?;
        }
    }
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
async fn handle(state: &AppState, req: Value, initialized: &mut bool) -> Option<Value> {
    if req["jsonrpc"] != "2.0" || !req["method"].is_string() {
        return Some(error(Value::Null, -32600, "Invalid Request"));
    }
    // Notifications, including malformed tool calls with no ID, never do work.
    let id = req.get("id")?.clone();
    if !id.is_string() && !id.is_i64() && !id.is_u64() {
        return Some(error(Value::Null, -32600, "Invalid ID"));
    }
    let params = &req["params"];
    let result = match req["method"].as_str()? {
        "initialize" if !*initialized => {
            let Some(requested) = params["protocolVersion"].as_str() else {
                return Some(error(id, -32602, "Missing protocolVersion"));
            };
            let version = match requested {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => requested,
                _ => "2025-11-25",
            };
            *initialized = true;
            json!({"protocolVersion":version,"capabilities":{"tools":{}},
                "serverInfo":{"name":"cocos-build-lan","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        _ if !*initialized => return Some(error(id, -32600, "Initialize first")),
        "tools/list" => json!({"tools":tools::list()}),
        "tools/call" => {
            let mut params = params.clone();
            if let Some(obj) = params.as_object_mut() {
                obj.remove("_meta");
                obj.entry("arguments").or_insert(json!({}));
            }
            let Ok(tool) = serde_json::from_value::<tools::Tool>(params) else {
                return Some(error(id, -32602, "Unknown tool or invalid arguments"));
            };
            let result = tools::invoke(state, tool).await;
            let (failed, body) = match result {
                Ok(value) => (false, value.to_string()),
                Err(e) => (true, e.to_string()),
            };
            let text = crate::services::redact(state, &body).await;
            json!({"content":[{"type":"text","text":text}],"isError":failed})
        }
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn calls_require_initialization_ids_and_strict_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::load(dir.path().to_owned()).await;
        let mut ready = false;
        let mut req =
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"status"}});
        assert_eq!(
            handle(&state, req.clone(), &mut ready).await.unwrap()["error"]["code"],
            -32600
        );
        let init = json!({"jsonrpc":"2.0","id":"hi","method":"initialize","params":{"protocolVersion":"2025-06-18"}});
        assert_eq!(
            handle(&state, init, &mut ready).await.unwrap()["result"]["protocolVersion"],
            "2025-06-18"
        );
        assert_eq!(
            handle(&state, req.clone(), &mut ready).await.unwrap()["result"]["isError"],
            false
        );
        req["params"]["arguments"] = json!({"approved":true});
        assert_eq!(
            handle(&state, req.clone(), &mut ready).await.unwrap()["error"]["code"],
            -32602
        );
        req.as_object_mut().unwrap().remove("id");
        assert!(handle(&state, req, &mut ready).await.is_none());
    }
}
