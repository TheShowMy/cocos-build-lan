use crate::process::Command;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use tokio::{
    fs::File,
    io::AsyncReadExt,
    sync::{mpsc, watch},
    task::JoinHandle,
    time::sleep,
};
use tracing::info;

use crate::{
    error::AppError,
    models::Engine,
    state::{AppState, RuntimeFlushMode},
};

use super::logging::write_log_line;

/// 提高 Cocos Creator（Electron/Node）构建进程的 V8 堆上限，
/// 避免大图集打包时因默认堆上限触发"内存不足"而失败。
const COCOS_BUILD_MAX_OLD_SPACE_MB: u32 = 8192;
/// 看门狗检查节奏。
const COCOS_BUILD_WATCHDOG_TICK: Duration = Duration::from_secs(30);
/// 超过该时长无新输出先写告警日志。
const COCOS_BUILD_STALL_WARN_AFTER: Duration = Duration::from_secs(10 * 60);
/// 超过该时长无新输出判定卡死并终止（保留原样拼写以匹配 Cocos 输出）。
const COCOS_BUILD_STALL_KILL_AFTER: Duration = Duration::from_secs(20 * 60);
/// 输出中出现这些关键词即认为构建进程已崩溃，立即终止。
const COCOS_BUILD_CRASH_KEYWORDS: [&str; 6] = [
    "构建进程奔溃",
    "Builder Process Creashed",
    "Creashed when build platform",
    "render-process-gone",
    "heap out of memory",
    "FATAL ERROR",
];
/// 失败原因中携带的崩溃前输出行数。
const CRASH_CONTEXT_LINES: usize = 40;
/// 检测到崩溃关键词后继续读取输出的宽限期，用于捕获 V8 堆溢出的 FATAL ERROR 堆栈。
const CRASH_GRACE: Duration = Duration::from_secs(5);
/// 默认附加的 Chromium/Electron 参数：渲染进程崩溃（隐藏窗口，如自动图集）的常见修复项。
#[cfg(not(target_os = "macos"))]
const DEFAULT_COCOS_EXTRA_FLAGS: [&str; 2] = ["--no-sandbox", "--disable-gpu"];

#[cfg(target_os = "macos")]
const DEFAULT_COCOS_EXTRA_FLAGS: [&str; 0] = [];

#[derive(Clone, Copy)]
pub enum BuildTarget<'a> {
    Formal(&'a str),
    Preview(&'a str),
}
impl<'a> BuildTarget<'a> {
    fn id(self) -> &'a str {
        match self {
            Self::Formal(id) | Self::Preview(id) => id,
        }
    }
    async fn progress(self, state: &AppState, progress: u8, label: &str) -> Result<(), AppError> {
        match self {
            Self::Formal(id) => {
                state
                    .update_task_runtime(id, RuntimeFlushMode::Deferred, |task| {
                        task.progress = task.progress.max(progress);
                        task.step_label = label.to_owned();
                    })
                    .await?;
            }
            Self::Preview(id) => {
                crate::services::preview::progress(state, id, progress, label).await?
            }
        }
        Ok(())
    }
    async fn log(self, state: &AppState) -> Result<Option<PathBuf>, AppError> {
        match self {
            Self::Formal(id) => Ok(state
                .get_task_runtime(id)
                .await?
                .last_log_path
                .map(PathBuf::from)),
            Self::Preview(id) => crate::services::preview::log_path(state, id).map(Some),
        }
    }
}

// In Creator 3.8.8 on fast Macs the asset worker can snapshot the plugin
// list before engine-extends registers the importers (cocos-engine #19250).
// Restrict the startup barrier to this version and this app's renderer.
#[cfg(target_os = "macos")]
fn creator_renderer(executable: &Path) -> Option<PathBuf> {
    let binary = executable.canonicalize().ok()?;
    let contents = binary.parent()?.parent()?;
    let package =
        std::fs::read(contents.join("Resources/resources/3d/engine/package.json")).ok()?;
    let package: serde_json::Value = serde_json::from_slice(&package).ok()?;
    if package["version"] != "3.8.8" {
        return None;
    }
    contents
        .join("Frameworks/CocosCreator Helper (Renderer).app/Contents/MacOS/CocosCreator Helper (Renderer)")
        .canonicalize()
        .ok()
}

pub async fn execute_cocos_build(
    state: &AppState,
    target: BuildTarget<'_>,
    task_name: &str,
    engine: &Engine,
    project_path: &Path,
    config_path: &Path,
    log_file: &mut File,
) -> Result<(), AppError> {
    execute_cocos_build_with_watchdog(
        state,
        target,
        task_name,
        engine,
        project_path,
        config_path,
        log_file,
        COCOS_BUILD_STALL_KILL_AFTER,
        COCOS_BUILD_WATCHDOG_TICK,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_cocos_build_with_watchdog(
    state: &AppState,
    target: BuildTarget<'_>,
    task_name: &str,
    engine: &Engine,
    project_path: &Path,
    config_path: &Path,
    log_file: &mut File,
    stall_kill_after: Duration,
    watchdog_tick: Duration,
) -> Result<(), AppError> {
    let task_id = target.id();
    let executable = resolve_creator_executable(&engine.path)?;
    write_log_line(
        log_file,
        &format!(
            "开始调用 Cocos Creator: {} --project {} --build configPath={}",
            executable.display(),
            project_path.display(),
            config_path.display()
        ),
    )
    .await?;
    write_log_line(
        log_file,
        &format!(
            "本机内存状态：{}；Cocos Creator 架构：{}；构建进程 V8 堆上限已设为 {}MB",
            memory_status_text(),
            executable_arch_text(&executable),
            COCOS_BUILD_MAX_OLD_SPACE_MB
        ),
    )
    .await?;
    info!(
        task_id,
        executable = %executable.display(),
        project_path = %project_path.display(),
        config_path = %config_path.display(),
        "开始执行 Cocos Creator 构建"
    );
    target.progress(state, 40, "Cocos Creator 构建中").await?;
    let log_path = target.log(state).await?;

    let memory_flags = format!("--max-old-space-size={COCOS_BUILD_MAX_OLD_SPACE_MB}");
    let extra_flags = cocos_extra_flags();
    let mut command = Command::new(&executable);
    command
        .arg(&memory_flags)
        .arg(format!("--js-flags={memory_flags}"))
        .args(&extra_flags)
        .arg("--project")
        .arg(project_path)
        .arg("--build")
        .arg(format!("configPath={}", config_path.display()))
        .env("NODE_OPTIONS", &memory_flags)
        .current_dir(project_path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    write_log_line(
        log_file,
        &format!(
            "额外 Chromium 参数：{}（可用环境变量 COCOS_BUILD_EXTRA_FLAGS 覆盖）",
            extra_flags.join(" ")
        ),
    )
    .await?;

    #[cfg(target_os = "macos")]
    let mut renderer = creator_renderer(&executable);
    #[cfg(target_os = "macos")]
    let mut paused = Vec::new();
    let mut child = command
        .spawn()
        .map_err(|error| AppError::internal(format!("启动 Cocos Creator 失败: {error}")))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::internal("无法读取构建标准输出"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AppError::internal("无法读取构建标准错误"))?;

    let redactor = std::sync::Arc::new(crate::services::Redactor::for_app(state).await);
    let (tx, mut rx) = mpsc::channel::<String>(512);
    let mut lines = Vec::with_capacity(128);
    let mut written = log_file.metadata().await?.len();
    let mut status = None;
    let stdout_handle = tokio::spawn(read_stream(stdout, tx.clone(), redactor.clone()));
    let stderr_handle = tokio::spawn(read_stream(stderr, tx.clone(), redactor));
    drop(tx);

    let mut max_progress = 40u8;
    let mut cancellation = state.cancellation_receiver().await;
    let mut last_output = Instant::now();
    let mut stall_warned = false;
    let mut abort_reason: Option<String> = None;
    let mut no_scenes = false;
    let mut no_scripts = false;
    let mut recent = VecDeque::new();
    loop {
        tokio::select! {
            _ = wait_for_cancellation(&mut cancellation) => {
                terminate_build_child(&mut child, stdout_handle, stderr_handle).await;
                write_log_line(log_file, "已终止 Cocos Creator 子进程").await?;
                return Err(AppError::canceled(format!("任务 {task_name} 已取消")));
            }
            result=child.wait(), if status.is_none()=>{
                status=Some(result?);
                // The parent has exited. Helpers must no longer keep our pipes open.
                child.terminate();
            }
            count = rx.recv_many(&mut lines,128) => {
                if count==0 {break}
                last_output=Instant::now();
                stall_warned=false;
                let block=lines.join("\n");
                append_chunk(log_file,log_path.as_deref(),&mut written,&block).await?;
                for line in lines.drain(..) {
                    #[cfg(target_os = "macos")]
                    if let Some(path) = &renderer {
                        if line.starts_with("[Package] asset-db@") || line.starts_with("[Package] scene@") {
                            paused.extend(child.pause_helpers(path, Duration::from_secs(3)));
                        } else if line.starts_with("[Package] engine-extends@") {
                            paused.clear();
                            renderer = None;
                        }
                    }
                    // Creator can return 0 after failing to load a custom engine,
                    // or 36 with no game data when its importers did not start.
                    no_scenes |= line.trim_end().ends_with("Number of all scenes: 0");
                    no_scripts |= line.trim_end().ends_with("Number of all scripts: 0");
                    let failure = if line.contains("Compile engine failed, Do you want to restart with the built-in engine?") {
                        Some("自定义引擎编译失败，请核对依赖和引擎版本")
                    } else if (no_scenes && no_scripts)
                        || line.contains("[Assets] Init asset worker failed!")
                        || line.contains("[Assets] preload engine failed!")
                    {
                        Some("Creator 资源导入异常，请检查自定义引擎和场景的 .meta 文件")
                    } else {
                        None
                    };
                    if let Some(message) = failure {
                        terminate_build_child(&mut child, stdout_handle, stderr_handle).await;
                        write_log_line(log_file, message).await?;
                        return Err(AppError::internal(message));
                    }
                    if let Some(keyword)=COCOS_BUILD_CRASH_KEYWORDS.iter().find(|keyword|line.contains(**keyword)){
                        abort_reason=Some(format!("检测到 Cocos 构建进程崩溃信息（{keyword}），构建终止。当前内存状态：{}",memory_status_text()));
                    }
                    if let Some(progress)=extract_cocos_progress(&line) {
                        let mapped=40+((progress/100.0)*55.0).round() as u8;
                        if mapped>max_progress{
                            max_progress=mapped.min(95);
                            target.progress(state,max_progress,&format!("Cocos Creator 构建中（{}%）",progress.round())).await?;
                        }
                    }
                    push_context_line(&mut recent,line);
                }
                if abort_reason.is_some(){
                    drain_crash_grace(log_file,&mut rx,&mut recent).await?;
                    break
                }
            }
            _ = sleep(watchdog_tick) => {
                let idle = last_output.elapsed();
                if idle >= stall_kill_after {
                    abort_reason = Some(format!(
                        "Cocos 构建超过 {} 秒无新输出，判定进程卡死，已强制终止。可能原因：图集构建内存不足弹出对话框等待确认、构建进程崩溃。本机内存状态：{}",
                        stall_kill_after.as_secs(),
                        memory_status_text()
                    ));
                    break;
                } else if idle >= COCOS_BUILD_STALL_WARN_AFTER && !stall_warned {
                    stall_warned = true;
                    write_log_line(
                        log_file,
                        &format!(
                            "Cocos 构建已超过 {} 秒无新输出，可能卡死或崩溃，将再等待 {} 秒后终止",
                            idle.as_secs(),
                            (stall_kill_after - idle).as_secs()
                        ),
                    )
                    .await?;
                }
            }
        }
    }

    if let Some(reason) = abort_reason {
        let message = abort_message(&reason, &recent);
        write_log_line(log_file, &message).await?;
        terminate_build_child(&mut child, stdout_handle, stderr_handle).await;
        return Err(AppError::internal(message));
    }

    let status = match status {
        Some(exit) => exit,
        None => tokio::select! {
            result=child.wait()=>result?,
            _=wait_for_cancellation(&mut cancellation)=>return Err(AppError::canceled("已取消构建")),
            _=sleep(stall_kill_after)=>return Err(AppError::internal("Cocos 输出关闭后仍未退出")),
        },
    };
    let _ = stdout_handle.await;
    let _ = stderr_handle.await;

    let exit_code = status.code().unwrap_or(-1);
    if !status.success()
        && exit_code != 36
        && (exit_code != 32 || matches!(target, BuildTarget::Preview(_)))
    {
        return Err(AppError::internal(format!(
            "任务 {task_name} 构建失败，退出码: {exit_code}。本机内存状态：{}",
            memory_status_text()
        )));
    }

    if exit_code == 36 {
        write_log_line(log_file, "Cocos Creator 返回退出码 36，按配置忽略并继续").await?;
    }
    if exit_code == 32 {
        write_log_line(log_file, "Cocos Creator 返回退出码 32，按配置忽略并继续").await?;
    }

    target.progress(state, 95, "Cocos Creator 构建完成").await?;
    info!(task_id, exit_code, "Cocos Creator 构建结束");

    Ok(())
}

/// 终止构建子进程：Windows 下连进程树一起杀（防止孙进程持有输出管道导致排空卡死），
/// macOS 终止受管进程组。所有等待都带超时，保证取消和失败路径能尽快返回。
async fn terminate_build_child(
    child: &mut crate::process::Child,
    stdout_handle: JoinHandle<()>,
    stderr_handle: JoinHandle<()>,
) {
    child.terminate();
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), stdout_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), stderr_handle).await;
}

fn parse_extra_flags(value: Option<&str>) -> Vec<String> {
    match value {
        Some(value) if !value.trim().is_empty() => {
            value.split_whitespace().map(ToOwned::to_owned).collect()
        }
        _ => DEFAULT_COCOS_EXTRA_FLAGS
            .iter()
            .map(|flag| flag.to_string())
            .collect(),
    }
}

fn cocos_extra_flags() -> Vec<String> {
    parse_extra_flags(std::env::var("COCOS_BUILD_EXTRA_FLAGS").ok().as_deref())
}

fn memory_status_text() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        unsafe {
            let mut status = MEMORYSTATUSEX {
                dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                dwMemoryLoad: 0,
                ullTotalPhys: 0,
                ullAvailPhys: 0,
                ullTotalPageFile: 0,
                ullAvailPageFile: 0,
                ullTotalVirtual: 0,
                ullAvailVirtual: 0,
                ullAvailExtendedVirtual: 0,
            };
            if GlobalMemoryStatusEx(&mut status) != 0 {
                let gib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                format!(
                    "{:.1} GB 可用 / {:.1} GB 总计",
                    gib(status.ullAvailPhys),
                    gib(status.ullTotalPhys)
                )
            } else {
                "查询失败".to_owned()
            }
        }
    }
    #[cfg(not(windows))]
    {
        "未知（非 Windows 平台）".to_owned()
    }
}

async fn wait_for_cancellation(receiver: &mut Option<watch::Receiver<bool>>) {
    match receiver.as_mut() {
        Some(receiver) => {
            if *receiver.borrow() {
                return;
            }
            let _ = receiver.changed().await;
        }
        None => std::future::pending::<()>().await,
    }
}

const ROTATE_BYTES: u64 = 8 * 1024 * 1024;

async fn append_chunk(
    file: &mut File,
    path: Option<&Path>,
    bytes: &mut u64,
    block: &str,
) -> Result<(), AppError> {
    if *bytes >= ROTATE_BYTES
        && let Some(path) = path
    {
        let previous = path.with_extension("log.1");
        if previous.exists() {
            tokio::fs::rename(&previous, path.with_extension("log.2")).await?;
        }
        tokio::fs::rename(path, &previous).await?;
        *file = File::create(path).await?;
        *bytes = 0;
    }
    write_log_line(file, block).await?;
    *bytes += block.len() as u64 + 1;
    Ok(())
}

async fn read_stream(
    mut stream: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    tx: mpsc::Sender<String>,
    redactor: std::sync::Arc<crate::services::Redactor>,
) {
    let mut buf = [0u8; 16384];
    let mut line = Vec::new();
    while let Ok(n) = stream.read(&mut buf).await {
        if n == 0 {
            break;
        }
        for part in buf[..n].split_inclusive(|b| *b == b'\n') {
            line.extend_from_slice(part);
            if line.ends_with(b"\n") || line.len() >= 65536 {
                if tx
                    .send(
                        redactor
                            .clean(String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n'])),
                    )
                    .await
                    .is_err()
                {
                    return;
                }
                line.clear();
            }
        }
    }
    if !line.is_empty() {
        let _ = tx
            .send(redactor.clean(&String::from_utf8_lossy(&line)))
            .await;
    }
}

fn push_context_line(recent: &mut VecDeque<String>, line: String) {
    if recent.len() >= CRASH_CONTEXT_LINES {
        recent.pop_front();
    }
    recent.push_back(line);
}

fn abort_message(reason: &str, recent: &VecDeque<String>) -> String {
    let mut message = reason.to_owned();
    if !recent.is_empty() {
        message.push_str("\n── 崩溃前最近输出 ──");
        for line in recent {
            message.push('\n');
            message.push_str(line);
        }
    }
    message
}

/// 检测到崩溃关键词后继续读取一段宽限期，捕获 V8 堆溢出的 FATAL ERROR 堆栈等后续输出。
async fn drain_crash_grace(
    log_file: &mut File,
    rx: &mut mpsc::Receiver<String>,
    recent: &mut VecDeque<String>,
) -> Result<(), AppError> {
    write_log_line(
        log_file,
        &format!(
            "检测到崩溃信息，继续捕获 {} 秒输出以定位真实原因…",
            CRASH_GRACE.as_secs()
        ),
    )
    .await?;
    let deadline = Instant::now() + CRASH_GRACE;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(line)) => {
                write_log_line(log_file, &line).await?;
                push_context_line(recent, line);
            }
            Ok(None) | Err(_) => break,
        }
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn pe_machine(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return None;
    }
    let e_lfanew = u32::from_le_bytes(bytes[0x3c..0x40].try_into().ok()?) as usize;
    if bytes.len() < e_lfanew + 24 || &bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        return None;
    }
    Some(u16::from_le_bytes(
        bytes[e_lfanew + 4..e_lfanew + 6].try_into().ok()?,
    ))
}

fn executable_arch_text(path: &Path) -> String {
    #[cfg(windows)]
    {
        let Ok(bytes) = std::fs::read(path) else {
            return "未知".to_owned();
        };
        match pe_machine(&bytes) {
            Some(0x8664) => "x64".to_owned(),
            Some(0x014c) => "x86（32 位进程约 2GB 地址空间上限）".to_owned(),
            Some(0xaa64) => "ARM64".to_owned(),
            Some(other) => format!("0x{other:04x}").to_owned(),
            None => "未知（非 PE 文件）".to_owned(),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        "未知（非 Windows 平台）".to_owned()
    }
}

pub(crate) fn resolve_creator_executable(engine_path: &str) -> Result<PathBuf, AppError> {
    let path = PathBuf::from(engine_path);
    let executable =
        if cfg!(target_os = "macos") && path.extension().is_some_and(|ext| ext == "app") {
            path.join("Contents").join("MacOS").join("CocosCreator")
        } else if cfg!(target_os = "windows") && path.is_dir() {
            path.join("CocosCreator.exe")
        } else {
            path
        };

    if !executable.exists() {
        return Err(AppError::validation(format!(
            "未找到 Cocos Creator 可执行文件: {}",
            executable.display()
        )));
    }

    Ok(executable)
}

fn extract_cocos_progress(line: &str) -> Option<f32> {
    if let Some(value) = parse_percent_after(line, "progress:") {
        return Some(value);
    }
    if let Some(value) = parse_percent_after(line, "building...") {
        return Some(value);
    }
    None
}

fn parse_percent_after(line: &str, needle: &str) -> Option<f32> {
    let rest = line.split_once(needle)?.1.trim();
    let number = rest.split('%').next()?.trim().parse::<f32>().ok()?;
    Some(number.clamp(0.0, 100.0))
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[cfg(windows)]
    use crate::models::{AppSettings, PackageTask};

    use super::*;

    #[cfg(windows)]
    fn temp_test_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time should move forward")
            .as_nanos();
        std::env::temp_dir().join(format!("cocos_build_watchdog_{name}_{unique}"))
    }

    #[test]
    fn memory_status_text_should_render_gib_format() {
        let text = memory_status_text();
        #[cfg(windows)]
        assert!(text.contains("GB 可用"), "unexpected: {text}");
        #[cfg(not(windows))]
        assert!(text.contains("未知"), "unexpected: {text}");
    }

    #[test]
    fn crash_keyword_list_should_include_heap_oom_markers() {
        assert!(COCOS_BUILD_CRASH_KEYWORDS.contains(&"FATAL ERROR"));
        assert!(COCOS_BUILD_CRASH_KEYWORDS.contains(&"heap out of memory"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn creator_asset_failure_takes_precedence_over_success_exit() -> Result<(), AppError> {
        use crate::models::{AppSettings, PackageTask};
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let state = AppState::load(dir.join("state")).await;
        state
            .save_settings(AppSettings {
                package_tasks: vec![PackageTask {
                    id: "probe".into(),
                    name: "引擎测试".into(),
                    build_args_json: "{}".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .await?;
        let exe = dir.join("creator");
        let engine = Engine {
            name: "fixture".into(),
            path: exe.to_string_lossy().into_owned(),
        };
        for (output, code, expected) in [
            (
                "Number of all scenes: 1\nNumber of all scripts: 0",
                36,
                None,
            ),
            (
                "Error: Compile engine failed, Do you want to restart with the built-in engine?",
                0,
                Some("引擎编译"),
            ),
            (
                "Error: [Assets] Init asset worker failed!",
                0,
                Some("资源导入"),
            ),
            (
                "debug: Number of all scenes: 0\ndebug: Number of all scripts: 0",
                36,
                Some("资源导入"),
            ),
        ] {
            std::fs::write(&exe, format!("#!/bin/sh\necho '{output}'\nexit {code}\n"))?;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))?;
            let mut log = File::create(dir.join("test.log")).await?;
            let result = execute_cocos_build(
                &state,
                BuildTarget::Formal("probe"),
                "引擎测试",
                &engine,
                dir,
                &dir.join("config.json"),
                &mut log,
            )
            .await;
            match expected {
                Some(text) => assert!(result.unwrap_err().message().contains(text)),
                None => result?,
            }
        }
        Ok(())
    }

    #[test]
    fn context_buffer_should_keep_most_recent_lines() {
        let mut recent = VecDeque::new();
        for index in 0..(CRASH_CONTEXT_LINES + 10) {
            push_context_line(&mut recent, format!("line {index}"));
        }
        assert_eq!(recent.len(), CRASH_CONTEXT_LINES);
        assert_eq!(recent.front().map(String::as_str), Some("line 10"));
        assert_eq!(recent.back().map(String::as_str), Some("line 49"));
    }

    #[test]
    fn abort_message_should_include_recent_output_when_present() {
        let mut recent = VecDeque::new();
        push_context_line(&mut recent, "first".to_owned());
        push_context_line(&mut recent, "second".to_owned());

        let message = abort_message("构建终止", &recent);

        assert!(message.contains("构建终止"));
        assert!(message.contains("崩溃前最近输出"));
        assert!(message.contains("first"));
        assert!(message.contains("second"));

        let without_context = abort_message("构建终止", &VecDeque::new());
        assert!(!without_context.contains("崩溃前最近输出"));
    }

    #[test]
    fn extra_flags_should_default_and_allow_env_override() {
        for value in [None, Some(""), Some("   ")] {
            assert_eq!(parse_extra_flags(value), DEFAULT_COCOS_EXTRA_FLAGS);
        }
        assert_eq!(
            parse_extra_flags(Some("--no-sandbox --disable-gpu-compositing")),
            vec![
                "--no-sandbox".to_owned(),
                "--disable-gpu-compositing".to_owned()
            ]
        );
        assert_eq!(
            parse_extra_flags(Some("--js-flags=--max-old-space-size=16384")),
            vec!["--js-flags=--max-old-space-size=16384".to_owned()]
        );
    }

    #[test]
    fn pe_machine_should_parse_x64_and_x86_headers() {
        fn fake_pe(machine: u16) -> Vec<u8> {
            let mut bytes = vec![0u8; 0x100];
            bytes[0..2].copy_from_slice(b"MZ");
            let e_lfanew: u32 = 0x40;
            bytes[0x3c..0x40].copy_from_slice(&e_lfanew.to_le_bytes());
            bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
            bytes[0x44..0x46].copy_from_slice(&machine.to_le_bytes());
            bytes
        }
        assert_eq!(pe_machine(&fake_pe(0x8664)), Some(0x8664));
        assert_eq!(pe_machine(&fake_pe(0x014c)), Some(0x014c));
        assert_eq!(pe_machine(&fake_pe(0x014c)[..0x3c]), None);
        assert_eq!(pe_machine(b"not a pe file"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn log_flood_rotates_and_drains_final_error_after_process_exit() -> Result<(), AppError> {
        let dir = tempfile::tempdir()?;
        let state = AppState::load(dir.path().to_owned()).await;
        let path = dir.path().join("build.log");
        let mut file = File::create(&path).await?;
        let mut bytes = 0;
        let mut count = 0;
        let mut child = Command::new("/usr/bin/awk")
            .arg(r#"BEGIN{ for(i=1;i<=70000;i++) printf "%04d %0400d\n", i, i; print "last-error" }"#)
            .stdout(std::process::Stdio::piped()).spawn()?;
        let (tx, mut rx) = mpsc::channel(512);
        let redactor = std::sync::Arc::new(crate::services::Redactor::for_app(&state).await);
        let reader = tokio::spawn(read_stream(child.stdout.take().unwrap(), tx, redactor));
        let mut lines = Vec::with_capacity(128);
        tokio::time::timeout(Duration::from_secs(40), async {
            while rx.recv_many(&mut lines, 128).await != 0 {
                append_chunk(&mut file, Some(&path), &mut bytes, &lines.join("\n"))
                    .await
                    .unwrap();
                count += lines.len();
                lines.clear();
            }
            assert!(child.wait().await.unwrap().success());
            reader.await.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(count, 70_001);
        assert!(std::fs::read_to_string(&path)?.ends_with("last-error\n"));
        assert!(path.with_extension("log.1").metadata()?.len() >= ROTATE_BYTES);
        assert!(path.with_extension("log.2").metadata()?.len() >= ROTATE_BYTES);
        assert!(!path.with_extension("log.3").exists());
        Ok(())
    }

    #[cfg(windows)]
    mod windows_process {
        use super::*;

        fn write_fake_engine(dir: &Path, body: &str) -> PathBuf {
            std::fs::create_dir_all(dir).expect("create engine dir");
            let path = dir.join("fake-creator.cmd");
            std::fs::write(&path, format!("@echo off\r\n{body}")).expect("write fake engine");
            path
        }

        async fn run_fake(
            engine_script: &str,
            stall_kill_after: Duration,
            tick: Duration,
        ) -> Result<(), AppError> {
            let dir = temp_test_dir("fake");
            std::fs::create_dir_all(&dir).expect("create temp dir");
            let engine_path = write_fake_engine(&dir, engine_script);
            let project_path = dir.join("project");
            let config_path = dir.join("config.json");
            std::fs::create_dir_all(&project_path).expect("create project dir");
            std::fs::write(&config_path, "{}").expect("write config");

            let state = AppState::load(dir.join("data")).await;
            state
                .save_settings(AppSettings {
                    package_tasks: vec![PackageTask {
                        id: "task_test".to_owned(),
                        name: "测试任务".to_owned(),
                        build_args_json: "{}".to_owned(),
                        ..PackageTask::default()
                    }],
                    ..AppSettings::default()
                })
                .await
                .expect("save settings");

            let mut log_file = File::create(dir.join("task.log"))
                .await
                .expect("create log file");
            let result = execute_cocos_build_with_watchdog(
                &state,
                BuildTarget::Formal("task_test"),
                "测试任务",
                &Engine {
                    name: "fake".to_owned(),
                    path: engine_path.to_string_lossy().to_string(),
                },
                &project_path,
                &config_path,
                &mut log_file,
                stall_kill_after,
                tick,
            )
            .await;
            let _ = tokio::fs::remove_dir_all(&dir).await;
            result
        }

        #[tokio::test]
        async fn silent_build_is_terminated_by_stall_watchdog() {
            let started = std::time::Instant::now();
            let error = run_fake(
                "ping -n 300 127.0.0.1 >nul",
                Duration::from_secs(2),
                Duration::from_millis(300),
            )
            .await
            .expect_err("stall watchdog should fail the build");
            assert!(
                error.to_string().contains("无新输出"),
                "unexpected: {error}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "watchdog took too long: {:?}",
                started.elapsed()
            );
        }

        #[tokio::test]
        async fn crash_keyword_output_aborts_build_immediately() {
            let started = std::time::Instant::now();
            let error = run_fake(
                "echo FATAL ERROR: Reached heap limit\nping -n 300 127.0.0.1 >nul",
                Duration::from_secs(60),
                Duration::from_secs(1),
            )
            .await
            .expect_err("crash keyword should abort the build");
            let message = error.to_string();
            assert!(message.contains("FATAL ERROR"), "unexpected: {message}");
            assert!(
                message.contains("崩溃前最近输出"),
                "crash context should be included: {message}"
            );
            assert!(
                message.contains("FATAL ERROR: Reached heap limit"),
                "crash line should appear in context: {message}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "crash abort took too long: {:?}",
                started.elapsed()
            );
        }

        #[tokio::test]
        async fn stall_abort_includes_recent_output_context() {
            let started = std::time::Instant::now();
            let error = run_fake(
                "echo atlas build start\nping -n 300 127.0.0.1 >nul",
                Duration::from_secs(2),
                Duration::from_millis(300),
            )
            .await
            .expect_err("stall watchdog should fail the build");
            let message = error.to_string();
            assert!(message.contains("无新输出"), "unexpected: {message}");
            assert!(
                message.contains("atlas build start"),
                "recent output should appear in stall message: {message}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "watchdog took too long: {:?}",
                started.elapsed()
            );
        }

        #[tokio::test]
        async fn cancel_terminates_process_tree_and_returns_canceled() {
            let dir = temp_test_dir("cancel");
            std::fs::create_dir_all(&dir).expect("create temp dir");
            let engine_path = write_fake_engine(
                &dir,
                "start /b cmd /c ping -n 300 127.0.0.1\nping -n 300 127.0.0.1 >nul",
            );
            let project_path = dir.join("project");
            let config_path = dir.join("config.json");
            std::fs::create_dir_all(&project_path).expect("create project dir");
            std::fs::write(&config_path, "{}").expect("write config");

            let state = AppState::load(dir.join("data")).await;
            state
                .save_settings(AppSettings {
                    package_tasks: vec![PackageTask {
                        id: "task_cancel".to_owned(),
                        name: "取消任务".to_owned(),
                        build_args_json: "{}".to_owned(),
                        ..PackageTask::default()
                    }],
                    ..AppSettings::default()
                })
                .await
                .expect("save settings");
            state.try_start_build().await.expect("start build");
            state.set_active_task(Some("task_cancel".to_owned())).await;

            let state_for_build = state.clone();
            let dir_for_build = dir.clone();
            let build = tokio::spawn(async move {
                let mut log_file = File::create(dir_for_build.join("task.log"))
                    .await
                    .expect("create log file");
                execute_cocos_build_with_watchdog(
                    &state_for_build,
                    BuildTarget::Formal("task_cancel"),
                    "取消任务",
                    &Engine {
                        name: "fake".to_owned(),
                        path: engine_path.to_string_lossy().to_string(),
                    },
                    &project_path,
                    &config_path,
                    &mut log_file,
                    Duration::from_secs(60),
                    Duration::from_secs(1),
                )
                .await
            });

            tokio::time::sleep(Duration::from_millis(1200)).await;
            state
                .cancel_active_build("task_cancel")
                .await
                .expect("cancel build");

            let started = std::time::Instant::now();
            let result = tokio::time::timeout(Duration::from_secs(20), build)
                .await
                .expect("cancel should finish in time")
                .expect("build task should not panic");
            assert!(
                matches!(result, Err(AppError::Canceled(_))),
                "unexpected: {result:?}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "cancel took too long: {:?}",
                started.elapsed()
            );
            state.finish_build().await;
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }
}
