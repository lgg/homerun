use crate::persistence::atomic_write;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

fn default_scan_labels() -> Vec<String> {
    vec!["self-hosted".to_string()]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Preferences {
    pub start_runners_on_launch: bool,
    pub notify_status_changes: bool,
    pub notify_job_completions: bool,
    #[serde(default = "default_scan_labels")]
    pub scan_labels: Vec<String>,
    #[serde(default)]
    pub workspace_path: Option<String>,
    #[serde(default)]
    pub auto_scan: bool,
    #[serde(default)]
    pub hide_offline_runners_in_mini_view: bool,
    #[serde(default)]
    pub sort_runners_by_activity: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            start_runners_on_launch: false,
            notify_status_changes: true,
            notify_job_completions: true,
            scan_labels: default_scan_labels(),
            workspace_path: None,
            auto_scan: false,
            hide_offline_runners_in_mini_view: false,
            sort_runners_by_activity: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    base_dir: PathBuf,
    #[serde(default)]
    pub preferences: Preferences,
}

impl Config {
    fn from_home(home: Option<PathBuf>) -> Result<Self> {
        let home = home.context("Cannot determine home directory for HomeRun configuration")?;
        Ok(Self {
            base_dir: home.join(".homerun"),
            preferences: Preferences::default(),
        })
    }

    pub fn try_default() -> Result<Self> {
        Self::from_home(dirs::home_dir())
    }
    pub fn with_base_dir(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            preferences: Preferences::default(),
        }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn socket_path(&self) -> PathBuf {
        self.base_dir.join("daemon.sock")
    }

    /// Return the Windows named pipe name for this daemon instance.
    #[cfg(windows)]
    pub fn pipe_name(&self) -> std::io::Result<String> {
        crate::platform::ipc::pipe_name()
    }

    pub fn runners_dir(&self) -> PathBuf {
        self.base_dir.join("runners")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.base_dir.join("cache")
    }

    pub fn log_dir(&self) -> PathBuf {
        self.base_dir.join("logs")
    }

    pub fn config_path(&self) -> PathBuf {
        self.base_dir.join("config.toml")
    }

    pub fn runners_json_path(&self) -> PathBuf {
        self.base_dir.join("runners.json")
    }

    pub fn history_dir(&self) -> PathBuf {
        self.base_dir.join("history")
    }

    pub fn scan_results_path(&self) -> PathBuf {
        self.base_dir.join("scan-results.json")
    }

    pub fn load(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        let content = {
            use std::io::Read;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            let metadata = file.metadata()?;
            anyhow::ensure!(
                metadata.is_file() && metadata.uid() == unsafe { libc::geteuid() }
                    && metadata.mode() & 0o022 == 0,
                "Configuration must be a regular file owned by the daemon account and not writable by other users"
            );
            let mut content = String::new();
            file.read_to_string(&mut content)?;
            content
        };
        #[cfg(not(unix))]
        let content = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&content)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let serialized = toml::to_string_pretty(self)?;
        atomic_write(path, serialized.as_bytes(), Some(0o600))
    }

    pub fn ensure_private_base_dir(&self) -> Result<()> {
        ensure_state_directory(&self.base_dir)
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        self.ensure_private_base_dir()?;
        for directory in [
            self.runners_dir(),
            self.cache_dir(),
            self.log_dir(),
            self.history_dir(),
        ] {
            ensure_state_directory(&directory)?;
        }
        Ok(())
    }
}

fn ensure_state_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        // Open the actual directory before checking/changing it. Never
        // change permissions of a substituted final-component symlink.
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let metadata = directory.metadata()?;
        anyhow::ensure!(
            metadata.is_dir() && metadata.uid() == unsafe { libc::geteuid() },
            "State directory must be owned by the daemon account: {}",
            path.display()
        );
        anyhow::ensure!(
            metadata.mode() & 0o022 == 0,
            "State directory is writable by other users; verify its contents and correct permissions: {}", path.display()
        );
        if metadata.mode() & 0o777 != 0o700 {
            directory.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn state_directories_are_private_and_reject_writable_or_symlink_roots() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("state");
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = Config::with_base_dir(path.clone());
        config.ensure_dirs().unwrap();
        for directory in [
            path.clone(),
            config.runners_dir(),
            config.cache_dir(),
            config.log_dir(),
            config.history_dir(),
        ] {
            assert_eq!(
                std::fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(config.ensure_dirs().is_err());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o777
        );
        let link = parent.path().join("linked");
        symlink(&path, &link).unwrap();
        assert!(Config::with_base_dir(link).ensure_dirs().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn config_load_rejects_symlink_or_other_user_write_access() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("config.toml");
        let config = Config::with_base_dir(parent.path().join("state"));
        config.save(&path).unwrap();
        let link = parent.path().join("linked.toml");
        symlink(&path, &link).unwrap();
        assert!(Config::load(&link).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(Config::load(&path).is_err());
    }

    #[test]
    fn test_default_config() {
        let config = Config::try_default().unwrap();
        assert_eq!(
            config.socket_path(),
            dirs::home_dir().unwrap().join(".homerun/daemon.sock")
        );
        assert_eq!(
            config.runners_dir(),
            dirs::home_dir().unwrap().join(".homerun/runners")
        );
        assert_eq!(
            config.cache_dir(),
            dirs::home_dir().unwrap().join(".homerun/cache")
        );
        assert_eq!(
            config.log_dir(),
            dirs::home_dir().unwrap().join(".homerun/logs")
        );
    }

    #[test]
    fn test_scan_results_path() {
        let config = Config::try_default().unwrap();
        assert_eq!(
            config.scan_results_path(),
            dirs::home_dir().unwrap().join(".homerun/scan-results.json")
        );
    }

    #[test]
    fn test_config_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.save(&path).unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(config, loaded);
    }

    #[test]
    fn test_config_with_preferences_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut config = Config::with_base_dir(dir.path().join(".homerun"));
        config.preferences.notify_status_changes = false;
        config.preferences.start_runners_on_launch = true;
        config.save(&path).unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(config.preferences, loaded.preferences);
    }

    #[test]
    fn test_preferences_backward_compat_defaults() {
        // Simulate a legacy config.toml that is missing newer preference fields.
        let toml_str = r#"
            base_dir = "/tmp/.homerun"

            [preferences]
            start_runners_on_launch = true
            notify_status_changes = false
            notify_job_completions = true
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let prefs = config.preferences;
        assert_eq!(prefs.scan_labels, vec!["self-hosted".to_string()]);
        assert_eq!(prefs.workspace_path, None);
        assert!(!prefs.auto_scan);
        assert!(!prefs.hide_offline_runners_in_mini_view);
        assert!(!prefs.sort_runners_by_activity);
        // Existing fields preserved
        assert!(prefs.start_runners_on_launch);
        assert!(!prefs.notify_status_changes);
    }

    #[cfg(windows)]
    #[test]
    fn test_pipe_name() {
        let config = Config::try_default().unwrap();
        let name = config.pipe_name().unwrap();
        assert!(
            name.starts_with(r"\\.\pipe\"),
            "pipe name should start with \\\\.\\pipe\\"
        );
        assert!(name.contains("homerun"));
    }

    #[test]
    fn test_missing_home_is_reported_without_panicking() {
        let error = Config::from_home(None).expect_err("missing HOME should fail");
        assert!(error
            .to_string()
            .contains("Cannot determine home directory"));
    }

    #[test]
    fn test_preferences_scan_fields_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut config = Config::with_base_dir(dir.path().join(".homerun"));
        config.preferences.scan_labels = vec!["self-hosted".to_string(), "gpu".to_string()];
        config.preferences.workspace_path = Some("/Users/dev/workspace".to_string());
        config.preferences.auto_scan = true;
        config.save(&path).unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.preferences.scan_labels, vec!["self-hosted", "gpu"]);
        assert_eq!(
            loaded.preferences.workspace_path,
            Some("/Users/dev/workspace".to_string())
        );
        assert!(loaded.preferences.auto_scan);
    }
}
