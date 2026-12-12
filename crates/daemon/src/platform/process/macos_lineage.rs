//! Darwin original-parent lineage supplements inherited scope markers.
//! A sampled process table cannot prove discovery of an unobserved fork chain.
use super::macos_identity::Identity;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

const RECORD: &str = ".homerun-native-lineage";
const MAX_SNAPSHOT_IDENTITIES: usize = 65_536;
const IDS_PER_PAGE: u64 = 4096;
const PAGE_BYTES: usize = (IDS_PER_PAGE / 8) as usize;
const MAX_RECORD_BYTES: u64 = 2 * 1024 * 1024;

// A cancelled async caller cannot cancel an already-running blocking scan.
// Serialize read/extend/flush and retirement so a late observer cannot
// overwrite a newer page or recreate pages after cleanup.
static JOURNAL_TRANSACTION: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn journal_transaction() -> Result<std::sync::MutexGuard<'static, ()>> {
    JOURNAL_TRANSACTION
        .lock()
        .map_err(|_| anyhow::anyhow!("Darwin lineage transaction poisoned"))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    scope: String,
    boot: String,
    // Empty means a root has not yet been committed. Never infer absence
    // of processes from this pending record.
    known: BTreeSet<u64>,
    // Commit cleanup before removing the exact-membership pages. This makes
    // interrupted journal reclamation retryable without losing evidence.
    #[serde(default)]
    finished: bool,
}

fn boot_session() -> Result<String> {
    let mut bytes = [0_u8; 64];
    let mut length = bytes.len();
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error()).context("Cannot identify Darwin boot session");
    }
    anyhow::ensure!(
        length > 1 && length <= bytes.len(),
        "Invalid Darwin boot session length"
    );
    let end = bytes[..length]
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(length);
    let id = uuid::Uuid::parse_str(std::str::from_utf8(&bytes[..end])?)?;
    Ok(id.to_string())
}

pub(super) fn has_record(directory: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(directory.join(RECORD)) {
        Ok(meta) => {
            anyhow::ensure!(
                meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= MAX_RECORD_BYTES,
                "Invalid Darwin lineage record"
            );
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn ensure_no_record(directory: &Path) -> Result<()> {
    anyhow::ensure!(
        !has_record(directory)?,
        "Previous Darwin lineage ownership remains unresolved"
    );
    Ok(())
}

fn read(directory: &Path, scope: &str) -> Result<Option<Record>> {
    if !has_record(directory)? {
        return Ok(None);
    }
    let record: Record = serde_json::from_slice(&std::fs::read(directory.join(RECORD))?)?;
    anyhow::ensure!(
        record.scope == scope && uuid::Uuid::parse_str(scope)?.to_string() == scope,
        "Darwin lineage scope changed"
    );
    anyhow::ensure!(
        uuid::Uuid::parse_str(&record.boot)?.to_string() == record.boot
            && record.known.len() <= MAX_SNAPSHOT_IDENTITIES
            && !record.known.contains(&0),
        "Invalid Darwin lineage identity record"
    );
    Ok(Some(record))
}

fn save(directory: &Path, record: &Record) -> Result<()> {
    let path = directory.join(RECORD);
    let bytes = serde_json::to_vec(record)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_RECORD_BYTES,
        "Darwin lineage record exceeds limit"
    );
    crate::persistence::atomic_write(&path, &bytes, Some(0o600))?;
    crate::persistence::sync_parent(&path)?;
    Ok(())
}

pub(super) fn prepare(directory: &Path, scope: &str) -> Result<()> {
    let _transaction = journal_transaction()?;
    ensure_no_record(directory)?;
    let record = Record {
        scope: scope.to_owned(),
        boot: boot_session()?,
        known: BTreeSet::new(),
        finished: false,
    };
    save(directory, &record)
}

pub(super) fn capture_root(directory: &Path, scope: &str, pid: u32) -> Result<()> {
    let _transaction = journal_transaction()?;
    let mut record = read(directory, scope)?.context("Missing pending Darwin lineage record")?;
    anyhow::ensure!(
        record.boot == boot_session()? && record.known.is_empty() && !record.finished,
        "Darwin lineage admission changed"
    );
    let root = Identity::read_owned_root(pid)?.context("Cannot identify owned Darwin root")?;
    record.known.insert(root.unique_id());
    save(directory, &record)
}

fn expand_known(
    known: &mut BTreeSet<u64>,
    pairs: impl IntoIterator<Item = (u64, u64)>,
) -> Result<()> {
    let mut by_parent: HashMap<u64, Vec<u64>> = HashMap::new();
    for (child, parent) in pairs {
        if child != 0 && parent != 0 && child != parent {
            by_parent.entry(parent).or_default().push(child);
        }
    }
    let mut queue: VecDeque<u64> = known.iter().copied().collect();
    while let Some(parent) = queue.pop_front() {
        if let Some(children) = by_parent.remove(&parent) {
            for child in children {
                if known.insert(child) {
                    anyhow::ensure!(
                        known.len() <= 2 * MAX_SNAPSHOT_IDENTITIES,
                        "Darwin lineage snapshot exceeds limit"
                    );
                    queue.push_back(child);
                }
            }
        }
    }
    Ok(())
}

/// Exact historical membership, partitioned by kernel ID. Memory use is
/// proportional to a bounded current snapshot, not all previous job forks.
/// Sparse pages use 512 bytes per 4096 possible IDs, including dead ancestors.
struct Journal {
    path: PathBuf,
    pages: BTreeMap<u64, [u8; PAGE_BYTES]>,
    dirty: BTreeSet<u64>,
}

impl Journal {
    fn path(directory: &Path, scope: &str) -> PathBuf {
        directory.join(format!(".homerun-lineage-pages-{scope}"))
    }

    fn open(directory: &Path, scope: &str) -> Result<Self> {
        let path = Self::path(directory, scope);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => anyhow::ensure!(
                meta.is_dir() && !meta.file_type().is_symlink(),
                "Invalid Darwin lineage page directory"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&path)?;
                crate::persistence::sync_parent(&path)?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(Self {
            path,
            pages: BTreeMap::new(),
            dirty: BTreeSet::new(),
        })
    }

    fn page(&mut self, number: u64) -> Result<&mut [u8; PAGE_BYTES]> {
        use std::collections::btree_map::Entry;
        let path = self.path.join(format!("{number:016x}"));
        match self.pages.entry(number) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let bytes = match std::fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        anyhow::ensure!(
                            meta.is_file()
                                && !meta.file_type().is_symlink()
                                && meta.len() == PAGE_BYTES as u64,
                            "Invalid Darwin lineage membership page"
                        );
                        let bytes = std::fs::read(path)?;
                        <[u8; PAGE_BYTES]>::try_from(bytes)
                            .map_err(|_| anyhow::anyhow!("Darwin lineage page length changed"))?
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => [0; PAGE_BYTES],
                    Err(error) => return Err(error.into()),
                };
                Ok(entry.insert(bytes))
            }
        }
    }

    fn contains(&mut self, id: u64) -> Result<bool> {
        let bit = (id % IDS_PER_PAGE) as usize;
        Ok(self.page(id / IDS_PER_PAGE)?[bit / 8] & (1 << (bit % 8)) != 0)
    }

    fn insert(&mut self, id: u64) -> Result<()> {
        let bit = (id % IDS_PER_PAGE) as usize;
        let number = id / IDS_PER_PAGE;
        let byte = &mut self.page(number)?[bit / 8];
        let mask = 1 << (bit % 8);
        if *byte & mask == 0 {
            *byte |= mask;
            self.dirty.insert(number);
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        for number in &self.dirty {
            let path = self.path.join(format!("{number:016x}"));
            crate::persistence::atomic_write(&path, &self.pages[number], Some(0o600))?;
        }
        // Confirm directory metadata durability for every page replacement.
        std::fs::File::open(&self.path)?.sync_all()?;
        Ok(())
    }
}

pub(super) fn observe(directory: &Path, scope: &str) -> Result<Vec<Identity>> {
    let _transaction = journal_transaction()?;
    let Some(record) = read(directory, scope)? else {
        return Ok(Vec::new());
    };
    // Process unique IDs are boot-local. Never signal using a previous
    // boot's IDs. A reboot terminates every process of that old lineage.
    if record.finished || record.boot != boot_session()? {
        return Ok(Vec::new());
    }
    anyhow::ensure!(
        !record.known.is_empty(),
        "Darwin root identity was not committed"
    );
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    anyhow::ensure!(
        system.process(Pid::from_u32(std::process::id())).is_some(),
        "Darwin process enumeration did not include the daemon"
    );
    let mut snapshot = Vec::new();
    for (pid, process) in system.processes() {
        let pid = pid.as_u32();
        if pid == 0 || pid == std::process::id() || process.status() == ProcessStatus::Zombie {
            continue;
        }
        if let Some(identity) = Identity::read(pid)? {
            snapshot.push(identity);
            anyhow::ensure!(
                snapshot.len() <= MAX_SNAPSHOT_IDENTITIES,
                "Darwin process snapshot exceeds limit"
            );
        }
    }
    let mut journal = Journal::open(directory, scope)?;
    let mut known = BTreeSet::new();
    for identity in &snapshot {
        for id in [identity.unique_id(), identity.parent_unique_id()] {
            if id != 0 && (record.known.contains(&id) || journal.contains(id)?) {
                known.insert(id);
            }
        }
    }
    expand_known(
        &mut known,
        snapshot
            .iter()
            .map(|identity| (identity.unique_id(), identity.parent_unique_id())),
    )?;
    for id in &known {
        if !record.known.contains(id) {
            journal.insert(*id)?;
        }
    }
    journal.flush()?;
    Ok(snapshot
        .into_iter()
        .filter(|identity| known.contains(&identity.unique_id()))
        .collect())
}

pub(super) fn member(directory: &Path, scope: &str, pid: u32) -> Result<bool> {
    Ok(observe(directory, scope)?
        .into_iter()
        .any(|identity| identity.pid() == pid))
}

pub(super) async fn cleanup(directory: &Path, scope: &str) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut empty = 0;
    loop {
        let directory = directory.to_owned();
        let scope = scope.to_owned();
        let found = tokio::task::spawn_blocking(move || -> Result<bool> {
            let owned = observe(&directory, &scope)?;
            for identity in &owned {
                // Re-read generation and unique ID. Never signal solely by
                // numeric PID, even if an old lineage contained that number.
                if Identity::read(identity.pid())? == Some(*identity) {
                    identity.signal(libc::SIGKILL)?;
                }
            }
            Ok(!owned.is_empty())
        })
        .await
        .context("Darwin lineage cleanup task failed")??;
        empty = if found { 0 } else { empty + 1 };
        if empty == 2 {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "Darwin lineage cleanup remains unconfirmed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(super) fn rollback_unstarted(directory: &Path, scope: &str) -> Result<()> {
    if let Some(record) = read(directory, scope)? {
        anyhow::ensure!(
            record.known.is_empty(),
            "Darwin root identity already committed"
        );
        finish(directory, scope)?;
    }
    Ok(())
}

pub(super) fn finish(directory: &Path, scope: &str) -> Result<()> {
    let _transaction = journal_transaction()?;
    if let Some(mut record) = read(directory, scope)? {
        if !record.finished {
            record.finished = true;
            save(directory, &record)?;
        }
        let pages = Journal::path(directory, scope);
        match std::fs::symlink_metadata(&pages) {
            Ok(meta) => {
                anyhow::ensure!(
                    meta.is_dir() && !meta.file_type().is_symlink(),
                    "Invalid Darwin lineage page directory"
                );
                std::fs::remove_dir_all(&pages)?;
                crate::persistence::sync_parent(&pages)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let path = directory.join(RECORD);
        std::fs::remove_file(&path)?;
        crate::persistence::sync_parent(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_pages_preserve_more_than_old_lifetime_limit() {
        let directory = tempfile::tempdir().unwrap();
        let scope = uuid::Uuid::new_v4().to_string();
        {
            let mut journal = Journal::open(directory.path(), &scope).unwrap();
            for id in 1..=70_000 {
                journal.insert(id * 2).unwrap();
            }
            journal.flush().unwrap();
        }
        let mut journal = Journal::open(directory.path(), &scope).unwrap();
        for id in [2, 4096, 65_536, 140_000] {
            assert!(journal.contains(id).unwrap());
            assert!(!journal.contains(id + 1).unwrap());
        }
        assert!(!journal.contains(140_002).unwrap());
    }

    #[test]
    fn corrupt_membership_page_is_not_treated_as_absence() {
        let directory = tempfile::tempdir().unwrap();
        let scope = uuid::Uuid::new_v4().to_string();
        let journal = Journal::open(directory.path(), &scope).unwrap();
        std::fs::write(journal.path.join("0000000000000000"), b"bad").unwrap();
        let mut reopened = Journal::open(directory.path(), &scope).unwrap();
        assert!(reopened.contains(17).is_err());
    }

    #[test]
    fn original_parent_lineage_ignores_unrelated_and_keeps_intermediate_identity() {
        let mut known = BTreeSet::from([10]);
        // Child order is not guaranteed. Parent 20 is observed before it
        // disappears; a later snapshot still proves child 40's lineage.
        expand_known(&mut known, [(30, 20), (20, 10), (99, 98)]).unwrap();
        assert_eq!(known, BTreeSet::from([10, 20, 30]));
        expand_known(&mut known, [(40, 20), (98, 97), (0, 10)]).unwrap();
        assert_eq!(known, BTreeSet::from([10, 20, 30, 40]));
    }
}
