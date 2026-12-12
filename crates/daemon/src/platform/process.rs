use anyhow::{Context, Result};
use std::path::Path;

// ── Script name helpers ──────────────────────────────────────────────

#[cfg(unix)]
pub fn runner_script(name: &str) -> String {
    format!("{name}.sh")
}

#[cfg(windows)]
pub fn runner_script(name: &str) -> String {
    format!("{name}.cmd")
}

pub fn run_script() -> String {
    runner_script("run")
}

pub fn config_script() -> String {
    runner_script("config")
}

// ── Process discovery ────────────────────────────────────────────────

fn same_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn runner_binary_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "runner.listener" | "runner.listener.exe" | "runner.worker" | "runner.worker.exe"
    )
}

fn matches_runner_script(arg: &std::ffi::OsStr, script: &Path) -> bool {
    let arg = arg.to_string_lossy();
    let candidate = Path::new(arg.trim_matches('"'));
    if same_path(candidate, script) {
        return true;
    }
    // cmd.exe may expose an entire /C command as one argument. Only accept
    // a quoted or whitespace-delimited exact script path, not a path substring.
    #[cfg(windows)]
    {
        let expected = script.to_string_lossy();
        let lower = arg.to_ascii_lowercase();
        let expected = expected.to_ascii_lowercase();
        lower.match_indices(&expected).any(|(index, matched)| {
            let before = lower[..index].chars().next_back();
            let after = lower[index + matched.len()..].chars().next();
            before.is_none_or(|c| c.is_whitespace() || c == '"')
                && after.is_none_or(|c| c.is_whitespace() || c == '"')
        })
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    started_at: u64,
    root_script: bool,
}

fn is_shell(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "cmd.exe"
    )
}

async fn discover_runner_processes(runner_dir: &Path) -> Result<Vec<ProcessIdentity>> {
    let runner_dir = runner_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};
        let script = runner_dir.join(run_script());
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cmd(UpdateKind::Always)
                .with_exe(UpdateKind::Always)
                .with_cwd(UpdateKind::Always),
        );
        let mut matches = Vec::new();
        for (pid, process) in system.processes() {
            if pid.as_u32() == std::process::id() || process.status() == ProcessStatus::Zombie {
                continue;
            }
            let is_script = process
                .exe()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .is_some_and(is_shell)
                && process.cwd().is_some_and(|cwd| same_path(cwd, &runner_dir))
                && process
                    .cmd()
                    .iter()
                    .any(|arg| matches_runner_script(arg, &script));
            let is_runner = process.exe().is_some_and(|exe| {
                exe.parent().is_some_and(|parent| {
                    same_path(parent, &runner_dir) || same_path(parent, &runner_dir.join("bin"))
                }) && exe
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(runner_binary_name)
            });
            if is_script || is_runner {
                matches.push(ProcessIdentity {
                    pid: pid.as_u32(),
                    started_at: process.start_time(),
                    root_script: is_script,
                });
            }
        }
        // Prefer the root script to a worker when reattaching.
        matches.sort_unstable_by_key(|identity| (!identity.root_script, identity.pid));
        matches
    })
    .await
    .context("Process discovery task failed")
}

pub async fn find_runner_pids(dir_str: &str) -> Result<Vec<u32>> {
    Ok(discover_runner_processes(Path::new(dir_str))
        .await?
        .into_iter()
        .map(|identity| identity.pid)
        .collect())
}

pub async fn find_runner_pid(runner_dir: &Path) -> Result<Option<u32>> {
    Ok(discover_runner_processes(runner_dir)
        .await?
        .first()
        .map(|identity| identity.pid))
}

pub async fn runner_process_identity(
    runner_dir: &Path,
    pid: u32,
) -> Result<Option<ProcessIdentity>> {
    Ok(discover_runner_processes(runner_dir)
        .await?
        .into_iter()
        .find(|identity| identity.pid == pid))
}

impl ProcessIdentity {
    pub async fn is_current(self) -> Result<bool> {
        let start = tokio::task::spawn_blocking(move || {
            use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
            let pid = Pid::from_u32(self.pid);
            let mut system = System::new();
            system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[pid]),
                true,
                ProcessRefreshKind::nothing(),
            );
            system.process(pid).map(|process| {
                (
                    process.start_time(),
                    process.status() == ProcessStatus::Zombie,
                )
            })
        })
        .await
        .context("Process identity inspection failed")?;
        match start {
            Some((started_at, zombie)) => Ok(!zombie && started_at == self.started_at),
            None if process_is_alive(self.pid).await? => {
                anyhow::bail!("Cannot verify identity of live process {}", self.pid)
            }
            None => Ok(false),
        }
    }
}

// ── Confirmed process termination ──────────────────────────────────

#[cfg(unix)]
pub async fn process_is_alive(pid: u32) -> Result<bool> {
    let pid = i32::try_from(pid).context("Invalid process ID")?;
    if pid <= 0 {
        anyhow::bail!("Invalid process ID");
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(error.into()),
    }
}

#[cfg(windows)]
pub async fn process_is_alive(pid: u32) -> Result<bool> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    if pid == 0 {
        anyhow::bail!("Invalid process ID");
    }
    // A zero-time wait checks the process object without blocking.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(false);
        }
        return Err(error.into());
    }
    let status = unsafe { WaitForSingleObject(handle, 0) };
    let error = std::io::Error::last_os_error();
    unsafe { CloseHandle(handle) };
    match status {
        WAIT_OBJECT_0 => Ok(false),
        WAIT_TIMEOUT => Ok(true),
        _ => Err(error.into()),
    }
}

#[cfg(unix)]
pub fn signal_process_group(pid: u32, signal: i32) -> Result<()> {
    let pid = i32::try_from(pid).context("Invalid process ID")?;
    if pid <= 0 {
        anyhow::bail!("Invalid process ID");
    }
    if unsafe { libc::kill(-pid, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ESRCH) {
        return Err(error.into());
    }
    if unsafe { libc::kill(pid, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error.into())
    }
}

#[cfg(windows)]
pub async fn terminate_process_tree(pid: u32) -> Result<()> {
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .kill_on_drop(true)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status(),
    )
    .await
    .context("Timed out terminating process tree")??;
    if !status.success() && process_is_alive(pid).await? {
        anyhow::bail!("taskkill failed: {status}");
    }
    Ok(())
}

// Keep the Linux group leader unreaped until its owned process group is
// empty. The unreaped child reserves its PID, so group termination cannot
// accidentally address a newly reused numeric group ID.
#[cfg(unix)]
fn unix_child_exited_unreaped(pid: u32) -> Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { info.si_pid() } != 0)
}

#[cfg(unix)]
fn signal_owned_unix_group(pid: u32, signal: i32) -> Result<()> {
    let group = i32::try_from(pid).context("Invalid group ID")?;
    anyhow::ensure!(group > 0, "Invalid owned process group");
    // waitid(WNOWAIT) above proves the child identity is still held; on
    // Darwin getpgid may fail for an exited leader, even before reaping.
    if unsafe { libc::kill(-group, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) { Ok(()) } else { Err(error.into()) }
}

#[cfg(target_os = "linux")]
fn linux_stat_group(contents: &str) -> Result<(bool, u32, u32)> {
    // The executable name in /proc/PID/stat can contain spaces and ')'.
    let (_, fields) = contents.rsplit_once(')').context("Invalid process stat")?;
    let mut fields = fields.split_whitespace();
    let state = fields.next().context("Missing process state")?;
    fields.next().context("Missing process parent")?;
    let group = fields.next().context("Missing process group")?.parse()?;
    let session = fields.next().context("Missing process session")?.parse()?;
    Ok((!matches!(state, "Z" | "X" | "x"), group, session))
}

#[cfg(target_os = "linux")]
fn unix_session_live_members(leader: u32) -> Result<(bool, bool)> {
    let mut group_live = false;
    let mut other_group_live = false;
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == leader {
            continue;
        }
        let contents = match std::fs::read(entry.path().join("stat")) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) => continue,
            Err(error) => return Err(error.into()),
        };
        let (live, group, session) = linux_stat_group(&String::from_utf8_lossy(&contents))?;
        if live && session == leader {
            if group == leader {
                group_live = true;
            } else {
                other_group_live = true;
            }
        }
    }
    Ok((group_live, other_group_live))
}

// The unreaped session leader anchors the session ID. Pin each other
// member with a pidfd before rechecking membership and sending a signal.
#[cfg(target_os = "linux")]
fn signal_other_session_groups(leader: u32, signal: i32) -> Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue; };
        if pid <= 0 || pid as u32 == leader { continue; }
        let stat = entry.path().join("stat");
        let read_member = || -> Result<bool> {
            match std::fs::read(&stat) {
                Ok(bytes) => {
                    let (live, group, session) = linux_stat_group(&String::from_utf8_lossy(&bytes))?;
                    Ok(live && session == leader && group != leader)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
                Err(error) => Err(error.into()),
            }
        };
        if !read_member()? { continue; }
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) { continue; }
            return Err(error).context("Cannot pin owned session member");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        if !read_member()? { continue; }
        if unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), signal, std::ptr::null::<libc::siginfo_t>(), 0) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) { return Err(error.into()); }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn unix_session_live_members(leader: u32) -> Result<(bool, bool)> {
    use sysinfo::{System, ProcessesToUpdate, ProcessRefreshKind, ProcessStatus};
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let mut group_live = false;
    let mut other_group_live = false;
    for (pid, process) in system.processes() {
        let pid = pid.as_u32();
        if pid == leader || process.status() == ProcessStatus::Zombie { continue; }
        let pid = i32::try_from(pid)?;
        let session = unsafe { libc::getsid(pid) };
        if session < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) { continue; }
            return Err(error.into());
        }
        if session as u32 != leader { continue; }
        let group = unsafe { libc::getpgid(pid) };
        if group < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) { continue; }
            return Err(error.into());
        }
        if group as u32 == leader { group_live = true; } else { other_group_live = true; }
    }
    Ok((group_live, other_group_live))
}

#[cfg(unix)]
pub async fn supervise_owned_unix_group(
    child: &mut tokio::process::Child,
    stop: &tokio::sync::Notify,
    runner_id: &str,
) -> Result<std::process::ExitStatus> {
    use std::time::{Duration, Instant};

    let pid = child.id().context("Missing Unix child PID")?;
    let mut stopping = false;
    let mut graceful_at = None;
    loop {
        let cleanup: Result<bool> = async {
            let exited = unix_child_exited_unreaped(pid)?;
            if !stopping && !exited {
                return Ok(false);
            }
            if graceful_at.is_none() {
                signal_owned_unix_group(pid, libc::SIGTERM)?;
                graceful_at = Some(Instant::now());
            }
            let (live, outside_group) =
                tokio::task::spawn_blocking(move || unix_session_live_members(pid)).await??;
            if graceful_at.is_some_and(|start| start.elapsed() >= Duration::from_secs(5)) {
                signal_owned_unix_group(pid, libc::SIGKILL)?;
            }
            if outside_group {
                #[cfg(target_os = "linux")]
                {
                    let signal = if graceful_at.is_some_and(|start| start.elapsed() >= Duration::from_secs(5)) {
                        libc::SIGKILL
                    } else { libc::SIGTERM };
                    tokio::task::spawn_blocking(move || signal_other_session_groups(pid, signal)).await??;
                    return Ok(false);
                }
                #[cfg(target_os = "macos")]
                anyhow::bail!("Live processes in another group of owned session {pid}");
            }
            if exited && !live {
                // Cover members created during the process-table snapshot.
                signal_owned_unix_group(pid, libc::SIGKILL)?;
                let (live, outside_group) =
                    tokio::task::spawn_blocking(move || unix_session_live_members(pid)).await??;
                return Ok(!live && !outside_group);
            }
            Ok(false)
        }.await;
        match cleanup {
            Ok(true) => return child.wait().await.context("Cannot reap Unix runner leader"),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%runner_id, %error, "Owned Unix process group cleanup unconfirmed");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            _ = stop.notified() => { stopping = true; }
        }
    }
}

pub async fn stop_orphan(identity: ProcessIdentity) -> Result<()> {
    let pid = identity.pid;
    if !identity.is_current().await? {
        return Ok(());
    }
    #[cfg(unix)]
    {
        signal_process_group(pid, libc::SIGTERM)?;
        for _ in 0..10 {
            if !identity.is_current().await? {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        if identity.is_current().await? {
            signal_process_group(pid, libc::SIGKILL)?;
        }
    }
    #[cfg(windows)]
    terminate_process_tree(pid).await?;

    for _ in 0..10 {
        if !identity.is_current().await? {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    anyhow::bail!("Process {pid} is still running after termination")
}

pub const NATIVE_SCRIPT_PENDING: &str = ".homerun-native-script-pending";

/// A failed script can leave descendants whose executables do not match the runner.
pub fn ensure_native_script_clear(runner_dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(runner_dir.join(NATIVE_SCRIPT_PENDING)) {
        Ok(_) => anyhow::bail!(
            "Native script cleanup unconfirmed in {}; verify remaining processes and explicitly clear {} before retrying",
            runner_dir.display(),
            NATIVE_SCRIPT_PENDING
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Cannot inspect native script ownership marker"),
    }
}

pub async fn kill_orphaned_processes(runner_dir: &Path) -> Result<()> {
    ensure_native_script_clear(runner_dir)?;
    for identity in discover_runner_processes(runner_dir).await? {
        stop_orphan(identity).await?;
    }
    if !discover_runner_processes(runner_dir).await?.is_empty() {
        anyhow::bail!("Runner processes remain in {}", runner_dir.display());
    }
    Ok(())
}

// ── Process group configuration ──────────────────────────────────────

#[cfg(unix)]
pub fn configure_process_group(cmd: &mut tokio::process::Command) {
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
pub fn configure_process_group(cmd: &mut tokio::process::Command) {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
}


// A suspended root cannot launch descendants before assignment to the Job.
// Keep the non-inheritable Job handle until the entire tree has exited.
#[cfg(windows)]
mod windows_job {
    use anyhow::{Context, Result};
    use std::{os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle}, time::Duration};
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE, ERROR_NO_MORE_FILES},
        System::{
            Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32},
            JobObjects::{AssignProcessToJobObject, CreateJobObjectW, QueryInformationJobObject, SetInformationJobObject, TerminateJobObject, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE},
            Threading::{OpenProcess, OpenThread, ResumeThread, GetProcessIdOfThread, PROCESS_SET_QUOTA, PROCESS_TERMINATE, THREAD_SUSPEND_RESUME, THREAD_QUERY_LIMITED_INFORMATION, CREATE_SUSPENDED, CREATE_NEW_PROCESS_GROUP},
        },
    };

    fn owned(handle: HANDLE) -> Result<OwnedHandle> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    pub(super) struct Job(OwnedHandle);

    impl Job {
        fn new() -> Result<Self> {
            let handle = owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if unsafe { SetInformationJobObject(
                handle.as_raw_handle(), JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(Self(handle))
        }

        fn assign_and_resume(&self, pid: u32) -> Result<()> {
            let process = owned(unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) })?;
            if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process.as_raw_handle()) } == 0 {
                return Err(std::io::Error::last_os_error()).context("Cannot assign suspended runner to owned Job");
            }
            // std/Tokio close the original primary-thread handle. Recover the
            // sole suspended thread while the process handle pins its identity.
            let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
            let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
            entry.dwSize = std::mem::size_of_val(&entry) as u32;
            let mut present = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
            let mut thread_id = None;
            while present != 0 {
                if entry.th32OwnerProcessID == pid {
                    anyhow::ensure!(thread_id.is_none(), "Suspended runner has multiple threads");
                    thread_id = Some(entry.th32ThreadID);
                }
                entry.dwSize = std::mem::size_of_val(&entry) as u32;
                present = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
                return Err(error).context("Cannot enumerate suspended runner thread");
            }
            let thread = owned(unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION, 0, thread_id.context("Missing suspended runner thread")?) })?;
            anyhow::ensure!(unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } == pid, "Suspended runner thread identity changed");
            let previous = unsafe { ResumeThread(thread.as_raw_handle()) };
            anyhow::ensure!(previous == 1, "Cannot resume owned runner thread (suspend count {previous})");
            Ok(())
        }

        pub(super) fn active(&self) -> Result<u32> {
            let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            if unsafe { QueryInformationJobObject(self.0.as_raw_handle(), JobObjectBasicAccountingInformation,
                (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                std::mem::size_of_val(&accounting) as u32, std::ptr::null_mut()) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(accounting.ActiveProcesses)
        }

        pub(super) async fn terminate(&self) -> Result<()> {
            if self.active()? == 0 { return Ok(()); }
            if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                if self.active()? == 0 { return Ok(()); }
                anyhow::ensure!(tokio::time::Instant::now() < deadline, "Owned Job still has active processes");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    pub(super) fn spawn(command: &mut tokio::process::Command) -> Result<super::OwnedChild> {
        let job = Job::new()?;
        command.creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP).kill_on_drop(true);
        let mut child = command.spawn()?;
        if let Err(error) = job.assign_and_resume(child.id().context("Missing suspended runner PID")?) {
            // The root has never been permitted to launch a descendant.
            let _ = child.start_kill();
            return Err(error);
        }
        Ok(super::OwnedChild { child, job })
    }
}

/// A child plus its platform ownership token. Never expose a bare spawned
/// Windows child to lifecycle callers: dropping the Job kills the entire tree.
pub struct OwnedChild {
    child: tokio::process::Child,
    #[cfg(windows)]
    job: windows_job::Job,
}

impl std::ops::Deref for OwnedChild {
    type Target = tokio::process::Child;
    fn deref(&self) -> &Self::Target { &self.child }
}
impl std::ops::DerefMut for OwnedChild {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.child }
}

pub fn spawn_owned(command: &mut tokio::process::Command) -> Result<OwnedChild> {
    #[cfg(windows)]
    { windows_job::spawn(command) }
    #[cfg(unix)]
    {
        configure_process_group(command);
        Ok(OwnedChild { child: command.spawn()? })
    }
}

impl OwnedChild {
    pub async fn supervise(&mut self, stop: &tokio::sync::Notify, runner_id: &str) -> Result<std::process::ExitStatus> {
        #[cfg(unix)]
        {
            if self.child.id().is_none() {
                return Ok(self.child.wait().await?);
            }
            supervise_owned_unix_group(&mut self.child, stop, runner_id).await
        }
        #[cfg(windows)]
        {
            let _ = runner_id;
            let status = tokio::select! {
                result = self.child.wait() => Some(result?),
                _ = stop.notified() => None,
            };
            self.job.terminate().await?;
            match status {
                Some(status) => Ok(status),
                None => Ok(self.child.wait().await?),
            }
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_stat_parser_handles_parentheses_and_zombies() {
        assert_eq!(linux_stat_group("20 (weird ) name) S 19 18 18 0").unwrap(), (true, 18, 18));
        assert_eq!(linux_stat_group("20 (sleep) Z 19 18 18 0").unwrap(), (false, 18, 18));
        assert!(linux_stat_group("malformed").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn early_root_exit_does_not_leave_term_resistant_group_member() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("descendant");
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "trap '' TERM; sleep 30 & echo $! > \"$1\"; exit 0", "fixture"])
            .arg(&marker)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        configure_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let leader = child.id().unwrap();
        let stop = tokio::sync::Notify::new();
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            supervise_owned_unix_group(&mut child, &stop, "fixture"),
        ).await;
        if result.is_err() {
            let _ = signal_owned_unix_group(leader, libc::SIGKILL);
            let _ = child.wait().await;
        }
        assert!(result.unwrap().unwrap().success());
        let pid: u32 = std::fs::read_to_string(marker).unwrap().trim().parse().unwrap();
        #[cfg(target_os = "linux")]
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        #[cfg(target_os = "linux")]
        if let Ok(stat) = stat {
            let (live, group, session) = linux_stat_group(&stat).unwrap();
            assert!(!live || group != leader || session != leader);
        }
        #[cfg(target_os = "macos")]
        assert!(!unix_session_live_members(leader).unwrap().0);
        #[cfg(target_os = "macos")]
        let _ = pid;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn owned_session_cleans_member_in_another_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("member");
        let mut command = tokio::process::Command::new("python3");
        command.arg("-c").arg("import os, signal, sys, time\npid = os.fork()\nif pid == 0:\n os.setpgid(0, 0)\n signal.signal(signal.SIGTERM, signal.SIG_IGN)\n open(sys.argv[1], 'w').write(str(os.getpid()))\n time.sleep(20)\nelse:\n while not os.path.exists(sys.argv[1]): time.sleep(.01)\n os._exit(0)").arg(&marker);
        configure_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let leader = child.id().unwrap();
        let stop = tokio::sync::Notify::new();
        let result = tokio::time::timeout(std::time::Duration::from_secs(15), supervise_owned_unix_group(&mut child, &stop, "fixture")).await;
        if result.is_err() {
            let _ = signal_other_session_groups(leader, libc::SIGKILL);
            let _ = signal_owned_unix_group(leader, libc::SIGKILL);
            let _ = child.wait().await;
        }
        assert!(result.unwrap().unwrap().success());
        let pid: u32 = std::fs::read_to_string(marker).unwrap().parse().unwrap();
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            let (live, _, session) = linux_stat_group(&stat).unwrap();
            assert!(!live || session != leader);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_job_terminates_descendants_after_root_exits() {
        let mut command = tokio::process::Command::new("cmd.exe");
        command.args(["/D", "/C", "start /B cmd.exe /D /C ping -n 40 127.0.0.1 >NUL"]);
        command.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let mut child = spawn_owned(&mut command).unwrap();
        let stop = tokio::sync::Notify::new();
        let result = tokio::time::timeout(std::time::Duration::from_secs(15), child.supervise(&stop, "fixture")).await.unwrap().unwrap();
        assert!(result.success());
        assert_eq!(child.job.active().unwrap(), 0);
    }

    #[test]
    fn runner_discovery_matches_exact_script_not_path_substrings() {
        let script = Path::new("runner").join(run_script());
        assert!(matches_runner_script(script.as_os_str(), &script));
        let other = Path::new("other-runner").join(run_script());
        assert!(!matches_runner_script(other.as_os_str(), &script));
        assert!(runner_binary_name("Runner.Listener.exe"));
        assert!(!runner_binary_name("not-Runner.Listener.exe"));
    }

    #[tokio::test]
    async fn stale_identity_does_not_match_live_pid() {
        let pid = std::process::id();
        let started_at = tokio::task::spawn_blocking(move || {
            use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
            let pid = Pid::from_u32(pid);
            let mut system = System::new();
            system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[pid]),
                true,
                ProcessRefreshKind::nothing(),
            );
            system.process(pid).unwrap().start_time()
        })
        .await
        .unwrap();
        let identity = ProcessIdentity {
            pid,
            started_at,
            root_script: false,
        };
        assert!(identity.is_current().await.unwrap());
        assert!(!ProcessIdentity {
            started_at: started_at.saturating_add(1),
            ..identity
        }
        .is_current()
        .await
        .unwrap());
    }

    #[tokio::test]
    async fn current_process_has_confirmed_liveness() {
        assert!(process_is_alive(std::process::id()).await.unwrap());
        assert!(process_is_alive(0).await.is_err());
    }

    #[test]
    fn test_runner_script_returns_platform_extension() {
        let script = runner_script("run");
        #[cfg(unix)]
        assert_eq!(script, "run.sh");
        #[cfg(windows)]
        assert_eq!(script, "run.cmd");
    }

    #[test]
    fn test_run_script() {
        let script = run_script();
        #[cfg(unix)]
        assert_eq!(script, "run.sh");
        #[cfg(windows)]
        assert_eq!(script, "run.cmd");
    }

    #[test]
    fn test_config_script() {
        let script = config_script();
        #[cfg(unix)]
        assert_eq!(script, "config.sh");
        #[cfg(windows)]
        assert_eq!(script, "config.cmd");
    }

    #[test]
    fn test_runner_script_custom_name() {
        let script = runner_script("setup");
        #[cfg(unix)]
        assert_eq!(script, "setup.sh");
        #[cfg(windows)]
        assert_eq!(script, "setup.cmd");
    }
}
