use anyhow::{Context, Result};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

#[cfg(all(test, target_os = "linux"))]
use crate::platform::process::spawn_owned_scoped;
use crate::platform::process::{
    config_script, ensure_native_script_admission, ensure_native_script_clear,
    ensure_script_containment_clear, run_script, spawn_owned, spawn_owned_guarded_script,
    spawn_owned_runtime, OwnedChild, NATIVE_SCRIPT_PENDING,
};
use crate::platform::shell::SHELL_PATH;

pub use crate::platform::process::{find_runner_pid, kill_orphaned_processes};

const CONFIG_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CAPTURE_BYTES: usize = 16 * 1024;

struct ScriptOutput {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

async fn capture_bounded(mut reader: impl AsyncRead + Unpin) -> std::io::Result<String> {
    let mut buffer = [0; 8192];
    let mut captured = Vec::new();
    let mut truncated = false;
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let keep = read.min(MAX_CAPTURE_BYTES.saturating_sub(captured.len()));
        captured.extend_from_slice(&buffer[..keep]);
        truncated |= keep < read;
    }
    let mut result = String::from_utf8_lossy(&captured).into_owned();
    if truncated {
        result.push_str(" [output truncated]");
    }
    Ok(result)
}

async fn run_script_bounded(
    command: &mut Command,
    deadline: Duration,
    scope: Option<(&Path, &str)>,
) -> Result<ScriptOutput> {
    command
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match scope {
        Some((directory, id)) => spawn_owned_guarded_script(command, directory, id).await?,
        None => spawn_owned(command)?,
    };
    let stdout = child.stdout.take().context("Script stdout unavailable")?;
    let stderr = child.stderr.take().context("Script stderr unavailable")?;
    let stop = tokio::sync::Notify::new();
    let outcome = tokio::time::timeout(deadline, async {
        let wait = child.supervise(&stop, "configuration script");
        let (status, stdout, stderr) = tokio::try_join!(
            wait,
            async { capture_bounded(stdout).await.map_err(anyhow::Error::from) },
            async { capture_bounded(stderr).await.map_err(anyhow::Error::from) }
        )?;
        Ok::<_, anyhow::Error>(ScriptOutput {
            status,
            stdout,
            stderr,
        })
    })
    .await;
    match outcome {
        Ok(Ok(output)) => Ok(output),
        failure => {
            stop.notify_one();
            let cleanup = match tokio::time::timeout(
                Duration::from_secs(12),
                child.supervise(&stop, "configuration cleanup"),
            )
            .await
            {
                Ok(result) => result.map(|_| ()),
                Err(_) => Err(anyhow::anyhow!(
                    "Owned configuration process tree cleanup timed out"
                )),
            };
            let reason = match failure {
                Ok(Err(error)) => format!("Script I/O failed: {error}"),
                Err(_) => "Runner configuration script timed out".to_string(),
                Ok(Ok(_)) => unreachable!(),
            };
            if let Err(error) = cleanup {
                anyhow::bail!("{reason}; cleanup failed: {error:#}");
            }
            anyhow::bail!("{reason}");
        }
    }
}

/// Persistent admission guard. Cancellation and uncertain cleanup leave it intact.
struct NativeScriptGuard {
    path: std::path::PathBuf,
    scope: String,
}

impl NativeScriptGuard {
    fn begin(directory: &Path) -> Result<Self> {
        use std::io::Write;
        ensure_native_script_admission(directory)?;
        let path = directory.join(NATIVE_SCRIPT_PENDING);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .context("Cannot reserve native script ownership")?;
        // Persist the exact scope before spawning so restart can identify
        // inherited descendants without relying on process names.
        let scope = uuid::Uuid::new_v4().to_string();
        file.write_all(scope.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        std::fs::File::open(directory)?.sync_all()?;
        Ok(Self { path, scope })
    }

    fn complete(self) -> Result<()> {
        ensure_script_containment_clear(self.path.parent().context("Missing marker parent")?)?;
        anyhow::ensure!(
            std::fs::read_to_string(&self.path)? == self.scope,
            "Native script ownership changed during cleanup"
        );
        std::fs::remove_file(&self.path).context("Cannot clear native script ownership marker")?;
        #[cfg(unix)]
        std::fs::File::open(self.path.parent().context("Missing marker parent")?)?.sync_all()?;
        Ok(())
    }
}

async fn run_guarded_script(
    guard: NativeScriptGuard,
    command: &mut Command,
    deadline: Duration,
) -> Result<ScriptOutput> {
    let directory = guard.path.parent().context("Missing marker parent")?;
    let output = run_script_bounded(command, deadline, Some((directory, &guard.scope))).await?;
    guard.complete()?;
    Ok(output)
}

fn redact_detail(output: &ScriptOutput, token: &str) -> String {
    let detail = if !output.stderr.trim().is_empty() {
        output.stderr.trim()
    } else {
        output.stdout.trim()
    };
    if token.is_empty() {
        detail.to_owned()
    } else {
        detail.replace(token, "[redacted]")
    }
}

pub async fn configure_runner(
    runner_dir: &Path,
    url: &str,
    token: &str,
    name: &str,
    labels: &[String],
) -> Result<()> {
    // Newer GitHub Actions runner versions may leave `.runner_migrated`
    // instead of `.runner`. Keep all stale-config cleanup in one helper so
    // every configure path handles the same complete set of files.
    let guard = NativeScriptGuard::begin(runner_dir)?;
    let work_dir = runner_dir.to_path_buf();
    let clean = tokio::task::spawn_blocking(move || clean_runner_config(&work_dir)).await?;
    if let Err(error) = clean {
        guard.complete()?;
        return Err(error);
    }

    let labels_str = labels.join(",");
    let dir_str = runner_dir.to_string_lossy().to_string();
    let script = config_script();
    let mut config_cmd = Command::new(runner_dir.join(&script));
    config_cmd
        .env("HOMERUN_RUNNER_DIR", &dir_str)
        .env("HOMERUN_MANAGED", "1");
    if let Some(ref path) = *SHELL_PATH {
        config_cmd.env("PATH", path);
    }
    config_cmd
        .args([
            "--url",
            url,
            "--token",
            token,
            "--name",
            name,
            "--labels",
            &labels_str,
            "--unattended",
            "--replace",
        ])
        .current_dir(runner_dir);
    let output = run_guarded_script(guard, &mut config_cmd, CONFIG_TIMEOUT).await?;

    if !output.status.success() {
        let detail = redact_detail(&output, token);
        anyhow::bail!(
            "{} failed (exit {}): {}",
            script,
            output.status.code().unwrap_or(-1),
            detail
        );
    }
    Ok(())
}

pub(super) async fn registered_runner_id(runner_dir: &Path, expected_name: &str) -> Result<u64> {
    use serde::Deserialize;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Settings {
        agent_id: u64,
        agent_name: String,
    }
    for name in [".runner", ".runner_migrated"] {
        let path = runner_dir.join(name);
        let file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(64 * 1024 + 1).read_to_end(&mut bytes).await?;
        anyhow::ensure!(
            bytes.len() <= 64 * 1024,
            "Runner settings exceed size limit"
        );
        let settings: Settings =
            serde_json::from_slice(&bytes).context("Invalid runner registration settings")?;
        anyhow::ensure!(
            settings.agent_id > 0 && settings.agent_name == expected_name,
            "Runner registration identity mismatch"
        );
        return Ok(settings.agent_id);
    }
    anyhow::bail!("Runner registration settings not found")
}

pub(super) async fn wait_for_native_readiness<F, Fut>(
    mut probe: F,
    mut exited: tokio::sync::watch::Receiver<bool>,
    timeout: Duration,
    interval: Duration,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    let wait = async {
        loop {
            let ready = tokio::select! {
                biased;
                result = exited.wait_for(|done| *done) => {
                    let _ = result;
                    anyhow::bail!("Runner exited before readiness was confirmed");
                }
                result = probe() => result?,
            };
            if ready {
                anyhow::ensure!(!*exited.borrow(), "Runner exited during readiness check");
                return Ok(());
            }
            tokio::select! {
                biased;
                _ = exited.wait_for(|done| *done) => anyhow::bail!("Runner exited before readiness was confirmed"),
                _ = tokio::time::sleep(interval) => {}
            }
        }
    };
    tokio::time::timeout(timeout, wait)
        .await
        .context("Timed out waiting for native runner readiness")?
}

pub async fn start_runner(runner_dir: &Path, preserve: bool) -> Result<OwnedChild> {
    ensure_native_script_clear(runner_dir)?;
    let dir_str = runner_dir.to_string_lossy().to_string();
    let mut cmd = Command::new(runner_dir.join(run_script()));
    cmd.current_dir(runner_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Tag all child processes so we can always find them
        .env("HOMERUN_RUNNER_DIR", &dir_str)
        .env("HOMERUN_MANAGED", "1");
    // Pass the user's full shell PATH so runners can find node, docker, etc.
    if let Some(ref path) = *SHELL_PATH {
        cmd.env("PATH", path);
    }

    if preserve {
        // Service runners outlive this daemon. A daemon-owned output pipe
        // would become broken after exit; use the existing _diag watcher
        // instead of making runner continuity depend on that pipe.
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    spawn_owned_runtime(&mut cmd, runner_dir, preserve).await
}

/// Remove stale configuration files left by a previous config script run.
/// The GitHub Actions runner checks `.runner` (or `.runner_migrated` in newer
/// versions) and refuses to configure if either exists.  This helper removes
/// all four known config files so that a subsequent config script succeeds.
pub fn clean_runner_config(runner_dir: &Path) -> Result<()> {
    for file_name in [
        ".runner",
        ".runner_migrated",
        ".credentials",
        ".credentials_rsaparams",
    ] {
        let path = runner_dir.join(file_name);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(anyhow::anyhow!("Cannot remove {}: {error}", path.display())),
        }
    }
    Ok(())
}

pub async fn remove_runner(runner_dir: &Path, token: &str) -> Result<()> {
    let script = config_script();
    let mut command = Command::new(runner_dir.join(&script));
    command
        .args(["remove", "--token", token])
        .current_dir(runner_dir);
    let guard = NativeScriptGuard::begin(runner_dir)?;
    let output = run_guarded_script(guard, &mut command, CONFIG_TIMEOUT).await?;

    if !output.status.success() {
        let detail = redact_detail(&output, token);
        anyhow::bail!(
            "{} remove failed (exit {}): {}",
            script,
            output.status.code().unwrap_or(-1),
            detail
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_script_reservation_blocks_reentry_until_explicit_clear() {
        let dir = tempfile::tempdir().unwrap();
        let guard = NativeScriptGuard::begin(dir.path()).unwrap();
        assert!(NativeScriptGuard::begin(dir.path()).is_err());
        drop(guard);
        assert!(ensure_native_script_clear(dir.path()).is_err());
        std::fs::remove_file(dir.path().join(NATIVE_SCRIPT_PENDING)).unwrap();
        NativeScriptGuard::begin(dir.path())
            .unwrap()
            .complete()
            .unwrap();
        assert!(ensure_native_script_clear(dir.path()).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn startup_cleans_pending_script_scope_without_releasing_its_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let guard = NativeScriptGuard::begin(dir.path()).unwrap();
        let mut command = Command::new("sleep");
        command.arg("20");
        let mut child = spawn_owned_scoped(&mut command, &guard.scope).unwrap();
        let id = guard.scope.clone();
        assert_eq!(std::fs::read_to_string(&guard.path).unwrap(), id);
        // Model a previous daemon exiting before recording script outcome.
        drop(guard);
        let result = crate::platform::process::recover_pending_native_script(dir.path()).await;
        assert!(result.is_err());
        let exited = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        if exited.is_err() {
            let _ = child.start_kill();
        }
        assert!(!exited.unwrap().unwrap().success());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(NATIVE_SCRIPT_PENDING)).unwrap(),
            id
        );
        assert!(ensure_native_script_clear(dir.path()).is_err());
    }

    #[tokio::test]
    async fn pending_script_prevents_native_cleanup_and_start() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = NativeScriptGuard::begin(dir.path()).unwrap();
        assert!(kill_orphaned_processes(dir.path()).await.is_err());
        assert!(start_runner(dir.path(), false).await.is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires an explicitly delegated writable cgroup v2; exercised by the required Linux quality step"]
    async fn linux_delegated_cgroup_cleans_untagged_script_descendant() {
        assert!(std::env::var_os("HOMERUN_CGROUP_ROOT").is_some());
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("detached");
        let guard = NativeScriptGuard::begin(directory.path()).unwrap();
        let mut command = Command::new("python3");
        command.arg("-c").arg("import os, sys, time\npid = os.fork()\nif pid == 0:\n os.setsid()\n os.environ.pop('HOMERUN_PROCESS_SCOPE', None)\n with open(sys.argv[1], 'w') as f: f.write(str(os.getpid()))\n os.execv('/bin/sleep', ['sleep', '20'])\nelse:\n while not os.path.exists(sys.argv[1]) or not os.path.getsize(sys.argv[1]): time.sleep(.01)\n time.sleep(.2)\n os._exit(0)").arg(&marker);
        let mut unrelated = Command::new("sleep")
            .arg("20")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let result = run_guarded_script(guard, &mut command, Duration::from_secs(20)).await;
        if result.is_err() {
            let _ = crate::platform::process::recover_pending_native_script(directory.path()).await;
        }
        assert!(result.unwrap().status.success());
        let pid = std::fs::read_to_string(marker).unwrap();
        match std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
            Ok(stat) => assert!(matches!(
                stat.rsplit_once(')')
                    .unwrap()
                    .1
                    .split_whitespace()
                    .next()
                    .unwrap(),
                "Z" | "X" | "x"
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("Cannot verify script descendant exit: {error}"),
        }
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.kill().await.unwrap();
        ensure_native_script_clear(directory.path()).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn guarded_script_retains_reservation_on_timeout_and_clears_after_nonzero_exit() {
        let dir = tempfile::tempdir().unwrap();
        let guard = NativeScriptGuard::begin(dir.path()).unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 30"]);
        assert!(
            run_guarded_script(guard, &mut command, Duration::from_millis(100))
                .await
                .is_err()
        );
        assert!(ensure_native_script_clear(dir.path()).is_err());
        // This fixture owns the process; production requires independent
        // confirmation before the user removes a pending marker.
        let other = tempfile::tempdir().unwrap();
        let guard = NativeScriptGuard::begin(other.path()).unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "exit 7"]);
        let output = run_guarded_script(guard, &mut command, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert!(ensure_native_script_clear(other.path()).is_ok());
    }

    #[tokio::test]
    async fn capture_drains_large_output_with_bounded_memory() {
        let data = vec![b'x'; MAX_CAPTURE_BYTES * 8];
        let result = capture_bounded(data.as_slice()).await.unwrap();
        assert!(result.ends_with(" [output truncated]"));
        assert_eq!(
            result.len(),
            MAX_CAPTURE_BYTES + " [output truncated]".len()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hung_configuration_is_terminated_and_reaped() {
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 30"]);
        let error = run_script_bounded(&mut command, Duration::from_millis(100), None)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("timed out"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn script_root_exit_does_not_leave_inherited_output_pipe_open() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("child");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "trap '' TERM; sleep 30 & echo $! > \"$1\"; exit 0",
                "fixture",
            ])
            .arg(&marker);
        let output = run_script_bounded(&mut command, Duration::from_secs(15), None)
            .await
            .unwrap();
        assert!(output.status.success());
        let pid = std::fs::read_to_string(marker).unwrap();
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
            let state = stat
                .rsplit_once(')')
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap();
            assert!(matches!(state, "Z" | "X" | "x"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn configuration_nonzero_status_preserves_bounded_redacted_diagnostic() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'synthetic-token' >&2; exit 7"]);
        let output = run_script_bounded(&mut command, Duration::from_secs(10), None)
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(redact_detail(&output, "synthetic-token"), "[redacted]");
    }

    #[tokio::test]
    async fn native_readiness_requires_exact_registration_and_live_process() {
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(
            dir.path().join(".runner"),
            r#"{"agentId":42,"agentName":"fixture"}"#,
        )
        .await
        .unwrap();
        assert_eq!(
            registered_runner_id(dir.path(), "fixture").await.unwrap(),
            42
        );
        assert!(registered_runner_id(dir.path(), "other").await.is_err());
        let (exit, receiver) = tokio::sync::watch::channel(false);
        let mut probes = 0;
        wait_for_native_readiness(
            || {
                probes += 1;
                std::future::ready(Ok(probes == 3))
            },
            receiver.clone(),
            Duration::from_secs(2),
            Duration::from_millis(1),
        )
        .await
        .unwrap();
        assert_eq!(probes, 3);
        exit.send(true).unwrap();
        assert!(wait_for_native_readiness(
            || std::future::ready(Ok(true)),
            receiver,
            Duration::from_secs(2),
            Duration::from_millis(1)
        )
        .await
        .is_err());
        let (_exit, receiver) = tokio::sync::watch::channel(false);
        assert!(wait_for_native_readiness(
            || std::future::pending::<Result<bool>>(),
            receiver,
            Duration::from_millis(20),
            Duration::from_millis(1)
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("Timed out"));
    }

    #[tokio::test]
    async fn test_configure_runner_fails_without_script() {
        let dir = tempfile::tempdir().unwrap();
        let result = configure_runner(
            dir.path(),
            "https://github.com/test/repo",
            "fake-token",
            "test-runner",
            &["self-hosted".to_string()],
        )
        .await;
        // Should fail because the config script doesn't exist
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_configure_runner_cleans_runner_migrated_before_configuring() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".runner_migrated"), "{}").unwrap();
        std::fs::write(dir.path().join(".credentials"), "cred").unwrap();

        let result = configure_runner(
            dir.path(),
            "https://github.com/test/repo",
            "fake-token",
            "test-runner",
            &["self-hosted".to_string()],
        )
        .await;

        // The missing config script still makes the call fail, but cleanup
        // must happen first so a real config script would not reject stale
        // migrated registration state.
        assert!(result.is_err());
        assert!(!dir.path().join(".runner_migrated").exists());
        assert!(!dir.path().join(".credentials").exists());
    }

    #[tokio::test]
    async fn test_start_runner_fails_without_run_script() {
        let dir = tempfile::tempdir().unwrap();
        let result = start_runner(dir.path(), false).await;
        // On Unix, spawn fails because the script doesn't exist.
        // On Windows, cmd.exe may spawn but the script won't be found.
        // Either way, the result should indicate failure.
        assert!(
            result.is_err()
                || result
                    .unwrap()
                    .wait()
                    .await
                    .map(|s| !s.success())
                    .unwrap_or(true)
        );
    }

    #[tokio::test]
    async fn test_remove_runner_fails_without_config_script() {
        let dir = tempfile::tempdir().unwrap();
        let result = remove_runner(dir.path(), "fake-token").await;
        // On Unix, spawning the missing script fails. On Windows, cmd.exe may
        // start but must still return a non-success status. Both must surface.
        assert!(result.is_err());
    }

    #[test]
    fn test_clean_runner_config_removes_all_config_files() {
        let dir = tempfile::tempdir().unwrap();
        // Create all four config files
        for name in [
            ".runner",
            ".runner_migrated",
            ".credentials",
            ".credentials_rsaparams",
        ] {
            std::fs::write(dir.path().join(name), "test").unwrap();
        }
        clean_runner_config(dir.path()).unwrap();
        for name in [
            ".runner",
            ".runner_migrated",
            ".credentials",
            ".credentials_rsaparams",
        ] {
            assert!(!dir.path().join(name).exists(), "{name} should be removed");
        }
    }

    #[test]
    fn test_clean_runner_config_removes_only_runner_migrated() {
        let dir = tempfile::tempdir().unwrap();
        // Only .runner_migrated exists (newer runner version)
        std::fs::write(dir.path().join(".runner_migrated"), "{}").unwrap();
        std::fs::write(dir.path().join(".credentials"), "cred").unwrap();
        clean_runner_config(dir.path()).unwrap();
        assert!(!dir.path().join(".runner_migrated").exists());
        assert!(!dir.path().join(".credentials").exists());
    }

    #[test]
    fn test_clean_runner_config_noop_when_no_config_files() {
        let dir = tempfile::tempdir().unwrap();
        // No config files — should not panic or error
        clean_runner_config(dir.path()).unwrap();
    }

    #[test]
    fn test_clean_runner_config_preserves_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let run = run_script();
        let config = config_script();
        std::fs::write(dir.path().join(".runner"), "test").unwrap();
        std::fs::write(dir.path().join(&config), "#!/bin/bash").unwrap();
        std::fs::write(dir.path().join(&run), "#!/bin/bash").unwrap();
        clean_runner_config(dir.path()).unwrap();
        assert!(!dir.path().join(".runner").exists());
        assert!(
            dir.path().join(&config).exists(),
            "{config} should be preserved"
        );
        assert!(dir.path().join(&run).exists(), "{run} should be preserved");
    }

    #[tokio::test]
    async fn test_configure_runner_with_multiple_labels() {
        let dir = tempfile::tempdir().unwrap();
        let result = configure_runner(
            dir.path(),
            "https://github.com/owner/repo",
            "token123",
            "runner-name",
            &[
                "self-hosted".to_string(),
                "macOS".to_string(),
                "arm64".to_string(),
            ],
        )
        .await;
        // Still fails without script, but we verify the call compiles and runs
        assert!(result.is_err());
    }
}
