use std::{
    io,
    process::{ExitStatus, Stdio},
};

use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin, Command},
};

#[cfg(windows)]
struct Win32JobHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for Win32JobHandle {}

#[cfg(windows)]
unsafe impl Sync for Win32JobHandle {}

#[cfg(windows)]
impl Win32JobHandle {
    fn create_kill_on_close() -> io::Result<Self> {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self(handle);

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    fn assign_child(&self, child: &Child) -> io::Result<()> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        let raw_handle = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("child process handle is already closed"))?;
        let ok = unsafe { AssignProcessToJobObject(self.0, raw_handle as _) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn terminate(&self) -> io::Result<()> {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        let ok = unsafe { TerminateJobObject(self.0, 1) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for Win32JobHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

/// Three-platform zero-orphan managed process tree handle.
///
/// - **Windows**: Wraps the sidecar child in a Win32 Job Object configured with
///   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Closing the handle or calling
///   [`Self::force_kill_tree`] terminates the entire process tree.
/// - **Linux**: Spawns the child in its own process group (`process_group(0)`) with
///   `prctl(PR_SET_PDEATHSIG, SIGKILL)` so parent crash kills it immediately, and
///   [`Self::force_kill_tree`] sends `kill(-pgid, SIGKILL)`.
/// - **macOS**: Spawns the child in its own process group (`process_group(0)`) with
///   stdin EOF acting as the parent-death sentinel, and [`Self::force_kill_tree`]
///   sends `kill(-pgid, SIGKILL)`.
pub struct ManagedProcessTree {
    child: Child,
    stdin: Option<ChildStdin>,
    #[cfg(unix)]
    pgid: Option<i32>,
    #[cfg(windows)]
    job: Option<Win32JobHandle>,
}

impl ManagedProcessTree {
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        cmd.stdin(Stdio::piped());
        cmd.kill_on_drop(true);

        #[cfg(target_os = "linux")]
        {
            let parent_pid = unsafe { libc::getpid() };
            cmd.process_group(0);
            unsafe {
                cmd.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    // Guard against the race where the parent exits between fork() and prctl().
                    if libc::getppid() != parent_pid {
                        libc::_exit(1);
                    }
                    Ok(())
                });
            }
        }

        #[cfg(target_os = "macos")]
        {
            // Independent process group + piped stdin EOF sentinel.
            cmd.process_group(0);
        }

        #[cfg(windows)]
        let job = Win32JobHandle::create_kill_on_close()?;

        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take();

        #[cfg(windows)]
        {
            if let Err(err) = job.assign_child(&child) {
                if let Err(kill_err) = child.start_kill() {
                    tracing::warn!(
                        error = %kill_err,
                        "failed to kill child process after Win32 Job assignment error"
                    );
                }
                return Err(err);
            }
            return Ok(Self {
                child,
                stdin,
                job: Some(job),
            });
        }

        #[cfg(unix)]
        {
            let pgid = child.id().and_then(|value| i32::try_from(value).ok());
            Ok(Self { child, stdin, pgid })
        }
    }

    pub async fn write_stdin_line(&mut self, line: &str) -> io::Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "sidecar stdin pipe is closed",
            ));
        };
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await
    }

    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    pub fn close_stdin(&mut self) {
        let _ = self.stdin.take();
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.mark_exited();
        Ok(status)
    }

    pub async fn force_kill_tree(&mut self) -> io::Result<()> {
        self.close_stdin();

        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid.take() {
                let rc = unsafe { libc::kill(-pgid, libc::SIGKILL) };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::ESRCH) {
                        tracing::warn!(pgid, %err, "kill(-pgid, SIGKILL) returned error");
                    }
                }
            }
            if let Err(error) = self.child.kill().await {
                tracing::debug!(%error, "child.kill() returned error during force_kill_tree");
            }
            if let Err(error) = self.child.wait().await {
                tracing::debug!(%error, "child.wait() returned error during force_kill_tree");
            }
            Ok(())
        }

        #[cfg(windows)]
        {
            if let Some(job) = self.job.take() {
                if let Err(error) = job.terminate() {
                    tracing::warn!(%error, "Win32 TerminateJobObject failed during force_kill_tree");
                }
                drop(job);
            }
            if let Err(error) = self.child.kill().await {
                tracing::debug!(%error, "child.kill() returned error during force_kill_tree");
            }
            if let Err(error) = self.child.wait().await {
                tracing::debug!(%error, "child.wait() returned error during force_kill_tree");
            }
            Ok(())
        }
    }

    fn mark_exited(&mut self) {
        self.close_stdin();
        #[cfg(unix)]
        {
            self.pgid = None;
        }
        #[cfg(windows)]
        {
            self.job = None;
        }
    }
}

impl Drop for ManagedProcessTree {
    fn drop(&mut self) {
        self.close_stdin();
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            // Best-effort cleanup if dropped before wait() or force_kill_tree().
            let rc = unsafe { libc::kill(-pgid, libc::SIGKILL) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    tracing::debug!(pgid, %err, "kill(-pgid, SIGKILL) in Drop returned error");
                }
            }
        }
        // On Windows, dropping `self.job` closes the Job Object handle which triggers
        // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE in the kernel.
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use super::*;

    fn pid_is_alive(pid: i32) -> bool {
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            // 容器 PID 1 可能迟迟不回收孤儿进程；kill(pid, 0) 对僵尸也会成功。
            #[cfg(target_os = "linux")]
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                && let Some((_, fields)) = stat.rsplit_once(") ")
                && fields.starts_with("Z ")
            {
                return false;
            }
            return true;
        }
        matches!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM))
    }

    #[tokio::test]
    async fn force_kill_tree_eliminates_grandchild_without_orphans() {
        let dir = tempfile::tempdir().expect("tempdir");
        let grandchild_pid_file = dir.path().join("grandchild.pid");

        // Child spawns a background grandchild (`sleep 60`), records grandchild PID,
        // ignores SIGTERM to simulate a hung worker, and sleeps forever.
        let script = format!(
            "trap '' TERM; sleep 60 & echo $! > '{}'; wait",
            grandchild_pid_file.display()
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script);

        let mut tree = ManagedProcessTree::spawn(&mut cmd).expect("spawn process tree");

        // Wait until grandchild PID is written.
        let mut grandchild_pid: Option<i32> = None;
        for _ in 0..50 {
            if let Ok(text) = std::fs::read_to_string(&grandchild_pid_file)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                grandchild_pid = Some(pid);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let grandchild_pid = grandchild_pid.expect("grandchild pid should be recorded");
        assert!(
            pid_is_alive(grandchild_pid),
            "grandchild {grandchild_pid} should be alive before kill"
        );

        tree.force_kill_tree()
            .await
            .expect("force kill process tree");

        // Allow time for SIGKILL to take effect; reaping is up to the new parent.
        let mut still_alive = true;
        for _ in 0..30 {
            if !pid_is_alive(grandchild_pid) {
                still_alive = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !still_alive,
            "grandchild process {grandchild_pid} must not survive force_kill_tree"
        );
    }
}
