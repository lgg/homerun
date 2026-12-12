use super::bounded_logs::MAX_LINE_BYTES;
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const MAX_READ: u64 = 256 * 1024;

/// Each poll reads a bounded chunk. Oversized records are discarded through
/// their newline, never exposed as a synthetic complete job event.
#[derive(Default)]
pub(super) struct TailCursor {
    pub offset: u64,
    dropping_line: bool,
}

impl TailCursor {
    pub fn reset(&mut self, offset: u64, dropping_line: bool) {
        self.offset = offset;
        self.dropping_line = dropping_line;
    }
}

pub(super) async fn read_appended(path: &Path, cursor: &mut TailCursor) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    if file.metadata().await?.len() < cursor.offset {
        cursor.reset(0, false);
    }
    file.seek(SeekFrom::Start(cursor.offset)).await?;
    let mut bytes = Vec::new();
    file.take(MAX_READ).read_to_end(&mut bytes).await?;
    let mut start = 0;
    if cursor.dropping_line {
        if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            start = newline + 1;
            cursor.dropping_line = false;
        } else {
            cursor.offset += bytes.len() as u64;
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

pub(super) async fn end_cursor(path: &Path) -> std::io::Result<(u64, bool)> {
    let mut file = tokio::fs::File::open(path).await?;
    let offset = file.metadata().await?.len();
    if offset == 0 {
        return Ok((0, false));
    }
    file.seek(SeekFrom::Start(offset - 1)).await?;
    Ok((offset, file.read_u8().await? != b'\n'))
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
        let mut cursor = TailCursor::default();
        let (offset, incomplete) = end_cursor(&path).await.unwrap();
        cursor.reset(offset, incomplete);
        let mut file = tokio::fs::OpenOptions::new().append(true).open(&path).await.unwrap();
        file.write_all(b"WRITE LINE: Running job: fake\n\xffWRITE LINE: Running job: fake2\nreal\n").await.unwrap();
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
