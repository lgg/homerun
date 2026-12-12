//! Optional Linux cgroup v2 runtime containment using a delegated directory.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Runtime,
    Script,
}

impl Kind {
    fn record(self, directory: &Path) -> PathBuf {
        directory.join(match self {
            Self::Runtime => ".homerun-native-cgroup",
            Self::Script => ".homerun-native-script-cgroup",
        })
    }
}
const CGROUP2_MAGIC: libc::c_long = 0x63677270;
const MAX_GROUPS: usize = 4096;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    scope: String,
    boot: String,
    root: PathBuf,
    root_dev: u64,
    root_ino: u64,
    group_dev: u64,
    group_ino: u64,
}

fn boot_id() -> Result<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let id = id.trim().to_owned();
    uuid::Uuid::parse_str(&id)?;
    Ok(id)
}

fn group_name(scope: &str) -> Result<String> {
    anyhow::ensure!(
        uuid::Uuid::parse_str(scope)?.to_string() == scope,
        "Invalid native cgroup scope"
    );
    Ok(format!("homerun-{scope}"))
}

fn verify_cgroup_fs(path: &Path) -> Result<()> {
    let raw = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(raw.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("Cannot inspect delegated cgroup filesystem");
    }
    anyhow::ensure!(
        stat.f_type == CGROUP2_MAGIC,
        "Configured path is not a cgroup v2 filesystem"
    );
    Ok(())
}

fn read_record(directory: &Path, scope: &str, kind: Kind) -> Result<Option<Record>> {
    let path = kind.record(directory);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => anyhow::ensure!(
            meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= 16384,
            "Invalid native cgroup record"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let record: Record = serde_json::from_slice(&std::fs::read(path)?)?;
    anyhow::ensure!(record.scope == scope, "Native cgroup scope changed");
    group_name(scope)?;
    Ok(Some(record))
}

pub(super) fn ensure_no_record(directory: &Path, kind: Kind) -> Result<()> {
    match std::fs::symlink_metadata(kind.record(directory)) {
        Ok(_) => anyhow::bail!("Previous native cgroup ownership remains unresolved"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn has_scope(directory: &Path, scope: &str, kind: Kind) -> Result<bool> {
    Ok(read_record(directory, scope, kind)?.is_some())
}

struct VerifiedGroup {
    path: PathBuf,
    directory: File,
}

impl VerifiedGroup {
    fn open_control(&self, name: &str, write: bool) -> Result<File> {
        let name = std::ffi::CString::new(name)?;
        let mode = if write {
            libc::O_WRONLY
        } else {
            libc::O_RDONLY
        };
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                mode | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn populated(&self) -> Result<bool> {
        let mut contents = String::new();
        self.open_control("cgroup.events", false)?
            .take(4096)
            .read_to_string(&mut contents)?;
        parse_populated(&contents)
    }

    fn kill(&self) -> Result<()> {
        self.open_control("cgroup.kill", true)?.write_all(b"1\n")?;
        Ok(())
    }

    fn anchored_path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }

    fn remove_empty(&self) -> Result<()> {
        anyhow::ensure!(
            !self.populated()?,
            "Refusing to remove a populated native cgroup"
        );
        let anchor = self.anchored_path();
        // Nested cgroups are removed via the pinned directory, not through
        // a possibly substituted textual path.
        for path in group_dirs(&anchor)?.into_iter().skip(1).rev() {
            std::fs::remove_dir(path)?;
        }
        let current = std::fs::symlink_metadata(&self.path)?;
        let pinned = self.directory.metadata()?;
        anyhow::ensure!(
            current.is_dir()
                && !current.file_type().is_symlink()
                && current.dev() == pinned.dev()
                && current.ino() == pinned.ino(),
            "Native cgroup path changed before removal"
        );
        std::fs::remove_dir(&self.path)?;
        Ok(())
    }
}

impl Record {
    /// Pin the actual cgroup directory before opening control files.
    /// On cgroup v2 (unlike v1), kernfs has no cgroup rename operation.
    /// Removal requires an empty group. Absence is evidence only after
    /// verifying the same boot, root path, filesystem and root identity.
    fn verified_group(&self) -> Result<Option<VerifiedGroup>> {
        if self.boot != boot_id()? {
            return Ok(None);
        }
        anyhow::ensure!(
            self.root.is_absolute() && self.root.canonicalize()? == self.root,
            "Native cgroup root changed"
        );
        verify_cgroup_fs(&self.root)?;
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.root)?;
        let meta = root.metadata()?;
        anyhow::ensure!(
            meta.dev() == self.root_dev && meta.ino() == self.root_ino,
            "Native cgroup root identity changed"
        );
        let name = group_name(&self.scope)?;
        let path = self.root.join(&name);
        let name = std::ffi::CString::new(name)?;
        let fd = unsafe {
            libc::openat(
                root.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error.into());
        }
        let directory = unsafe { File::from_raw_fd(fd) };
        let meta = directory.metadata()?;
        anyhow::ensure!(
            meta.dev() == self.group_dev && meta.ino() == self.group_ino,
            "Native cgroup identity changed; refusing to signal"
        );
        Ok(Some(VerifiedGroup { path, directory }))
    }
}

pub(super) fn prepare(
    command: &mut tokio::process::Command,
    directory: &Path,
    scope: &str,
    kind: Kind,
) -> Result<()> {
    ensure_no_record(directory, kind)?;
    let Some(configured) = std::env::var_os("HOMERUN_CGROUP_ROOT") else {
        return Ok(());
    };
    let root = PathBuf::from(configured);
    anyhow::ensure!(
        root.is_absolute(),
        "HOMERUN_CGROUP_ROOT must be an absolute delegated directory"
    );
    let root = root
        .canonicalize()
        .context("Cannot resolve HOMERUN_CGROUP_ROOT")?;
    verify_cgroup_fs(&root)?;
    let root_meta = std::fs::metadata(&root)?;
    let group = root.join(group_name(scope)?);
    std::fs::create_dir(&group).context("Cannot create delegated native runner cgroup")?;
    let prepared = (|| -> Result<File> {
        let group_meta = std::fs::metadata(&group)?;
        let record = Record {
            scope: scope.to_owned(),
            boot: boot_id()?,
            root,
            root_dev: root_meta.dev(),
            root_ino: root_meta.ino(),
            group_dev: group_meta.dev(),
            group_ino: group_meta.ino(),
        };
        let verified = record
            .verified_group()?
            .context("New cgroup vanished before admission")?;
        anyhow::ensure!(
            !verified.populated()?,
            "New native cgroup unexpectedly populated"
        );
        // Verify actual kill permission while no process has been admitted.
        verified
            .kill()
            .context("Delegated cgroup.kill is not usable")?;
        let membership = verified.open_control("cgroup.procs", true)?;
        let path = kind.record(directory);
        crate::persistence::atomic_write(&path, &serde_json::to_vec(&record)?, Some(0o600))?;
        crate::persistence::sync_parent(&path)?;
        Ok(membership)
    })();
    let membership = match prepared {
        Ok(membership) => membership,
        Err(error) => {
            // If ownership was already committed, the caller's normal
            // cleanup must verify and drain that exact group.
            // Only a definitely unrecorded, never-admitted group is removed here.
            if matches!(
                std::fs::symlink_metadata(kind.record(directory)),
                Err(ref inspection) if inspection.kind() == std::io::ErrorKind::NotFound
            ) {
                if let Err(cleanup) = std::fs::remove_dir(&group) {
                    tracing::warn!(%cleanup, path = %group.display(), "Cannot remove unstarted native cgroup");
                }
            }
            return Err(error.context("Delegated native cgroup setup failed"));
        }
    };
    // cgroup.procs accepts 0 to move the calling process. Only async-signal-
    // safe operations are performed in this pre-exec callback.
    unsafe {
        command.pre_exec(move || {
            let bytes = b"0\n";
            let written = libc::write(membership.as_raw_fd(), bytes.as_ptr().cast(), bytes.len());
            if written != bytes.len() as isize {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

fn parse_populated(contents: &str) -> Result<bool> {
    let mut result = None;
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("populated") {
            continue;
        }
        let value = match fields.next() {
            Some("0") => false,
            Some("1") => true,
            _ => anyhow::bail!("Invalid cgroup populated value"),
        };
        anyhow::ensure!(
            fields.next().is_none() && result.is_none(),
            "Ambiguous cgroup populated value"
        );
        result = Some(value);
    }
    result.context("Missing cgroup populated value")
}

fn group_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut groups = vec![root.to_owned()];
    let mut index = 0;
    while index < groups.len() {
        for entry in std::fs::read_dir(&groups[index])? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                anyhow::ensure!(
                    groups.len() < MAX_GROUPS,
                    "Too many native cgroup subgroups"
                );
                groups.push(entry.path());
            }
        }
        index += 1;
    }
    Ok(groups)
}

pub(super) fn member(directory: &Path, scope: &str, pid: u32) -> Result<Option<bool>> {
    let Some(record) = read_record(directory, scope, Kind::Runtime)? else {
        return Ok(None);
    };
    let Some(group) = record.verified_group()? else {
        return Ok(Some(false));
    };
    let expected = pid.to_string();
    for path in group_dirs(&group.anchored_path())? {
        let mut list = String::new();
        File::open(path.join("cgroup.procs"))?
            .take(16 * 1024 * 1024 + 1)
            .read_to_string(&mut list)?;
        anyhow::ensure!(
            list.len() <= 16 * 1024 * 1024,
            "Native cgroup process list exceeds limit"
        );
        if list.lines().any(|line| line == expected) {
            return Ok(Some(true));
        }
    }
    Ok(Some(false))
}

pub(super) async fn cleanup(directory: &Path, scope: &str, kind: Kind) -> Result<()> {
    let Some(record) = read_record(directory, scope, kind)? else {
        return Ok(());
    };
    let path = kind.record(directory);
    if let Some(group) = record.verified_group()? {
        group.kill().context("Cannot kill owned native cgroup")?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
        while group.populated()? {
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "Native cgroup remains populated"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        group
            .remove_empty()
            .context("Cannot remove empty native cgroup")?;
    }
    std::fs::remove_file(&path)?;
    crate::persistence::sync_parent(&path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires an explicitly delegated writable cgroup v2; exercised by the required Linux quality step"]
    async fn linux_delegated_cgroup_cleanup_retries_after_group_removal() {
        let directory = tempfile::tempdir().unwrap();
        let scope = uuid::Uuid::new_v4().to_string();
        let mut command = tokio::process::Command::new("unused-fixture");
        prepare(&mut command, directory.path(), &scope, Kind::Runtime).unwrap();
        let record = read_record(directory.path(), &scope, Kind::Runtime)
            .unwrap()
            .unwrap();
        let group = record.root.join(group_name(&scope).unwrap());
        let renamed = record.root.join(format!("renamed-{scope}"));

        // The v2 kernfs syscall table has no rename callback.
        // Verify this on the actual delegated acceptance environment.
        let rename = std::fs::rename(&group, &renamed);
        if rename.is_ok() {
            std::fs::rename(&renamed, &group).unwrap();
        }
        let rename_error = rename.unwrap_err();
        assert_eq!(rename_error.raw_os_error(), Some(libc::EPERM));

        // Simulate interruption after deleting an empty kernel group, but
        // before removing the durable ownership record.
        let verified = record.verified_group().unwrap().unwrap();
        verified.kill().unwrap();
        assert!(!verified.populated().unwrap());
        verified.remove_empty().unwrap();
        assert!(read_record(directory.path(), &scope, Kind::Runtime)
            .unwrap()
            .is_some());
        cleanup(directory.path(), &scope, Kind::Runtime)
            .await
            .unwrap();
        ensure_no_record(directory.path(), Kind::Runtime).unwrap();
    }

    #[test]
    fn script_and_runtime_records_are_independent() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Kind::Runtime.record(directory.path());
        let script = Kind::Script.record(directory.path());
        assert_ne!(runtime, script);
        std::fs::write(&script, b"fixture").unwrap();
        assert!(ensure_no_record(directory.path(), Kind::Runtime).is_ok());
        assert!(ensure_no_record(directory.path(), Kind::Script).is_err());
    }

    #[test]
    fn populated_parser_rejects_missing_and_ambiguous_values() {
        assert!(!parse_populated("populated 0\nfrozen 0\n").unwrap());
        assert!(parse_populated("populated 1\n").unwrap());
        for malformed in [
            "",
            "populated 2",
            "populated 0\npopulated 1",
            "populated 0 1",
        ] {
            assert!(parse_populated(malformed).is_err());
        }
    }

    #[test]
    fn group_name_rejects_path_components_and_noncanonical_scope() {
        assert!(group_name("../outside").is_err());
        assert!(group_name("00000000-0000-0000-0000-000000000000").is_ok());
    }
}
