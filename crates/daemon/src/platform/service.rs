#[cfg(any(target_os = "macos", test))]
fn install_plist_transactionally(
    path: &std::path::Path,
    contents: &[u8],
    is_loaded: impl Fn() -> anyhow::Result<bool>,
    load: impl Fn() -> anyhow::Result<()>,
    unload: impl Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let previous = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("Cannot inspect previous LaunchAgent"),
    };
    if is_loaded()? {
        if previous.as_deref() == Some(contents) {
            return Ok(());
        }
        anyhow::bail!("LaunchAgent is already loaded with different or missing configuration; uninstall it before replacing it");
    }
    crate::persistence::atomic_write(path, contents, Some(0o600))?;
    let result = load().and_then(|()| {
        anyhow::ensure!(is_loaded()?, "LaunchAgent not loaded after installation");
        Ok(())
    });
    if let Err(error) = result {
        // Do not change the file while a possibly loaded candidate uses it.
        let rollback = (|| -> anyhow::Result<()> {
            if is_loaded()? {
                unload()?;
                anyhow::ensure!(!is_loaded()?, "Candidate LaunchAgent remains loaded");
            }
            if let Some(bytes) = previous {
                crate::persistence::atomic_write(path, &bytes, Some(0o600))?;
            } else {
                match std::fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(())
        })();
        if let Err(rollback) = rollback {
            anyhow::bail!(
                "LaunchAgent installation failed: {error:#}; rollback uncertain: {rollback:#}"
            );
        }
        return Err(error)
            .context("LaunchAgent installation failed; previous configuration restored");
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(any(target_os = "macos", test))]
fn launch_agent_pid(output: &str, label: &str) -> anyhow::Result<Option<Option<u32>>> {
    let mut found = None;
    for line in output.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.last() != Some(&label) {
            continue;
        }
        anyhow::ensure!(
            fields.len() == 3 && found.is_none(),
            "Ambiguous LaunchAgent state"
        );
        let pid = if fields[0] == "-" {
            None
        } else {
            let pid = fields[0].parse::<u32>()?;
            anyhow::ensure!(pid > 0, "Invalid LaunchAgent PID");
            Some(pid)
        };
        found = Some(pid);
    }
    Ok(found)
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{install_plist_transactionally, launch_agent_pid, xml_escape_text};
    use anyhow::{Context, Result};
    use std::path::{Path, PathBuf};

    const PLIST_LABEL: &str = "com.homerun.daemon";
    const PLIST_FILENAME: &str = "com.homerun.daemon.plist";

    fn plist_path() -> Result<PathBuf> {
        let home = dirs::home_dir().context("Could not determine home directory")?;
        Ok(home.join("Library/LaunchAgents").join(PLIST_FILENAME))
    }

    fn service_lock() -> Result<std::fs::File> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let path = plist_path()?.with_extension("lock");
        std::fs::create_dir_all(path.parent().context("Missing LaunchAgent directory")?)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("Another LaunchAgent operation is in progress");
        }
        Ok(file)
    }

    fn home_dir_str() -> Result<String> {
        let home = dirs::home_dir().context("Could not determine home directory")?;
        Ok(home.display().to_string())
    }

    fn resolve_shell_path() -> String {
        crate::platform::shell::resolve_shell_path().unwrap_or_else(|| {
            "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_string()
        })
    }

    fn build_plist(daemon_path: &Path) -> Result<String> {
        let home = xml_escape_text(&home_dir_str()?);
        let path = xml_escape_text(&resolve_shell_path());
        let daemon_path = xml_escape_text(&daemon_path.display().to_string());
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{PLIST_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{daemon_path}</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path}</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ExitTimeOut</key>
    <integer>300</integer>
    <key>StandardOutPath</key>
    <string>{home}/.homerun/logs/daemon.stdout.log</string>
    <key>StandardErrorPath</key>
    <string>{home}/.homerun/logs/daemon.err</string>
</dict>
</plist>"#,
        ))
    }

    /// Install the HomeRun daemon as a launchd LaunchAgent so it starts on login.
    /// Writes the plist to ~/Library/LaunchAgents/com.homerun.daemon.plist and
    /// loads it with `launchctl load`.
    pub fn install_daemon_service(daemon_path: &Path) -> Result<()> {
        let _lock = service_lock()?;
        let plist_path = plist_path()?;
        let log_dir = dirs::home_dir()
            .context("Could not determine home directory")?
            .join(".homerun/logs");
        std::fs::create_dir_all(&log_dir)
            .with_context(|| format!("Failed to create log directory: {}", log_dir.display()))?;

        // Ensure parent directory exists
        if let Some(parent) = plist_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "Failed to create LaunchAgents directory: {}",
                    parent.display()
                )
            })?;
        }

        let plist = build_plist(daemon_path)?;
        install_plist_transactionally(
            &plist_path,
            plist.as_bytes(),
            is_loaded,
            || {
                let status = std::process::Command::new("/bin/launchctl")
                    .arg("load")
                    .arg(&plist_path)
                    .status()
                    .context("Failed to run launchctl load")?;
                anyhow::ensure!(status.success(), "launchctl load failed: {status}");
                Ok(())
            },
            unload_loaded,
        )?;
        tracing::info!("Daemon service installed and loaded via launchd");
        Ok(())
    }

    fn loaded_pid() -> Result<Option<Option<u32>>> {
        let output = std::process::Command::new("/bin/launchctl")
            .arg("list")
            .output()
            .context("Failed to enumerate launchd services")?;
        anyhow::ensure!(
            output.status.success(),
            "Cannot enumerate launchd services: {}",
            output.status
        );
        launch_agent_pid(&String::from_utf8(output.stdout)?, PLIST_LABEL)
    }

    fn is_loaded() -> Result<bool> {
        Ok(loaded_pid()?.is_some())
    }

    fn unload_loaded() -> Result<()> {
        let Some(pid) = loaded_pid()? else {
            return Ok(());
        };
        // launchctl would terminate this process before it could remove the
        // plist or report a verified result. An external helper must own it.
        anyhow::ensure!(pid != Some(std::process::id()),
            "Cannot unload this daemon's own LaunchAgent; run homerund --uninstall-service from another process");
        let status = std::process::Command::new("/bin/launchctl")
            .args(["remove", PLIST_LABEL])
            .status()
            .context("Failed to unload LaunchAgent")?;
        anyhow::ensure!(
            !is_loaded()?,
            "LaunchAgent still loaded after unload: {status}"
        );
        Ok(())
    }

    /// Unload and remove the HomeRun daemon launchd plist.
    pub fn uninstall_daemon_service() -> Result<()> {
        let _lock = service_lock()?;
        unload_loaded()?;
        let path = plist_path()?;
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Failed to remove LaunchAgent plist"),
        }
        crate::persistence::sync_parent(&path)?;
        anyhow::ensure!(
            !try_is_daemon_installed()?,
            "LaunchAgent removal not confirmed"
        );
        tracing::info!("Daemon service uninstalled");
        Ok(())
    }

    /// A configured plist or loaded service both require explicit removal.
    pub fn try_is_daemon_installed() -> Result<bool> {
        Ok(plist_path()?.try_exists()? || is_loaded()?)
    }
}

#[cfg(windows)]
mod windows {
    use anyhow::{Context, Result};
    use std::path::Path;

    const REG_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const REG_VALUE: &str = "HomeRun Daemon";

    /// Install the HomeRun daemon to start on login via the Windows Registry Run key.
    /// This does not require administrator privileges.
    pub fn install_daemon_service(daemon_path: &Path) -> Result<()> {
        let daemon_str = daemon_path.display().to_string();
        let value = format!("\"{}\"", daemon_str);

        let output = std::process::Command::new("reg")
            .args([
                "add",
                &format!("HKCU\\{}", REG_KEY),
                "/v",
                REG_VALUE,
                "/t",
                "REG_SZ",
                "/d",
                &value,
                "/f",
            ])
            .output()
            .context("Failed to run reg add")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("reg add failed: {}", stderr.trim());
        }

        tracing::info!("Daemon registered to start on login via Registry Run key");
        Ok(())
    }

    /// Remove the HomeRun daemon from the Windows Registry Run key.
    pub fn uninstall_daemon_service() -> Result<()> {
        // Query first instead of parsing localized `reg delete` error text.
        if !try_is_daemon_installed()? {
            tracing::info!("Daemon Registry Run entry is not installed");
            return Ok(());
        }

        let output = std::process::Command::new("reg")
            .args([
                "delete",
                &format!("HKCU\\{}", REG_KEY),
                "/v",
                REG_VALUE,
                "/f",
            ])
            .output()
            .context("Failed to run reg delete")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("reg delete failed: {}", stderr.trim());
        }

        tracing::info!("Daemon removed from Registry Run key");
        Ok(())
    }

    /// Returns true if the HomeRun daemon is registered in the Windows Registry Run key.
    pub fn try_is_daemon_installed() -> Result<bool> {
        use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_ANY};

        let key: Vec<u16> = REG_KEY.encode_utf16().chain([0]).collect();
        let value: Vec<u16> = REG_VALUE.encode_utf16().chain([0]).collect();
        let mut size = 0;
        // Both strings are NUL-terminated and the output size is writable.
        // No value data is requested.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_ANY,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        registry_presence(status)
    }

    fn registry_presence(status: u32) -> Result<bool> {
        use windows_sys::Win32::Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
        };
        match status {
            ERROR_SUCCESS => Ok(true),
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(false),
            code => Err(std::io::Error::from_raw_os_error(code as i32))
                .context("Cannot inspect daemon registry entry"),
        }
    }

    #[cfg(test)]
    #[test]
    fn registry_access_failure_is_not_absence() {
        use windows_sys::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS,
        };
        assert!(registry_presence(ERROR_SUCCESS).unwrap());
        assert!(!registry_presence(ERROR_FILE_NOT_FOUND).unwrap());
        assert!(registry_presence(ERROR_ACCESS_DENIED).is_err());
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod linux_stub {
    use anyhow::Result;
    use std::path::Path;

    pub fn install_daemon_service(_daemon_path: &Path) -> Result<()> {
        anyhow::bail!("Auto-start is not yet supported on Linux")
    }

    pub fn uninstall_daemon_service() -> Result<()> {
        anyhow::bail!("Auto-start is not yet supported on Linux")
    }

    pub fn try_is_daemon_installed() -> Result<bool> {
        Ok(false)
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub use linux_stub::*;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(windows)]
pub use windows::*;

pub fn is_daemon_installed() -> bool {
    match try_is_daemon_installed() {
        Ok(installed) => installed,
        Err(error) => {
            tracing::warn!(%error, "Cannot inspect daemon service; treating status as potentially installed");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_agent_pid_distinguishes_loaded_waiting_and_absent() {
        let label = "com.homerun.daemon";
        assert_eq!(
            launch_agent_pid("PID\tStatus\tLabel\n123\t0\tcom.homerun.daemon\n", label).unwrap(),
            Some(Some(123))
        );
        assert_eq!(
            launch_agent_pid("-\t0\tcom.homerun.daemon\n", label).unwrap(),
            Some(None)
        );
        assert_eq!(
            launch_agent_pid("123\t0\tcom.homerun.daemon.other\n", label).unwrap(),
            None
        );
        assert!(launch_agent_pid(
            "123 0 com.homerun.daemon\n124 0 com.homerun.daemon\n",
            label
        )
        .is_err());
        assert!(launch_agent_pid("invalid 0 com.homerun.daemon\n", label).is_err());
    }

    #[test]
    fn failed_install_restores_previous_plist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.plist");
        std::fs::write(&path, b"old").unwrap();
        let result = install_plist_transactionally(
            &path,
            b"new",
            || Ok(false),
            || anyhow::bail!("load failed"),
            || panic!("unloaded service must not be unloaded"),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
    }

    #[test]
    fn failed_first_install_removes_candidate_and_loaded_conflict_preserves_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.plist");
        assert!(install_plist_transactionally(
            &path,
            b"new",
            || Ok(false),
            || anyhow::bail!("load failed"),
            || Ok(())
        )
        .is_err());
        assert!(!path.exists());
        std::fs::write(&path, b"old").unwrap();
        assert!(install_plist_transactionally(
            &path,
            b"new",
            || Ok(true),
            || panic!("already loaded"),
            || Ok(())
        )
        .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
    }

    #[test]
    fn test_xml_escape_text_handles_reserved_plist_characters() {
        assert_eq!(
            xml_escape_text("A&B <runner> > logs"),
            "A&amp;B &lt;runner&gt; &gt; logs"
        );
    }

    #[test]
    fn test_is_daemon_installed_returns_bool() {
        // Just verify it doesn't panic; actual value depends on the machine state
        let _result: bool = is_daemon_installed();
    }
}
