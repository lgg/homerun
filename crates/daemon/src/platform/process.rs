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

#[cfg(unix)]
pub async fn find_runner_pids(dir_str: &str) -> Result<Vec<u32>> {
    use std::process::Stdio;
    use tokio::process::Command;

    let output = Command::new("pgrep")
        .args(["-f", dir_str])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;

    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| line.trim().parse::<u32>().map_err(Into::into))
            .collect(),
        Ok(out) if out.status.code() == Some(1) => Ok(Vec::new()),
        Ok(out) => anyhow::bail!("Process discovery failed: {}", out.status),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
pub async fn find_runner_pids(dir_str: &str) -> Result<Vec<u32>> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

    let dir_lower = dir_str.to_lowercase();
    tokio::task::spawn_blocking(move || {
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always),
        );
        sys.processes()
            .iter()
            .filter(|(_pid, proc)| {
                proc.cmd()
                    .iter()
                    .any(|arg| arg.to_string_lossy().to_lowercase().contains(&dir_lower))
            })
            .map(|(pid, _)| pid.as_u32())
            .collect()
    })
    .await
    .context("Process discovery task failed")
}

#[cfg(unix)]
pub async fn find_runner_pid(runner_dir: &Path) -> Result<Option<u32>> {
    use std::process::Stdio;
    use tokio::process::Command;

    let dir_str = runner_dir.to_string_lossy();
    let pattern = format!("{}/{}", dir_str, run_script());

    let output = Command::new("pgrep")
        .args(["-f", &pattern])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if output.status.code() == Some(1) {
        return Ok(None);
    }
    if !output.status.success() {
        anyhow::bail!("Process discovery failed: {}", output.status);
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .map(|line| line.trim().parse::<u32>().map_err(Into::into))
        .transpose()
}

#[cfg(windows)]
pub async fn find_runner_pid(runner_dir: &Path) -> Result<Option<u32>> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

    let run = run_script();
    let dir_str = runner_dir.to_string_lossy().to_lowercase();

    tokio::task::spawn_blocking(move || {
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always),
        );
        sys.processes()
            .iter()
            .find(|(_pid, proc)| {
                proc.cmd().iter().any(|arg| {
                    let arg_lower = arg.to_string_lossy().to_lowercase();
                    arg_lower.contains(&dir_str) && arg_lower.contains(&run)
                })
            })
            .map(|(pid, _)| pid.as_u32())
    })
    .await
    .context("Process discovery task failed")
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
    tokio::task::spawn_blocking(move || {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[Pid::from_u32(pid)]),
            true,
            ProcessRefreshKind::nothing(),
        );
        sys.process(Pid::from_u32(pid)).is_some()
    })
    .await
    .context("Process inspection task failed")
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

pub async fn stop_orphan(pid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        signal_process_group(pid, libc::SIGTERM)?;
        for _ in 0..10 {
            if !process_is_alive(pid).await? {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        signal_process_group(pid, libc::SIGKILL)?;
    }
    #[cfg(windows)]
    terminate_process_tree(pid).await?;

    for _ in 0..10 {
        if !process_is_alive(pid).await? {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    anyhow::bail!("Process {pid} is still running after termination")
}

pub async fn kill_orphaned_processes(runner_dir: &Path) -> Result<()> {
    let dir = runner_dir.to_string_lossy();
    for pid in find_runner_pids(&dir).await? {
        stop_orphan(pid).await?;
    }
    if !find_runner_pids(&dir).await?.is_empty() {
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
