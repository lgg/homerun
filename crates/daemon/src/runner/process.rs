use anyhow::{Context, Result};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use std::path::Path;
use std::process::Stdio;
use tokio::process::{Child, Command};

use crate::platform::process::{config_script, configure_process_group, run_script};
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
        if read == 0 { break; }
        let keep = read.min(MAX_CAPTURE_BYTES.saturating_sub(captured.len()));
        captured.extend_from_slice(&buffer[..keep]);
        truncated |= keep < read;
    }
    let mut result = String::from_utf8_lossy(&captured).into_owned();
    if truncated { result.push_str(" [output truncated]"); }
    Ok(result)
}

async fn run_script_bounded(command: &mut Command, deadline: Duration) -> Result<ScriptOutput> {
    command.kill_on_drop(true).stdout(Stdio::piped()).stderr(Stdio::piped());
    configure_process_group(command);
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().context("Script stdout unavailable")?;
    let stderr = child.stderr.take().context("Script stderr unavailable")?;
    #[cfg(target_os = "linux")]
    let stop = tokio::sync::Notify::new();
    let outcome = tokio::time::timeout(deadline, async {
        // On Linux the unreaped root anchors the group identity until all
        // ordinary descendants are gone. Do not reap it just because stdout
        // or stderr is still held open by a surviving grandchild.
        #[cfg(target_os = "linux")]
        let wait = crate::platform::process::supervise_owned_linux_group(&mut child, &stop, "configuration script");
        #[cfg(not(target_os = "linux"))]
        let wait = async { child.wait().await.map_err(anyhow::Error::from) };
        let (status, stdout, stderr) = tokio::try_join!(
            wait,
            async { capture_bounded(stdout).await.map_err(anyhow::Error::from) },
            async { capture_bounded(stderr).await.map_err(anyhow::Error::from) }
        )?;
        Ok::<_, anyhow::Error>(ScriptOutput { status, stdout, stderr })
    }).await;
    match outcome {
        Ok(Ok(output)) => Ok(output),
        failure => {
            // Only signal a root whose child handle still owns its PID.
            // If it has already been reaped we cannot prove descendants are gone.
            #[cfg(target_os = "linux")]
            let cleanup = if child.id().is_some() {
                stop.notify_one();
                match tokio::time::timeout(
                    Duration::from_secs(12),
                    crate::platform::process::supervise_owned_linux_group(&mut child, &stop, "configuration cleanup"),
                ).await {
                    Ok(result) => result.map(|_| ()),
                    Err(_) => Err(anyhow::anyhow!("Owned configuration process tree cleanup timed out")),
                }
            } else {
                Err(anyhow::anyhow!("Root script already exited; remaining output producer cannot be confirmed"))
            };
            #[cfg(not(target_os = "linux"))]
            let cleanup = if let Some(pid) = child.id() {
                #[cfg(unix)]
                let stopped = crate::platform::process::signal_process_group(pid, libc::SIGKILL);
                #[cfg(windows)]
                let stopped = crate::platform::process::terminate_process_tree(pid).await;
                match stopped {
                    Ok(()) => tokio::time::timeout(Duration::from_secs(10), child.wait())
                        .await
                        .context("Timed out reaping configuration script")?
                        .map(|_| ()).map_err(anyhow::Error::from),
                    Err(error) => Err(error),
                }
            } else {
                Err(anyhow::anyhow!("Root script already exited; descendant cleanup cannot be confirmed"))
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

fn redact_detail(output: &ScriptOutput, token: &str) -> String {
    let detail = if !output.stderr.trim().is_empty() {
        output.stderr.trim()
    } else {
        output.stdout.trim()
    };
    if token.is_empty() { detail.to_owned() } else { detail.replace(token, "[redacted]") }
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
    let work_dir = runner_dir.to_path_buf();
    tokio::task::spawn_blocking(move || clean_runner_config(&work_dir)).await??;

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
    let output = run_script_bounded(&mut config_cmd, CONFIG_TIMEOUT).await?;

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

pub async fn start_runner(runner_dir: &Path) -> Result<Child> {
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

    // Spawn in its own process group so we can signal the entire tree
    configure_process_group(&mut cmd);

    let child = cmd.spawn()?;
    Ok(child)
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
    command.args(["remove", "--token", token]).current_dir(runner_dir);
    let output = run_script_bounded(&mut command, CONFIG_TIMEOUT).await?;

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

    #[tokio::test]
    async fn capture_drains_large_output_with_bounded_memory() {
        let data = vec![b'x'; MAX_CAPTURE_BYTES * 8];
        let result = capture_bounded(data.as_slice()).await.unwrap();
        assert!(result.ends_with(" [output truncated]"));
        assert_eq!(result.len(), MAX_CAPTURE_BYTES + " [output truncated]".len());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hung_configuration_is_terminated_and_reaped() {
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 30"]);
        let error = run_script_bounded(&mut command, Duration::from_millis(100)).await.err().unwrap();
        assert!(error.to_string().contains("timed out"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn script_root_exit_does_not_leave_inherited_output_pipe_open() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("child");
        let mut command = Command::new("sh");
        command.args(["-c", "trap '' TERM; sleep 30 & echo $! > \"$1\"; exit 0", "fixture"]).arg(&marker);
        let output = run_script_bounded(&mut command, Duration::from_secs(15)).await.unwrap();
        assert!(output.status.success());
        let pid = std::fs::read_to_string(marker).unwrap();
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
            let state = stat.rsplit_once(')').unwrap().1.split_whitespace().next().unwrap();
            assert!(matches!(state, "Z" | "X" | "x"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn configuration_nonzero_status_preserves_bounded_redacted_diagnostic() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'synthetic-token' >&2; exit 7"]);
        let output = run_script_bounded(&mut command, Duration::from_secs(10)).await.unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(redact_detail(&output, "synthetic-token"), "[redacted]");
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
        let result = start_runner(dir.path()).await;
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
