use super::LogEntry;
use std::collections::{HashMap, VecDeque};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

pub(super) const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_BUFFER_BYTES: usize = 32 * 1024 * 1024;
const MAX_BUFFER_ENTRIES: usize = 4096;
const TRUNCATED: &str = " [truncated]";

pub(super) fn limit_line(mut line: String) -> String {
    if line.len() > MAX_LINE_BYTES {
        let mut end = MAX_LINE_BYTES - TRUNCATED.len();
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push_str(TRUNCATED);
        line.shrink_to_fit();
    }
    line
}

/// Consume one full record, discarding excess bytes without treating a
/// truncated fragment as a control event. Memory is independent of line size.
pub(super) async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<(String, bool)>> {
    let mut bytes = Vec::new();
    let mut overflow = false;
    let mut terminated = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if bytes.is_empty() && !overflow {
                return Ok(None);
            }
            break;
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let count = newline.unwrap_or(chunk.len());
        let available = MAX_LINE_BYTES.saturating_sub(bytes.len());
        bytes.extend_from_slice(&chunk[..count.min(available)]);
        overflow |= count > available;
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            terminated = true;
            break;
        }
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    let valid_utf8 = std::str::from_utf8(&bytes).is_ok();
    let mut line = String::from_utf8_lossy(&bytes).into_owned();
    if overflow {
        line.push_str(TRUNCATED);
    }
    Ok(Some((
        limit_line(line),
        terminated && !overflow && valid_utf8,
    )))
}

fn size(entry: &LogEntry) -> usize {
    entry.line.len() + entry.runner_id.len() + entry.stream.len() + std::mem::size_of::<LogEntry>()
}

pub(super) fn insert(
    logs: &mut HashMap<String, VecDeque<LogEntry>>,
    entry: LogEntry,
    per_runner: usize,
) {
    let queue = logs.entry(entry.runner_id.clone()).or_default();
    queue.push_back(entry);
    while queue.len() > per_runner {
        queue.pop_front();
    }
    let mut count: usize = logs.values().map(VecDeque::len).sum();
    let mut bytes: usize = logs.values().flatten().map(size).sum();
    while count > MAX_BUFFER_ENTRIES || bytes > MAX_BUFFER_BYTES {
        let Some(oldest) = logs
            .iter()
            .filter_map(|(id, queue)| queue.front().map(|entry| (id, entry.timestamp)))
            .min_by_key(|(_, timestamp)| *timestamp)
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        let queue = logs.get_mut(&oldest).expect("selected queue exists");
        if let Some(entry) = queue.pop_front() {
            count -= 1;
            bytes -= size(&entry);
        }
        if queue.is_empty() {
            logs.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oversized_line_cannot_become_a_control_event() {
        let mut input = vec![b'x'; MAX_LINE_BYTES * 8];
        input.extend_from_slice(b"Running job: fake\nnext\n");
        let mut reader = tokio::io::BufReader::new(input.as_slice());
        let (line, complete) = read_line(&mut reader).await.unwrap().unwrap();
        assert!(!complete);
        assert!(line.len() <= MAX_LINE_BYTES);
        assert!(line.ends_with(TRUNCATED));
        assert_eq!(
            read_line(&mut reader).await.unwrap(),
            Some(("next".into(), true))
        );
        assert!(read_line(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn unterminated_record_is_not_a_control_event() {
        let mut reader = tokio::io::BufReader::new(&b"Running job: fake"[..]);
        assert_eq!(
            read_line(&mut reader).await.unwrap(),
            Some(("Running job: fake".into(), false))
        );
        assert!(read_line(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn crlf_and_invalid_utf8_preserve_record_boundaries() {
        let mut reader = tokio::io::BufReader::new(&b"first\r\n\xffbad\nnext\n"[..]);
        assert_eq!(
            read_line(&mut reader).await.unwrap(),
            Some(("first".into(), true))
        );
        assert_eq!(
            read_line(&mut reader).await.unwrap(),
            Some(("\u{fffd}bad".into(), false))
        );
        assert_eq!(
            read_line(&mut reader).await.unwrap(),
            Some(("next".into(), true))
        );
        assert!(read_line(&mut reader).await.unwrap().is_none());
    }

    #[test]
    fn truncation_preserves_utf8_at_a_multibyte_boundary() {
        let prefix = "x".repeat(MAX_LINE_BYTES - TRUNCATED.len() - 1);
        let line = limit_line(format!("{prefix}🦀{}", "y".repeat(MAX_LINE_BYTES)));
        assert_eq!(line, format!("{prefix}{TRUNCATED}"));
        assert!(line.len() <= MAX_LINE_BYTES);
    }

    #[test]
    fn per_runner_budget_evicts_oldest_records_only() {
        let mut logs = HashMap::new();
        for (runner_id, line) in [("a", "old"), ("b", "keep"), ("a", "new")] {
            insert(
                &mut logs,
                LogEntry {
                    runner_id: runner_id.into(),
                    timestamp: chrono::Utc::now(),
                    line: line.into(),
                    stream: "stdout".into(),
                },
                1,
            );
        }
        assert_eq!(logs["a"].len(), 1);
        assert_eq!(logs["a"][0].line, "new");
        assert_eq!(logs["b"].len(), 1);
        assert_eq!(logs["b"][0].line, "keep");
    }

    #[test]
    fn global_budget_applies_across_runners() {
        let mut logs = HashMap::new();
        for index in 0..(MAX_BUFFER_BYTES / MAX_LINE_BYTES + 100) {
            insert(
                &mut logs,
                LogEntry {
                    runner_id: index.to_string(),
                    timestamp: chrono::Utc::now(),
                    line: "x".repeat(MAX_LINE_BYTES),
                    stream: "stdout".into(),
                },
                500,
            );
        }
        assert!(logs.values().flatten().map(size).sum::<usize>() <= MAX_BUFFER_BYTES);
        assert!(logs.values().all(|queue| !queue.is_empty()));
    }
}
