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
#[cfg(target_os = "linux")]
fn linux_child_exited_unreaped(pid: u32) -> Result<bool> {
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

#[cfg(target_os = "linux")]
fn signal_owned_linux_group(pid: u32, signal: i32) -> Result<()> {
    let group = i32::try_from(pid).context("Invalid group ID")?;
    if group <= 0 || unsafe { libc::getpgid(group) } != group {
        anyhow::bail!("Cannot verify owned Linux process group {pid}");
    }
    if unsafe { libc::kill(-group, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().into())
    }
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
fn linux_session_live_members(leader: u32) -> Result<(bool, bool)> {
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
        let contents = match std::fs::read_to_string(entry.path().join("stat")) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) => continue,
            Err(error) => return Err(error.into()),
        };
        let (live, group, session) = linux_stat_group(&contents)?;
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

#[cfg(target_os = "linux")]
pub async fn supervise_owned_linux_group(
    child: &mut tokio::process::Child,
    stop: &tokio::sync::Notify,
    runner_id: &str,
) -> Result<std::process::ExitStatus> {
    use std::time::{Duration, Instant};

    let pid = child.id().context("Missing Linux child PID")?;
    let mut stopping = false;
    let mut graceful_at = None;
    loop {
        let cleanup: Result<bool> = async {
            let exited = linux_child_exited_unreaped(pid)?;
            if !stopping && !exited {
                return Ok(false);
            }
            if graceful_at.is_none() {
                signal_owned_linux_group(pid, libc::SIGTERM)?;
                graceful_at = Some(Instant::now());
            }
            let (live, outside_group) =
                tokio::task::spawn_blocking(move || linux_session_live_members(pid)).await??;
            if outside_group {
                // A descendant changed group within the session. Do not
                // signal an unanchored numeric group that may have been reused.
                anyhow::bail!("Live processes in another group of owned session {pid}");
            }
            if exited && !live {
                // Cover members created during the process-table snapshot.
                signal_owned_linux_group(pid, libc::SIGKILL)?;
                let (live, outside_group) =
                    tokio::task::spawn_blocking(move || linux_session_live_members(pid)).await??;
                return Ok(!live && !outside_group);
            }
            if graceful_at.is_some_and(|start| start.elapsed() >= Duration::from_secs(5)) {
                signal_owned_linux_group(pid, libc::SIGKILL)?;
            }
            Ok(false)
        }.await;
        match cleanup {
            Ok(true) => return child.wait().await.context("Cannot reap Linux runner leader"),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%runner_id, %error, "Owned Linux process group cleanup unconfirmed");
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

pub async fn kill_orphaned_processes(runner_dir: &Path) -> Result<()> {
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

    #[cfg(target_os = "linux")]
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
            supervise_owned_linux_group(&mut child, &stop, "fixture"),
        ).await;
        if result.is_err() {
            let _ = signal_owned_linux_group(leader, libc::SIGKILL);
            let _ = child.wait().await;
        }
        assert!(result.unwrap().unwrap().success());
        let pid: u32 = std::fs::read_to_string(marker).unwrap().trim().parse().unwrap();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        if let Ok(stat) = stat {
            let (live, group, session) = linux_stat_group(&stat).unwrap();
            assert!(!live || group != leader || session != leader);
        }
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
