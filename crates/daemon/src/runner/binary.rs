use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

/// Global lock to prevent concurrent downloads/extractions of the runner binary.
static DOWNLOAD_LOCK: Mutex<()> = Mutex::const_new(());

/// Written only after a runner archive has been extracted and its required
/// scripts have been verified. Its presence distinguishes a complete cache
/// from a directory left behind by an interrupted/failed extraction.
const CACHE_READY_MARKER: &str = ".homerun-cache-ready";
const VERIFIED_MARKER: &[u8] = b"verified-v2\n";

fn runner_script_name(os: &str, base: &str) -> String {
    if os == "win" {
        format!("{base}.cmd")
    } else {
        format!("{base}.sh")
    }
}

fn cache_is_ready(runner_dir: &Path, os: &str) -> bool {
    use std::io::Read;
    let marker_path = runner_dir.join(CACHE_READY_MARKER);
    let mut marker = Vec::with_capacity(VERIFIED_MARKER.len());
    marker_path.is_file()
        && std::fs::File::open(marker_path)
            .and_then(|file| {
                file.take(VERIFIED_MARKER.len() as u64 + 1)
                    .read_to_end(&mut marker)
            })
            .is_ok()
        && marker == VERIFIED_MARKER
        && runner_dir.join(runner_script_name(os, "run")).is_file()
        && runner_dir.join(runner_script_name(os, "config")).is_file()
}

/// Constructs the GitHub Actions runner download URL for the given version, OS, and architecture.
pub fn runner_download_url(version: &str, os: &str, arch: &str) -> String {
    let ext = if os == "win" { "zip" } else { "tar.gz" };
    format!(
        "https://github.com/actions/runner/releases/download/v{version}/actions-runner-{os}-{arch}-{version}.{ext}"
    )
}

/// Returns (os, arch) for the current platform.
pub fn detect_platform() -> (&'static str, &'static str) {
    let os = if cfg!(target_os = "macos") {
        "osx"
    } else if cfg!(target_os = "windows") {
        "win"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    (os, arch)
}

/// Fetches the latest GitHub Actions runner version from the GitHub releases API.
/// Returns the version string without the "v" prefix (e.g., "2.321.0").
pub async fn get_latest_runner_version() -> Result<String> {
    let octocrab = octocrab::instance();
    let repos = octocrab.repos("actions", "runner");
    let releases = repos.releases();
    let release = tokio::time::timeout(std::time::Duration::from_secs(30), releases.get_latest())
        .await
        .context("Latest runner version request timed out")?
        .context("Failed to fetch latest runner release from GitHub")?;

    let tag = release.tag_name;
    let version = tag.strip_prefix('v').unwrap_or(&tag).to_string();
    if crate::updater::parse_runner_version(&version).is_none()
        || version.trim() != version
        || version.starts_with('v')
    {
        anyhow::bail!("Unexpected runner version tag");
    }
    Ok(version)
}

/// Ensures the GitHub Actions runner binary is downloaded and extracted to cache_dir.
/// A cache is considered complete only after extraction has written the
/// completion marker and both required scripts are present. Interrupted caches
/// are discarded and rebuilt on the next call.
/// Returns the path to the versioned runner directory.
pub async fn ensure_runner_binary(cache_dir: &Path) -> Result<PathBuf> {
    let (os, arch) = detect_platform();
    ensure_versioned_runner(cache_dir, os, arch, &format!("-native-{os}-{arch}")).await
}

fn validate_container_arch(arch: &str) -> Result<()> {
    match arch {
        "x64" | "arm64" | "arm" => Ok(()),
        _ => anyhow::bail!("Unsupported Linux runner architecture: {arch}"),
    }
}

/// Ensures a **Linux** GitHub Actions runner binary is downloaded and
/// extracted to cache_dir, for bind-mounting into a Docker container.
///
/// Always resolves to `os = "linux"` regardless of the daemon's host OS —
/// a Docker container, even one launched from Docker Desktop on
/// macOS/Windows, runs a Linux kernel and needs the Linux runner build.
/// Cached under a distinct `runner-{version}-linux-{arch}` directory so it
/// never collides with (or reuses) the host-native cache entry.
pub async fn ensure_runner_binary_for_container(cache_dir: &Path, arch: &str) -> Result<PathBuf> {
    validate_container_arch(arch)?;
    ensure_versioned_runner(cache_dir, "linux", arch, &format!("-linux-{arch}")).await
}

async fn ensure_versioned_runner(
    cache_dir: &Path,
    os: &str,
    arch: &str,
    suffix: &str,
) -> Result<PathBuf> {
    match get_latest_runner_version().await {
        Ok(version) => {
            let runner_dir = cache_dir.join(format!("runner-{version}{suffix}"));
            fetch_and_cache(runner_dir, &version, os, arch).await
        }
        Err(upstream) => {
            let cache_dir = cache_dir.to_owned();
            let os = os.to_owned();
            let suffix = suffix.to_owned();
            let fallback = tokio::task::spawn_blocking(move || {
                latest_verified_cache(&cache_dir, &os, &suffix)
            })
            .await
            .context("Runner cache lookup task failed")??;
            if let Some((version, path)) = fallback {
                tracing::warn!(%upstream, %version, "Latest runner release unavailable; using verified platform cache");
                Ok(path)
            } else {
                Err(upstream).context(
                    "Latest runner release unavailable and no verified platform cache exists",
                )
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub(crate) struct VerifiedCache {
    pub version: String,
    pub target: String,
}

/// Inventory completed platform-specific caches only. The legacy global
/// version file is not proof of any installed or usable runner.
pub(crate) fn verified_cache_inventory(cache_dir: &Path) -> Result<Vec<VerifiedCache>> {
    let entries = match std::fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut result = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_prefix("runner-")) else {
            continue;
        };
        let Some((version, target)) = name.split_once('-') else {
            continue;
        };
        let os = match target {
            "native-win-x64" | "native-win-arm64" => "win",
            "native-osx-x64" | "native-osx-arm64" => "osx",
            "native-linux-x64" | "native-linux-arm64" | "linux-x64" | "linux-arm64"
            | "linux-arm" => "linux",
            _ => continue,
        };
        if version.starts_with('v')
            || crate::updater::parse_runner_version(version).is_none()
            || !cache_is_ready(&entry.path(), os)
        {
            continue;
        }
        result.push(VerifiedCache {
            version: version.into(),
            target: target.into(),
        });
    }
    result.sort_by(|a, b| {
        a.target.cmp(&b.target).then_with(|| {
            crate::updater::parse_runner_version(&b.version)
                .cmp(&crate::updater::parse_runner_version(&a.version))
        })
    });
    Ok(result)
}

fn latest_verified_cache(
    cache_dir: &Path,
    os: &str,
    suffix: &str,
) -> Result<Option<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut best: Option<([u64; 3], String, PathBuf)> = None;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(version) = name
            .to_str()
            .and_then(|name| name.strip_prefix("runner-"))
            .and_then(|name| name.strip_suffix(suffix))
        else {
            continue;
        };
        let Some(parsed) = crate::updater::parse_runner_version(version) else {
            continue;
        };
        if version.starts_with('v') || !cache_is_ready(&entry.path(), os) {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(previous, _, _)| parsed > *previous)
        {
            best = Some((parsed, version.to_owned(), entry.path()));
        }
    }
    Ok(best.map(|(_, version, path)| (version, path)))
}

#[cfg(test)]
#[test]
fn inventory_excludes_incomplete_unknown_and_legacy_caches() {
    let dir = tempfile::tempdir().unwrap();
    for (name, ready, os) in [
        ("runner-2.9.0-linux-x64", true, "linux"),
        ("runner-2.10.0-linux-x64", true, "linux"),
        ("runner-2.99.0-linux-arm64", false, "linux"),
        ("runner-2.11.0-native-win-x64", true, "win"),
        ("runner-2.88.0", true, "linux"),
        ("runner-2.77.0-unknown-x64", true, "linux"),
    ] {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        for script in ["run", "config"] {
            std::fs::write(path.join(runner_script_name(os, script)), b"fixture").unwrap();
        }
        if ready {
            std::fs::write(path.join(CACHE_READY_MARKER), VERIFIED_MARKER).unwrap();
        }
    }
    let entries = verified_cache_inventory(dir.path()).unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.target.as_str(), e.version.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("linux-x64", "2.10.0"),
            ("linux-x64", "2.9.0"),
            ("native-win-x64", "2.11.0")
        ]
    );
}

#[cfg(test)]
#[test]
fn fallback_cache_uses_numeric_version_and_exact_target() {
    let dir = tempfile::tempdir().unwrap();
    for (name, complete) in [
        ("runner-2.9.0-linux-x64", true),
        ("runner-2.10.0-linux-x64", true),
        ("runner-2.99.0-linux-x64", false),
        ("runner-2.100.0-linux-arm64", true),
        ("runner-2.101.0-native-linux-x64", true),
        ("runner-invalid-linux-x64", true),
    ] {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("run.sh"), b"").unwrap();
        std::fs::write(path.join("config.sh"), b"").unwrap();
        if complete {
            std::fs::write(path.join(CACHE_READY_MARKER), VERIFIED_MARKER).unwrap();
        }
    }
    let (version, path) = latest_verified_cache(dir.path(), "linux", "-linux-x64")
        .unwrap()
        .unwrap();
    assert_eq!(version, "2.10.0");
    assert_eq!(path, dir.path().join("runner-2.10.0-linux-x64"));
    assert!(latest_verified_cache(dir.path(), "linux", "-linux-arm")
        .unwrap()
        .is_none());
}

/// Shared download/extract/cache logic for a given `(os, arch)` runner build,
/// written directly into `runner_dir` (already versioned by the caller).
async fn fetch_and_cache(
    runner_dir: PathBuf,
    version: &str,
    os: &str,
    arch: &str,
) -> Result<PathBuf> {
    // Fast path: use only a cache that was explicitly marked complete.
    if cache_is_ready(&runner_dir, os) {
        tracing::debug!("Runner binary already cached at {:?}", runner_dir);
        return Ok(runner_dir);
    }

    // Serialize concurrent downloads — only one caller extracts at a time.
    let guard = DOWNLOAD_LOCK.lock().await;

    // Re-check after acquiring lock (another caller may have finished).
    if cache_is_ready(&runner_dir, os) {
        tracing::debug!("Runner binary already cached at {:?}", runner_dir);
        return Ok(runner_dir);
    }

    let version = version.to_owned();
    let os = os.to_owned();
    let arch = arch.to_owned();
    // Filesystem work may outlive a cancelled caller, especially ZIP extraction
    // on a blocking worker. Keep the lock in the task that owns the entire
    // transaction, not in the caller awaiting its result.
    spawn_cache_operation(guard, async move {
        download_and_extract(runner_dir, &version, &os, &arch).await
    })
    .await
    .context("Runner cache worker failed")?
}

fn spawn_cache_operation<T, F>(
    guard: tokio::sync::MutexGuard<'static, ()>,
    operation: F,
) -> tokio::task::JoinHandle<Result<T>>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T>> + Send + 'static,
{
    tokio::spawn(async move {
        let _guard = guard;
        operation.await
    })
}

const MAX_EXPANDED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 50_000;

const EXTRACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

struct DeadlineReader<R> {
    inner: R,
    deadline: std::time::Instant,
}

impl<R> DeadlineReader<R> {
    fn check(&self) -> std::io::Result<()> {
        check_extraction_deadline(self.deadline)
    }
}

fn check_extraction_deadline(deadline: std::time::Instant) -> std::io::Result<()> {
    if std::time::Instant::now() >= deadline {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Runner archive extraction timed out",
        ));
    }
    Ok(())
}

impl<R: std::io::Read> std::io::Read for DeadlineReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.check()?;
        self.inner.read(buf)
    }
}

impl<R: std::io::Seek> std::io::Seek for DeadlineReader<R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.check()?;
        self.inner.seek(pos)
    }
}

fn extract_zip<R: std::io::Read + std::io::Seek>(
    reader: R,
    destination: &Path,
    max_bytes: u64,
    max_entries: usize,
) -> Result<()> {
    extract_zip_until(
        reader,
        destination,
        max_bytes,
        max_entries,
        std::time::Instant::now() + EXTRACTION_TIMEOUT,
    )
}

fn extract_zip_until<R: std::io::Read + std::io::Seek>(
    reader: R,
    destination: &Path,
    max_bytes: u64,
    max_entries: usize,
    deadline: std::time::Instant,
) -> Result<()> {
    use std::io::{Read, Write};

    check_extraction_deadline(deadline)?;
    let mut archive = zip::ZipArchive::new(DeadlineReader {
        inner: reader,
        deadline,
    })?;
    if archive.len() > max_entries {
        anyhow::bail!("Runner ZIP contains too many entries");
    }
    let mut remaining = max_bytes;
    for index in 0..archive.len() {
        check_extraction_deadline(deadline)?;
        let entry = archive.by_index(index)?;
        let relative = entry.enclosed_name().context("Unsafe path in runner ZIP")?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            || entry.is_symlink()
        {
            anyhow::bail!("Unsupported path or link in runner ZIP");
        }
        let output = destination.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(output)?;
            continue;
        }
        let expected = entry.size();
        if expected > remaining {
            anyhow::bail!("Runner ZIP exceeds expanded size limit");
        }
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&output)?;
        let mut bounded = entry.take(remaining.saturating_add(1));
        let mut written = 0u64;
        let mut chunk = [0u8; 64 * 1024];
        loop {
            check_extraction_deadline(deadline)?;
            let count = bounded.read(&mut chunk)?;
            if count == 0 {
                break;
            }
            written += count as u64;
            if written > remaining || written > expected {
                anyhow::bail!("Runner ZIP contains an oversized or inconsistent entry");
            }
            file.write_all(&chunk[..count])?;
        }
        if written > remaining || written != expected {
            anyhow::bail!("Runner ZIP contains an oversized or inconsistent entry");
        }
        remaining -= written;
    }
    check_extraction_deadline(deadline)?;
    Ok(())
}

#[cfg(test)]
#[test]
fn zip_extraction_rejects_expansion_and_entry_limits() {
    use std::io::{Cursor, Write};
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file("file.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    writer.write_all(b"12345").unwrap();
    let bytes = writer.finish().unwrap().into_inner();
    let dir = tempfile::tempdir().unwrap();
    assert!(extract_zip(Cursor::new(&bytes), dir.path(), 4, 10).is_err());
    assert!(extract_zip(Cursor::new(&bytes), dir.path(), 10, 0).is_err());
    extract_zip(Cursor::new(bytes), dir.path(), 10, 10).unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("file.txt")).unwrap(),
        b"12345"
    );
}

#[cfg(test)]
#[test]
fn zip_extraction_rejects_expired_deadline_and_malformed_archive() {
    use std::io::Cursor;
    let dir = tempfile::tempdir().unwrap();
    let error = extract_zip_until(
        Cursor::new(Vec::<u8>::new()),
        dir.path(),
        1024,
        10,
        std::time::Instant::now(),
    )
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::TimedOut
    );
    assert!(extract_zip(Cursor::new(b"not a zip"), dir.path(), 1024, 10).is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

// Bound all decoded tar bytes, including headers, padding and extension
// records, not just the sizes declared by regular file entries.
struct TarBudget<R> {
    inner: R,
    remaining: u64,
    deadline: std::time::Instant,
}

impl<R: std::io::Read> std::io::Read for TarBudget<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        check_extraction_deadline(self.deadline)?;
        if buf.is_empty() {
            return Ok(0);
        }
        let limit = buf.len().min(self.remaining.saturating_add(1) as usize);
        let read = self.inner.read(&mut buf[..limit])?;
        if read as u64 > self.remaining {
            return Err(std::io::Error::other(
                "Runner tar exceeds decoded stream limit",
            ));
        }
        self.remaining -= read as u64;
        Ok(read)
    }
}

fn tar_stream<R: std::io::Read>(
    reader: R,
    max_bytes: u64,
    max_entries: usize,
    deadline: std::time::Instant,
) -> tar::Archive<TarBudget<flate2::read::MultiGzDecoder<R>>> {
    // Include a bounded allowance for tar headers and extension metadata.
    let overhead = (max_entries as u64)
        .saturating_mul(2048)
        .saturating_add(1024 * 1024);
    tar::Archive::new(TarBudget {
        inner: flate2::read::MultiGzDecoder::new(reader),
        remaining: max_bytes.saturating_add(overhead),
        deadline,
    })
}

fn extract_tar<R: std::io::Read + std::io::Seek>(
    mut reader: R,
    destination: &Path,
    max_bytes: u64,
    max_entries: usize,
) -> Result<()> {
    use std::io::{Read, SeekFrom, Write};
    let deadline = std::time::Instant::now() + EXTRACTION_TIMEOUT;

    // Raw preflight prevents the parser from allocating arbitrarily large
    // GNU long-name/PAX metadata and counts extension records as entries.
    {
        let mut archive = tar_stream(&mut reader, max_bytes, max_entries, deadline);
        for (index, entry) in archive.entries()?.raw(true).enumerate() {
            check_extraction_deadline(deadline)?;
            if index >= max_entries {
                anyhow::bail!("Runner tar contains too many entries");
            }
            let entry = entry?;
            let kind = entry.header().entry_type();
            if kind.is_gnu_longname() || kind.is_pax_local_extensions() {
                if entry.size() > 1024 * 1024 {
                    anyhow::bail!("Runner tar extension exceeds metadata limit");
                }
            } else if !(kind.is_file() || kind.is_dir()) {
                anyhow::bail!(
                    "Unsupported runner tar entry type (links and special files are not allowed)"
                );
            }
        }
        // Consume the remainder to enforce the decoded-byte limit and gzip CRC.
        std::io::copy(&mut archive.into_inner(), &mut std::io::sink())?;
    }

    reader.seek(SeekFrom::Start(0))?;
    let mut archive = tar_stream(reader, max_bytes, max_entries, deadline);
    let mut remaining = max_bytes;
    for (index, entry) in archive.entries()?.enumerate() {
        check_extraction_deadline(deadline)?;
        if index >= max_entries {
            anyhow::bail!("Runner tar contains too many entries");
        }
        let mut entry = entry?;
        let relative = entry.path()?.into_owned();
        if relative.components().any(|part| {
            !matches!(
                part,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }) {
            anyhow::bail!("Unsafe path in runner tar");
        }
        // Reject Windows path separators and drive prefixes on all hosts.
        if relative.to_string_lossy().contains(['\\', ':']) {
            anyhow::bail!("Nonportable path in runner tar");
        }
        let output = destination.join(relative);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            if entry.size() != 0 {
                anyhow::bail!("Nonempty directory record in runner tar");
            }
            std::fs::create_dir_all(output)?;
            continue;
        }
        if !kind.is_file() || output == destination {
            anyhow::bail!("Unsupported runner tar file");
        }
        let expected = entry.size();
        if expected > remaining {
            anyhow::bail!("Runner tar exceeds expanded size limit");
        }
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&output)?;
        let mut written = 0u64;
        let mut chunk = [0u8; 64 * 1024];
        loop {
            check_extraction_deadline(deadline)?;
            let count = entry.read(&mut chunk)?;
            if count == 0 {
                break;
            }
            written += count as u64;
            if written > expected || written > remaining {
                anyhow::bail!("Inconsistent runner tar size");
            }
            file.write_all(&chunk[..count])?;
        }
        if written != expected {
            anyhow::bail!("Truncated runner tar file");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Keep executable bits, but never restore setuid/setgid/sticky bits.
            file.set_permissions(std::fs::Permissions::from_mode(
                entry.header().mode()? & 0o777,
            ))?;
        }
        remaining -= written;
    }
    std::io::copy(&mut archive.into_inner(), &mut std::io::sink())?;
    check_extraction_deadline(deadline)?;
    Ok(())
}

#[cfg(test)]
#[test]
fn tar_expansion_limits_and_legacy_cache_marker() {
    use std::io::Cursor;
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o755);
    header.set_size(5);
    header.set_cksum();
    archive
        .append_data(&mut header, "run.sh", &b"12345"[..])
        .unwrap();
    let bytes = archive.into_inner().unwrap().finish().unwrap();
    let dir = tempfile::tempdir().unwrap();
    assert!(extract_tar(Cursor::new(&bytes), dir.path(), 4, 10).is_err());
    assert!(extract_tar(Cursor::new(&bytes), dir.path(), 10, 0).is_err());
    extract_tar(Cursor::new(bytes), dir.path(), 10, 10).unwrap();
    assert_eq!(std::fs::read(dir.path().join("run.sh")).unwrap(), b"12345");
    std::fs::write(dir.path().join("config.sh"), b"config").unwrap();
    std::fs::write(dir.path().join(CACHE_READY_MARKER), b"ready\n").unwrap();
    assert!(!cache_is_ready(dir.path(), "linux"));
}

#[derive(serde::Deserialize)]
struct ReleaseAsset {
    name: String,
    digest: Option<String>,
}

#[derive(serde::Deserialize)]
struct ReleaseMetadata {
    tag_name: String,
    assets: Vec<ReleaseAsset>,
}

fn expected_asset_digest(metadata: ReleaseMetadata, version: &str, name: &str) -> Result<String> {
    if metadata.tag_name != format!("v{version}") {
        anyhow::bail!("Runner metadata refers to an unexpected release");
    }
    let mut matching = metadata
        .assets
        .into_iter()
        .filter(|asset| asset.name == name);
    let digest = matching
        .next()
        .and_then(|asset| asset.digest)
        .context("No SHA-256 digest published for the runner archive")?;
    if matching.next().is_some() {
        anyhow::bail!("Ambiguous runner archive metadata");
    }
    let digest = digest
        .strip_prefix("sha256:")
        .context("Unsupported runner digest algorithm")?;
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("Invalid runner archive SHA-256 digest");
    }
    Ok(digest.to_ascii_lowercase())
}

async fn fetch_asset_digest(client: &reqwest::Client, version: &str, name: &str) -> Result<String> {
    let mut response = client
        .get(format!(
            "https://api.github.com/repos/actions/runner/releases/tags/v{version}"
        ))
        .header("User-Agent", "homerun-runner-manager")
        .send()
        .await?
        .error_for_status()?;
    const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
    let mut metadata = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_METADATA_BYTES.saturating_sub(metadata.len()) {
            anyhow::bail!("Runner release metadata exceeds size limit");
        }
        metadata.extend_from_slice(&chunk);
    }
    expected_asset_digest(serde_json::from_slice(&metadata)?, version, name)
}

fn verify_digest(hasher: Sha256, expected: &str) -> Result<()> {
    if format!("{:x}", hasher.finalize()) != expected {
        anyhow::bail!("Runner archive SHA-256 mismatch");
    }
    Ok(())
}

async fn download_and_extract(
    runner_dir: PathBuf,
    version: &str,
    os: &str,
    arch: &str,
) -> Result<PathBuf> {
    let run_script_path = runner_dir.join(runner_script_name(os, "run"));
    let config_script_path = runner_dir.join(runner_script_name(os, "config"));

    // A previous download/extraction may have died after creating `run.sh`
    // but before the archive was complete. Never layer a new extraction over
    // a directory whose completeness is unknown.
    if runner_dir.try_exists()? {
        tracing::warn!(
            "Discarding incomplete runner cache at {:?} before re-download",
            runner_dir
        );
        tokio::fs::remove_dir_all(&runner_dir)
            .await
            .with_context(|| {
                format!("Failed to remove incomplete runner cache {:?}", runner_dir)
            })?;
    }

    tokio::fs::create_dir_all(&runner_dir)
        .await
        .with_context(|| format!("Failed to create runner directory {:?}", runner_dir))?;

    let url = runner_download_url(version, os, arch);

    tracing::info!("Downloading runner from {}", url);

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(300))
        .build()?;
    let ext = if os == "win" { "zip" } else { "tar.gz" };
    let archive_name = format!("actions-runner-{os}-{arch}-{version}.{ext}");
    let expected_digest = fetch_asset_digest(&client, version, &archive_name)
        .await
        .context("Cannot verify runner release integrity")?;
    let response = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("Failed to download runner from {url}"))?;

    if !response.status().is_success() {
        anyhow::bail!("Failed to download runner: HTTP {}", response.status());
    }

    let archive_path = runner_dir.join(archive_name);

    use tokio::io::AsyncWriteExt;
    const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
    if response
        .content_length()
        .is_some_and(|size| size > MAX_ARCHIVE_BYTES)
    {
        anyhow::bail!("Runner archive exceeds the download size limit");
    }
    let mut response = response;
    let mut archive = tokio::fs::File::create(&archive_path).await?;
    let mut downloaded = 0u64;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response.chunk().await? {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_ARCHIVE_BYTES {
            anyhow::bail!("Runner archive exceeds the download size limit");
        }
        hasher.update(&chunk);
        archive.write_all(&chunk).await?;
    }
    archive.sync_all().await?;
    drop(archive);
    verify_digest(hasher, &expected_digest)?;

    tracing::info!("Extracting runner archive to {:?}", runner_dir);

    // Select the target archive format, independently of the daemon host OS.
    if ext == "zip" {
        let archive_clone = archive_path.clone();
        let dir_clone = runner_dir.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let file = std::fs::File::open(&archive_clone)?;
            extract_zip(file, &dir_clone, MAX_EXPANDED_BYTES, MAX_ARCHIVE_ENTRIES)
        })
        .await
        .context("Zip extraction task panicked")??;
    } else {
        let archive_clone = archive_path.clone();
        let dir_clone = runner_dir.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let file = std::fs::File::open(archive_clone)?;
            extract_tar(file, &dir_clone, MAX_EXPANDED_BYTES, MAX_ARCHIVE_ENTRIES)
        })
        .await
        .context("Tar extraction task panicked")??;
    }

    tokio::fs::remove_file(&archive_path)
        .await
        .with_context(|| format!("Failed to remove runner archive {:?}", archive_path))?;

    if !run_script_path.is_file() || !config_script_path.is_file() {
        anyhow::bail!(
            "Runner archive extraction incomplete: expected {:?} and {:?}",
            run_script_path,
            config_script_path
        );
    }

    // This must be the last write in the successful extraction path. If the
    // process exits before here, the next caller will discard and rebuild the
    // incomplete directory instead of accepting it as a cache hit.
    let marker_path = runner_dir.join(CACHE_READY_MARKER);
    let temp_marker = runner_dir.join(".homerun-cache-ready.tmp");
    let mut marker = tokio::fs::File::create(&temp_marker).await?;
    marker.write_all(VERIFIED_MARKER).await?;
    marker.sync_all().await?;
    drop(marker);
    tokio::fs::rename(&temp_marker, &marker_path)
        .await
        .with_context(|| format!("Failed to publish runner cache marker {:?}", marker_path))?;

    tracing::info!("Runner binary ready at {:?}", runner_dir);

    Ok(runner_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_or_mismatched_asset_digest() {
        let name = "actions-runner-win-x64-2.321.0.zip";
        let digest = format!("{:x}", Sha256::digest(b"verified archive"));
        let metadata = |value: Option<String>| ReleaseMetadata {
            tag_name: "v2.321.0".into(),
            assets: vec![ReleaseAsset {
                name: name.into(),
                digest: value,
            }],
        };
        assert!(expected_asset_digest(metadata(None), "2.321.0", name).is_err());
        assert!(
            expected_asset_digest(metadata(Some("sha256:invalid".into())), "2.321.0", name)
                .is_err()
        );
        let expected =
            expected_asset_digest(metadata(Some(format!("sha256:{digest}"))), "2.321.0", name)
                .unwrap();
        let mut valid = Sha256::new();
        valid.update(b"verified archive");
        assert!(verify_digest(valid, &expected).is_ok());
        let mut invalid = Sha256::new();
        invalid.update(b"corrupted archive");
        assert!(verify_digest(invalid, &expected).is_err());
    }

    #[tokio::test]
    async fn cache_transaction_keeps_lock_after_caller_disconnects() {
        static LOCK: Mutex<()> = Mutex::const_new(());
        let guard = LOCK.lock().await;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
        let worker = spawn_cache_operation(guard, async move {
            started_tx.send(()).unwrap();
            finish_rx.await.unwrap();
            completed_tx.send(()).unwrap();
            Ok(())
        });
        started_rx.await.unwrap();
        drop(worker);
        assert!(LOCK.try_lock().is_err());
        finish_tx.send(()).unwrap();
        completed_rx.await.unwrap();
        let _guard = tokio::time::timeout(std::time::Duration::from_secs(2), LOCK.lock())
            .await
            .expect("cache worker must release the lock after completion");
    }

    #[test]
    fn test_download_url_macos_arm64() {
        let url = runner_download_url("2.321.0", "osx", "arm64");
        assert_eq!(
            url,
            "https://github.com/actions/runner/releases/download/v2.321.0/actions-runner-osx-arm64-2.321.0.tar.gz"
        );
    }

    #[test]
    fn test_download_url_macos_x64() {
        let url = runner_download_url("2.321.0", "osx", "x64");
        assert_eq!(
            url,
            "https://github.com/actions/runner/releases/download/v2.321.0/actions-runner-osx-x64-2.321.0.tar.gz"
        );
    }

    #[test]
    fn test_download_url_windows_x64() {
        let url = runner_download_url("2.321.0", "win", "x64");
        assert_eq!(
            url,
            "https://github.com/actions/runner/releases/download/v2.321.0/actions-runner-win-x64-2.321.0.zip"
        );
    }

    #[test]
    fn test_download_url_linux_x64() {
        let url = runner_download_url("2.321.0", "linux", "x64");
        assert_eq!(
            url,
            "https://github.com/actions/runner/releases/download/v2.321.0/actions-runner-linux-x64-2.321.0.tar.gz"
        );
    }

    #[test]
    fn test_download_url_different_version() {
        let url = runner_download_url("2.300.0", "osx", "arm64");
        assert!(url.contains("v2.300.0"));
        assert!(url.contains("arm64"));
        assert!(url.ends_with(".tar.gz"));
    }

    #[test]
    fn test_download_url_contains_github_actions_runner() {
        let url = runner_download_url("2.321.0", "osx", "arm64");
        assert!(url.starts_with("https://github.com/actions/runner/releases/download/"));
    }

    #[test]
    fn test_detect_platform() {
        let (os, arch) = detect_platform();
        if cfg!(target_os = "macos") {
            assert_eq!(os, "osx");
        } else if cfg!(target_os = "windows") {
            assert_eq!(os, "win");
        } else {
            assert_eq!(os, "linux");
        }
        assert!(arch == "arm64" || arch == "x64");
    }

    #[test]
    fn test_detect_platform_os_is_correct() {
        let (os, _arch) = detect_platform();
        if cfg!(target_os = "macos") {
            assert_eq!(os, "osx");
        } else if cfg!(target_os = "windows") {
            assert_eq!(os, "win");
        } else {
            assert_eq!(os, "linux");
        }
    }

    #[test]
    fn test_detect_platform_arch_is_valid() {
        let (_os, arch) = detect_platform();
        assert!(arch == "arm64" || arch == "x64", "unexpected arch: {arch}");
    }

    #[test]
    fn test_cache_requires_completion_marker() {
        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::write(tmp.path().join("run.sh"), "#!/bin/bash\n").unwrap();
        std::fs::write(tmp.path().join("config.sh"), "#!/bin/bash\n").unwrap();

        assert!(
            !cache_is_ready(tmp.path(), "linux"),
            "scripts alone must not make an interrupted extraction a cache hit"
        );

        std::fs::write(tmp.path().join(CACHE_READY_MARKER), VERIFIED_MARKER).unwrap();
        assert!(cache_is_ready(tmp.path(), "linux"));
    }

    #[test]
    fn incomplete_marker_is_not_a_cache_hit() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("run.sh"), "run").unwrap();
        std::fs::write(tmp.path().join("config.sh"), "config").unwrap();
        for marker in ["", "rea", "ready", "ready\n", "invalid\n"] {
            std::fs::write(tmp.path().join(CACHE_READY_MARKER), marker).unwrap();
            assert!(!cache_is_ready(tmp.path(), "linux"), "{marker:?}");
        }
        std::fs::write(tmp.path().join(CACHE_READY_MARKER), VERIFIED_MARKER).unwrap();
        assert!(cache_is_ready(tmp.path(), "linux"));
    }

    #[test]
    fn container_architecture_rejects_path_components_and_unknown_targets() {
        for arch in ["x64", "arm64", "arm"] {
            assert!(validate_container_arch(arch).is_ok());
        }
        for arch in ["", "../x64", "x64/../../escape", "x86", "aarch64"] {
            assert!(validate_container_arch(arch).is_err());
        }
    }

    #[test]
    fn test_cache_marker_requires_both_scripts() {
        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::write(tmp.path().join(CACHE_READY_MARKER), VERIFIED_MARKER).unwrap();
        std::fs::write(tmp.path().join("run.sh"), "#!/bin/bash\n").unwrap();

        assert!(!cache_is_ready(tmp.path(), "linux"));

        std::fs::write(tmp.path().join("config.sh"), "#!/bin/bash\n").unwrap();
        assert!(cache_is_ready(tmp.path(), "linux"));
    }

    #[test]
    fn test_cache_ready_uses_target_os_script_extension() {
        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::write(tmp.path().join(CACHE_READY_MARKER), VERIFIED_MARKER).unwrap();
        std::fs::write(tmp.path().join("run.sh"), "#!/bin/bash\n").unwrap();
        std::fs::write(tmp.path().join("config.sh"), "#!/bin/bash\n").unwrap();

        assert!(cache_is_ready(tmp.path(), "linux"));
        assert!(
            !cache_is_ready(tmp.path(), "win"),
            "container Linux cache must not be mistaken for a Windows cache"
        );
    }

    /// Test the cache-hit early-return building blocks without making a network call.
    #[test]
    fn test_complete_cache_is_recognized() {
        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        let runner_dir = tmp.path().join("runner-2.999.0");
        std::fs::create_dir_all(&runner_dir).expect("failed to create runner dir");
        std::fs::write(runner_dir.join("run.sh"), "#!/bin/bash\necho runner")
            .expect("failed to write run script");
        std::fs::write(runner_dir.join("config.sh"), "#!/bin/bash\necho config")
            .expect("failed to write config script");
        std::fs::write(runner_dir.join(CACHE_READY_MARKER), VERIFIED_MARKER)
            .expect("failed to write marker");

        assert!(cache_is_ready(&runner_dir, "linux"));
    }

    /// Verify that runner_download_url produces a URL that correctly incorporates
    /// all three parameters without any confusion between them.
    #[test]
    fn test_download_url_components_are_distinct() {
        let version = "1.2.3";
        let os = "osx";
        let arch = "arm64";
        let url = runner_download_url(version, os, arch);
        // All three are present
        assert!(url.contains(version));
        assert!(url.contains(os));
        assert!(url.contains(arch));
        // Version appears after the /v prefix on the release path AND in the filename
        assert!(url.contains(&format!("v{version}")));
        assert!(url.contains(&format!("actions-runner-{os}-{arch}-{version}")));
    }

    /// Test that runner_download_url with edge case version still produces a valid URL structure.
    #[test]
    fn test_download_url_with_edge_case_version() {
        let url = runner_download_url("0.0.0", "osx", "x64");
        assert!(url.starts_with("https://"));
        assert!(url.ends_with(".tar.gz"));
        assert!(url.contains("0.0.0"));
    }

    /// Verify that detect_platform always returns the same value (deterministic).
    #[test]
    fn test_detect_platform_is_deterministic() {
        let (os1, arch1) = detect_platform();
        let (os2, arch2) = detect_platform();
        assert_eq!(os1, os2);
        assert_eq!(arch1, arch2);
    }

    /// The URL must always use HTTPS (not HTTP or any other scheme).
    #[test]
    fn test_download_url_is_https() {
        let url = runner_download_url("2.321.0", "osx", "arm64");
        assert!(url.starts_with("https://"), "URL must use HTTPS: {url}");
    }

    /// Ensure the URL embeds the version in both the release path and the filename.
    #[test]
    fn test_download_url_version_in_path_and_filename() {
        let version = "2.400.1";
        let url = runner_download_url(version, "osx", "arm64");
        // The release tag part (e.g. /download/v2.400.1/)
        assert!(
            url.contains(&format!("v{version}")),
            "release path missing v-prefix: {url}"
        );
        // The archive filename (e.g. actions-runner-osx-arm64-2.400.1.tar.gz)
        assert!(
            url.contains(&format!("actions-runner-osx-arm64-{version}.tar.gz")),
            "filename missing version: {url}"
        );
    }

    /// Validate URL format consistency across several version strings.
    #[test]
    fn test_download_url_format_consistency() {
        for version in &["2.300.0", "2.321.0", "3.0.0", "10.0.100"] {
            let url = runner_download_url(version, "osx", "arm64");
            assert!(url.starts_with("https://github.com/actions/runner/releases/download/v"));
            assert!(url.ends_with(".tar.gz"));
        }
    }

    #[test]
    fn test_detect_platform_arch_not_empty() {
        let (_os, arch) = detect_platform();
        assert!(!arch.is_empty(), "arch must not be empty");
    }
}
