use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const MAX_READ: u64 = 256 * 1024;

/// Read only appended bytes, preserving incomplete lines between polls.
pub(super) async fn read_appended(path: &Path, offset: &mut u64) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    if file.metadata().await?.len() < *offset {
        *offset = 0;
    }
    file.seek(SeekFrom::Start(*offset)).await?;
    let mut bytes = Vec::new();
    file.take(MAX_READ).read_to_end(&mut bytes).await?;
    let consumed = match bytes.iter().rposition(|byte| *byte == b'\n') {
        Some(index) => index + 1,
        None if bytes.len() as u64 == MAX_READ => bytes.len(),
        None => 0,
    };
    *offset += consumed as u64;
    Ok(String::from_utf8_lossy(&bytes[..consumed]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn reads_only_complete_lines_and_handles_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.log");
        tokio::fs::write(&path, "first\npart").await.unwrap();
        let mut offset = 0;
        assert_eq!(
            read_appended(&path, &mut offset).await.unwrap(),
            "first\n"
        );
        assert_eq!(offset, 6);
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
