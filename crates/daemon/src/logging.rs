use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};
use tracing::field::{Field, Visit};
use tracing::Subscriber;
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

pub const RECENT_DAEMON_LOGS_MAX: usize = 2000;
pub const DAEMON_LOG_BROADCAST_CAPACITY: usize = 1024;
pub const DAEMON_LOG_FILE_MAX_BYTES: u64 = 10 * 1024 * 1024; // 10MB

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonLogEntry {
    pub timestamp: DateTime<Utc>,
    pub level: String,
    pub target: String,
    pub message: String,
}

#[derive(Clone)]
pub struct DaemonLogState {
    pub log_tx: Arc<broadcast::Sender<DaemonLogEntry>>,
    pub recent_logs: Arc<Mutex<VecDeque<DaemonLogEntry>>>,
    log_file_path: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl DaemonLogState {
    pub fn new(log_dir: &Path) -> Self {
        let log_file_path = log_dir.join("daemon.log");

        // Rotate existing log file on startup
        if log_file_path.exists() {
            let backup = log_dir.join("daemon.log.1");
            if let Err(error) = fs::rename(&log_file_path, &backup) {
                eprintln!("Cannot rotate daemon log: {error}");
            }
        }

        let (log_tx, _) = broadcast::channel(DAEMON_LOG_BROADCAST_CAPACITY);

        Self {
            log_tx: Arc::new(log_tx),
            recent_logs: Arc::new(Mutex::new(VecDeque::with_capacity(RECENT_DAEMON_LOGS_MAX))),
            log_file_path,
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DaemonLogEntry> {
        self.log_tx.subscribe()
    }

    pub async fn push(&self, entry: DaemonLogEntry) {
        if let Err(error) = self.push_with_result(entry).await {
            eprintln!("Cannot persist daemon log: {error:#}");
        }
    }

    async fn push_with_result(&self, entry: DaemonLogEntry) -> anyhow::Result<()> {
        let _write = self.write_lock.lock().await;
        // Broadcast to SSE subscribers
        let _ = self.log_tx.send(entry.clone());

        // Push to ring buffer
        let mut recent = self.recent_logs.lock().await;
        if recent.len() >= RECENT_DAEMON_LOGS_MAX {
            recent.pop_front();
        }
        recent.push_back(entry.clone());
        drop(recent);

        let path = self.log_file_path.clone();
        tokio::task::spawn_blocking(move || append_to_file(&path, &entry)).await?
    }

    pub async fn get_recent(
        &self,
        level: Option<&str>,
        limit: usize,
        search: Option<&str>,
    ) -> Vec<DaemonLogEntry> {
        let recent = self.recent_logs.lock().await;
        recent
            .iter()
            .filter(|e| {
                if let Some(min_level) = level {
                    level_value(&e.level) >= level_value(min_level)
                } else {
                    true
                }
            })
            .filter(|e| {
                if let Some(s) = search {
                    e.message.to_lowercase().contains(&s.to_lowercase())
                } else {
                    true
                }
            })
            .rev()
            .take(limit)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
}

fn open_log(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.seek(SeekFrom::End(0))?;
    Ok(file)
}

fn append_to_file(path: &Path, entry: &DaemonLogEntry) -> anyhow::Result<()> {
    let mut file = open_log(path)?;
    if file.metadata()?.len() > DAEMON_LOG_FILE_MAX_BYTES {
        drop(file);
        fs::rename(path, path.with_extension("log.1"))?;
        file = open_log(path)?;
    }
    let mut record = serde_json::to_vec(entry)?;
    record.push(b'\n');
    append_record(&mut file, &record, |file, record| file.write_all(record))
}

fn append_record(
    file: &mut std::fs::File,
    record: &[u8],
    write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    let start = repair_log_tail(file)?;
    if let Err(error) = write(file, record) {
        file.set_len(start).map_err(|rollback| {
            anyhow::anyhow!("Log write failed: {error}; rollback failed: {rollback}")
        })?;
        file.seek(SeekFrom::Start(start))?;
        return Err(error.into());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn partial_write_rollback_preserves_previous_records_and_next_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("daemon.log");
    let mut file = open_log(&path).unwrap();
    let first = b"{\"message\":\"first\"}\n";
    let next = b"{\"message\":\"next\"}\n";
    append_record(&mut file, first, |f, b| f.write_all(b)).unwrap();
    let error = append_record(&mut file, next, |f, b| {
        f.write_all(&b[..5])?;
        Err(std::io::Error::other("injected partial write"))
    })
    .unwrap_err();
    assert!(error.to_string().contains("injected partial write"));
    assert_eq!(fs::read(&path).unwrap(), first);
    append_record(&mut file, next, |f, b| f.write_all(b)).unwrap();
    assert_eq!(
        fs::read(&path).unwrap(),
        [first.as_slice(), next.as_slice()].concat()
    );
}

/// Recover the final incomplete record, including after an interrupted write.
/// The caller serializes access and rotates oversized files before this read.
fn repair_log_tail(file: &mut std::fs::File) -> std::io::Result<u64> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(0);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(len);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    (&mut *file)
        .take(DAEMON_LOG_FILE_MAX_BYTES)
        .read_to_end(&mut bytes)?;
    let end = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index as u64 + 1);
    file.set_len(end)?;
    file.seek(SeekFrom::Start(end))?;
    Ok(end)
}

#[cfg(test)]
#[test]
fn append_recovers_incomplete_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("daemon.log");
    let entry = DaemonLogEntry {
        timestamp: Utc::now(),
        level: "INFO".into(),
        target: "test".into(),
        message: "intact".into(),
    };
    append_to_file(&path, &entry).unwrap();
    {
        let mut file = open_log(&path).unwrap();
        file.write_all(b"{\"broken\":").unwrap();
    }
    append_to_file(&path, &entry).unwrap();
    let content = fs::read_to_string(path).unwrap();
    let records: Vec<DaemonLogEntry> = content
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|record| record.message == "intact"));
}

pub fn level_value(level: &str) -> u8 {
    match level.to_uppercase().as_str() {
        "ERROR" => 5,
        "WARN" => 4,
        "INFO" => 3,
        "DEBUG" => 2,
        "TRACE" => 1,
        _ => 0,
    }
}

const LOG_QUEUE_CAPACITY: usize = 1024;
const MAX_MESSAGE_BYTES: usize = 16 * 1024;

enum LogCommand {
    Entry(DaemonLogEntry),
    Flush(oneshot::Sender<anyhow::Result<()>>),
}

pub struct DaemonLogDrain {
    tx: mpsc::Sender<LogCommand>,
}

impl DaemonLogDrain {
    pub async fn flush(self) -> anyhow::Result<()> {
        let (ack, done) = oneshot::channel();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            self.tx
                .send(LogCommand::Flush(ack))
                .await
                .map_err(|_| anyhow::anyhow!("Log writer stopped"))?;
            done.await
                .map_err(|_| anyhow::anyhow!("Log writer did not acknowledge flush"))?
        })
        .await?
    }
}

pub struct DaemonLogLayer {
    tx: mpsc::Sender<LogCommand>,
    dropped: Arc<AtomicU64>,
}

impl DaemonLogLayer {
    pub fn new(state: DaemonLogState, runtime: tokio::runtime::Handle) -> (Self, DaemonLogDrain) {
        let (tx, mut rx) = mpsc::channel::<LogCommand>(LOG_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let lost = dropped.clone();
        runtime.spawn(async move {
            let mut first_error = None;
            while let Some(command) = rx.recv().await {
                let count = lost.swap(0, Ordering::Relaxed);
                if count > 0 {
                    let result = state
                        .push_with_result(DaemonLogEntry {
                            timestamp: Utc::now(),
                            level: "WARN".into(),
                            target: "homerund::logging".into(),
                            message: format!(
                                "{count} log events dropped because the log queue was full"
                            ),
                        })
                        .await;
                    if let Err(error) = result {
                        eprintln!("Cannot persist daemon log: {error:#}");
                        first_error.get_or_insert(error);
                    }
                }
                match command {
                    LogCommand::Entry(entry) => {
                        if let Err(error) = state.push_with_result(entry).await {
                            eprintln!("Cannot persist daemon log: {error:#}");
                            first_error.get_or_insert(error);
                        }
                    }
                    LogCommand::Flush(ack) => {
                        let result = match first_error.take() {
                            Some(error) => Err(error),
                            None => Ok(()),
                        };
                        if ack.send(result).is_err() {
                            eprintln!("Daemon log flush acknowledgement receiver disconnected");
                        }
                    }
                }
            }
        });
        (
            Self {
                tx: tx.clone(),
                dropped,
            },
            DaemonLogDrain { tx },
        )
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: Vec<String>,
}

fn sensitive_field(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["token", "password", "secret", "authorization", "credential"]
        .iter()
        .any(|needle| name.contains(*needle))
}

fn limit_message(mut message: String) -> String {
    if message.len() > MAX_MESSAGE_BYTES {
        let suffix = " [truncated]";
        let mut boundary = MAX_MESSAGE_BYTES - suffix.len();
        while !message.is_char_boundary(boundary) {
            boundary -= 1;
        }
        message.truncate(boundary);
        message.push_str(suffix);
    }
    message
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else if !sensitive_field(field.name()) {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        } else {
            self.record_debug(field, &value);
        }
    }
}

impl<S: Subscriber> Layer<S> for DaemonLogLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        if !visitor.fields.is_empty() {
            visitor.message.push(' ');
            visitor.message.push_str(&visitor.fields.join(" "));
        }
        let entry = DaemonLogEntry {
            timestamp: Utc::now(),
            level: event.metadata().level().to_string(),
            target: event.metadata().target().to_string(),
            message: limit_message(visitor.message),
        };
        match self.tx.try_send(LogCommand::Entry(entry)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                if self.dropped.fetch_add(1, Ordering::Relaxed) == 0 {
                    eprintln!("Daemon log queue is full; some log events will be dropped");
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                eprintln!("Daemon log writer is unavailable");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn log_message_truncation_respects_utf8() {
        let message = limit_message("🦀".repeat(MAX_MESSAGE_BYTES));
        assert!(message.len() <= MAX_MESSAGE_BYTES);
        assert!(message.ends_with(" [truncated]"));
    }

    #[tokio::test]
    async fn flush_persists_structured_fields_without_credential_values() {
        let directory = tempfile::tempdir().unwrap();
        let state = DaemonLogState::new(directory.path());
        let (layer, drain) = DaemonLogLayer::new(state.clone(), tokio::runtime::Handle::current());
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                runner_id = "abc",
                error = "offline",
                token = "private",
                "Operation failed"
            );
        });
        drain.flush().await.unwrap();
        let recent = state.get_recent(None, 1, None).await;
        assert_eq!(recent.len(), 1);
        assert!(recent[0].message.contains("offline"));
        assert!(recent[0].message.contains("runner_id"));
        assert!(!recent[0].message.contains("private"));
        let persisted = std::fs::read_to_string(directory.path().join("daemon.log")).unwrap();
        let entry: DaemonLogEntry = serde_json::from_str(persisted.trim_end()).unwrap();
        assert_eq!(entry.message, recent[0].message);
    }

    #[tokio::test]
    async fn flush_reports_file_write_failure() {
        let directory = tempfile::tempdir().unwrap();
        let state = DaemonLogState::new(directory.path());
        std::fs::create_dir(directory.path().join("daemon.log")).unwrap();
        let (layer, drain) = DaemonLogLayer::new(state.clone(), tokio::runtime::Handle::current());
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!("Cannot persist this event");
        });
        assert!(drain.flush().await.is_err());
        assert_eq!(state.get_recent(None, 1, None).await.len(), 1);
    }
}
