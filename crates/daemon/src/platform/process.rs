use anyhow::{Context, Result};
use std::path::Path;

#[cfg(target_os = "macos")]
mod macos_lineage;
#[cfg(target_os = "linux")]
mod native_cgroup;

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
    root_script: bool,
    listener: bool,
    birth: u64,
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
        anyhow::ensure!(
            system
                .process(sysinfo::Pid::from_u32(std::process::id()))
                .is_some(),
            "Native process enumeration did not include the daemon"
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
                let birth = match native_process_birth(pid.as_u32())? {
                    Some(birth) => birth,
                    None => continue,
                };
                matches.push(ProcessIdentity {
                    pid: pid.as_u32(),
                    root_script: is_script,
                    birth,
                    listener: is_runner
                        && process
                            .exe()
                            .and_then(Path::file_name)
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                name.eq_ignore_ascii_case("Runner.Listener")
                                    || name.eq_ignore_ascii_case("Runner.Listener.exe")
                            }),
                });
            }
        }
        // A Worker alone is not a listening runner. Prefer the actual listener
        // over the wrapper when selecting a reattachment monitor.
        matches.sort_unstable_by_key(|identity| {
            (!identity.listener, !identity.root_script, identity.pid)
        });
        Ok::<_, anyhow::Error>(matches)
    })
    .await
    .context("Process discovery task failed")?
}

pub async fn find_runner_pids(dir_str: &str) -> Result<Vec<u32>> {
    Ok(discover_runner_processes(Path::new(dir_str))
        .await?
        .into_iter()
        .map(|identity| identity.pid)
        .collect())
}

pub async fn find_runner_pid(runner_dir: &Path) -> Result<Option<u32>> {
    let identities = discover_runner_processes(runner_dir).await?;
    if identities.is_empty() {
        return Ok(None);
    }
    let scope = read_native_run_scope(runner_dir)?
        .context("Legacy native runner has no confirmed ownership record; stop it and its jobs externally before retrying")?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        anyhow::ensure!(
            supports_live_native_reattachment(),
            "Identity-bound native reattachment is unavailable on this system"
        );
        let mut first = None;
        for identity in identities {
            if !identity.is_current().await? {
                continue;
            }
            if !runtime_scope_member(runner_dir, identity.pid, &scope).await? {
                if identity.is_current().await? {
                    anyhow::bail!(
                        "Cannot verify native runner ownership for PID {}",
                        identity.pid
                    );
                }
                continue;
            }
            if identity.listener && identity.is_current().await? {
                anyhow::ensure!(
                    first.is_none(),
                    "Multiple native listeners in one runner scope"
                );
                first = Some(identity.pid);
            }
        }
        Ok(first)
    }
    #[cfg(windows)]
    {
        let job = windows_job::Job::open_committed(&scope)?
            .context("Persisted Windows Job has no live ownership handle")?;
        let mut listener = None;
        for identity in identities {
            if !identity.is_current().await? {
                continue;
            }
            anyhow::ensure!(
                job.contains(identity.pid)?,
                "Recognised runner is outside its persisted Windows Job"
            );
            if identity.listener && identity.is_current().await? {
                anyhow::ensure!(
                    listener.is_none(),
                    "Multiple Windows listeners in one runner scope"
                );
                listener = Some(identity.pid);
            }
        }
        Ok(listener)
    }
}

/// A service may remain alive through daemon shutdown only on platforms where
/// the next daemon can stop the recovered tree without PID-only signalling.
pub fn supports_live_native_reattachment() -> bool {
    #[cfg(target_os = "linux")]
    {
        true
    }
    #[cfg(target_os = "macos")]
    {
        macos_identity::signal_api().is_some()
    }
    #[cfg(windows)]
    {
        true
    }
}

pub async fn runner_process_identity(
    runner_dir: &Path,
    pid: u32,
) -> Result<Option<ProcessIdentity>> {
    let identity = discover_runner_processes(runner_dir)
        .await?
        .into_iter()
        .find(|identity| identity.pid == pid && identity.listener);
    #[cfg(unix)]
    if let Some(identity) = identity {
        let scope = read_native_run_scope(runner_dir)?
            .context("Missing persisted ownership for the reattached listener")?;
        if !identity.is_current().await? {
            return Ok(None);
        }
        anyhow::ensure!(
            runtime_scope_member(runner_dir, pid, &scope).await?,
            "Reattached listener ownership changed"
        );
        if !identity.is_current().await? {
            return Ok(None);
        }
    }
    #[cfg(windows)]
    if let Some(identity) = identity {
        let scope = read_native_run_scope(runner_dir)?
            .context("Missing persisted ownership for the reattached listener")?;
        let Some(job) = windows_job::Job::open_committed(&scope)? else {
            return Ok(None);
        };
        if !identity.is_current().await? {
            return Ok(None);
        }
        anyhow::ensure!(
            job.contains(pid)?,
            "Reattached listener is outside its persisted Windows Job"
        );
        if !identity.is_current().await? {
            return Ok(None);
        }
    }
    Ok(identity)
}

#[cfg(target_os = "linux")]
fn linux_birth_from_stat(contents: &str) -> Result<Option<u64>> {
    let (_, tail) = contents
        .rsplit_once(')')
        .context("Invalid Linux process stat")?;
    let mut fields = tail.split_whitespace();
    let state = fields.next().context("Missing process state")?;
    if matches!(state, "Z" | "X" | "x") {
        return Ok(None);
    }
    // Field 22, starttime, is in kernel clock ticks, not wall-clock seconds.
    Ok(Some(
        fields
            .nth(18)
            .context("Missing process birth ticks")?
            .parse()?,
    ))
}

#[cfg(target_os = "linux")]
fn native_process_birth(pid: u32) -> Result<Option<u64>> {
    match std::fs::read(format!("/proc/{pid}/stat")) {
        // Linux comm is an arbitrary byte string. Only the numeric suffix
        // is parsed, so a non-UTF-8 executable name cannot break recovery.
        Ok(contents) => linux_birth_from_stat(&String::from_utf8_lossy(&contents)),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).context("Cannot inspect Linux process birth"),
    }
}

#[cfg(target_os = "macos")]
fn native_process_birth(pid: u32) -> Result<Option<u64>> {
    Ok(macos_identity::Identity::read(pid)?.map(|identity| identity.unique_id()))
}

#[cfg(windows)]
fn native_process_birth(pid: u32) -> Result<Option<u64>> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE,
    };

    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(error).context("Cannot open process creation identity");
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => return Ok(None),
        WAIT_TIMEOUT => {}
        _ => return Err(std::io::Error::last_os_error().into()),
    }
    let mut created: FILETIME = unsafe { std::mem::zeroed() };
    let mut exited = created;
    let mut kernel = created;
    let mut user = created;
    if unsafe {
        GetProcessTimes(
            handle.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .context("Cannot read process creation identity");
    }
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => Ok(None),
        WAIT_TIMEOUT => Ok(Some(
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
        )),
        _ => Err(std::io::Error::last_os_error().into()),
    }
}

impl ProcessIdentity {
    pub async fn is_current(self) -> Result<bool> {
        tokio::task::spawn_blocking(move || Ok(native_process_birth(self.pid)? == Some(self.birth)))
            .await
            .context("Native process birth inspection failed")?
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
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Cannot inspect unreaped Unix child {pid}"));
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
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    // Darwin killpg1 returns EPERM for an existing group containing
    // only zombies, not just for a genuine permission denial. The
    // unreaped root reserves the group ID. Only accept that result
    // after proving the root exited and no live group member remains.
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(libc::EPERM)
        && unix_child_exited_unreaped(pid)?
        && !unix_session_live_members(pid)?.0
    {
        return Ok(());
    }
    Err(error).with_context(|| format!("Cannot signal owned Unix process group {group}"))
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
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue
            }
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
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid <= 0 || pid as u32 == leader {
            continue;
        }
        let stat = entry.path().join("stat");
        let read_member = || -> Result<bool> {
            match std::fs::read(&stat) {
                Ok(bytes) => {
                    let (live, group, session) =
                        linux_stat_group(&String::from_utf8_lossy(&bytes))?;
                    Ok(live && session == leader && group != leader)
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(libc::ESRCH) =>
                {
                    Ok(false)
                }
                Err(error) => Err(error.into()),
            }
        };
        if !read_member()? {
            continue;
        }
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(error).context("Cannot pin owned session member");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        if !read_member()? {
            continue;
        }
        if unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        } < 0
        {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error.into());
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn unix_session_live_members(leader: u32) -> Result<(bool, bool)> {
    use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let mut group_live = false;
    let mut other_group_live = false;
    for (pid, process) in system.processes() {
        let pid = pid.as_u32();
        if pid == leader || process.status() == ProcessStatus::Zombie {
            continue;
        }
        let pid = i32::try_from(pid)?;
        let session = unsafe { libc::getsid(pid) };
        if session < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(error.into());
        }
        if session as u32 != leader {
            continue;
        }
        let group = unsafe { libc::getpgid(pid) };
        if group < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(error.into());
        }
        if group as u32 == leader {
            group_live = true;
        } else {
            other_group_live = true;
        }
    }
    Ok((group_live, other_group_live))
}

#[cfg(unix)]
pub async fn supervise_owned_unix_group(
    child: &mut tokio::process::Child,
    stop: &tokio::sync::Notify,
    runner_id: &str,
) -> Result<std::process::ExitStatus> {
    supervise_owned_unix_group_with_runtime(child, stop, runner_id, None).await
}

#[cfg(unix)]
async fn supervise_owned_unix_group_with_runtime(
    child: &mut tokio::process::Child,
    stop: &tokio::sync::Notify,
    runner_id: &str,
    runtime: Option<&NativeRunScope>,
) -> Result<std::process::ExitStatus> {
    use std::time::{Duration, Instant};
    #[cfg(target_os = "linux")]
    let _ = runtime;

    let pid = child.id().context("Missing Unix child PID")?;
    let mut stopping = false;
    let mut graceful_at = None;
    #[cfg(target_os = "macos")]
    let mut last_lineage_scan: Option<Instant> = None;
    loop {
        #[cfg(target_os = "macos")]
        if let Some(ownership) = runtime {
            if last_lineage_scan.is_none_or(|last| last.elapsed() >= Duration::from_secs(1)) {
                let directory = ownership
                    .path
                    .parent()
                    .context("Missing native runtime directory")?
                    .to_owned();
                let scope = ownership.id.clone();
                let observation = tokio::task::spawn_blocking(move || {
                    macos_lineage::observe(&directory, &scope).map(|_| ())
                })
                .await;
                match observation {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(%runner_id, %error, "Darwin lineage observation unavailable");
                        #[cfg(test)]
                        eprintln!("Darwin lineage observation unavailable: {error:#}");
                    }
                    Err(error) => {
                        tracing::warn!(%runner_id, %error, "Darwin lineage observation task failed")
                    }
                }
                // A failed observation must not prevent signalling the
                // directly owned session; later lineage cleanup still
                // has to succeed before we release durable ownership.
                last_lineage_scan = Some(Instant::now());
            }
        }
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
                    let signal = if graceful_at
                        .is_some_and(|start| start.elapsed() >= Duration::from_secs(5))
                    {
                        libc::SIGKILL
                    } else {
                        libc::SIGTERM
                    };
                    tokio::task::spawn_blocking(move || signal_other_session_groups(pid, signal))
                        .await??;
                    return Ok(false);
                }
                #[cfg(target_os = "macos")]
                {
                    let signal = if graceful_at
                        .is_some_and(|start| start.elapsed() >= Duration::from_secs(5))
                    {
                        libc::SIGKILL
                    } else {
                        libc::SIGTERM
                    };
                    tokio::task::spawn_blocking(move || {
                        macos_identity::signal_other_session_groups(pid, signal)
                    })
                    .await??;
                    return Ok(false);
                }
            }
            if exited && !live {
                // Cover members created during the process-table snapshot.
                signal_owned_unix_group(pid, libc::SIGKILL)?;
                let (live, outside_group) =
                    tokio::task::spawn_blocking(move || unix_session_live_members(pid)).await??;
                return Ok(!live && !outside_group);
            }
            Ok(false)
        }
        .await;
        match cleanup {
            Ok(true) => return child.wait().await.context("Cannot reap Unix runner leader"),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%runner_id, %error, "Owned Unix process group cleanup unconfirmed");
                #[cfg(test)]
                eprintln!("Owned Unix process group cleanup unconfirmed: {error:#}");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            _ = stop.notified() => { stopping = true; }
        }
    }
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
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ensure_script_containment_clear(runner_dir),
        Err(error) => Err(error).context("Cannot inspect native script ownership marker"),
    }
}

const NATIVE_RUN_SCOPE: &str = ".homerun-native-run-scope";
const NATIVE_LEGACY_MIGRATION: &str = ".homerun-native-migration";

fn migration_status(directory: &Path) -> Result<Option<String>> {
    let path = directory.join(NATIVE_LEGACY_MIGRATION);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => anyhow::ensure!(
            meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= 64,
            "Invalid native migration record"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let status = std::fs::read_to_string(path)?;
    anyhow::ensure!(
        matches!(status.as_str(), "pending-v1\n" | "confirmed-v1\n"),
        "Invalid native migration status"
    );
    Ok(Some(status))
}

fn ensure_legacy_native_clear(directory: &Path) -> Result<()> {
    anyhow::ensure!(migration_status(directory)?.as_deref() != Some("pending-v1\n"),
        "Legacy native ownership is unconfirmed in {}; stop the previous runner and all its job processes, then explicitly confirm migration in {}",
        directory.display(), NATIVE_LEGACY_MIGRATION);
    Ok(())
}

/// Older active snapshots contain no durable tree identity. An empty
/// executable-name scan cannot establish that their descendants are gone.
pub async fn prepare_legacy_native_migration(
    directory: &Path,
    previous_activity: bool,
) -> Result<()> {
    ensure_legacy_native_clear(directory)?;
    if read_native_run_scope(directory)?.is_some() || migration_status(directory)?.is_some() {
        return Ok(());
    }
    let identities = discover_runner_processes(directory).await?;
    if previous_activity || !identities.is_empty() {
        std::fs::create_dir_all(directory)?;
        crate::persistence::atomic_write(
            &directory.join(NATIVE_LEGACY_MIGRATION),
            b"pending-v1\n",
            Some(0o600),
        )?;
        ensure_legacy_native_clear(directory)?;
    }
    Ok(())
}
#[cfg(unix)]
const PROCESS_SCOPE_ENV: &str = "HOMERUN_PROCESS_SCOPE";

/// A durable per-launch record is created before spawning, not after a PID
/// has already become visible. It is not a security boundary against a job
/// running under the same account.
struct NativeRunScope {
    path: std::path::PathBuf,
    id: String,
}

impl NativeRunScope {
    fn begin(directory: &Path) -> Result<Self> {
        use std::io::Write;
        ensure_native_script_clear(directory)?;
        ensure_legacy_native_clear(directory)?;
        #[cfg(target_os = "linux")]
        native_cgroup::ensure_no_record(directory, native_cgroup::Kind::Runtime)?;
        #[cfg(target_os = "macos")]
        macos_lineage::ensure_no_record(directory)?;
        let path = directory.join(NATIVE_RUN_SCOPE);
        let id = uuid::Uuid::new_v4().to_string();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .context("Previous native runtime ownership is unresolved")?;
        file.write_all(id.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        std::fs::File::open(directory)?.sync_all()?;
        Ok(Self { path, id })
    }

    /// Only call this when no child was ever launched or its entire
    /// ownership has been conclusively cleaned. An admission failure must
    /// not certify an older, unrelated legacy migration.
    fn abandon_unstarted(&self) -> Result<()> {
        let directory = self
            .path
            .parent()
            .context("Missing native ownership directory")?;
        anyhow::ensure!(
            read_native_run_scope(directory)?.as_deref() == Some(self.id.as_str()),
            "Native runtime ownership changed during admission rollback"
        );
        // The reservation itself belongs to the new ownership protocol.
        // Persist that fact before removal so a saved Error/desired-running
        // snapshot cannot be mistaken for an unknown pre-protocol runtime.
        // NativeRunScope::begin refuses a pending legacy migration.
        crate::persistence::atomic_write(
            &directory.join(NATIVE_LEGACY_MIGRATION),
            b"confirmed-v1\n",
            Some(0o600),
        )?;
        std::fs::remove_file(&self.path)?;
        crate::persistence::sync_parent(&self.path)
    }

    fn complete(&self) -> Result<()> {
        let directory = self
            .path
            .parent()
            .context("Missing native ownership directory")?;
        let current = read_native_run_scope(directory)?;
        match current.as_deref() {
            Some(id) if id == self.id => {
                // Commit the migration/version stamp before removing active
                // ownership. A crash between the two cannot lose the scope.
                crate::persistence::atomic_write(
                    &directory.join(NATIVE_LEGACY_MIGRATION),
                    b"confirmed-v1\n",
                    Some(0o600),
                )?;
                std::fs::remove_file(&self.path)?;
            }
            None => {}
            _ => anyhow::bail!("Native runtime ownership changed during cleanup"),
        }
        #[cfg(unix)]
        std::fs::File::open(directory)?.sync_all()?;
        Ok(())
    }
}

fn read_native_run_scope(directory: &Path) -> Result<Option<String>> {
    let path = directory.join(NATIVE_RUN_SCOPE);
    #[cfg(windows)]
    {
        read_scope_record_with_prefix(&path, "windows-job-v1:")
    }
    #[cfg(unix)]
    {
        read_scope_record(&path)
    }
}

#[cfg(unix)]
fn read_scope_record(path: &Path) -> Result<Option<String>> {
    read_scope_record_with_prefix(path, "")
}

fn read_scope_record_with_prefix(path: &Path, prefix: &str) -> Result<Option<String>> {
    use std::io::Read;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => anyhow::ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "Invalid native ownership record"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut id = String::new();
    std::fs::File::open(path)?
        .take(128)
        .read_to_string(&mut id)?;
    let raw = if prefix.is_empty() {
        id.as_str()
    } else {
        id.strip_prefix(prefix).unwrap_or(&id)
    };
    let parsed =
        uuid::Uuid::parse_str(raw).context("Invalid native runtime ownership identifier")?;
    anyhow::ensure!(
        parsed.to_string() == raw,
        "Noncanonical native runtime ownership identifier"
    );
    Ok(Some(id))
}

#[cfg(target_os = "linux")]
fn environment_contains_scope(bytes: &[u8], id: &str) -> bool {
    let expected = format!("{PROCESS_SCOPE_ENV}={id}");
    bytes
        .split(|byte| *byte == 0)
        .any(|entry| entry == expected.as_bytes())
}

#[cfg(target_os = "linux")]
fn linux_scope_member(pid: u32, id: &str) -> Result<bool> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    if pid == 0 || pid == std::process::id() {
        return Ok(false);
    }
    let directory = format!("/proc/{pid}");
    // Only inspect environments owned by the daemon's effective user.
    // Processes changing credentials or dumpability are outside this
    // environment-marker recovery contract.
    match std::fs::metadata(&directory) {
        Ok(meta) if meta.uid() != unsafe { libc::geteuid() } => return Ok(false),
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(error.into()),
    }
    let path = format!("{directory}/environ");
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        // Unrelated processes may be inaccessible. An inaccessible recognised
        // runner is rejected separately; no signal is sent without a match.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    match file.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes) {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(error.into()),
    }
    // Never use a partial environment as a positive match.
    if bytes.len() > 4 * 1024 * 1024 {
        return Ok(false);
    }
    Ok(environment_contains_scope(&bytes, id))
}

#[cfg(target_os = "linux")]
fn signal_linux_scope(id: &str, signal: i32) -> Result<bool> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let mut found = false;
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if !linux_scope_member(pid, id)? {
            continue;
        }
        let pid = i32::try_from(pid)?;
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(error).context("Cannot pin native scope member");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        if !linux_scope_member(pid as u32, id)? {
            continue;
        }
        // The pidfd still refers to the original process if the numeric PID
        // subsequently exits or is reused.
        if unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        } < 0
        {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(error).context("Cannot terminate native scope member");
        }
        found = true;
    }
    Ok(found)
}

#[cfg(target_os = "linux")]
async fn cleanup_linux_scope(id: &str) -> Result<()> {
    use std::time::Duration;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut empty = 0;
    loop {
        let scope = id.to_owned();
        let found = tokio::task::spawn_blocking(move || signal_linux_scope(&scope, libc::SIGKILL))
            .await
            .context("Native scope inspection failed")??;
        empty = if found { 0 } else { empty + 1 };
        if empty == 2 {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "Native scope cleanup remains unconfirmed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// Darwin has no pidfd equivalent in its public POSIX interface. The
// identity-bound libproc signal operation is available on recent macOS,
// but is not a stable SDK contract. Resolve it at runtime and never fall
// back to kill(numeric_pid) when a process is not our unreaped child.
#[cfg(target_os = "macos")]
mod macos_identity {
    use anyhow::{Context, Result};
    use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

    // XNU bsd/sys/proc_info.h: PROC_PIDUNIQIDENTIFIERINFO (17).
    // Only the unique ID and generation fields are consumed.
    #[repr(C)]
    struct UniqueInfo {
        executable_uuid: [u8; 16],
        unique_id: u64,
        parent_unique_id: u64,
        generation: i32,
        reserved: u32,
        reserved_tail: [u64; 2],
    }

    type SignalFn = unsafe extern "C" fn(*mut [u32; 8], libc::c_int) -> libc::c_int;

    pub(super) fn signal_api() -> Option<SignalFn> {
        let symbol =
            unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"proc_signal_with_audittoken".as_ptr()) };
        if symbol.is_null() {
            None
        } else {
            // The libproc wrapper takes audit_token_t* (eight uint32_t words)
            // and returns zero or a positive errno value.
            Some(unsafe { std::mem::transmute::<*mut libc::c_void, SignalFn>(symbol) })
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Identity {
        pid: u32,
        unique_id: u64,
        parent_unique_id: u64,
        generation: u32,
    }

    impl Identity {
        pub(super) fn unique_id(self) -> u64 {
            self.unique_id
        }
        pub(super) fn parent_unique_id(self) -> u64 {
            self.parent_unique_id
        }
        pub(super) fn pid(self) -> u32 {
            self.pid
        }

        pub(super) fn read(pid: u32) -> Result<Option<Self>> {
            Self::read_impl(pid, false)
        }

        // Only the owner of the unreaped root uses this variant. Darwin's
        // proc_pidinfo unique-identity flavor accepts arg=1 to find zombies.
        pub(super) fn read_owned_root(pid: u32) -> Result<Option<Self>> {
            Self::read_impl(pid, true)
        }

        fn read_impl(pid: u32, include_zombie: bool) -> Result<Option<Self>> {
            let raw = i32::try_from(pid)?;
            anyhow::ensure!(raw > 0, "Invalid native process ID");
            let mut info: UniqueInfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<UniqueInfo>() as i32;
            let received = unsafe {
                libc::proc_pidinfo(
                    raw,
                    17,
                    if include_zombie { 1 } else { 0 },
                    (&mut info as *mut UniqueInfo).cast(),
                    size,
                )
            };
            if received == size {
                anyhow::ensure!(info.unique_id != 0, "Missing Darwin process unique ID");
                return Ok(Some(Self {
                    pid,
                    unique_id: info.unique_id,
                    parent_unique_id: info.parent_unique_id,
                    generation: info.generation as u32,
                }));
            }
            if received == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    return Ok(None);
                }
                return Err(error).context("Cannot inspect Darwin process generation");
            }
            anyhow::bail!("Unexpected Darwin process identity record size: {received}");
        }

        #[cfg(test)]
        pub(super) fn with_wrong_generation_for_test(mut self) -> Self {
            self.generation = self.generation.wrapping_add(1);
            self
        }

        pub(super) fn signal(self, signal: i32) -> Result<bool> {
            let send = signal_api()
                .context("Identity-bound signalling is unavailable on this macOS version")?;
            // XNU checks the PID and its generation while holding the target
            // reference. Other audit-token words are not used for selection.
            let mut token = [0_u32; 8];
            token[5] = self.pid;
            token[7] = self.generation;
            let result = unsafe { send(&mut token, signal) };
            match result {
                0 => Ok(true),
                libc::ESRCH => Ok(false),
                code => Err(std::io::Error::from_raw_os_error(code))
                    .context("Identity-bound Darwin signal failed"),
            }
        }
    }

    fn session_member(pid: u32, leader: u32) -> Result<bool> {
        if pid == 0 || pid == leader || pid == std::process::id() {
            return Ok(false);
        }
        let raw = i32::try_from(pid)?;
        let session = unsafe { libc::getsid(raw) };
        if session < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(false);
            }
            return Err(error.into());
        }
        if session as u32 != leader {
            return Ok(false);
        }
        let group = unsafe { libc::getpgid(raw) };
        if group < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(false);
            }
            return Err(error.into());
        }
        Ok(group as u32 != leader)
    }

    pub(super) fn signal_other_session_groups(leader: u32, signal: i32) -> Result<()> {
        // The caller still owns the unreaped session leader. Check membership
        // between two generation reads, then ask the kernel to signal exactly
        // that generation, not a newly allocated numeric PID or group.
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        for (pid, process) in system.processes() {
            let pid = pid.as_u32();
            if process.status() == ProcessStatus::Zombie || !session_member(pid, leader)? {
                continue;
            }
            let Some(identity) = Identity::read(pid)? else {
                continue;
            };
            if !session_member(pid, leader)? || Identity::read(pid)? != Some(identity) {
                continue;
            }
            identity.signal(signal)?;
        }
        Ok(())
    }

    fn marker_matches(process: &sysinfo::Process, scope: &str) -> bool {
        let expected = format!("{}={scope}", super::PROCESS_SCOPE_ENV);
        process.status() != ProcessStatus::Zombie
            && process
                .environ()
                .iter()
                .any(|entry| entry == std::ffi::OsStr::new(&expected))
    }

    pub(super) fn scoped_identity(pid: u32, scope: &str) -> Result<Option<Identity>> {
        if pid == 0 || pid == std::process::id() {
            return Ok(None);
        }
        let Some(identity) = Identity::read(pid)? else {
            return Ok(None);
        };
        let key = Pid::from_u32(pid);
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[key]),
            true,
            ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
        );
        if system
            .process(key)
            .is_none_or(|process| !marker_matches(process, scope))
        {
            return Ok(None);
        }
        if Identity::read(pid)? != Some(identity) {
            return Ok(None);
        }
        Ok(Some(identity))
    }

    pub(super) fn signal_scope(scope: &str, signal: i32) -> Result<bool> {
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
        );
        anyhow::ensure!(
            system.process(Pid::from_u32(std::process::id())).is_some(),
            "Darwin process enumeration did not include the current daemon"
        );
        let mut found = false;
        for (pid, process) in system.processes() {
            if pid.as_u32() == std::process::id() || !marker_matches(process, scope) {
                continue;
            }
            // Even a generation changed during lookup requires another pass.
            found = true;
            if let Some(identity) = scoped_identity(pid.as_u32(), scope)? {
                identity.signal(signal)?;
            }
        }
        Ok(found)
    }
}

#[cfg(target_os = "macos")]
async fn cleanup_macos_scope(id: &str) -> Result<()> {
    use std::time::Duration;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut empty = 0;
    loop {
        let scope = id.to_owned();
        let found = tokio::task::spawn_blocking(move || {
            macos_identity::signal_scope(&scope, libc::SIGKILL)
        })
        .await
        .context("Native macOS scope inspection failed")??;
        empty = if found { 0 } else { empty + 1 };
        if empty == 2 {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "Native macOS scope cleanup remains unconfirmed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_scope_member(pid: u32, scope: &str) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        linux_scope_member(pid, scope)
    }
    #[cfg(target_os = "macos")]
    {
        Ok(macos_identity::scoped_identity(pid, scope)?.is_some())
    }
}

/// Called only during startup under the daemon instance lock. A recovered
/// script's process cleanup is not proof that registration/removal succeeded.
pub(crate) fn ensure_script_containment_clear(directory: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    native_cgroup::ensure_no_record(directory, native_cgroup::Kind::Script)?;
    #[cfg(not(target_os = "linux"))]
    let _ = directory;
    Ok(())
}

pub(crate) fn ensure_native_script_admission(directory: &Path) -> Result<()> {
    ensure_native_script_clear(directory)?;
    ensure_legacy_native_clear(directory)?;
    ensure_script_containment_clear(directory)?;
    anyhow::ensure!(
        read_native_run_scope(directory)?.is_none(),
        "Native runtime ownership must be resolved before running a configuration script"
    );
    #[cfg(target_os = "linux")]
    native_cgroup::ensure_no_record(directory, native_cgroup::Kind::Runtime)?;
    #[cfg(target_os = "macos")]
    macos_lineage::ensure_no_record(directory)?;
    Ok(())
}

pub async fn recover_pending_native_script(runner_dir: &Path) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let marker = runner_dir.join(NATIVE_SCRIPT_PENDING);
        if let Some(scope) = read_scope_record(&marker)
            .context("Pending native script ownership is not verifiable; inspect its processes before clearing the marker")?
        {
            #[cfg(target_os = "linux")]
            {
                native_cgroup::cleanup(runner_dir, &scope, native_cgroup::Kind::Script).await?;
                cleanup_linux_scope(&scope).await?;
            }
            #[cfg(target_os = "macos")]
            cleanup_macos_scope(&scope).await?;
        }
    }
    ensure_script_containment_clear(runner_dir)?;
    // Preserve the marker even after process cleanup. The caller must not
    // repeat an operation whose registration outcome is unknown.
    ensure_native_script_clear(runner_dir)
}

#[cfg(unix)]
async fn runtime_scope_member(directory: &Path, pid: u32, scope: &str) -> Result<bool> {
    let directory = directory.to_owned();
    let scope = scope.to_owned();
    tokio::task::spawn_blocking(move || runtime_scope_member_blocking(&directory, pid, &scope))
        .await
        .context("Native ownership inspection task failed")?
}

#[cfg(unix)]
fn runtime_scope_member_blocking(directory: &Path, pid: u32, scope: &str) -> Result<bool> {
    #[cfg(target_os = "linux")]
    if native_cgroup::member(directory, scope, pid)? == Some(true) {
        return Ok(true);
    }
    #[cfg(target_os = "macos")]
    if macos_lineage::member(directory, scope, pid)? {
        return Ok(true);
    }
    native_scope_member(pid, scope)
}

pub async fn kill_orphaned_processes(runner_dir: &Path) -> Result<()> {
    ensure_native_script_clear(runner_dir)?;
    ensure_legacy_native_clear(runner_dir)?;
    let identities = discover_runner_processes(runner_dir).await?;
    let Some(scope) = read_native_run_scope(runner_dir)? else {
        #[cfg(target_os = "linux")]
        native_cgroup::ensure_no_record(runner_dir, native_cgroup::Kind::Runtime)?;
        #[cfg(target_os = "macos")]
        macos_lineage::ensure_no_record(runner_dir)?;
        if !identities.is_empty() && migration_status(runner_dir)?.is_none() {
            crate::persistence::atomic_write(
                &runner_dir.join(NATIVE_LEGACY_MIGRATION),
                b"pending-v1\n",
                Some(0o600),
            )?;
            ensure_legacy_native_clear(runner_dir)?;
        }
        anyhow::ensure!(identities.is_empty(), "Legacy native processes remain in {}; ownership cannot be proven, stop the runner and its jobs externally before retrying", runner_dir.display());
        return Ok(());
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // A path/name match alone never authorizes termination.
        #[cfg(target_os = "macos")]
        anyhow::ensure!(supports_live_native_reattachment() || macos_lineage::has_record(runner_dir)?,
            "Previous macOS runtime ownership cannot be recovered on this system; independently confirm cleanup before clearing its record");
        for identity in identities {
            if identity.is_current().await?
                && !runtime_scope_member(runner_dir, identity.pid, &scope).await?
            {
                anyhow::bail!(
                    "Unverified legacy native process {} remains in {}",
                    identity.pid,
                    runner_dir.display()
                );
            }
        }
        #[cfg(target_os = "linux")]
        {
            native_cgroup::cleanup(runner_dir, &scope, native_cgroup::Kind::Runtime).await?;
            cleanup_linux_scope(&scope).await?;
        }
        #[cfg(target_os = "macos")]
        {
            macos_lineage::cleanup(runner_dir, &scope).await?;
            cleanup_macos_scope(&scope).await?;
            finish_macos_lineage(runner_dir, &scope).await?;
        }
        anyhow::ensure!(
            discover_runner_processes(runner_dir).await?.is_empty(),
            "Runner processes remain in {}",
            runner_dir.display()
        );
        NativeRunScope {
            path: runner_dir.join(NATIVE_RUN_SCOPE),
            id: scope,
        }
        .complete()
    }
    #[cfg(windows)]
    {
        let job = windows_job::Job::open_committed(&scope)?;
        if let Some(job) = job {
            for identity in identities {
                if identity.is_current().await? && !job.contains(identity.pid)? {
                    anyhow::bail!(
                        "Unverified legacy process {} remains outside the owned Job",
                        identity.pid
                    );
                }
            }
            job.terminate().await?;
        } else {
            // Only a committed Job record is eligible for this path. Before
            // assignment the record has the old plain UUID format and is
            // deliberately not considered evidence of cleanup.
            anyhow::ensure!(
                identities.is_empty(),
                "Recognised native processes remain without their recorded Windows Job"
            );
        }
        anyhow::ensure!(
            discover_runner_processes(runner_dir).await?.is_empty(),
            "Runner processes remain in {}",
            runner_dir.display()
        );
        NativeRunScope {
            path: runner_dir.join(NATIVE_RUN_SCOPE),
            id: scope,
        }
        .complete()
    }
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
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        time::Duration,
    };
    use windows_sys::Win32::{
        Foundation::{
            LocalFree, SetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
            ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
        Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD,
                THREADENTRY32,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
                JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
                OpenJobObjectW, QueryInformationJobObject, SetInformationJobObject,
                TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
            SystemServices::{JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE},
            Threading::{
                GetProcessIdOfThread, OpenProcess, OpenThread, ResumeThread, WaitForSingleObject,
                CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE,
                PROCESS_TERMINATE, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
            },
        },
    };

    fn owned(handle: HANDLE) -> Result<OwnedHandle> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    pub(super) struct Job(OwnedHandle);

    const COMMITTED_PREFIX: &str = "windows-job-v1:";

    fn job_name(scope: &str) -> Result<Vec<u16>> {
        let uuid = uuid::Uuid::parse_str(scope).context("Invalid Windows Job scope")?;
        anyhow::ensure!(uuid.to_string() == scope, "Noncanonical Windows Job scope");
        let sid = crate::platform::ipc::current_user_sid()?;
        Ok(format!("Global\\HomeRun.Job.{sid}.{scope}")
            .encode_utf16()
            .chain([0])
            .collect())
    }

    fn create_named(scope: &str) -> Result<OwnedHandle> {
        let name = job_name(scope)?;
        let sid = crate::platform::ipc::current_user_sid()?;
        let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid})")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let raw = unsafe {
            SetLastError(0);
            CreateJobObjectW(&attributes, name.as_ptr())
        };
        let error = std::io::Error::last_os_error();
        unsafe {
            LocalFree(descriptor);
        }
        if raw.is_null() {
            return Err(error.into());
        }
        let handle = owned(raw)?;
        anyhow::ensure!(
            error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32),
            "Windows Job name already exists"
        );
        Ok(handle)
    }

    impl Job {
        fn new(scope: Option<&str>) -> Result<Self> {
            let handle = match scope {
                Some(scope) => create_named(scope)?,
                None => owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?,
            };
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if unsafe {
                SetInformationJobObject(
                    handle.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of_val(&limits) as u32,
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(Self(handle))
        }

        pub(super) fn open_committed(record: &str) -> Result<Option<Self>> {
            let scope = record.strip_prefix(COMMITTED_PREFIX)
                .context("Legacy or interrupted Windows Job assignment is unconfirmed; stop the old runner and independently confirm cleanup before clearing its record")?;
            Self::open(scope)
        }

        fn open(scope: &str) -> Result<Option<Self>> {
            let name = job_name(scope)?;
            let raw = unsafe {
                OpenJobObjectW(JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE, 0, name.as_ptr())
            };
            if raw.is_null() {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                    return Ok(None);
                }
                return Err(error).context("Cannot reopen owned Windows Job");
            }
            let job = Self(owned(raw)?);
            // Reject a substituted Job without the containment contract.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            if unsafe {
                QueryInformationJobObject(
                    job.0.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of_val(&limits) as u32,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            anyhow::ensure!(
                limits.BasicLimitInformation.LimitFlags == JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                "Reopened Windows Job lacks the expected containment policy"
            );
            Ok(Some(job))
        }

        fn contains_handle(&self, process: HANDLE) -> Result<bool> {
            let mut member = 0;
            if unsafe { IsProcessInJob(process, self.0.as_raw_handle(), &mut member) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(member != 0)
        }

        pub(super) fn contains(&self, pid: u32) -> Result<bool> {
            let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if raw.is_null() {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                    return Ok(false);
                }
                return Err(error).context("Cannot inspect Windows Job member");
            }
            self.contains_handle(owned(raw)?.as_raw_handle())
        }

        fn assign(&self, pid: u32) -> Result<()> {
            let process =
                owned(unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) })?;
            if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process.as_raw_handle()) }
                == 0
            {
                return Err(std::io::Error::last_os_error())
                    .context("Cannot assign suspended runner to owned Job");
            }
            Ok(())
        }

        fn resume(&self, pid: u32) -> Result<()> {
            let process = owned(unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    pid,
                )
            })?;
            anyhow::ensure!(
                self.contains_handle(process.as_raw_handle())?,
                "Suspended root is not in the owned Job"
            );
            anyhow::ensure!(
                unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_TIMEOUT,
                "Suspended root has exited"
            );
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
            let thread = owned(unsafe {
                OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    0,
                    thread_id.context("Missing suspended runner thread")?,
                )
            })?;
            anyhow::ensure!(
                unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } == pid,
                "Suspended runner thread identity changed"
            );
            let previous = unsafe { ResumeThread(thread.as_raw_handle()) };
            anyhow::ensure!(
                previous == 1,
                "Cannot resume owned runner thread (suspend count {previous})"
            );
            Ok(())
        }

        pub(super) fn active(&self) -> Result<u32> {
            let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION =
                unsafe { std::mem::zeroed() };
            if unsafe {
                QueryInformationJobObject(
                    self.0.as_raw_handle(),
                    JobObjectBasicAccountingInformation,
                    (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    std::mem::size_of_val(&accounting) as u32,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(accounting.ActiveProcesses)
        }

        pub(super) async fn terminate(&self) -> Result<()> {
            if self.active()? == 0 {
                return Ok(());
            }
            if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                if self.active()? == 0 {
                    return Ok(());
                }
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "Owned Job still has active processes"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    fn spawn_suspended(
        command: &mut tokio::process::Command,
        scope: Option<&str>,
        preserve: bool,
    ) -> Result<super::OwnedChild> {
        let job = Job::new(scope)?;
        spawn_in_job(command, job, preserve)
    }

    fn spawn_in_job(
        command: &mut tokio::process::Command,
        job: Job,
        preserve: bool,
    ) -> Result<super::OwnedChild> {
        command
            .creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP)
            .kill_on_drop(!preserve);
        let mut child = command.spawn()?;
        if let Err(error) = job.assign(child.id().context("Missing suspended runner PID")?) {
            let _ = child.start_kill();
            return Err(error);
        }
        Ok(super::OwnedChild {
            child,
            job,
            runtime: None,
        })
    }

    pub(super) fn spawn(command: &mut tokio::process::Command) -> Result<super::OwnedChild> {
        let mut owned = spawn_suspended(command, None, false)?;
        if let Err(error) = owned
            .job
            .resume(owned.id().context("Missing suspended root")?)
        {
            let _ = owned.start_kill();
            return Err(error);
        }
        Ok(owned)
    }

    pub(super) async fn spawn_runtime(
        command: &mut tokio::process::Command,
        mut ownership: super::NativeRunScope,
        preserve: bool,
    ) -> Result<super::OwnedChild> {
        use tokio::io::AsyncReadExt;
        let job = match Job::new(Some(&ownership.id)) {
            Ok(job) => job,
            Err(error) => {
                ownership.abandon_unstarted()?;
                return Err(error);
            }
        };
        command
            .creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP)
            .kill_on_drop(!preserve);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                ownership.abandon_unstarted()?;
                return Err(error.into());
            }
        };
        let pid = child.id().context("Missing suspended root")?;
        if let Err(error) = job.assign(pid) {
            // The unassigned root was never resumed. Only release the record
            // after its exit is observed, not merely after start_kill.
            child
                .start_kill()
                .context("Cannot terminate unassigned suspended root")?;
            tokio::time::timeout(Duration::from_secs(10), child.wait())
                .await
                .context("Unassigned suspended root termination unconfirmed")??;
            ownership.abandon_unstarted()?;
            return Err(error);
        }
        let mut owned = super::OwnedChild {
            child,
            job,
            runtime: None,
        };
        let scope = ownership.id.clone();
        let result: Result<()> = async {
            // Publish only after assignment and before allowing the root to
            // run. A crash before this commit remains explicitly uncertain.
            anyhow::ensure!(
                super::read_native_run_scope(
                    ownership
                        .path
                        .parent()
                        .context("Missing ownership parent")?
                )?
                .as_deref()
                    == Some(scope.as_str()),
                "Windows runtime ownership changed before assignment commit"
            );
            let committed = format!("{COMMITTED_PREFIX}{scope}");
            crate::persistence::atomic_write(&ownership.path, committed.as_bytes(), Some(0o600))?;
            ownership.id = committed;
            if preserve {
                let mut guardian_command = tokio::process::Command::new(std::env::current_exe()?);
                // The independent keeper needs no application credentials.
                guardian_command.env_clear();
                if let Some(system_root) = std::env::var_os("SystemRoot") {
                    guardian_command.env("SystemRoot", system_root);
                }
                let mut guardian = guardian_command
                    .arg("--native-job-guardian")
                    .arg(&scope)
                    .arg(pid.to_string())
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(false)
                    .spawn()
                    .context("Cannot launch independent Windows Job guardian")?;
                let mut ready = guardian
                    .stdout
                    .take()
                    .context("Missing guardian handshake")?;
                let mut reply = [0; 6];
                tokio::time::timeout(Duration::from_secs(8), ready.read_exact(&mut reply))
                    .await
                    .context("Windows Job guardian did not acquire ownership")??;
                anyhow::ensure!(
                    &reply == b"READY\n",
                    "Invalid Windows Job guardian handshake"
                );
                anyhow::ensure!(
                    guardian.try_wait()?.is_none(),
                    "Windows Job guardian exited during admission"
                );
                // Do not wait for or kill the guardian on daemon shutdown.
            } else {
                owned.job.resume(pid)?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            // A successful Job termination confirms the entire assigned tree
            // is gone, including a root resumed by a guardian.
            if let Err(cleanup) = owned.job.terminate().await {
                return Err(error.context(format!("Windows Job cleanup unconfirmed: {cleanup:#}")));
            }
            ownership.abandon_unstarted()?;
            return Err(error);
        }
        owned.runtime = Some(ownership);
        Ok(owned)
    }

    pub(super) async fn guardian(scope: &str, pid: u32) -> Result<()> {
        use std::io::Write;
        let job = Job::open(scope)?.context("Windows Job no longer exists")?;
        let root = owned(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        })?;
        anyhow::ensure!(
            job.contains_handle(root.as_raw_handle())?,
            "Guardian root is outside the owned Job"
        );
        job.resume(pid)?;
        // Once the root is resumed, loss of the daemon's pipe must not
        // discard the last Job handle. The guardian still owns the tree.
        let mut output = std::io::stdout().lock();
        let _ = output.write_all(b"READY\n").and_then(|_| output.flush());
        drop(output);
        loop {
            match unsafe { WaitForSingleObject(root.as_raw_handle(), 0) } {
                WAIT_OBJECT_0 => return job.terminate().await,
                WAIT_TIMEOUT => {}
                _ => return Err(std::io::Error::last_os_error().into()),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[cfg(test)]
    #[tokio::test]
    async fn named_job_reopen_pins_only_assigned_processes() {
        let scope = uuid::Uuid::new_v4().to_string();
        let mut command = tokio::process::Command::new("cmd.exe");
        command.args(["/D", "/C", "ping -n 40 127.0.0.1 >NUL"]);
        let mut child = spawn_suspended(&mut command, Some(&scope), true).unwrap();
        let pid = child.id().unwrap();
        let other_handle = Job::open_committed(&format!("{COMMITTED_PREFIX}{scope}"))
            .unwrap()
            .unwrap();
        assert!(other_handle.contains(pid).unwrap());
        assert!(!other_handle.contains(std::process::id()).unwrap());
        assert!(Job::open_committed(&scope).is_err());
        other_handle.resume(pid).unwrap();
        // Releasing the original Job handle is equivalent to losing the
        // daemon's ownership; the independently opened handle remains live.
        drop(child.job);
        assert!(other_handle.active().unwrap() > 0);
        other_handle.terminate().await.unwrap();
        assert_eq!(other_handle.active().unwrap(), 0);
        assert!(!child.child.wait().await.unwrap().success());
    }
}

/// A child plus its platform ownership token. The Windows Job kills its
/// entire tree when the last handle closes (service mode has a guardian).
pub struct OwnedChild {
    child: tokio::process::Child,
    runtime: Option<NativeRunScope>,
    #[cfg(unix)]
    scope: String,
    #[cfg(target_os = "linux")]
    script_directory: Option<std::path::PathBuf>,
    #[cfg(windows)]
    job: windows_job::Job,
}

impl std::ops::Deref for OwnedChild {
    type Target = tokio::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.child
    }
}
impl std::ops::DerefMut for OwnedChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}

pub(crate) fn spawn_owned_scoped(
    command: &mut tokio::process::Command,
    scope: &str,
) -> Result<OwnedChild> {
    #[cfg(windows)]
    {
        let _ = scope;
        windows_job::spawn(command)
    }
    #[cfg(unix)]
    {
        command.env(PROCESS_SCOPE_ENV, scope);
        configure_process_group(command);
        Ok(OwnedChild {
            child: command.spawn()?,
            runtime: None,
            scope: scope.to_owned(),
            #[cfg(target_os = "linux")]
            script_directory: None,
        })
    }
}

pub fn spawn_owned(command: &mut tokio::process::Command) -> Result<OwnedChild> {
    spawn_owned_scoped(command, &uuid::Uuid::new_v4().to_string())
}

pub(crate) async fn spawn_owned_guarded_script(
    command: &mut tokio::process::Command,
    directory: &Path,
    scope: &str,
) -> Result<OwnedChild> {
    anyhow::ensure!(
        read_scope_record_with_prefix(&directory.join(NATIVE_SCRIPT_PENDING), "")?.as_deref()
            == Some(scope),
        "Native script ownership changed before spawn"
    );
    #[cfg(target_os = "linux")]
    {
        if let Err(error) =
            native_cgroup::prepare(command, directory, scope, native_cgroup::Kind::Script)
        {
            native_cgroup::cleanup(directory, scope, native_cgroup::Kind::Script).await?;
            return Err(error);
        }
        let mut child = match spawn_owned_scoped(command, scope) {
            Ok(child) => child,
            Err(error) => {
                native_cgroup::cleanup(directory, scope, native_cgroup::Kind::Script).await?;
                return Err(error);
            }
        };
        child.script_directory = Some(directory.to_owned());
        Ok(child)
    }
    #[cfg(not(target_os = "linux"))]
    {
        spawn_owned_scoped(command, scope)
    }
}

pub async fn spawn_owned_runtime(
    command: &mut tokio::process::Command,
    directory: &Path,
    preserve: bool,
) -> Result<OwnedChild> {
    let ownership = NativeRunScope::begin(directory)?;
    #[cfg(windows)]
    {
        windows_job::spawn_runtime(command, ownership, preserve).await
    }
    #[cfg(unix)]
    {
        let _ = preserve;
        #[cfg(target_os = "linux")]
        let prepared = native_cgroup::prepare(
            command,
            directory,
            &ownership.id,
            native_cgroup::Kind::Runtime,
        );
        #[cfg(target_os = "macos")]
        let prepared = {
            let directory = directory.to_owned();
            let scope = ownership.id.clone();
            tokio::task::spawn_blocking(move || macos_lineage::prepare(&directory, &scope))
                .await
                .context("Darwin lineage preparation task failed")?
        };
        if let Err(error) = prepared {
            rollback_unstarted_runtime(directory, &ownership).await?;
            return Err(error);
        }
        let mut child = match spawn_owned_scoped(command, &ownership.id) {
            Ok(child) => child,
            Err(error) => {
                rollback_unstarted_runtime(directory, &ownership).await?;
                return Err(error);
            }
        };
        #[cfg(target_os = "macos")]
        {
            let capture =
                match child.id() {
                    Some(pid) => {
                        let directory = directory.to_owned();
                        let scope = ownership.id.clone();
                        match tokio::task::spawn_blocking(move || {
                            macos_lineage::capture_root(&directory, &scope, pid)
                        })
                        .await
                        {
                            Ok(result) => result,
                            Err(error) => Err(anyhow::Error::from(error)
                                .context("Darwin root capture task failed")),
                        }
                    }
                    None => Err(anyhow::anyhow!("Missing native runtime root")),
                };
            if let Err(error) = capture {
                // A child has already been created. Stop the directly owned
                // session and keep the incomplete lineage record for review.
                let stop = tokio::sync::Notify::new();
                stop.notify_one();
                let cleanup = tokio::time::timeout(
                    std::time::Duration::from_secs(12),
                    supervise_owned_unix_group(&mut child.child, &stop, "native lineage admission"),
                )
                .await;
                if !matches!(cleanup, Ok(Ok(_))) {
                    tracing::warn!("Native lineage admission cleanup remains unconfirmed");
                }
                return Err(error.context(
                    "Cannot establish durable Darwin lineage; runtime ownership retained",
                ));
            }
        }
        child.runtime = Some(ownership);
        Ok(child)
    }
}

#[cfg(unix)]
async fn rollback_unstarted_runtime(directory: &Path, ownership: &NativeRunScope) -> Result<()> {
    // No executable has been admitted. Linux's pre-exec failure is reported
    // by spawn after the failed child is collected.
    #[cfg(target_os = "linux")]
    native_cgroup::cleanup(directory, &ownership.id, native_cgroup::Kind::Runtime).await?;
    #[cfg(target_os = "macos")]
    {
        let directory = directory.to_owned();
        let scope = ownership.id.clone();
        tokio::task::spawn_blocking(move || macos_lineage::rollback_unstarted(&directory, &scope))
            .await
            .context("Darwin lineage rollback task failed")??;
    }
    ownership.abandon_unstarted()
}

#[cfg(target_os = "macos")]
async fn finish_macos_lineage(directory: &Path, scope: &str) -> Result<()> {
    let directory = directory.to_owned();
    let scope = scope.to_owned();
    tokio::task::spawn_blocking(move || macos_lineage::finish(&directory, &scope))
        .await
        .context("Darwin lineage retirement task failed")?
}

#[cfg(windows)]
pub async fn run_native_job_guardian(scope: &str, pid: u32) -> Result<()> {
    windows_job::guardian(scope, pid).await
}

#[cfg(target_os = "linux")]
async fn supervise_delegated_cgroup(
    child: &mut tokio::process::Child,
    stop: &tokio::sync::Notify,
    directory: &Path,
    scope: &str,
    kind: native_cgroup::Kind,
) -> Result<std::process::ExitStatus> {
    use std::time::Duration;

    if let Some(pid) = child.id() {
        let mut stopping_at = None;
        loop {
            // Keep the leader unreaped while using its process-group ID.
            if unix_child_exited_unreaped(pid)?
                || stopping_at.is_some_and(|start: tokio::time::Instant| {
                    start.elapsed() >= Duration::from_secs(5)
                })
            {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                _ = stop.notified(), if stopping_at.is_none() => {
                    signal_owned_unix_group(pid, libc::SIGTERM)?;
                    stopping_at = Some(tokio::time::Instant::now());
                }
            }
        }
        // Stop the original group before draining the delegated tree,
        // including a root that moved out of the cgroup. Its unreaped
        // identity still anchors the group ID.
        if !unix_child_exited_unreaped(pid)? {
            signal_owned_unix_group(pid, libc::SIGKILL)?;
        }
        // The kernel owns the delegated tree, including detached and
        // unmarked descendants. No global session-table scan is required.
        native_cgroup::cleanup(directory, scope, kind).await?;
    } else {
        native_cgroup::cleanup(directory, scope, kind).await?;
    }
    tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .context("Delegated runtime root exit remains unconfirmed")?
        .context("Cannot reap delegated runtime root")
}

impl OwnedChild {
    pub async fn supervise(
        &mut self,
        stop: &tokio::sync::Notify,
        runner_id: &str,
    ) -> Result<std::process::ExitStatus> {
        #[cfg(unix)]
        let status = {
            #[cfg(target_os = "linux")]
            let status = {
                let location = if let Some(ownership) = self.runtime.as_ref() {
                    Some((
                        ownership
                            .path
                            .parent()
                            .context("Missing ownership directory")?,
                        native_cgroup::Kind::Runtime,
                    ))
                } else {
                    self.script_directory
                        .as_deref()
                        .map(|directory| (directory, native_cgroup::Kind::Script))
                };
                if let Some((directory, kind)) = location {
                    if native_cgroup::has_scope(directory, &self.scope, kind)? {
                        supervise_delegated_cgroup(
                            &mut self.child,
                            stop,
                            directory,
                            &self.scope,
                            kind,
                        )
                        .await?
                    } else if self.child.id().is_none() {
                        self.child.wait().await?
                    } else {
                        supervise_owned_unix_group_with_runtime(
                            &mut self.child,
                            stop,
                            runner_id,
                            self.runtime.as_ref(),
                        )
                        .await?
                    }
                } else if self.child.id().is_none() {
                    self.child.wait().await?
                } else {
                    supervise_owned_unix_group_with_runtime(
                        &mut self.child,
                        stop,
                        runner_id,
                        self.runtime.as_ref(),
                    )
                    .await?
                }
            };
            #[cfg(target_os = "macos")]
            let status = if self.child.id().is_none() {
                self.child.wait().await?
            } else {
                supervise_owned_unix_group_with_runtime(
                    &mut self.child,
                    stop,
                    runner_id,
                    self.runtime.as_ref(),
                )
                .await?
            };
            // Retain tagged-scope cleanup as a supplementary check for
            // descendants that moved outside the delegated group.
            #[cfg(target_os = "linux")]
            cleanup_linux_scope(&self.scope).await?;
            #[cfg(target_os = "macos")]
            {
                if let Some(ownership) = self.runtime.as_ref() {
                    let directory = ownership
                        .path
                        .parent()
                        .context("Missing native runtime directory")?;
                    macos_lineage::cleanup(directory, &self.scope).await?;
                    cleanup_macos_scope(&self.scope).await?;
                    finish_macos_lineage(directory, &self.scope).await?;
                } else {
                    cleanup_macos_scope(&self.scope).await?;
                }
            }
            status
        };
        #[cfg(windows)]
        let status = {
            let _ = runner_id;
            let status = tokio::select! {
                result = self.child.wait() => Some(result?),
                _ = stop.notified() => None,
            };
            self.job.terminate().await?;
            match status {
                Some(status) => status,
                None => self.child.wait().await?,
            }
        };
        if let Some(ownership) = self.runtime.as_ref() {
            ownership.complete()?;
            self.runtime = None;
        }
        Ok(status)
    }
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_script_admission_rejects_live_runtime_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let ownership = NativeRunScope::begin(directory.path()).unwrap();
        assert!(ensure_native_script_admission(directory.path()).is_err());
        ownership.abandon_unstarted().unwrap();
        ensure_native_script_admission(directory.path()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_stat_parser_handles_parentheses_and_zombies() {
        assert_eq!(
            linux_stat_group("20 (weird ) name) S 19 18 18 0").unwrap(),
            (true, 18, 18)
        );
        assert_eq!(
            linux_stat_group("20 (sleep) Z 19 18 18 0").unwrap(),
            (false, 18, 18)
        );
        assert!(linux_stat_group("malformed").is_err());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn darwin_zombie_only_group_can_be_reaped() {
        let mut command = tokio::process::Command::new("/usr/bin/true");
        configure_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let leader = child.id().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !unix_child_exited_unreaped(leader).unwrap() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(unix_session_live_members(leader).unwrap(), (false, false));
        signal_owned_unix_group(leader, libc::SIGTERM).unwrap();
        signal_owned_unix_group(leader, libc::SIGKILL).unwrap();
        assert!(child.wait().await.unwrap().success());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn early_root_exit_does_not_leave_term_resistant_group_member() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("descendant");
        let mut command = tokio::process::Command::new("sh");
        command
            .args([
                "-c",
                "trap '' TERM; sleep 30 & echo $! > \"$1\"; exit 0",
                "fixture",
            ])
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
        )
        .await;
        if result.is_err() {
            let _ = signal_owned_unix_group(leader, libc::SIGKILL);
            let _ = child.wait().await;
        }
        assert!(result.unwrap().unwrap().success());
        let pid: u32 = std::fs::read_to_string(marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            supervise_owned_unix_group(&mut child, &stop, "fixture"),
        )
        .await;
        if result.is_err() {
            #[cfg(target_os = "linux")]
            let _ = signal_other_session_groups(leader, libc::SIGKILL);
            #[cfg(target_os = "macos")]
            let _ = macos_identity::signal_other_session_groups(leader, libc::SIGKILL);
            let _ = signal_owned_unix_group(leader, libc::SIGKILL);
            let _ = child.wait().await;
        }
        assert!(result.unwrap().unwrap().success());
        let pid: u32 = std::fs::read_to_string(marker).unwrap().parse().unwrap();
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            let (live, _, session) = linux_stat_group(&stat).unwrap();
            assert!(!live || session != leader);
        }
        #[cfg(target_os = "macos")]
        {
            assert!(pid > 0);
            assert!(!unix_session_live_members(leader).unwrap().1);
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn darwin_generation_bound_signal_preserves_unrelated_process() {
        let mut owned = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut unrelated = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        assert!(
            macos_identity::signal_api().is_some(),
            "CI macOS must support identity-bound signals"
        );
        let wrong = macos_identity::Identity::read(unrelated.id().unwrap())
            .unwrap()
            .unwrap()
            .with_wrong_generation_for_test();
        assert!(!wrong.signal(libc::SIGKILL).unwrap());
        assert!(unrelated.try_wait().unwrap().is_none());
        let current = macos_identity::Identity::read(owned.id().unwrap())
            .unwrap()
            .unwrap();
        assert!(current.signal(libc::SIGKILL).unwrap());
        assert!(!owned.wait().await.unwrap().success());
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.kill().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_birth_uses_kernel_ticks_and_rejects_zombies() {
        let fields = (1..=18)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            linux_birth_from_stat(&format!("17 (name) S {fields} 123456 0")).unwrap(),
            Some(123456)
        );
        assert_eq!(linux_birth_from_stat("17 (name) Z").unwrap(), None);
        assert!(linux_birth_from_stat("17 (name) S 1").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_scope_requires_exact_environment_entry() {
        assert!(environment_contains_scope(
            b"OTHER=x\0HOMERUN_PROCESS_SCOPE=fixture\0",
            "fixture"
        ));
        assert!(!environment_contains_scope(
            b"OTHER=HOMERUN_PROCESS_SCOPE=fixture\0",
            "fixture"
        ));
        assert!(!environment_contains_scope(
            b"HOMERUN_PROCESS_SCOPE=fixture2\0",
            "fixture"
        ));
    }

    #[tokio::test]
    async fn missing_executable_does_not_leave_runtime_admission_fence() {
        let directory = tempfile::tempdir().unwrap();
        let mut command =
            tokio::process::Command::new(directory.path().join("nonexistent-runner-fixture"));
        assert!(spawn_owned_runtime(&mut command, directory.path(), false)
            .await
            .is_err());
        assert!(read_native_run_scope(directory.path()).unwrap().is_none());
        assert_eq!(
            migration_status(directory.path()).unwrap().as_deref(),
            Some("confirmed-v1\n")
        );
        prepare_legacy_native_migration(directory.path(), true)
            .await
            .unwrap();
        #[cfg(target_os = "macos")]
        macos_lineage::ensure_no_record(directory.path()).unwrap();
        #[cfg(target_os = "linux")]
        native_cgroup::ensure_no_record(directory.path(), native_cgroup::Kind::Runtime).unwrap();
    }

    #[tokio::test]
    async fn legacy_active_snapshot_requires_explicit_migration_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        assert!(prepare_legacy_native_migration(directory.path(), true)
            .await
            .is_err());
        assert_eq!(
            migration_status(directory.path()).unwrap().as_deref(),
            Some("pending-v1\n")
        );
        assert!(prepare_legacy_native_migration(directory.path(), false)
            .await
            .is_err());
        assert!(NativeRunScope::begin(directory.path()).is_err());
        assert!(kill_orphaned_processes(directory.path()).await.is_err());
        // Model the administrator's explicit confirmation after inspecting
        // all legacy processes. This fixture has no real legacy processes.
        std::fs::write(
            directory.path().join(NATIVE_LEGACY_MIGRATION),
            b"confirmed-v1\n",
        )
        .unwrap();
        prepare_legacy_native_migration(directory.path(), true)
            .await
            .unwrap();
        let ownership = NativeRunScope::begin(directory.path()).unwrap();
        ownership.complete().unwrap();
        prepare_legacy_native_migration(directory.path(), true)
            .await
            .unwrap();
    }

    #[test]
    fn runtime_scope_is_exclusive_and_rejects_replaced_record() {
        let directory = tempfile::tempdir().unwrap();
        let scope = NativeRunScope::begin(directory.path()).unwrap();
        assert_eq!(
            read_native_run_scope(directory.path()).unwrap().as_deref(),
            Some(scope.id.as_str())
        );
        assert!(NativeRunScope::begin(directory.path()).is_err());
        let replacement = uuid::Uuid::new_v4().to_string();
        std::fs::write(&scope.path, &replacement).unwrap();
        assert!(scope.complete().is_err());
        assert_eq!(
            read_native_run_scope(directory.path()).unwrap(),
            Some(replacement)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn owned_runtime_cleans_descendant_that_creates_a_new_session() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("escaped-pid");
        let mut command = tokio::process::Command::new("python3");
        command.arg("-c").arg("import os, sys, time\npid = os.fork()\nif pid == 0:\n os.setsid()\n with open(sys.argv[1], 'w') as f: f.write(str(os.getpid()))\n time.sleep(20)\nelse:\n while not os.path.exists(sys.argv[1]) or not os.path.getsize(sys.argv[1]): time.sleep(.01)\n os._exit(0)").arg(&marker);
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = spawn_owned_runtime(&mut command, directory.path(), false)
            .await
            .unwrap();
        let scope = read_native_run_scope(directory.path()).unwrap().unwrap();
        let stop = tokio::sync::Notify::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            child.supervise(&stop, "fixture"),
        )
        .await;
        if !matches!(&result, Ok(Ok(_))) {
            #[cfg(target_os = "linux")]
            let _ = signal_linux_scope(&scope, libc::SIGKILL);
            #[cfg(target_os = "macos")]
            let _ = macos_identity::signal_scope(&scope, libc::SIGKILL);
        }
        assert!(result.unwrap().unwrap().success());
        let pid: u32 = std::fs::read_to_string(marker).unwrap().parse().unwrap();
        assert!(!native_scope_member(pid, &scope).unwrap());
        assert!(read_native_run_scope(directory.path()).unwrap().is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires an explicitly delegated writable cgroup v2; run with HOMERUN_CGROUP_ROOT and --ignored"]
    async fn linux_delegated_cgroup_cleans_untagged_detached_child() {
        assert!(
            std::env::var_os("HOMERUN_CGROUP_ROOT").is_some(),
            "Set a delegated test cgroup root"
        );
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("detached");
        let mut command = tokio::process::Command::new("python3");
        command.arg("-c").arg("import os, sys, time\npid = os.fork()\nif pid == 0:\n os.setsid()\n os.environ.pop('HOMERUN_PROCESS_SCOPE', None)\n with open(sys.argv[1], 'w') as f: f.write(str(os.getpid()))\n os.execv('/bin/sleep', ['sleep', '20'])\nelse:\n while not os.path.exists(sys.argv[1]) or not os.path.getsize(sys.argv[1]): time.sleep(.01)\n time.sleep(.2)\n os._exit(0)").arg(&marker);
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = spawn_owned_runtime(&mut command, directory.path(), false)
            .await
            .unwrap();
        let scope = read_native_run_scope(directory.path()).unwrap().unwrap();
        let (pid, birth) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Ok(value) = std::fs::read_to_string(&marker) {
                    if let Ok(pid) = value.trim().parse::<u32>() {
                        if let Some(birth) = native_process_birth(pid).unwrap() {
                            if !native_scope_member(pid, &scope).unwrap() {
                                break (pid, birth);
                            }
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            native_cgroup::member(directory.path(), &scope, pid).unwrap(),
            Some(true)
        );
        let mut unrelated = tokio::process::Command::new("sleep")
            .arg("20")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stop = tokio::sync::Notify::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            child.supervise(&stop, "fixture"),
        )
        .await;
        if !matches!(&result, Ok(Ok(_))) {
            let _ = native_cgroup::cleanup(directory.path(), &scope, native_cgroup::Kind::Runtime)
                .await;
        }
        assert!(result.unwrap().unwrap().success());
        assert_ne!(native_process_birth(pid).unwrap(), Some(birth));
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.kill().await.unwrap();
        assert!(read_native_run_scope(directory.path()).unwrap().is_none());
        native_cgroup::ensure_no_record(directory.path(), native_cgroup::Kind::Runtime).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn darwin_owned_lineage_cleans_untagged_detached_child() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("detached");
        let mut command = tokio::process::Command::new("python3");
        command.arg("-c").arg("import os, sys, time\npid = os.fork()\nif pid == 0:\n os.setsid()\n os.environ.pop('HOMERUN_PROCESS_SCOPE', None)\n with open(sys.argv[1], 'w') as f: f.write(str(os.getpid()))\n os.execv('/bin/sleep', ['sleep', '20'])\nelse:\n while not os.path.exists(sys.argv[1]) or not os.path.getsize(sys.argv[1]): time.sleep(.01)\n time.sleep(.2)\n os._exit(0)").arg(&marker);
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = spawn_owned_runtime(&mut command, directory.path(), false)
            .await
            .unwrap();
        let scope = read_native_run_scope(directory.path()).unwrap().unwrap();
        let (pid, original) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Ok(value) = std::fs::read_to_string(&marker) {
                    if let Ok(pid) = value.trim().parse::<u32>() {
                        if let Some(identity) = macos_identity::Identity::read(pid).unwrap() {
                            if !native_scope_member(pid, &scope).unwrap() {
                                break (pid, identity.unique_id());
                            }
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let stop = tokio::sync::Notify::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            child.supervise(&stop, "fixture"),
        )
        .await;
        if !matches!(&result, Ok(Ok(_))) {
            let _ = macos_lineage::cleanup(directory.path(), &scope).await;
        }
        assert!(result.unwrap().unwrap().success());
        assert_ne!(
            macos_identity::Identity::read(pid)
                .unwrap()
                .map(|identity| identity.unique_id()),
            Some(original),
            "The original untagged descendant must have exited, not merely lost its marker"
        );
        assert!(!macos_lineage::has_record(directory.path()).unwrap());
        assert!(read_native_run_scope(directory.path()).unwrap().is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn persisted_scope_can_clean_after_owner_handle_is_lost() {
        let directory = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::new("sleep");
        command.arg("20");
        let mut child = spawn_owned_runtime(&mut command, directory.path(), false)
            .await
            .unwrap();
        let pid = child.id().unwrap();
        let scope = read_native_run_scope(directory.path()).unwrap().unwrap();
        // Wait until exec has made the inherited marker visible.
        let visible = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !native_scope_member(pid, &scope).unwrap() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        if visible.is_err() {
            let _ = child.start_kill();
        }
        visible.unwrap();
        let result = kill_orphaned_processes(directory.path()).await;
        if result.is_err() {
            let _ = child.start_kill();
        }
        result.unwrap();
        child.wait().await.unwrap();
        assert!(read_native_run_scope(directory.path()).unwrap().is_none());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_job_terminates_descendants_after_root_exits() {
        let mut command = tokio::process::Command::new("cmd.exe");
        command.args([
            "/D",
            "/C",
            "start /B cmd.exe /D /C ping -n 40 127.0.0.1 >NUL",
        ]);
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = spawn_owned(&mut command).unwrap();
        let stop = tokio::sync::Notify::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            child.supervise(&stop, "fixture"),
        )
        .await
        .unwrap()
        .unwrap();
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
        let birth = native_process_birth(pid).unwrap().unwrap();
        let identity = ProcessIdentity {
            pid,
            birth,
            root_script: false,
            listener: false,
        };
        assert!(identity.is_current().await.unwrap());
        assert!(!ProcessIdentity {
            birth: birth.wrapping_add(1),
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
