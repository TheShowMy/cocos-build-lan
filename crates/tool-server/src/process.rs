//! Only task subprocesses enter jobs; opening a browser never does.
use std::{
    ffi::OsStr,
    io,
    ops::{Deref, DerefMut},
    process::{Output, Stdio},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

static JOBS: OnceLock<Mutex<Vec<Weak<Job>>>> = OnceLock::new();
static STOPPING: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
tokio::task_local! { static PRIVATE_REPOS: Job; }

/// A named job survives the last handle until its last process exits. A new
/// operation therefore cannot take over a canceled operation's private repos.
pub async fn with_private_repos<T>(
    dir: &std::path::Path,
    work: impl Future<Output = Result<T, crate::error::AppError>>,
) -> Result<T, crate::error::AppError> {
    std::fs::create_dir_all(dir)?;
    let busy = || {
        crate::error::AppError::conflict(format!(
            "任务私有仓库正被占用：{}；请结束占用后重新启动此任务",
            dir.display()
        ))
    };
    #[cfg(windows)]
    {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut key = DefaultHasher::new();
        dir.canonicalize()?
            .to_string_lossy()
            .to_lowercase()
            .hash(&mut key);
        let name: Vec<u16> = format!("Global\\cocos-build-lan-repos-{:016x}\0", key.finish())
            .encode_utf16()
            .collect();
        for attempt in 0..=5 {
            match Job::create(name.as_ptr()) {
                Ok(job) => return PRIVATE_REPOS.scope(job, work).await,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 5 => {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(busy()),
                Err(e) => return Err(e.into()),
            }
        }
        unreachable!()
    }
    #[cfg(not(windows))]
    {
        let lease = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(".private-repos.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lease).map_err(|_| busy())?;
        work.await
    }
}

pub fn stop_all() {
    STOPPING.store(true, Ordering::SeqCst);
    if let Some(jobs) = JOBS.get() {
        for job in jobs.lock().unwrap().iter().filter_map(Weak::upgrade) {
            job.terminate();
        }
    }
}

pub struct Command(tokio::process::Command);
impl Command {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self(tokio::process::Command::new(program))
    }
    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.0.arg(arg);
        self
    }
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.0.args(args);
        self
    }
    #[cfg(target_os = "macos")]
    pub fn env_clear(&mut self) -> &mut Self {
        self.0.env_clear();
        self
    }
    pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.0.env(key, value);
        self
    }
    pub fn current_dir(&mut self, path: impl AsRef<OsStr>) -> &mut Self {
        self.0.current_dir(path.as_ref());
        self
    }
    pub fn stdout(&mut self, value: Stdio) -> &mut Self {
        self.0.stdout(value);
        self
    }
    pub fn stderr(&mut self, value: Stdio) -> &mut Self {
        self.0.stderr(value);
        self
    }
    pub fn spawn(&mut self) -> io::Result<Child> {
        let mut jobs = JOBS.get_or_init(Default::default).lock().unwrap();
        if STOPPING.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "服务正在退出"));
        }
        self.0.kill_on_drop(true).stdin(Stdio::null());
        #[cfg(target_os = "macos")]
        let job = {
            let job = Arc::new(Job::new()?);
            self.0.process_group(job.pgid.load(Ordering::Relaxed));
            job
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        self.0.process_group(0);
        #[cfg(windows)]
        self.0.creation_flags(
            windows_sys::Win32::System::Threading::CREATE_SUSPENDED
                | windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
        );
        #[cfg(target_os = "macos")]
        let child = self.0.spawn()?;
        #[cfg(not(target_os = "macos"))]
        let mut child = self.0.spawn()?;
        #[cfg(not(target_os = "macos"))]
        let job = match Job::attach(&child) {
            Ok(job) => Arc::new(job),
            Err(error) => {
                let _ = child.start_kill();
                return Err(error);
            }
        };
        jobs.retain(|job| job.strong_count() > 0);
        jobs.push(Arc::downgrade(&job));
        Ok(Child { child, job })
    }
    pub async fn output(&mut self) -> io::Result<Output> {
        self.stdout(Stdio::piped()).stderr(Stdio::piped());
        use tokio::io::AsyncReadExt;
        let mut child = self.spawn()?;
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (status, _, _) = tokio::try_join!(
            async {
                let status = child.wait().await?;
                // Stop any helpers still holding inherited pipe descriptors.
                child.terminate();
                io::Result::Ok(status)
            },
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        )?;
        Ok(Output {
            status,
            stdout: out,
            stderr: err,
        })
    }
}

pub struct Child {
    child: tokio::process::Child,
    job: Arc<Job>,
}
impl Deref for Child {
    type Target = tokio::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.child
    }
}
impl DerefMut for Child {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}
impl Child {
    pub fn terminate(&self) {
        self.job.terminate();
    }

    /// Only pause direct children with the exact executable in this private job.
    /// Dropping the sender or reaching the deadline releases them independently
    /// of the owner's log reader. The job still owns cleanup on cancellation.
    #[cfg(target_os = "macos")]
    pub fn pause_helpers(
        &self,
        executable: &std::path::Path,
        limit: std::time::Duration,
    ) -> Option<tokio::sync::oneshot::Sender<()>> {
        use std::os::unix::ffi::OsStrExt;
        let parent = self.id()?;
        let group = self.job.pgid.load(Ordering::Acquire);
        if group <= 1 {
            return None;
        }
        let identity = move |pid| {
            let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
            let len = size_of::<libc::proc_bsdinfo>() as i32;
            // SAFETY: the kernel initializes exactly one proc_bsdinfo on success.
            let info = unsafe {
                if libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    len,
                ) != len
                {
                    return None;
                }
                info.assume_init()
            };
            (info.pbi_ppid == parent && info.pbi_pgid == group as u32).then_some((
                (info.pbi_start_tvsec, info.pbi_start_tvusec),
                info.pbi_status,
            ))
        };
        let mut pids = [0i32; 64];
        let mut held = Vec::new();
        // SAFETY: both kernel calls receive the size of their writable buffers.
        unsafe {
            libc::proc_listchildpids(
                parent as i32,
                pids.as_mut_ptr().cast(),
                size_of_val(&pids) as i32,
            );
        }
        for pid in pids.into_iter().filter(|pid| *pid > 1) {
            let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            let len =
                unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
            if len > 0
                && path.get(..len as usize) == Some(executable.as_os_str().as_bytes())
                && let Some((started, status)) = identity(pid)
                && status != libc::SSTOP
                && unsafe { libc::kill(pid, libc::SIGSTOP) } == 0
            {
                held.push((pid, started));
            }
        }
        if held.is_empty() {
            return None;
        }
        let (release, wait) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(limit, wait).await;
            for (pid, started) in held {
                if identity(pid).is_some_and(|(same, _)| same == started) {
                    // SAFETY: verify parent, process group and start time again.
                    unsafe { libc::kill(pid, libc::SIGCONT) };
                }
            }
        });
        Some(release)
    }
}

#[cfg(windows)]
struct Job(windows_sys::Win32::Foundation::HANDLE);
#[cfg(windows)]
unsafe impl Send for Job {}
#[cfg(windows)]
unsafe impl Sync for Job {}
#[cfg(windows)]
impl Job {
    fn create(name: *const u16) -> io::Result<Self> {
        use windows_sys::Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
            System::JobObjects::*,
        };
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), name);
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let exists = !name.is_null() && GetLastError() == ERROR_ALREADY_EXISTS;
            let job = Self(handle);
            if exists {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&info) as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }
    fn attach(child: &tokio::process::Child) -> io::Result<Self> {
        use windows_sys::Win32::{
            Foundation::HANDLE, System::JobObjects::AssignProcessToJobObject,
        };
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtResumeProcess(process: HANDLE) -> i32;
        }
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("子进程句柄不可用"))?;
        let job = Self::create(std::ptr::null())?;
        unsafe {
            if let Ok(result) =
                PRIVATE_REPOS.try_with(|outer| AssignProcessToJobObject(outer.0, process))
                && result == 0
            {
                return Err(io::Error::last_os_error());
            }
            if AssignProcessToJobObject(job.0, process) == 0 {
                return Err(io::Error::last_os_error());
            }
            if NtResumeProcess(process) < 0 {
                return Err(io::Error::other("无法恢复受控子进程"));
            }
            Ok(job)
        }
    }
    fn terminate(&self) {
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1);
        }
    }
}
#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(unix)]
struct Job {
    pgid: std::sync::atomic::AtomicI32,
    #[cfg(target_os = "macos")]
    _guard: tokio::process::Child,
}

#[cfg(unix)]
impl Job {
    // A private process group survives SIGKILL of the service on macOS. Keep
    // its leader blocked on a pipe whose only writer is owned by the service.
    // EOF kills just this group, including grandchildren. The command is fixed,
    // contains no user input and runs without the task's environment.
    #[cfg(target_os = "macos")]
    fn new() -> io::Result<Self> {
        let guard = tokio::process::Command::new("/bin/sh")
            .args(["-c", "read -r unused; kill -KILL 0"])
            .env_clear()
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let pgid = guard
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 1)
            .ok_or_else(|| io::Error::other("无效的进程组"))?;
        Ok(Self {
            pgid: pgid.into(),
            _guard: guard,
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn attach(child: &tokio::process::Child) -> io::Result<Self> {
        let pid = child
            .id()
            .and_then(|v| i32::try_from(v).ok())
            .filter(|pid| *pid > 1)
            .ok_or_else(|| io::Error::other("无效的进程组"))?;
        Ok(Self { pgid: pid.into() })
    }

    fn terminate(&self) {
        // process_group(0) gives this command its own group before exec.
        let pgid = self.pgid.swap(0, Ordering::AcqRel);
        if pgid > 1 {
            // SAFETY: only signal this child's group, never the service's group.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for Job {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn pause_is_limited_to_matching_children_and_always_expires() {
        use std::{path::Path, time::Duration};
        use tokio::time::{sleep, timeout};
        let limit = Duration::from_secs(2);
        let mut task = Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 0.3 & wait"])
            .spawn()
            .unwrap();
        let mut unrelated = Command::new("/bin/sleep").arg("0.4").spawn().unwrap();
        let hold = timeout(limit, async {
            loop {
                if let Some(hold) = task.pause_helpers(Path::new("/bin/sleep"), limit) {
                    break hold;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(task.pause_helpers(Path::new("/bin/ls"), limit).is_none());
        assert!(
            timeout(Duration::from_secs(1), unrelated.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(task.try_wait().unwrap().is_none());
        drop(hold);
        assert!(
            timeout(Duration::from_secs(1), task.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );

        let mut task = Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 0.4 & wait"])
            .spawn()
            .unwrap();
        sleep(Duration::from_millis(80)).await;
        let _hold = task
            .pause_helpers(Path::new("/bin/sleep"), Duration::from_millis(120))
            .unwrap();
        assert!(
            timeout(limit, task.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn abrupt_owner_exit_reaps_only_its_group() {
        const PID_FILE: &str = "CBL_TEST_GROUP_PID";
        if let Some(file) = std::env::var_os(PID_FILE) {
            let mut task = Command::new("/bin/sleep").arg("40").spawn().unwrap();
            std::fs::write(file, task.id().unwrap().to_string()).unwrap();
            let _ = task.wait().await;
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("child");
        let mut unrelated = Command::new("/bin/sleep").arg("40").spawn().unwrap();
        let mut owner = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "process::unix_tests::abrupt_owner_exit_reaps_only_its_group",
            ])
            .env(PID_FILE, &file)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let tick = std::time::Duration::from_millis(30);
        tokio::time::timeout(std::time::Duration::from_secs(6), async {
            let pid = loop {
                if let Some(pid) = std::fs::read_to_string(&file)
                    .ok()
                    .and_then(|s| s.parse::<i32>().ok())
                {
                    break pid;
                }
                tokio::time::sleep(tick).await;
            };
            // Signal 0 checks liveness without delivering a signal.
            assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
            owner.kill().await.unwrap();
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(tick).await
            }
            assert!(unrelated.try_wait().unwrap().is_none());
            unrelated.terminate();
            unrelated.wait().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn parent_exit_releases_inherited_output_pipes() {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            Command::new("/bin/sh")
                .args(["-c", "sleep 60 & echo finished"])
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, b"finished\n");
    }

    #[tokio::test]
    async fn cancellation_closes_grandchild_pipes_but_leaves_other_tasks_alive() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::time::{Duration, timeout};
        let mut unrelated = Command::new("sleep").arg("60").spawn().unwrap();
        let mut child = Command::new("sh")
            .args(["-c", "sleep 60 & echo ready; wait"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ready"));
        child.terminate();
        assert!(!child.wait().await.unwrap().success());
        assert!(
            timeout(Duration::from_secs(3), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.terminate();
        unrelated.wait().await.unwrap();
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn managed_output_preserves_unicode_and_exit_status() {
        let output = Command::new("cmd")
            .args(["/d", "/c", "echo managed-job"])
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("managed-job"));
    }
    #[tokio::test]
    async fn job_termination_reaps_a_silent_process() {
        let mut child = Command::new("cmd")
            .args(["/d", "/c", "ping -n 60 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        child.terminate();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(!result.success());
    }
}
