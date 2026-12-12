//! Optional Linux cgroup v2 runtime containment using a delegated directory.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};

const RECORD: &str = ".homerun-native-cgroup";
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
    anyhow::ensure!(uuid::Uuid::parse_str(scope)?.to_string() == scope, "Invalid native cgroup scope");
    Ok(format!("homerun-{scope}"))
}

fn verify_cgroup_fs(path: &Path) -> Result<()> {
    let raw = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(raw.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error()).context("Cannot inspect delegated cgroup filesystem");
    }
    anyhow::ensure!(stat.f_type == CGROUP2_MAGIC, "Configured path is not a cgroup v2 filesystem");
    Ok(())
}

fn read_record(directory: &Path, scope: &str) -> Result<Option<Record>> {
    let path = directory.join(RECORD);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => anyhow::ensure!(meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= 16384, "Invalid native cgroup record"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let record: Record = serde_json::from_slice(&std::fs::read(path)?)?;
    anyhow::ensure!(record.scope == scope, "Native cgroup scope changed");
    group_name(scope)?;
    Ok(Some(record))
}

pub(super) fn ensure_no_record(directory: &Path) -> Result<()> {
    match std::fs::symlink_metadata(directory.join(RECORD)) {
        Ok(_) => anyhow::bail!("Previous native cgroup ownership remains unresolved"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

impl Record {
    /// A vanished group on the same verified root cannot contain processes:
    /// the kernel only permits removing an empty cgroup.
    fn verified_group(&self) -> Result<Option<PathBuf>> {
        if self.boot != boot_id()? {
            return Ok(None);
        }
        anyhow::ensure!(self.root.is_absolute() && self.root.canonicalize()? == self.root, "Native cgroup root changed");
        verify_cgroup_fs(&self.root)?;
        let root = std::fs::metadata(&self.root)?;
        anyhow::ensure!(root.dev() == self.root_dev && root.ino() == self.root_ino,
            "Native cgroup root identity changed");
        let path = self.root.join(group_name(&self.scope)?);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(meta.is_dir() && !meta.file_type().is_symlink() && meta.dev() == self.group_dev && meta.ino() == self.group_ino,
            "Native cgroup identity changed; refusing to signal");
        Ok(Some(path))
    }
}

pub(super) fn prepare(command: &mut tokio::process::Command, directory: &Path, scope: &str) -> Result<()> {
    let Some(configured) = std::env::var_os("HOMERUN_CGROUP_ROOT") else {
        return Ok(());
    };
    let root = PathBuf::from(configured);
    anyhow::ensure!(root.is_absolute(), "HOMERUN_CGROUP_ROOT must be an absolute delegated directory");
    let root = root.canonicalize().context("Cannot resolve HOMERUN_CGROUP_ROOT")?;
    verify_cgroup_fs(&root)?;
    let root_meta = std::fs::metadata(&root)?;
    let group = root.join(group_name(scope)?);
    std::fs::create_dir(&group).context("Cannot create delegated native runner cgroup")?;
    let prepared = (|| -> Result<File> {
        let group_meta = std::fs::metadata(&group)?;
        let membership = OpenOptions::new().write(true).open(group.join("cgroup.procs"))?;
        // Verify the exact kill primitive is available before starting work.
        let _kill = OpenOptions::new().write(true).open(group.join("cgroup.kill"))?;
        anyhow::ensure!(!read_populated(&group)?, "New native cgroup unexpectedly populated");
        let record = Record {
            scope: scope.to_owned(), boot: boot_id()?, root,
            root_dev: root_meta.dev(), root_ino: root_meta.ino(),
            group_dev: group_meta.dev(), group_ino: group_meta.ino(),
        };
        crate::persistence::atomic_write(&directory.join(RECORD), &serde_json::to_vec(&record)?, Some(0o600))?;
        crate::persistence::sync_parent(&directory.join(RECORD))?;
        Ok(membership)
    })();
    let membership = match prepared {
        Ok(membership) => membership,
        Err(error) => {
            // No child has been spawned. An empty directory can be removed.
            let _ = std::fs::remove_dir(&group);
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
        if fields.next() != Some("populated") { continue; }
        let value = match fields.next() {
            Some("0") => false,
            Some("1") => true,
            _ => anyhow::bail!("Invalid cgroup populated value"),
        };
        anyhow::ensure!(fields.next().is_none() && result.is_none(), "Ambiguous cgroup populated value");
        result = Some(value);
    }
    result.context("Missing cgroup populated value")
}

fn read_populated(group: &Path) -> Result<bool> {
    parse_populated(&std::fs::read_to_string(group.join("cgroup.events"))?)
}

fn group_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut groups = vec![root.to_owned()];
    let mut index = 0;
    while index < groups.len() {
        for entry in std::fs::read_dir(&groups[index])? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                anyhow::ensure!(groups.len() < MAX_GROUPS, "Too many native cgroup subgroups");
                groups.push(entry.path());
            }
        }
        index += 1;
    }
    Ok(groups)
}

pub(super) fn member(directory: &Path, scope: &str, pid: u32) -> Result<Option<bool>> {
    let Some(record) = read_record(directory, scope)? else { return Ok(None); };
    let Some(group) = record.verified_group()? else { return Ok(Some(false)); };
    let expected = pid.to_string();
    for path in group_dirs(&group)? {
        let mut list = String::new();
        File::open(path.join("cgroup.procs"))?.take(16 * 1024 * 1024 + 1).read_to_string(&mut list)?;
        anyhow::ensure!(list.len() <= 16 * 1024 * 1024, "Native cgroup process list exceeds limit");
        if list.lines().any(|line| line == expected) { return Ok(Some(true)); }
    }
    Ok(Some(false))
}

pub(super) async fn cleanup(directory: &Path, scope: &str) -> Result<()> {
    let Some(record) = read_record(directory, scope)? else { return Ok(()); };
    if let Some(group) = record.verified_group()? {
        std::fs::write(group.join("cgroup.kill"), b"1\n").context("Cannot kill owned native cgroup")?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
        while read_populated(&group)? {
            anyhow::ensure!(tokio::time::Instant::now() < deadline, "Native cgroup remains populated");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        // Remove nested groups only after the entire tree is empty.
        for path in group_dirs(&group)?.into_iter().rev() {
            std::fs::remove_dir(path).context("Cannot remove empty native cgroup")?;
        }
    }
    std::fs::remove_file(directory.join(RECORD))?;
    crate::persistence::sync_parent(&directory.join(RECORD))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn populated_parser_rejects_missing_and_ambiguous_values() {
        assert!(!parse_populated("populated 0\nfrozen 0\n").unwrap());
        assert!(parse_populated("populated 1\n").unwrap());
        for malformed in ["", "populated 2", "populated 0\npopulated 1", "populated 0 1"] {
            assert!(parse_populated(malformed).is_err());
        }
    }

    #[test]
    fn group_name_rejects_path_components_and_noncanonical_scope() {
        assert!(group_name("../outside").is_err());
        assert!(group_name("00000000-0000-0000-0000-000000000000").is_ok());
    }
}
