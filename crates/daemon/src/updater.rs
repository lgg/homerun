use anyhow::Result;
use std::path::Path;

const VERSION_CACHE_FILE: &str = "cached_runner_version.txt";

/// Reads the version cache without treating damaged or inaccessible data as absence.
pub fn try_read_cached_version(cache_dir: &Path) -> Result<Option<String>> {
    let path = cache_dir.join(VERSION_CACHE_FILE);
    let value = match std::fs::read_to_string(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let value = value.trim();
    if parse_runner_version(value).is_none() {
        anyhow::bail!("Invalid runner version in {}", path.display());
    }
    Ok(Some(value.to_owned()))
}

pub fn read_cached_version(cache_dir: &Path) -> Option<String> {
    match try_read_cached_version(cache_dir) {
        Ok(version) => version,
        Err(error) => {
            tracing::warn!(%error, "Cannot read cached runner version");
            None
        }
    }
}

/// Atomically replace the version cache after validating the new version.
pub fn write_cached_version(cache_dir: &Path, version: &str) -> Result<()> {
    if parse_runner_version(version).is_none() {
        anyhow::bail!("Invalid runner version");
    }
    crate::persistence::atomic_write(
        &cache_dir.join(VERSION_CACHE_FILE),
        version.trim().as_bytes(),
        Some(0o600),
    )
}

/// Fetches the latest GitHub Actions runner version from the GitHub releases API.
/// Returns the version string without the "v" prefix (e.g., "2.322.0").
pub async fn fetch_latest_version() -> Result<String> {
    crate::runner::binary::get_latest_runner_version().await
}

fn parse_runner_version(version: &str) -> Option<[u64; 3]> {
    let trimmed = version.trim();
    let mut parts = trimmed.strip_prefix('v').unwrap_or(trimmed).split('.');
    let mut version = [0; 3];
    for component in &mut version {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *component = part.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(version)
}

pub fn is_newer_runner_version(current: &str, latest: &str) -> bool {
    match (parse_runner_version(current), parse_runner_version(latest)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

/// Checks whether a newer GitHub Actions runner version is available.
///
/// Compares the version recorded in `cache_dir/cached_runner_version.txt`
/// with the latest version from GitHub's releases API.
///
/// Returns `Some(latest_version)` when an update is available,
/// or `None` when already up-to-date or the cached version is unknown.
pub async fn check_for_update(cache_dir: &Path) -> Option<String> {
    let current = read_cached_version(cache_dir)?;
    let latest = match fetch_latest_version().await {
        Ok(version) => version,
        Err(error) => {
            tracing::warn!(%error, "Cannot check latest runner version");
            return None;
        }
    };
    if is_newer_runner_version(&current, &latest) {
        Some(latest)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runner_version_comparison_only_flags_newer_versions() {
        assert!(is_newer_runner_version("2.321.0", "2.322.0"));
        assert!(!is_newer_runner_version("2.322.0", "2.322.0"));
        assert!(!is_newer_runner_version("2.323.0", "2.322.0"));
        assert!(is_newer_runner_version("v2.321.9", "2.322.0"));
        assert!(!is_newer_runner_version("not-a-version", "2.322.0"));
    }

    #[test]
    fn test_read_cached_version_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let result = read_cached_version(dir.path());
        assert!(result.is_none());
    }

    #[test]
    fn test_write_and_read_cached_version() {
        let dir = tempfile::tempdir().unwrap();
        write_cached_version(dir.path(), "2.321.0").unwrap();
        let version = read_cached_version(dir.path());
        assert_eq!(version, Some("2.321.0".to_string()));
    }

    #[test]
    fn test_write_cached_version_trims_on_read() {
        let dir = tempfile::tempdir().unwrap();
        // Write with trailing newline (common on Unix)
        std::fs::write(dir.path().join(VERSION_CACHE_FILE), "2.321.0\n").unwrap();
        let version = read_cached_version(dir.path());
        assert_eq!(version, Some("2.321.0".to_string()));
    }

    #[test]
    fn test_read_cached_version_empty_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(VERSION_CACHE_FILE), "").unwrap();
        let result = read_cached_version(dir.path());
        assert!(result.is_none());
    }

    #[test]
    fn invalid_cache_is_distinct_from_missing_cache() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(try_read_cached_version(dir.path()).unwrap(), None);
        for value in ["", "2.321", "2.321.0.1", "vv2.321.0", "2.+321.0"] {
            std::fs::write(dir.path().join(VERSION_CACHE_FILE), value).unwrap();
            assert!(try_read_cached_version(dir.path()).is_err());
        }
    }

    #[test]
    fn invalid_replacement_preserves_previous_version() {
        let dir = tempfile::tempdir().unwrap();
        write_cached_version(dir.path(), "2.321.0").unwrap();
        assert!(write_cached_version(dir.path(), "invalid").is_err());
        assert_eq!(
            try_read_cached_version(dir.path()).unwrap().as_deref(),
            Some("2.321.0")
        );
    }

    #[test]
    fn test_overwrite_cached_version() {
        let dir = tempfile::tempdir().unwrap();
        write_cached_version(dir.path(), "2.321.0").unwrap();
        write_cached_version(dir.path(), "2.322.0").unwrap();
        let version = read_cached_version(dir.path());
        assert_eq!(version, Some("2.322.0".to_string()));
    }
}
