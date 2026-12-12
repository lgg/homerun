use anyhow::{Context, Result};
#[cfg(unix)]
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

fn temporary_path(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .context("Persistence path has no parent directory")?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Persistence path has no UTF-8 file name")?;
    Ok(parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4()
    )))
}

/// Replace a same-filesystem destination. Windows requests write-through
/// rather than relying on std::fs::rename's default metadata flush policy.
pub(crate) fn replace_path(source: &Path, destination: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let source: Vec<u16> = source.as_os_str().encode_wide().chain([0]).collect();
        let destination: Vec<u16> = destination.as_os_str().encode_wide().chain([0]).collect();
        anyhow::ensure!(
            !source[..source.len() - 1].contains(&0)
                && !destination[..destination.len() - 1].contains(&0),
            "Invalid persistence path"
        );
        if unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    #[cfg(not(windows))]
    std::fs::rename(source, destination)?;
    Ok(())
}

/// Confirm directory metadata durability after a replacement or unlink.
pub(crate) fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .context("Persistence path has no parent directory")?;
        File::open(parent)?
            .sync_all()
            .context("Cannot sync persistence directory")?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Write a small state file without exposing a partially-written destination.
///
/// Write and sync a unique sibling file before replacing the destination with
/// the platform's same-filesystem rename operation.
pub fn atomic_write(path: &Path, contents: &[u8], unix_mode: Option<u32>) -> Result<()> {
    let parent = path
        .parent()
        .context("Persistence path has no parent directory")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create {}", parent.display()))?;

    let temp = temporary_path(path)?;
    write_via_temporary(path, contents, unix_mode, &temp)
}

fn write_via_temporary(
    path: &Path,
    contents: &[u8],
    unix_mode: Option<u32>,
    temp: &Path,
) -> Result<()> {
    #[cfg(windows)]
    let _ = unix_mode;
    #[cfg(unix)]
    let parent = path
        .parent()
        .context("Persistence path has no parent directory")?;
    let mut created = false;
    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }

        let mut file = options
            .open(temp)
            .with_context(|| format!("Failed to create {}", temp.display()))?;
        created = true;
        file.write_all(contents)
            .with_context(|| format!("Failed to write {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to sync {}", temp.display()))?;
        drop(file);

        replace_path(temp, path)
            .with_context(|| format!("Failed to replace {}", path.display()))?;

        // The replacement is already committed. A directory sync failure
        // means crash durability is uncertain, not that the old file remains.
        #[cfg(unix)]
        if let Err(error) = File::open(parent).and_then(|directory| directory.sync_all()) {
            tracing::warn!(path = %parent.display(), %error, "State replaced but directory sync failed");
        }
        Ok(())
    })();

    if result.is_err() && created {
        if let Err(error) = std::fs::remove_file(temp) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %temp.display(), %error, "Cannot remove failed state-write temporary file");
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_exclusive_create_does_not_remove_unowned_temp_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state");
        let temp = directory.path().join("occupied.tmp");
        std::fs::write(&path, b"old").unwrap();
        std::fs::write(&temp, b"other writer").unwrap();

        assert!(write_via_temporary(&path, b"new", Some(0o600), &temp).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read(&temp).unwrap(), b"other writer");
    }

    #[test]
    fn atomic_write_creates_new_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("new-state.json");

        atomic_write(&path, b"created", Some(0o600)).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"created");
    }

    #[test]
    fn atomic_write_replaces_existing_file_and_cleans_temporary_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        std::fs::write(&path, b"old").unwrap();

        atomic_write(&path, b"new", Some(0o600)).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let leftovers = std::fs::read_dir(directory.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn failed_replacement_preserves_existing_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state");
        std::fs::create_dir(&path).unwrap();
        assert!(atomic_write(&path, b"new", Some(0o600)).is_err());
        assert!(path.is_dir());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_applies_restrictive_mode_at_creation() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("secret");
        atomic_write(&path, b"token", Some(0o600)).unwrap();

        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
