use super::bounded_logs::MAX_LINE_BYTES;
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const MAX_READ: u64 = 256 * 1024;
const ANCHOR_BYTES: u64 = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity(u64, u64);

#[cfg(unix)]
async fn file_identity(file: &tokio::fs::File) -> std::io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata().await?;
    Ok(FileIdentity(metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
async fn file_identity(file: &tokio::fs::File) -> std::io::Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut information: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(FileIdentity(
        information.dwVolumeSerialNumber as u64,
        (information.nFileIndexHigh as u64) << 32 | information.nFileIndexLow as u64,
    ))
}

async fn boundary(file: &mut tokio::fs::File, offset: u64) -> std::io::Result<Vec<u8>> {
    let count = offset.min(ANCHOR_BYTES);
    file.seek(SeekFrom::Start(offset - count)).await?;
    let mut bytes = vec![0; count as usize];
    file.read_exact(&mut bytes).await?;
    Ok(bytes)
}

/// Each poll reads a bounded chunk. Oversized records are discarded through
/// their newline, never exposed as a synthetic complete job event.
#[derive(Clone, Default)]
pub(super) struct TailCursor {
    pub offset: u64,
    dropping_line: bool,
    identity: Option<FileIdentity>,
    anchor: Vec<u8>,
}

impl TailCursor {
    pub fn reset(&mut self, offset: u64, dropping_line: bool) {
        self.offset = offset;
        self.dropping_line = dropping_line;
        self.identity = None;
        self.anchor.clear();
    }
}

pub(super) async fn read_appended(path: &Path, cursor: &mut TailCursor) -> std::io::Result<String> {
    read_transaction(path, cursor, false).await
}

/// A worker log is pinned to one job. Unlike a general diagnostic tail,
/// replacing/truncating it invalidates that binding instead of replaying it.
pub(super) async fn read_appended_pinned(
    path: &Path,
    cursor: &mut TailCursor,
) -> std::io::Result<String> {
    read_transaction(path, cursor, true).await
}

// Failed or cancelled reads must not consume unreported records.
async fn read_transaction(
    path: &Path,
    cursor: &mut TailCursor,
    pinned: bool,
) -> std::io::Result<String> {
    let mut next = cursor.clone();
    let result = read_inner(path, &mut next, pinned).await?;
    *cursor = next;
    Ok(result)
}

async fn read_inner(path: &Path, cursor: &mut TailCursor, pinned: bool) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let identity = file_identity(&file).await?;
    let replaced = cursor.identity.is_some_and(|previous| previous != identity);
    let truncated = file.metadata().await?.len() < cursor.offset;
    let overwritten = !replaced
        && !truncated
        && !cursor.anchor.is_empty()
        && boundary(&mut file, cursor.offset).await? != cursor.anchor;
    if replaced || truncated || overwritten {
        if pinned {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Pinned worker log identity or boundary changed",
            ));
        }
        cursor.reset(0, false);
    }
    cursor.identity = Some(identity);
    file.seek(SeekFrom::Start(cursor.offset)).await?;
    let mut bytes = Vec::new();
    (&mut file).take(MAX_READ).read_to_end(&mut bytes).await?;
    let mut start = 0;
    if cursor.dropping_line {
        if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            start = newline + 1;
            cursor.dropping_line = false;
        } else {
            cursor.offset += bytes.len() as u64;
            cursor.anchor = boundary(&mut file, cursor.offset).await?;
            return Ok(String::new());
        }
    }
    let rest = &bytes[start..];
    let consumed = match rest.iter().rposition(|byte| *byte == b'\n') {
        Some(index) => index + 1,
        None if rest.len() > MAX_LINE_BYTES => {
            cursor.dropping_line = true;
            rest.len()
        }
        None => 0,
    };
    cursor.offset += (start + consumed) as u64;
    cursor.anchor = boundary(&mut file, cursor.offset).await?;
    if cursor.dropping_line {
        return Ok(String::new());
    }
    // Invalid UTF-8 is not a trusted event line.
    let mut result = String::new();
    for line in rest[..consumed].split_inclusive(|byte| *byte == b'\n') {
        if line.len().saturating_sub(1) > MAX_LINE_BYTES {
            continue;
        }
        if let Ok(line) = std::str::from_utf8(line) {
            result.push_str(line);
        }
    }
    Ok(result)
}

pub(super) async fn end_cursor(path: &Path) -> std::io::Result<TailCursor> {
    let mut file = tokio::fs::File::open(path).await?;
    let identity = file_identity(&file).await?;
    let offset = file.metadata().await?.len();
    let anchor = boundary(&mut file, offset).await?;
    Ok(TailCursor {
        offset,
        dropping_line: anchor.last().is_some_and(|byte| *byte != b'\n'),
        identity: Some(identity),
        anchor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn invalid_utf8_and_preexisting_partial_lines_do_not_emit_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.log");
        tokio::fs::write(&path, b"partial").await.unwrap();
        let mut cursor = end_cursor(&path).await.unwrap();
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .await
            .unwrap();
        file.write_all(
            b"WRITE LINE: Running job: fake\n\xffWRITE LINE: Running job: fake2\nreal\n",
        )
        .await
        .unwrap();
        file.flush().await.unwrap();
        assert_eq!(read_appended(&path, &mut cursor).await.unwrap(), "real\n");
    }

    #[tokio::test]
    async fn oversized_line_cannot_emit_a_forged_event_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.log");
        let mut bytes = vec![b'x'; MAX_READ as usize * 2];
        bytes.extend_from_slice(b"WRITE LINE: Running job: fake\nreal\n");
        tokio::fs::write(&path, bytes).await.unwrap();
        let mut cursor = TailCursor::default();
        assert_eq!(read_appended(&path, &mut cursor).await.unwrap(), "");
        assert_eq!(read_appended(&path, &mut cursor).await.unwrap(), "");
        assert_eq!(read_appended(&path, &mut cursor).await.unwrap(), "real\n");
        assert!(!cursor.dropping_line);
    }

    #[tokio::test]
    async fn oversized_complete_record_in_one_chunk_is_not_an_event() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.log");
        let mut bytes = vec![b'x'; MAX_LINE_BYTES + 1];
        bytes.extend_from_slice(b"WRITE LINE: Running job: fake\nreal\n");
        tokio::fs::write(&path, bytes).await.unwrap();
        let mut cursor = TailCursor::default();
        assert_eq!(read_appended(&path, &mut cursor).await.unwrap(), "real\n");
    }

    #[tokio::test]
    async fn replacement_and_regrowth_do_not_reuse_stale_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.log");
        tokio::fs::write(&path, "original\n").await.unwrap();
        let mut cursor = TailCursor::default();
        let mut pinned = TailCursor::default();
        assert_eq!(
            read_appended(&path, &mut cursor).await.unwrap(),
            "original\n"
        );
        assert_eq!(
            read_appended_pinned(&path, &mut pinned).await.unwrap(),
            "original\n"
        );
        tokio::fs::rename(&path, dir.path().join("old.log"))
            .await
            .unwrap();
        tokio::fs::write(&path, "replacement record\n")
            .await
            .unwrap();
        assert_eq!(
            read_appended(&path, &mut cursor).await.unwrap(),
            "replacement record\n"
        );
        let previous = pinned.clone();
        assert_eq!(
            read_appended_pinned(&path, &mut pinned)
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(pinned.offset, previous.offset);
        assert_eq!(pinned.anchor, previous.anchor);
        tokio::fs::write(&path, "rewritten longer than before\n")
            .await
            .unwrap();
        assert_eq!(
            read_appended(&path, &mut cursor).await.unwrap(),
            "rewritten longer than before\n"
        );
    }

    #[tokio::test]
    async fn pinned_tail_rejects_in_place_truncation_without_advancing_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.log");
        tokio::fs::write(&path, "original worker record\n")
            .await
            .unwrap();
        let mut cursor = TailCursor::default();
        assert_eq!(
            read_appended_pinned(&path, &mut cursor).await.unwrap(),
            "original worker record\n"
        );
        let previous = cursor.clone();
        tokio::fs::write(&path, "new\n").await.unwrap();
        assert_eq!(
            read_appended_pinned(&path, &mut cursor)
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(cursor.offset, previous.offset);
        assert_eq!(cursor.anchor, previous.anchor);
        tokio::fs::remove_file(&path).await.unwrap();
        assert_eq!(
            read_appended_pinned(&path, &mut cursor)
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(cursor.offset, previous.offset);
        assert_eq!(cursor.anchor, previous.anchor);
    }

    #[tokio::test]
    async fn reads_only_complete_lines_and_handles_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.log");
        tokio::fs::write(&path, "first\npart").await.unwrap();
        let mut offset = TailCursor::default();
        assert_eq!(read_appended(&path, &mut offset).await.unwrap(), "first\n");
        assert_eq!(offset.offset, 6);
        assert!(read_appended(&path, &mut offset).await.unwrap().is_empty());
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .await
            .unwrap();
        file.write_all("ial\n".as_bytes()).await.unwrap();
        file.flush().await.unwrap();
        drop(file);
        assert_eq!(
            read_appended(&path, &mut offset).await.unwrap(),
            "partial\n"
        );
        tokio::fs::write(&path, "new\n").await.unwrap();
        assert_eq!(read_appended(&path, &mut offset).await.unwrap(), "new\n");
    }
}
