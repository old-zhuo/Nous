//! Processes whose lifetime belongs to one Host operation. Applies to
//! executor probes, native turns and tool shells, never to detached Hosts.
use std::{io, process::ExitStatus};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};

pub(crate) struct Process {
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    #[cfg(windows)]
    child: std::process::Child,
    #[cfg(windows)]
    job: std::os::windows::io::OwnedHandle,
    #[cfg(unix)]
    child: tokio::process::Child,
    #[cfg(unix)]
    group: Option<libc::pid_t>,
}

#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

#[cfg(windows)]
fn kill_on_close_job() -> io::Result<OwnedHandle> {
    use windows_sys::Win32::System::JobObjects::*;
    // SAFETY: unnamed job, no inherited job handle. OwnedHandle closes
    // the only handle even on early errors and when the Host is killed.
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
}

// The daemon owns the only handle for its entire process lifetime. The OS
// closes it even on forced exit. Inheritance covers the interval between
// CreateProcess(CREATE_SUSPENDED) and assignment to the per-operation job.
#[cfg(windows)]
static HOST_JOB: std::sync::OnceLock<io::Result<OwnedHandle>> = std::sync::OnceLock::new();

#[cfg(windows)]
pub(crate) fn supervise_host() -> io::Result<()> {
    use windows_sys::Win32::System::{
        JobObjects::AssignProcessToJobObject, Threading::GetCurrentProcess,
    };
    let _ = HOST_JOB.get_or_init(|| {
        let job = kill_on_close_job()?;
        // SAFETY: the job handle is live and the pseudo-handle identifies this daemon only.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    });
    check_host_job()
}

#[cfg(windows)]
fn check_host_job() -> io::Result<()> {
    if let Some(Err(e)) = HOST_JOB.get() {
        return Err(io::Error::new(
            e.kind(),
            format!("cannot supervise Host subprocesses: {e}"),
        ));
    }
    Ok(())
}

impl Process {
    #[cfg(windows)]
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        use std::os::windows::process::{ChildExt, CommandExt};
        use windows_sys::Win32::System::{
            JobObjects::AssignProcessToJobObject,
            Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED, ResumeThread},
        };
        check_host_job()?;
        let job = kill_on_close_job()?;
        // Assign before the first instruction so even a fast launcher cannot
        // leave a grandchild outside the job. Never fall back to an unowned run.
        let mut child = command
            .as_std_mut()
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        // SAFETY: both handles belong to this launch and remain open here.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
            let e = io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                e.kind(),
                format!("cannot supervise native process: {e}"),
            ));
        }
        let stdin = child.stdin.take().map(ChildStdin::from_std).transpose()?;
        let stdout = child.stdout.take().map(ChildStdout::from_std).transpose()?;
        let stderr = child.stderr.take().map(ChildStderr::from_std).transpose()?;
        // SAFETY: this is the suspended primary thread of our own child.
        if unsafe { ResumeThread(child.main_thread_handle().as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            stdin,
            stdout,
            stderr,
            child,
            job,
        })
    }

    #[cfg(unix)]
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let mut child = command.process_group(0).kill_on_drop(true).spawn()?;
        let group = child
            .id()
            .and_then(|id| libc::pid_t::try_from(id).ok())
            .filter(|id| *id > 1);
        Ok(Self {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            group,
        })
    }

    fn terminate(&mut self) {
        #[cfg(windows)]
        {
            // SAFETY: the job contains only descendants of this operation.
            unsafe {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(
                    self.job.as_raw_handle(),
                    1,
                );
            }
        }
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            // SAFETY: unique positive group established by process_group(0).
            unsafe {
                libc::killpg(group, libc::SIGKILL);
            }
        }
    }
    pub async fn kill(&mut self) -> io::Result<ExitStatus> {
        self.terminate();
        self.wait().await
    }
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.stdin.take();
        #[cfg(unix)]
        {
            self.child.wait().await
        }
        #[cfg(windows)]
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

#[cfg(unix)]
impl Drop for Process {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    use std::{
        fs,
        os::windows::process::CommandExt,
        process::Command,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::System::Threading::*;

    #[test]
    fn host_exit_during_suspended_launch_reaps_child() -> io::Result<()> {
        const MARKER: &str = "NOUS_TEST_SUSPENDED_LAUNCH";
        let exe = std::env::current_exe()?;
        if let Some(marker) = std::env::var_os(MARKER) {
            supervise_host()?;
            // Freeze exactly before AssignProcessToJobObject for this launch.
            let mut child = Command::new(exe)
                .arg("--list")
                .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
                .spawn()?;
            let marker = std::path::PathBuf::from(marker);
            let pending = marker.with_extension("tmp");
            fs::write(&pending, child.id().to_string())?;
            fs::rename(pending, marker)?;
            std::thread::sleep(Duration::from_secs(12));
            let _ = child.kill();
            let _ = child.wait();
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let marker = root.path().join("pid");
        let mut host = Command::new(exe)
            .args([
                "--exact",
                "owned_process::tests::host_exit_during_suspended_launch_reaps_child",
            ])
            .env(MARKER, &marker)
            .stdout(std::process::Stdio::null())
            .spawn()?;
        let start = Instant::now();
        let pid = loop {
            if let Ok(s) = fs::read_to_string(&marker)
                && let Ok(pid) = s.parse::<u32>()
            {
                break pid;
            }
            assert!(host.try_wait()?.is_none() && start.elapsed() < Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(10));
        };
        // SAFETY: open a private handle to our own live child before killing its
        // parent. Keep it open through the wait to avoid PID reuse.
        let process = unsafe {
            let raw = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid);
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(raw)
        };
        host.kill()?;
        host.wait()?;
        // SAFETY: only the suspended test child can be terminated on failure.
        unsafe {
            let wait = WaitForSingleObject(process.as_raw_handle(), 3000);
            if wait != 0 {
                TerminateProcess(process.as_raw_handle(), 1);
            }
            assert_eq!(wait, 0, "suspended launch survived the Host");
        }
        Ok(())
    }
}
