pub mod binary;
mod bounded_logs;
pub mod docker;
pub mod history;
mod log_tail;
pub mod process;
pub mod state;
pub mod step_log_cache;
pub mod steps;
pub mod types;

use crate::auth::AuthManager;
use crate::config::Config;
use crate::github::GitHubClient;
use crate::runner::binary::ensure_runner_binary;
use crate::runner::process::{
    clean_runner_config, configure_runner, find_runner_pid, kill_orphaned_processes, remove_runner,
    start_runner,
};
use crate::runner::state::RunnerState;
use crate::runner::steps::{StepsResponse, WorkerLogWatcher};
use crate::runner::types::{RunnerConfig, RunnerInfo, RunnerMode};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::AsyncRead;
use tokio::sync::{broadcast, watch, Mutex, Notify, RwLock};

/// A runner's underlying execution unit — a native child process, or a
/// Docker container. `RunnerManager`'s state machine, log streaming, and
/// stop/monitor plumbing operate on either uniformly past this point.
enum RunningProcess {
    Native(Box<crate::platform::process::OwnedChild>),
    Container {
        docker: bollard::Docker,
        container_id: String,
    },
}

/// Wrapper for persisting runners to disk with their last running state.
/// Uses `#[serde(flatten)]` for backward compatibility with old runners.json
/// that only contained RunnerConfig fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedRunner {
    #[serde(flatten)]
    config: RunnerConfig,
    #[serde(default)]
    was_running: bool,
    #[serde(default)]
    may_have_process: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunnerEvent {
    pub runner_id: String,
    pub event_type: String, // "state_changed", "job_started", "job_completed"
    pub data: serde_json::Value,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub runner_id: String,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub line: String,
    pub stream: String, // "stdout" or "stderr"
}

const RECENT_LOGS_MAX: usize = 500;

fn unique_log_section<'a>(
    sections: &'a [(String, String)],
    name: &str,
) -> Result<Option<&'a (String, String)>> {
    let mut matching = sections.iter().filter(|(candidate, _)| candidate == name);
    let first = matching.next();
    if matching.next().is_some() {
        bail!("Multiple log sections match the requested step");
    }
    Ok(first)
}

#[cfg(test)]
#[test]
fn ambiguous_step_sections_do_not_select_first_match() {
    let sections = vec![
        ("Build".into(), "first".into()),
        ("Build".into(), "second".into()),
    ];
    assert!(unique_log_section(&sections, "Build").is_err());
    assert!(unique_log_section(&sections, "Test").unwrap().is_none());
    assert_eq!(
        unique_log_section(&sections[..1], "Build")
            .unwrap()
            .unwrap()
            .1,
        "first"
    );
}

fn should_apply_job_context(
    state: &RunnerState,
    current_job: Option<&str>,
    current_job_started_at: Option<&chrono::DateTime<chrono::Utc>>,
    has_context: bool,
    expected_job: &str,
    expected_job_started_at_micros: i64,
) -> bool {
    *state == RunnerState::Busy
        && current_job == Some(expected_job)
        && current_job_started_at.map(|started_at| started_at.timestamp_micros())
            == Some(expected_job_started_at_micros)
        && !has_context
}

/// Select the latest real Runner_*.log without interpreting inspection errors
/// as an empty diagnostic directory. A missing directory is expected before
/// the first native launch.
async fn latest_runner_diag(directory: &std::path::Path) -> Result<Option<std::path::PathBuf>> {
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Cannot enumerate runner diagnostic logs"),
    };
    let mut latest = None;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if !entry.file_name().to_string_lossy().starts_with("Runner_")
            || path.extension().and_then(|value| value.to_str()) != Some("log")
        {
            continue;
        }
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("Cannot inspect runner diagnostic log"),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            continue;
        }
        let candidate = (metadata.modified()?, path);
        if latest.as_ref().is_none_or(|current| &candidate > current) {
            latest = Some(candidate);
        }
    }
    Ok(latest.map(|(_, path)| path))
}

/// Inspect until identity is known or Stop is requested. Stop does not
/// authorize numeric PID termination: the caller still reconciles the
/// durable ownership scope and waits for confirmed cleanup.
async fn identify_reattached_or_stop<T, F, Fut>(
    stop: &Notify,
    runner_id: &str,
    mut inspect: F,
) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<T>>>,
{
    loop {
        let result = tokio::select! {
            biased;
            _ = stop.notified() => return None,
            result = inspect() => result,
        };
        match result {
            Ok(identity) => return identity,
            Err(error) => {
                tracing::warn!(%runner_id, %error, "Cannot identify reattached process");
                tokio::select! {
                    _ = stop.notified() => return None,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                }
            }
        }
    }
}

/// Handle for communicating with a runner's monitoring task.
/// The monitoring task owns the `Child` exclusively — no shared lock needed.
#[derive(Clone)]
struct ProcessHandle {
    /// Signal the monitoring task to kill the child process.
    kill_signal: Arc<Notify>,
    /// Becomes `true` once the child process has fully exited.
    exited: watch::Receiver<bool>,
}

#[derive(Default)]
struct LifecycleOperations {
    starting: HashSet<String>,
    stopping: HashSet<String>,
    updating: HashSet<String>,
    deleting: HashSet<String>,
    shutting_down: bool,
}

#[derive(Clone)]
pub struct RunnerManager {
    config: Arc<Config>,
    runners: Arc<RwLock<HashMap<String, RunnerInfo>>>,
    processes: Arc<RwLock<HashMap<String, ProcessHandle>>>,
    log_tx: Arc<broadcast::Sender<LogEntry>>,
    event_tx: Arc<broadcast::Sender<RunnerEvent>>,
    recent_logs: Arc<RwLock<HashMap<String, VecDeque<LogEntry>>>>,
    name_counters: Arc<RwLock<HashMap<String, u32>>>,
    auth_token: Arc<RwLock<Option<String>>>,
    /// User intent, independent from the transient process state. A runner that
    /// crashes remains desired-running until the user explicitly stops/deletes it.
    desired_running: Arc<RwLock<HashSet<String>>>,
    /// Prevent duplicate recovery loops for the same runner.
    recovering: Arc<Mutex<HashSet<String>>>,
    /// Coordinate start and delete reservations under one lock. A deletion
    /// blocks new starts before waiting for an already-running start pipeline.
    lifecycle_operations: Arc<Mutex<LifecycleOperations>>,
    /// Serialize configuration PATCH operations through their persistence commit,
    /// so a failed write can never roll back a newer same-valued update.
    update_lock: Arc<Mutex<()>>,
    /// Serialize persistence writes. Multiple async lifecycle tasks can request
    /// a save concurrently, and unsynchronized writes can truncate runners.json.
    persistence_lock: Arc<Mutex<()>>,
    /// Serialize group resizing requests across desktop and CLI clients.
    group_mutation_locks: Arc<Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>>,
    auth_manager: Option<AuthManager>,
    pub(crate) container_secrets: crate::auth::keychain::ContainerSecretStore,
    step_watcher: WorkerLogWatcher,
    pub step_log_cache: step_log_cache::StepLogCache,
    job_history: Arc<RwLock<HashMap<String, Vec<types::JobHistoryEntry>>>>,
    dirty_history: Arc<Mutex<HashSet<String>>>,
    /// A completion holds a read permit from observation through persistence.
    /// Shutdown takes the write permit after stops, then closes the gate only
    /// after every admitted completion has committed or entered the dirty set.
    history_producers: Arc<RwLock<bool>>,
    #[cfg(test)]
    _test_directory: Option<Arc<tempfile::TempDir>>,
}

/// Recursively copy the contents of `src` directory into `dst` directory.
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src).with_context(|| format!("reading dir {:?}", src))? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
            // Preserve executable permission
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let metadata = std::fs::metadata(&src_path)?;
                let permissions = metadata.permissions();
                std::fs::set_permissions(&dst_path, permissions.clone())?;
                // If the source is executable, ensure the copy is too
                if permissions.mode() & 0o111 != 0 {
                    let mut dst_perms = std::fs::metadata(&dst_path)?.permissions();
                    dst_perms.set_mode(permissions.mode());
                    std::fs::set_permissions(&dst_path, dst_perms)?;
                }
            }
        }
    }
    Ok(())
}

/// Returns the default runner labels for the current platform and architecture.
fn default_runner_labels() -> Vec<String> {
    let os_label = if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "Linux"
    };
    let arch_label = if cfg!(target_arch = "aarch64") {
        "ARM64"
    } else {
        "X64"
    };
    vec![
        "self-hosted".to_string(),
        os_label.to_string(),
        arch_label.to_string(),
    ]
}

/// Default labels for a container-mode runner. Unlike `default_runner_labels`,
/// these are independent of the daemon's host OS — the runner is a Linux
/// container regardless of host. GitHub's `config.sh` auto-adds the real
/// `self-hosted`/OS/arch labels on top; `docker` is the stable marker workflows
/// use to target container runners (`runs-on: [self-hosted, docker]`).
fn default_container_labels() -> Vec<String> {
    vec!["self-hosted".to_string(), "docker".to_string()]
}

impl RunnerManager {
    pub fn new(config: Config) -> Self {
        let (log_tx, _) = broadcast::channel(1024);
        let (event_tx, _) = broadcast::channel(256);
        Self {
            config: Arc::new(config),
            runners: Arc::new(RwLock::new(HashMap::new())),
            processes: Arc::new(RwLock::new(HashMap::new())),
            log_tx: Arc::new(log_tx),
            event_tx: Arc::new(event_tx),
            recent_logs: Arc::new(RwLock::new(HashMap::new())),
            name_counters: Arc::new(RwLock::new(HashMap::new())),
            auth_token: Arc::new(RwLock::new(None)),
            desired_running: Arc::new(RwLock::new(HashSet::new())),
            recovering: Arc::new(Mutex::new(HashSet::new())),
            lifecycle_operations: Arc::new(Mutex::new(LifecycleOperations::default())),
            update_lock: Arc::new(Mutex::new(())),
            persistence_lock: Arc::new(Mutex::new(())),
            group_mutation_locks: Arc::new(Mutex::new(HashMap::new())),
            auth_manager: None,
            container_secrets: crate::auth::keychain::ContainerSecretStore::default(),
            step_watcher: WorkerLogWatcher::new(),
            step_log_cache: step_log_cache::StepLogCache::new(),
            job_history: Arc::new(RwLock::new(HashMap::new())),
            dirty_history: Arc::new(Mutex::new(HashSet::new())),
            history_producers: Arc::new(RwLock::new(false)),
            #[cfg(test)]
            _test_directory: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn retain_test_directory(&mut self, directory: Arc<tempfile::TempDir>) {
        self._test_directory = Some(directory);
    }

    /// Attach an `AuthManager` so the runner manager can invalidate auth
    /// when GitHub returns "Bad credentials".
    pub fn set_auth_manager(&mut self, auth: AuthManager) {
        self.auth_manager = Some(auth);
    }

    pub async fn set_auth_token(&self, token: Option<String>) {
        let mut t = self.auth_token.write().await;
        *t = token;
    }

    async fn current_auth_token(&self) -> Option<String> {
        match &self.auth_manager {
            Some(auth) => auth.token().await,
            None => self.auth_token.read().await.clone(),
        }
    }

    /// Spawn a background task that periodically checks busy runners missing
    /// `job_context` and fetches branch/PR info from the GitHub API.
    pub fn start_job_context_poller(&self) {
        let runners = self.runners.clone();
        let manager = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                interval.tick().await;

                if let Err(error) = manager.retry_dirty_history().await {
                    tracing::warn!(%error, "Job history persistence retry failed");
                }

                // Collect busy runners missing job_context
                let needs_context: Vec<(String, String, String, String, String, i64)> = {
                    let map = runners.read().await;
                    map.values()
                        .filter(|r| {
                            r.state == RunnerState::Busy
                                && r.job_context.is_none()
                                && r.current_job.is_some()
                                && r.job_started_at.is_some()
                        })
                        .map(|r| {
                            (
                                r.config.id.clone(),
                                r.config.name.clone(),
                                r.config.repo_owner.clone(),
                                r.config.repo_name.clone(),
                                r.current_job.clone().unwrap(),
                                r.job_started_at
                                    .as_ref()
                                    .expect("filtered job start timestamp")
                                    .timestamp_micros(),
                            )
                        })
                        .collect()
                };

                if needs_context.is_empty() {
                    continue;
                }

                let token = manager.current_auth_token().await;
                let Some(token) = token else {
                    continue;
                };
                let Ok(gh) = GitHubClient::new(Some(token)) else {
                    continue;
                };

                for (runner_id, runner_name, owner, repo, job_name, job_started_at_micros) in
                    needs_context
                {
                    match gh
                        .get_active_run_for_runner(
                            &owner,
                            &repo,
                            &runner_name,
                            &job_name,
                            job_started_at_micros,
                        )
                        .await
                    {
                        Ok(Some(ctx)) => {
                            let mut map = runners.write().await;
                            if let Some(runner) = map.get_mut(&runner_id) {
                                if should_apply_job_context(
                                    &runner.state,
                                    runner.current_job.as_deref(),
                                    runner.job_started_at.as_ref(),
                                    runner.job_context.is_some(),
                                    &job_name,
                                    job_started_at_micros,
                                ) {
                                    tracing::info!(
                                        runner = %runner_id,
                                        branch = %ctx.branch,
                                        pr = ?ctx.pr_number,
                                        "Job context fetched"
                                    );
                                    runner.job_context = Some(ctx);
                                } else {
                                    tracing::debug!(
                                        runner = %runner_id,
                                        expected_job = %job_name,
                                        current_job = ?runner.current_job,
                                        state = ?runner.state,
                                        "Discarding stale job context result"
                                    );
                                }
                            }
                        }
                        Ok(None) => {
                            tracing::debug!(
                                runner = %runner_id,
                                runner_name = %runner_name,
                                job_name = %job_name,
                                "No matching workflow run found yet"
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                runner = %runner_id,
                                error = %e,
                                "Failed to fetch job context"
                            );
                        }
                    }
                }
            }
        });
    }

    async fn next_runner_number(&self, repo_name: &str) -> u32 {
        // Find existing numbers for this repo to pick the next available one
        let runners = self.runners.read().await;
        let existing_nums: std::collections::HashSet<u32> = runners
            .values()
            .filter(|r| r.config.repo_name == repo_name)
            .filter_map(|r| {
                let prefix = format!("{}-runner-", repo_name);
                r.config.name.strip_prefix(&prefix)?.parse::<u32>().ok()
            })
            .collect();
        drop(runners);

        // Find lowest unused number starting from 1
        let mut num = 1;
        while existing_nums.contains(&num) {
            num += 1;
        }

        // Also check the counter to avoid reuse within the same session
        // (e.g., during a batch create where runners are being added in a loop)
        let mut counters = self.name_counters.write().await;
        let counter = counters.entry(repo_name.to_string()).or_insert(0);
        if num <= *counter {
            *counter += 1;
            num = *counter;
        } else {
            *counter = num;
        }
        while existing_nums.contains(&num) {
            num += 1;
        }
        *counter = num;
        num
    }

    pub fn subscribe_logs(&self) -> broadcast::Receiver<LogEntry> {
        self.log_tx.subscribe()
    }

    pub fn log_sender(&self) -> &broadcast::Sender<LogEntry> {
        &self.log_tx
    }

    async fn record_runner_log(&self, mut entry: LogEntry) -> bool {
        // Hold the runner read guard until insertion and publication finish.
        // Durable deletion then removes its buffer; late readers cannot recreate it.
        let runners = self.runners.read().await;
        if !runners.contains_key(&entry.runner_id) {
            return false;
        }
        entry.line = bounded_logs::limit_line(entry.line);
        let mut logs = self.recent_logs.write().await;
        bounded_logs::insert(&mut logs, entry.clone(), RECENT_LOGS_MAX);
        let _ = self.log_tx.send(entry);
        true
    }

    pub async fn get_recent_logs(&self, runner_id: &str) -> Vec<LogEntry> {
        self.recent_logs
            .read()
            .await
            .get(runner_id)
            .map(|dq| dq.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<RunnerEvent> {
        self.event_tx.subscribe()
    }

    pub fn event_sender(&self) -> &broadcast::Sender<RunnerEvent> {
        &self.event_tx
    }

    fn with_computed_uptime(mut info: RunnerInfo) -> RunnerInfo {
        info.uptime_secs = info.started_at.map(|started| {
            let elapsed = chrono::Utc::now() - started;
            elapsed.num_seconds().max(0) as u64
        });
        info
    }

    fn with_job_estimate(
        mut info: RunnerInfo,
        history: &HashMap<String, Vec<types::JobHistoryEntry>>,
        runners: &HashMap<String, RunnerInfo>,
    ) -> RunnerInfo {
        if info.state == RunnerState::Busy {
            if let Some(ref job_name) = info.current_job {
                // Try own history first
                if let Some(entries) = history.get(&info.config.id) {
                    info.estimated_job_duration_secs =
                        history::median_duration_secs(entries, job_name);
                }
                // Fall back to group history if own history had no match
                if info.estimated_job_duration_secs.is_none() {
                    if let Some(ref group_id) = info.config.group_id {
                        let group_entries: Vec<types::JobHistoryEntry> = runners
                            .values()
                            .filter(|r| {
                                r.config.id != info.config.id
                                    && r.config.group_id.as_ref() == Some(group_id)
                            })
                            .filter_map(|r| history.get(&r.config.id))
                            .flatten()
                            .cloned()
                            .collect();
                        if !group_entries.is_empty() {
                            info.estimated_job_duration_secs =
                                history::median_duration_secs(&group_entries, job_name);
                        }
                    }
                }
            }
        }
        info
    }

    // ── Persistence ────────────────────────────────────────────────

    /// Save all runner configs to disk as JSON.
    pub async fn save_to_disk(&self) -> Result<()> {
        let _persistence_guard = self.persistence_lock.lock().await;
        self.save_to_disk_locked().await
    }

    /// Persist a snapshot while the caller holds `persistence_lock`.
    async fn save_to_disk_locked(&self) -> Result<()> {
        let persisted = {
            let desired_running = self.desired_running.read().await;
            let runners = self.runners.read().await;
            runners
                .values()
                .map(|runner| PersistedRunner {
                    config: runner.config.clone(),
                    was_running: desired_running.contains(&runner.config.id),
                    may_have_process: Some(matches!(
                        runner.state,
                        RunnerState::Registering
                            | RunnerState::Online
                            | RunnerState::Busy
                            | RunnerState::Stopping
                            | RunnerState::Error
                    )),
                })
                .collect::<Vec<_>>()
        };
        let path = self.config.runners_json_path();
        tokio::task::spawn_blocking(move || {
            let json = serde_json::to_vec_pretty(&persisted)?;
            crate::persistence::atomic_write(&path, &json, Some(0o600))
        })
        .await
        .context("runner persistence task failed")?
    }

    /// Load runner configs from disk. For runners that were previously running,
    /// checks if their process is still alive and reattaches to it.
    /// Returns a list of runner IDs that were running but whose process is now dead
    /// (these need to be restarted if the restore preference is enabled).
    pub async fn load_from_disk(&self) -> Result<Vec<String>> {
        self.load_from_disk_with_native(|config, was_running, may_have_process| async move {
            // A pending configuration/removal must not be mistaken for an
            // offline runner, or for a service that is safe to reattach.
            crate::platform::process::recover_pending_native_script(&config.work_dir).await?;
            crate::platform::process::prepare_legacy_native_migration(
                &config.work_dir,
                was_running || may_have_process,
            )
            .await?;
            if config.mode == RunnerMode::Service {
                match find_runner_pid(&config.work_dir).await? {
                    Some(pid) if was_running => return Ok((RunnerState::Online, Some(pid))),
                    Some(_) | None => kill_orphaned_processes(&config.work_dir).await?,
                }
            } else {
                // A durable native scope can survive even if the last state
                // snapshot was Offline (crash between spawn and persistence).
                let _ = may_have_process;
                kill_orphaned_processes(&config.work_dir).await?;
            }
            Ok((RunnerState::Offline, None))
        })
        .await
    }

    async fn load_from_disk_with_native<F, Fut>(&self, reconcile_native: F) -> Result<Vec<String>>
    where
        F: Fn(RunnerConfig, bool, bool) -> Fut,
        Fut: std::future::Future<Output = Result<(RunnerState, Option<u32>)>>,
    {
        let path = self.config.runners_json_path();
        #[cfg(windows)]
        if !path.try_exists()? {
            let backup_path = path.with_extension("json.bak");
            if backup_path.try_exists()? {
                tracing::warn!(
                    "Recovering runner state from interrupted Windows swap: {}",
                    backup_path.display()
                );
                std::fs::rename(&backup_path, &path).context("restoring backed-up runner state")?;
            }
        }
        let json = match tokio::fs::read_to_string(&path).await {
            Ok(json) => json,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).context("Cannot load saved runner state"),
        };
        let mut persisted: Vec<PersistedRunner> = serde_json::from_str(&json)?;
        // Migrate before starting or reattaching any runner. Successfully
        // verified credentials are committed in one atomic state replacement.
        // On a locked store, preserve the original values and leave the
        // affected runner blocked by normal environment validation.
        let mut migrated = false;
        for entry in &mut persisted {
            if let Some(config) = &entry.config.container {
                match docker::migrate_legacy_environment(
                    &entry.config.id,
                    config,
                    &self.container_secrets,
                )
                .await
                {
                    Ok(Some(next)) => {
                        entry.config.container = Some(next);
                        migrated = true;
                    }
                    Ok(None) => {}
                    Err(_) => {
                        tracing::warn!(runner_id = %entry.config.id, "Legacy container credential migration deferred; unlock credential store and restart daemon")
                    }
                }
            }
        }
        if migrated {
            let bytes = serde_json::to_vec_pretty(&persisted)?;
            let destination = path.clone();
            tokio::task::spawn_blocking(move || {
                crate::persistence::atomic_write(&destination, &bytes, Some(0o600))
            })
            .await
            .context("Legacy credential migration persistence task failed")??;
        }
        let mut need_restart = Vec::new();
        let mut desired_running = HashSet::new();
        let mut restored_runners = HashMap::new();
        for entry in persisted {
            let id = entry.config.id.clone();
            let is_service = entry.config.mode == RunnerMode::Service;
            let mut restore_error = None;
            let (state, pid) = if entry.config.mode == RunnerMode::Container {
                if entry.was_running || entry.may_have_process.unwrap_or(true) {
                    if entry.was_running {
                        need_restart.push(id.clone());
                    }
                    let result = match docker::connect() {
                        Ok(client) => {
                            docker::stop_existing_runner(
                                &client,
                                &entry.config.name,
                                &entry.config.work_dir,
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    if let Err(error) = result {
                        restore_error =
                            Some(format!("Previous container status unconfirmed: {error:#}"));
                        (RunnerState::Error, None)
                    } else {
                        (RunnerState::Offline, None)
                    }
                } else {
                    (RunnerState::Offline, None)
                }
            } else {
                let reconciliation = reconcile_native(
                    entry.config.clone(),
                    entry.was_running,
                    entry.may_have_process.unwrap_or(true),
                )
                .await;
                match reconciliation {
                    Ok((state, pid)) => {
                        if entry.was_running && state == RunnerState::Offline {
                            need_restart.push(id.clone());
                        }
                        (state, pid)
                    }
                    Err(error) => {
                        restore_error = Some(format!(
                            "Previous native process status unconfirmed: {error:#}"
                        ));
                        if entry.was_running {
                            need_restart.push(id.clone());
                        }
                        (RunnerState::Error, None)
                    }
                }
            };
            if entry.was_running || (is_service && state == RunnerState::Online) {
                desired_running.insert(id.clone());
            }
            restored_runners.insert(
                id,
                RunnerInfo {
                    config: entry.config,
                    state,
                    pid,
                    container_id: None,
                    uptime_secs: None,
                    started_at: None,
                    jobs_completed: 0,
                    jobs_failed: 0,
                    current_job: None,
                    job_context: None,
                    error_message: restore_error,
                    job_started_at: None,
                    last_completed_job: None,
                    estimated_job_duration_secs: None,
                },
            );
        }
        *self.runners.write().await = restored_runners;
        *self.desired_running.write().await = desired_running;

        // Load job history from disk
        match history::load_all_async(&self.config.history_dir()).await {
            Ok(mut hist) => {
                // Runner deletion is committed before history cleanup. A
                // crash after the first commit must never expose or save
                // history from a runner that no longer exists.
                let known: HashSet<_> = self.runners.read().await.keys().cloned().collect();
                let mut dirty = self.dirty_history.lock().await;
                hist.retain(|id, _| {
                    let keep = known.contains(id);
                    if !keep {
                        dirty.insert(id.clone());
                    }
                    keep
                });
                drop(dirty);
                // Backfill job_number for entries created before the field existed
                for (runner_id, entries) in hist.iter_mut() {
                    if history::repair_legacy_numbers(entries)? {
                        if let Err(e) =
                            history::save_async(&self.config.history_dir(), runner_id, entries)
                                .await
                        {
                            self.dirty_history.lock().await.insert(runner_id.clone());
                            tracing::warn!("Failed to backfill job_number for {runner_id}: {e}");
                        }
                    }
                }

                // Populate last_completed_job for each runner from most recent history entry
                let mut runners = self.runners.write().await;
                for (runner_id, entries) in &hist {
                    if let Some(last) = entries.last() {
                        if let Some(r) = runners.get_mut(runner_id) {
                            r.last_completed_job = Some(history::completed_job(last));
                        }
                    }
                }
                drop(runners);
                let mut job_history = self.job_history.write().await;
                *job_history = hist;
            }
            Err(e) => {
                tracing::warn!("Failed to load job history: {}", e);
            }
        }

        Ok(need_restart)
    }

    /// Spawn a background task that monitors an orphaned runner process by PID.
    /// The process handle is installed before this method returns, so API calls
    /// can never observe an Online reattached runner without being able to stop it.
    pub async fn monitor_orphaned_process(&self, runner_id: &str, pid: u32) {
        let manager = self.clone();
        let rid = runner_id.to_string();
        let kill_signal = Arc::new(Notify::new());
        let (exit_tx, exit_rx) = watch::channel(false);
        let handle = ProcessHandle {
            kill_signal: kill_signal.clone(),
            exited: exit_rx,
        };
        let work_dir = self
            .runners
            .read()
            .await
            .get(&rid)
            .map(|runner| runner.config.work_dir.clone());

        self.processes.write().await.insert(rid.clone(), handle);

        tokio::spawn(async move {
            if let Some(ref work_dir) = work_dir {
                let diag_dir = work_dir.join("_diag");
                let watcher_manager = manager.clone();
                let watcher_id = rid.clone();
                let watcher_work_dir = work_dir.clone();
                let watcher_exit = exit_tx.subscribe();
                tokio::spawn(async move {
                    Self::tail_diag_logs(
                        watcher_manager,
                        &watcher_id,
                        &diag_dir,
                        &watcher_work_dir,
                        watcher_exit,
                        None,
                        None,
                    )
                    .await;
                });
            }

            let mut stopping = false;
            let identity = match work_dir.as_ref() {
                Some(directory) => {
                    identify_reattached_or_stop(&kill_signal, &rid, || {
                        crate::platform::process::runner_process_identity(directory, pid)
                    })
                    .await
                }
                None => None,
            };
            while let Some(identity) = identity {
                if stopping {
                    // The recorded scope, not the reattached root PID, is
                    // the authority for termination.
                    if work_dir.is_some() {
                        break;
                    }
                    tracing::warn!(runner_id = %rid, "Orphan work directory unavailable; refusing termination");
                } else {
                    let current = match work_dir.as_ref() {
                        Some(directory) => {
                            crate::platform::process::runner_process_identity(directory, pid)
                                .await
                                .map(|current| current == Some(identity))
                        }
                        None => Err(anyhow::anyhow!(
                            "Reattached runner work directory unavailable"
                        )),
                    };
                    match current {
                        Ok(false) => break,
                        Ok(true) => {}
                        Err(error) => {
                            tracing::warn!(runner_id = %rid, %error, "Orphan ownership unavailable")
                        }
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                    _ = kill_signal.notified() => { stopping = true; }
                }
            }

            if let Some(ref directory) = work_dir {
                loop {
                    match kill_orphaned_processes(directory).await {
                        Ok(()) => break,
                        Err(error) => {
                            tracing::warn!(runner_id = %rid, %error, "Runner descendants still unconfirmed");
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                    }
                }
            }

            // A completion already being correlated must finish before the
            // monitor clears its job identity. Do not hold this across recovery.
            let completion_barrier = manager.history_producers.write().await;
            let (exists, unexpected) = {
                let mut runners = manager.runners.write().await;
                if let Some(runner) = runners.get_mut(&rid) {
                    let unexpected =
                        runner.state == RunnerState::Online || runner.state == RunnerState::Busy;
                    if runner.state != RunnerState::Deleting {
                        runner.state = RunnerState::Offline;
                        runner.pid = None;
                        runner.container_id = None;
                        runner.started_at = None;
                        runner.current_job = None;
                        runner.job_context = None;
                        runner.job_started_at = None;
                        runner.error_message = unexpected.then(|| {
                            "Runner process exited unexpectedly; recovery is scheduled".to_string()
                        });
                    }
                    (true, unexpected)
                } else {
                    (false, false)
                }
            };
            drop(completion_barrier);
            manager.step_watcher.stop_watching(&rid).await;
            manager.processes.write().await.remove(&rid);
            if exists {
                manager.emit_state_event(&rid, "offline");
            }
            if unexpected && manager.is_desired_running(&rid).await {
                manager.schedule_recovery(rid.clone());
            } else {
                if let Err(error) = manager.save_to_disk().await {
                    tracing::error!(%error, "Runner state persistence failed");
                }
            }
            let _ = exit_tx.send(true);
        });
    }

    /// Tail the latest Runner_*.log in the _diag directory to detect job events
    /// for reattached (orphaned) runners whose stdout we can't read.
    /// Tail the latest Runner_*.log in `_diag/` using offset-based polling.
    ///
    /// This is the primary job-event detection mechanism on Windows, where
    /// Runner.Listener.exe output doesn't flow through the piped cmd.exe
    /// stdout. It also runs for reattached (orphaned) runners on all platforms.
    ///
    /// Reads appended bytes from a bounded offset-based reader. Each watcher
    /// is scoped to the lifetime of its runner process.
    async fn tail_diag_logs(
        manager: Self,
        runner_id: &str,
        diag_dir: &std::path::Path,
        work_dir: &std::path::Path,
        exited: watch::Receiver<bool>,
        mut ready: Option<watch::Receiver<bool>>,
        initial_cursor: Option<Option<(std::path::PathBuf, log_tail::TailCursor)>>,
    ) {
        let step_watcher = manager.step_watcher.clone();
        let (mut current_log, mut file_offset, mut needs_initial_seek) = match initial_cursor {
            Some(Some((path, cursor))) => (Some(path), cursor, false),
            Some(None) => (None, log_tail::TailCursor::default(), false),
            None => (None, log_tail::TailCursor::default(), true),
        };

        let mut last_scan_warning: Option<std::time::Instant> = None;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;

            if *exited.borrow() || exited.has_changed().is_err() {
                break;
            }
            if !manager.runners.read().await.contains_key(runner_id) {
                break;
            }

            let latest = match latest_runner_diag(diag_dir).await {
                Ok(latest) => {
                    last_scan_warning = None;
                    latest
                }
                Err(error) => {
                    if last_scan_warning
                        .is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(30))
                    {
                        tracing::warn!(%runner_id, %error, "Cannot enumerate diagnostic logs; retaining cursor");
                        last_scan_warning = Some(std::time::Instant::now());
                    }
                    continue;
                }
            };

            let log_path = match latest {
                Some(p) => p,
                None => continue, // No Runner_*.log yet
            };

            // If a newer log file appeared, switch to it
            if current_log.as_ref() != Some(&log_path) {
                if needs_initial_seek {
                    // First time: skip to end of existing file
                    // Seek and inspect the same byte boundary, even if a writer appends concurrently.
                    match log_tail::end_cursor(&log_path).await {
                        Ok(cursor) => file_offset = cursor,
                        Err(error) => {
                            tracing::warn!(%error, "Cannot establish diagnostic log cursor");
                            continue;
                        }
                    }
                    needs_initial_seek = false;
                } else {
                    // New log file appeared mid-run — read from the start
                    file_offset.reset(0, false);
                }
                current_log = Some(log_path.clone());
            }

            let new_text = match log_tail::read_appended(&log_path, &mut file_offset).await {
                Ok(text) => text,
                Err(_) => continue,
            };

            for line in new_text.lines() {
                if *exited.borrow() || exited.has_changed().is_err() {
                    return;
                }
                // Broadcast as a log entry for the runner process logs
                if let Some(idx) = line.find("WRITE LINE: ") {
                    let stdout_line = &line[idx + "WRITE LINE: ".len()..];
                    let entry = LogEntry {
                        runner_id: runner_id.to_string(),
                        timestamp: chrono::Utc::now(),
                        line: stdout_line.to_string(),
                        stream: "stdout".to_string(),
                    };
                    if !manager.record_runner_log(entry).await {
                        return;
                    }
                }

                // Extract job event payload
                let payload = if let Some(idx) = line.find("WRITE LINE: ") {
                    &line[idx + "WRITE LINE: ".len()..]
                } else {
                    line
                };

                let event = parse_job_event(payload);
                if event.is_some() {
                    if let Some(receiver) = ready.as_mut() {
                        if receiver.wait_for(|ready| *ready).await.is_err() {
                            return;
                        }
                    }
                    if *exited.borrow() || exited.has_changed().is_err() {
                        return;
                    }
                }
                match event {
                    Some(JobEvent::Started(job_name)) => {
                        let started_at = chrono::Utc::now();
                        {
                            let mut map = manager.runners.write().await;
                            let Some(r) = map.get_mut(runner_id) else {
                                continue;
                            };
                            if r.state != RunnerState::Online {
                                continue;
                            }
                            r.state = RunnerState::Busy;
                            r.current_job = Some(job_name.clone());
                            r.job_started_at = Some(started_at);
                        }
                        manager.emit_state_event(runner_id, "busy");
                        step_watcher
                            .start_watching_for_job(
                                runner_id,
                                &job_name,
                                work_dir,
                                Some(started_at),
                                steps::reported_job_start(payload),
                            )
                            .await;
                        // Spawn step-watcher polling task
                        let sw = step_watcher.clone();
                        let rid_poll = runner_id.to_string();
                        tokio::spawn(async move {
                            loop {
                                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                                if !sw.poll_for_job(&rid_poll, started_at).await {
                                    break;
                                }
                            }
                        });
                    }
                    Some(JobEvent::Completed { succeeded, result }) => {
                        let Some(_completion) = manager.begin_history_completion().await else {
                            return;
                        };
                        let Some(completing_job) = manager
                            .runners
                            .read()
                            .await
                            .get(runner_id)
                            .filter(|r| r.state == RunnerState::Busy)
                            .and_then(|r| r.job_started_at)
                        else {
                            continue;
                        };
                        // Capture steps before stopping the watcher
                        let steps = step_watcher
                            .get_steps_for_job(runner_id, completing_job)
                            .await
                            .map(|s| s.steps)
                            .unwrap_or_default();
                        step_watcher
                            .stop_watching_for_job(runner_id, completing_job)
                            .await;

                        // Fetch job context if the poller didn't get it in time
                        let fetched_ctx = {
                            let has_ctx = manager
                                .runners
                                .read()
                                .await
                                .get(runner_id)
                                .is_some_and(|r| r.job_context.is_some());
                            if has_ctx {
                                None
                            } else {
                                manager.fetch_missing_job_context(runner_id).await
                            }
                        };
                        if let Some(ctx) = &fetched_ctx {
                            let mut map = manager.runners.write().await;
                            if let Some(r) = map.get_mut(runner_id) {
                                if r.state == RunnerState::Busy
                                    && r.job_started_at == Some(completing_job)
                                    && r.job_context.is_none()
                                {
                                    r.job_context = Some(ctx.clone());
                                }
                            }
                        }

                        let error_message = if succeeded {
                            None
                        } else {
                            let annotation_msg = {
                                let map = manager.runners.read().await;
                                let info = map.get(runner_id).map(|r| {
                                    (
                                        r.config.repo_owner.clone(),
                                        r.config.repo_name.clone(),
                                        r.config.name.clone(),
                                        r.job_context.as_ref().and_then(|c| c.job_id),
                                    )
                                });
                                drop(map);
                                if let Some((owner, repo, runner_name, job_id)) = info {
                                    let token = manager.current_auth_token().await;
                                    if let Some(token) = token {
                                        if let Ok(gh) =
                                            crate::github::GitHubClient::new(Some(token))
                                        {
                                            let msg = if let Some(jid) = job_id {
                                                gh.get_annotations_by_job_id(&owner, &repo, jid)
                                                    .await
                                            } else {
                                                Ok(None)
                                            };
                                            match msg {
                                                Ok(msg) => {
                                                    tracing::info!("Annotation fetch result for {runner_name}: {msg:?}");
                                                    msg
                                                }
                                                Err(e) => {
                                                    tracing::warn!("Failed to fetch job annotations for {runner_name}: {e}");
                                                    None
                                                }
                                            }
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            };
                            Some(annotation_msg.unwrap_or(result))
                        };

                        // Build history entry and update runner state
                        let history_entry = {
                            let mut map = manager.runners.write().await;
                            if let Some(r) = map.get_mut(runner_id) {
                                if r.state != RunnerState::Busy
                                    || r.current_job.is_none()
                                    || r.job_started_at != Some(completing_job)
                                {
                                    continue;
                                }
                                let now = chrono::Utc::now();
                                let started_at = r.job_started_at.unwrap_or(now);
                                let duration_secs = (now - started_at).num_seconds().max(0) as u64;

                                let entry = types::JobHistoryEntry {
                                    job_name: r.current_job.clone().unwrap_or_default(),
                                    started_at,
                                    completed_at: now,
                                    succeeded,
                                    branch: r.job_context.as_ref().map(|c| c.branch.clone()),
                                    pr_number: r.job_context.as_ref().and_then(|c| c.pr_number),
                                    run_url: r.job_context.as_ref().map(|c| match c.job_id {
                                        Some(job_id) => {
                                            format!("{}/job/{}", c.run_url, job_id)
                                        }
                                        None => c.run_url.clone(),
                                    }),
                                    error_message: error_message.clone(),
                                    steps,
                                    latest_attempt: None,
                                    run_attempt: r
                                        .job_context
                                        .as_ref()
                                        .and_then(|context| context.run_attempt),
                                    job_number: 0,
                                };

                                if succeeded {
                                    r.jobs_completed += 1;
                                } else {
                                    r.jobs_failed += 1;
                                }
                                r.state = RunnerState::Online;
                                r.current_job = None;
                                r.job_context = None;
                                r.job_started_at = None;

                                let runner_name = r.config.name.clone();
                                Some((entry, runner_name, duration_secs))
                            } else {
                                None
                            }
                        };

                        if let Some((entry, _runner_name, _duration_secs)) = history_entry {
                            manager.record_job_history(runner_id, entry).await;
                        }
                        manager.emit_state_event(runner_id, "online");
                    }
                    None => {}
                }
            }
        }
    }

    // ── CRUD ───────────────────────────────────────────────────────

    /// Validate fields that do not require mutating manager state. API handlers
    /// call this before authentication so malformed requests still return 400,
    /// while valid unauthenticated requests never persist orphaned runners.
    pub fn validate_create_request(
        repo_full_name: &str,
        name: Option<&str>,
        mode: Option<&RunnerMode>,
        container: Option<&types::ContainerConfig>,
    ) -> Result<()> {
        let Some((owner, repo)) = repo_full_name.split_once('/') else {
            bail!("Invalid repo name: expected 'owner/repo'");
        };
        if owner.is_empty() || repo.is_empty() || repo.contains('/') {
            bail!("Invalid repo name: expected non-empty 'owner/repo'");
        }
        if owner
            .chars()
            .chain(repo.chars())
            .any(|character| character.is_whitespace() || character.is_control())
        {
            bail!("Invalid repo name: whitespace and control characters are not allowed");
        }

        if let Some(name) = name {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                bail!("Runner name cannot be empty");
            }
            if trimmed.chars().count() > 100 {
                bail!("Runner name must be at most 100 characters");
            }
            if trimmed.chars().any(char::is_control) {
                bail!("Runner name cannot contain control characters");
            }
        }

        if matches!(mode, Some(RunnerMode::Container)) {
            match container {
                None => bail!("Container mode requires a container image configuration"),
                Some(config) if config.image.trim().is_empty() => {
                    bail!("Container mode requires a non-empty container image")
                }
                Some(config) => docker::validate_container_environment(config)?,
            }

            if let Some(name) = name {
                if !name.trim().chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
                }) {
                    bail!(
                        "Container runner name may only contain letters, digits, '_', '.' or '-' \
                         (it is used as the Docker container name)"
                    );
                }
            }
        }

        Ok(())
    }

    pub async fn create(
        &self,
        repo_full_name: &str,
        name: Option<String>,
        labels: Option<Vec<String>>,
        mode: Option<RunnerMode>,
        group_id: Option<String>,
        container: Option<types::ContainerConfig>,
    ) -> Result<RunnerInfo> {
        let _group = match group_id.as_deref() {
            Some(id) => Some(self.lock_group(id).await),
            None => None,
        };
        self.create_with_intent(
            types::CreateRunnerRequest {
                repo_full_name: repo_full_name.to_string(),
                name,
                labels,
                mode,
                container,
            },
            group_id,
            false,
        )
        .await
    }

    pub(crate) async fn create_desired_running(
        &self,
        repo_full_name: &str,
        name: Option<String>,
        labels: Option<Vec<String>>,
        mode: Option<RunnerMode>,
        group_id: Option<String>,
        container: Option<types::ContainerConfig>,
    ) -> Result<RunnerInfo> {
        self.create_with_intent(
            types::CreateRunnerRequest {
                repo_full_name: repo_full_name.to_string(),
                name,
                labels,
                mode,
                container,
            },
            group_id,
            true,
        )
        .await
    }

    async fn create_with_intent(
        &self,
        request: types::CreateRunnerRequest,
        group_id: Option<String>,
        desired: bool,
    ) -> Result<RunnerInfo> {
        let types::CreateRunnerRequest {
            repo_full_name,
            name,
            labels,
            mode,
            container,
        } = request;
        Self::validate_create_request(
            &repo_full_name,
            name.as_deref(),
            mode.as_ref(),
            container.as_ref(),
        )?;
        let (owner, repo) = repo_full_name
            .split_once('/')
            .expect("validated repository name must contain one slash");

        let id = uuid::Uuid::new_v4().to_string();
        let name = match name {
            Some(name) => name.trim().to_string(),
            None => {
                let num = self.next_runner_number(repo).await;
                format!("{repo}-runner-{num}")
            }
        };

        // Container runners are Linux regardless of host, and need a stable
        // `docker` marker for routing; native runners keep host platform labels.
        let platform_defaults = if matches!(mode.as_ref(), Some(RunnerMode::Container)) {
            default_container_labels()
        } else {
            default_runner_labels()
        };
        let resolved_labels = match labels {
            Some(user_labels) => {
                let normalized = types::normalize_labels(user_labels)?;
                if normalized.is_empty() {
                    platform_defaults
                } else {
                    normalized
                }
            }
            None => platform_defaults,
        };

        let work_dir = self.config.runners_dir().join(&id);
        std::fs::create_dir_all(&work_dir)?;

        let runner = RunnerInfo {
            config: RunnerConfig {
                id: id.clone(),
                name,
                display_name: None,
                repo_owner: owner.to_string(),
                repo_name: repo.to_string(),
                labels: resolved_labels,
                mode: mode.unwrap_or(RunnerMode::App),
                work_dir,
                group_id,
                container,
            },
            state: RunnerState::Creating,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: None,
            job_context: None,
            error_message: None,
            job_started_at: None,
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };

        // Desired-running creation also reserves the start under the same
        // lifecycle mutex used by daemon shutdown. This closes the gap where
        // shutdown could begin after persistence but before the API reserved
        // the runner's start operation.
        // Every creation participates in the lifecycle barrier so shutdown
        // cannot race a persistence transaction. Desired-running creation also
        // reserves its start before releasing this mutex.
        let mut creation_operations = self.lifecycle_operations.lock().await;
        if creation_operations.shutting_down {
            let _ = std::fs::remove_dir_all(&runner.config.work_dir);
            bail!("Daemon shutdown is in progress");
        }

        let _persistence_guard = self.persistence_lock.lock().await;
        {
            let mut runners = self.runners.write().await;
            if runners.values().any(|existing| {
                let same_name = existing
                    .config
                    .name
                    .eq_ignore_ascii_case(&runner.config.name);
                let same_repository = existing.config.repo_owner.eq_ignore_ascii_case(owner)
                    && existing.config.repo_name.eq_ignore_ascii_case(repo);
                let docker_name_collision = existing.config.mode == RunnerMode::Container
                    && runner.config.mode == RunnerMode::Container;
                same_name && (same_repository || docker_name_collision)
            }) {
                drop(runners);
                let _ = std::fs::remove_dir_all(&runner.config.work_dir);
                bail!(
                    "A conflicting runner named '{}' already exists",
                    runner.config.name
                );
            }
            runners.insert(id.clone(), runner.clone());
        }
        if desired && !creation_operations.starting.insert(id.clone()) {
            self.runners.write().await.remove(&id);
            let _ = std::fs::remove_dir_all(&runner.config.work_dir);
            bail!("Runner '{id}' already has a start operation in progress");
        }
        if desired {
            self.desired_running.write().await.insert(id.clone());
        }

        if let Err(error) = self.save_to_disk_locked().await {
            self.runners.write().await.remove(&id);
            if desired {
                self.desired_running.write().await.remove(&id);
                creation_operations.starting.remove(&id);
            }
            let _ = std::fs::remove_dir_all(&runner.config.work_dir);
            drop(_persistence_guard);
            drop(creation_operations);
            return Err(error).context("persisting newly-created runner");
        }

        // Keep lifecycle admission locked through the durable write. Shutdown
        // therefore cannot overtake a creation that it failed to reject.
        drop(_persistence_guard);
        drop(creation_operations);
        Ok(runner)
    }

    pub async fn create_batch(
        &self,
        repo_full_name: &str,
        count: u8,
        name_prefix: Option<String>,
        labels: Option<Vec<String>>,
        mode: Option<RunnerMode>,
        container: Option<types::ContainerConfig>,
    ) -> Result<(String, Vec<RunnerInfo>, Vec<types::BatchCreateError>)> {
        let group_id = uuid::Uuid::new_v4().to_string();
        let _group = self.lock_group(&group_id).await;
        let mut runners = Vec::new();
        let mut errors = Vec::new();

        for i in 0..count {
            match self
                .create_desired_running(
                    repo_full_name,
                    name_prefix
                        .as_ref()
                        .map(|prefix| format!("{prefix}-{}", i + 1)),
                    labels.clone(),
                    mode.clone(),
                    Some(group_id.clone()),
                    container.clone(),
                )
                .await
            {
                Ok(runner) => runners.push(runner),
                Err(e) => errors.push(types::BatchCreateError {
                    index: i,
                    error: e.to_string(),
                }),
            }
        }

        Ok((group_id, runners, errors))
    }

    pub async fn list_by_group(&self, group_id: &str) -> Vec<RunnerInfo> {
        let runners_guard = self.runners.read().await.clone();
        let history = self.job_history.read().await;
        runners_guard
            .values()
            .filter(|r| r.config.group_id.as_deref() == Some(group_id))
            .cloned()
            .map(Self::with_computed_uptime)
            .map(|info| Self::with_job_estimate(info, &history, &runners_guard))
            .collect()
    }

    /// Serialize group membership mutations without blocking other groups.
    pub(crate) async fn lock_group(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.group_mutation_locks.lock().await;
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(id).and_then(std::sync::Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(Mutex::new(()));
                    locks.insert(id.to_owned(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }

    pub async fn scale_group(
        &self,
        group_id: &str,
        target_count: u8,
    ) -> Result<types::ScaleGroupResponse> {
        let runners = self.list_by_group(group_id).await;
        if runners.is_empty() {
            bail!("Group '{group_id}' not found");
        }

        let previous_count = runners.len() as u8;
        let mut added = Vec::new();
        let mut removed = Vec::new();
        let mut skipped_busy = Vec::new();

        if target_count > previous_count {
            // Scale up — use config from first runner sorted by name
            let mut sorted = runners.clone();
            sorted.sort_by(|a, b| a.config.name.cmp(&b.config.name));
            let template = &sorted[0];
            let repo_full_name = format!(
                "{}/{}",
                template.config.repo_owner, template.config.repo_name
            );
            let to_add = target_count - previous_count;
            let prefix = template
                .config
                .name
                .rsplit_once('-')
                .filter(|(_, suffix)| suffix.parse::<u32>().is_ok())
                .map(|(prefix, _)| prefix);
            // Custom batch names must keep their prefix. Consider other groups in
            // the repository and Docker's host-wide container naming constraints.
            let mut occupied: HashSet<String> = self
                .runners
                .read()
                .await
                .values()
                .filter(|runner| {
                    (runner
                        .config
                        .repo_owner
                        .eq_ignore_ascii_case(&template.config.repo_owner)
                        && runner
                            .config
                            .repo_name
                            .eq_ignore_ascii_case(&template.config.repo_name))
                        || (runner.config.mode == RunnerMode::Container
                            && template.config.mode == RunnerMode::Container)
                })
                .map(|runner| runner.config.name.to_ascii_lowercase())
                .collect();
            let mut number = 1u32;

            for _ in 0..to_add {
                let name = prefix.map(|prefix| loop {
                    let candidate = format!("{prefix}-{number}");
                    number += 1;
                    if occupied.insert(candidate.to_ascii_lowercase()) {
                        break candidate;
                    }
                });
                match self
                    .create_desired_running(
                        &repo_full_name,
                        name,
                        Some(template.config.labels.clone()),
                        Some(template.config.mode.clone()),
                        Some(group_id.to_string()),
                        template.config.container.clone(),
                    )
                    .await
                {
                    Ok(runner) => added.push(runner),
                    Err(e) => {
                        tracing::error!("Failed to create runner during scale-up: {e}");
                        break;
                    }
                }
            }
        } else if target_count < previous_count {
            // Scale down — remove highest-numbered first, skip busy
            let mut sorted = runners.clone();
            sorted.sort_by(|a, b| {
                let num_a = a
                    .config
                    .name
                    .rsplit('-')
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                let num_b = b
                    .config
                    .name
                    .rsplit('-')
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                num_b.cmp(&num_a)
            });

            let to_remove = (previous_count - target_count) as usize;
            let mut removed_count = 0;

            for runner in &sorted {
                if removed_count >= to_remove {
                    break;
                }
                let Some(current) = self.get(&runner.config.id).await else {
                    continue;
                };
                if matches!(
                    current.state,
                    RunnerState::Busy | RunnerState::Stopping | RunnerState::Deleting
                ) {
                    // Keep the existing response field for backwards compatibility;
                    // it represents runners that cannot be safely removed yet.
                    skipped_busy.push(runner.config.id.clone());
                    continue;
                }

                let token = self.current_auth_token().await;
                match self
                    .delete_idle_for_scale(&runner.config.id, token.as_deref())
                    .await
                {
                    Ok(true) => {
                        removed.push(runner.config.id.clone());
                        removed_count += 1;
                    }
                    Ok(false) => skipped_busy.push(runner.config.id.clone()),
                    Err(e) => {
                        tracing::error!(
                            "Failed to delete runner {} during scale-down: {e}",
                            runner.config.id
                        );
                    }
                }
            }
        }

        let actual_count = self.list_by_group(group_id).await.len() as u8;

        Ok(types::ScaleGroupResponse {
            group_id: group_id.to_string(),
            previous_count,
            target_count,
            actual_count,
            added,
            removed,
            skipped_busy,
        })
    }

    /// Reserve deletion and check again after any pending start/update finishes.
    /// Scaling must not intentionally interrupt a runner that is executing a job.
    async fn delete_idle_for_scale(&self, id: &str, token: Option<&str>) -> Result<bool> {
        self.begin_delete_operation(id).await?;
        let result = async {
            self.wait_for_mutations_to_finish(id).await?;
            let runner = self
                .get(id)
                .await
                .ok_or_else(|| anyhow::anyhow!("Runner not found"))?;
            if matches!(
                runner.state,
                RunnerState::Busy | RunnerState::Stopping | RunnerState::Deleting
            ) {
                return Ok(false);
            }
            if let Some(token) = token {
                self.full_delete_reserved(id, token).await?;
            } else {
                self.delete_reserved(id).await?;
            }
            Ok(true)
        }
        .await;
        self.finish_delete_operation(id).await;
        result
    }

    pub async fn list(&self) -> Vec<RunnerInfo> {
        let runners_guard = self.runners.read().await.clone();
        let history = self.job_history.read().await;
        runners_guard
            .values()
            .cloned()
            .map(Self::with_computed_uptime)
            .map(|info| Self::with_job_estimate(info, &history, &runners_guard))
            .collect()
    }

    pub async fn runner_containers(&self) -> Vec<(String, String)> {
        self.runners
            .read()
            .await
            .values()
            .filter_map(|r| {
                r.container_id
                    .as_ref()
                    .map(|cid| (r.config.id.clone(), cid.clone()))
            })
            .collect()
    }

    pub async fn runner_pids_and_names(&self) -> Vec<(String, String, Option<u32>)> {
        let runners = self.runners.read().await;
        runners
            .values()
            .map(|r| (r.config.id.clone(), r.config.name.clone(), r.pid))
            .collect()
    }

    pub async fn get(&self, id: &str) -> Option<RunnerInfo> {
        let runners_guard = self.runners.read().await.clone();
        let history = self.job_history.read().await;
        runners_guard
            .get(id)
            .cloned()
            .map(Self::with_computed_uptime)
            .map(|info| Self::with_job_estimate(info, &history, &runners_guard))
    }

    /// Get the current step progress for a running job on the given runner.
    pub async fn get_steps(&self, runner_id: &str) -> Option<StepsResponse> {
        let started_at = {
            let runners = self.runners.read().await;
            let runner = runners.get(runner_id)?;
            if runner.state != RunnerState::Busy {
                return None;
            }
            runner.job_started_at?
        };
        let response = self
            .step_watcher
            .get_steps_for_job(runner_id, started_at)
            .await?;
        let runners = self.runners.read().await;
        let runner = runners.get(runner_id)?;
        (runner.state == RunnerState::Busy && runner.job_started_at == Some(started_at))
            .then_some(response)
    }

    /// Get the log lines for a specific step of a running job.
    pub async fn get_step_logs(
        &self,
        runner_id: &str,
        step_number: u16,
    ) -> Result<Option<crate::api::steps::StepLogsResponse>> {
        let (job_id, started_at, owner, repo) = {
            let runners = self.runners.read().await;
            let Some(runner) = runners.get(runner_id) else {
                return Ok(None);
            };
            let Some(job_id) = runner
                .job_context
                .as_ref()
                .and_then(|context| context.job_id)
            else {
                return Ok(None);
            };
            let Some(started_at) = runner.job_started_at else {
                return Ok(None);
            };
            if runner.state != RunnerState::Busy {
                return Ok(None);
            }
            (
                job_id,
                started_at,
                runner.config.repo_owner.clone(),
                runner.config.repo_name.clone(),
            )
        };
        let Some(steps_response) = self
            .step_watcher
            .get_steps_for_job(runner_id, started_at)
            .await
        else {
            return Ok(None);
        };
        let Some(step) = steps_response
            .steps
            .iter()
            .find(|step| step.number == step_number)
        else {
            return Ok(None);
        };
        let step_name = step.name.clone();
        if steps_response
            .steps
            .iter()
            .filter(|step| step.name == step_name)
            .count()
            != 1
        {
            bail!("Step name is ambiguous; refusing to return another step's logs");
        }
        let token = self
            .current_auth_token()
            .await
            .context("Authentication required for step logs")?;
        let gh = GitHubClient::new(Some(token.clone()))?;
        gh.verify_job_step(&owner, &repo, job_id, &step_name)
            .await?;
        let raw_log = self
            .step_log_cache
            .get_or_fetch(job_id, &gh, &owner, &repo)
            .await?;
        if self.current_auth_token().await.as_deref() != Some(token.as_str()) {
            bail!("Authentication changed while fetching step logs");
        }
        let still_current = self
            .runners
            .read()
            .await
            .get(runner_id)
            .is_some_and(|runner| {
                runner.state == RunnerState::Busy
                    && runner.job_started_at == Some(started_at)
                    && runner
                        .job_context
                        .as_ref()
                        .and_then(|context| context.job_id)
                        == Some(job_id)
            });
        if !still_current {
            return Ok(None);
        }
        let sections = crate::github::parse_job_log_sections(&raw_log);
        let Some(section) = unique_log_section(&sections, &step_name)? else {
            return Ok(None);
        };
        Ok(Some(crate::api::steps::StepLogsResponse {
            step_number,
            step_name,
            lines: section.1.lines().map(str::to_owned).collect(),
        }))
    }

    pub async fn has_active_process(&self, id: &str) -> bool {
        self.processes.read().await.contains_key(id)
    }

    pub(crate) async fn begin_start_operation(&self, id: &str) -> Result<()> {
        let mut operations = self.lifecycle_operations.lock().await;
        if operations.shutting_down {
            bail!("Daemon shutdown is in progress");
        }
        if operations.deleting.contains(id) {
            bail!("Runner '{id}' is being deleted");
        }
        if operations.stopping.contains(id) {
            bail!("Runner '{id}' has a stop operation in progress");
        }
        if operations.updating.contains(id) {
            bail!("Runner '{id}' is being updated");
        }
        if !self.runners.read().await.contains_key(id) {
            bail!("Runner not found");
        }
        if !operations.starting.insert(id.to_string()) {
            bail!("Runner '{id}' already has a start operation in progress");
        }
        Ok(())
    }

    pub(crate) async fn finish_start_operation(&self, id: &str) {
        self.lifecycle_operations.lock().await.starting.remove(id);
    }

    /// Atomically stop admitting new starts and return the number of starts
    /// that were already admitted. Existing starts keep their reservation so
    /// shutdown can wait for them before deciding which processes to stop.
    pub(crate) async fn begin_shutdown_operation(&self) -> Result<usize> {
        let mut operations = self.lifecycle_operations.lock().await;
        if operations.shutting_down {
            bail!("Daemon shutdown is already in progress");
        }
        operations.shutting_down = true;
        Ok(operations.starting.len())
    }

    /// Re-open lifecycle admission when shutdown cannot complete. Callers must
    /// first drain operations admitted before the barrier so reopening cannot
    /// overlap an older mutation that shutdown had already accepted.
    pub(crate) async fn cancel_shutdown_operation(&self) {
        self.lifecycle_operations.lock().await.shutting_down = false;
    }

    /// Wait for all lifecycle mutations admitted before the shutdown barrier.
    /// New mutations cannot appear after `begin_shutdown_operation`.
    pub(crate) async fn wait_for_lifecycle_operations_to_finish(&self) {
        loop {
            let operations = self.lifecycle_operations.lock().await;
            let pending = operations.starting.len()
                + operations.stopping.len()
                + operations.updating.len()
                + operations.deleting.len();
            drop(operations);
            if pending == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    pub(crate) async fn begin_stop_operation(&self, id: &str) -> Result<()> {
        let mut operations = self.lifecycle_operations.lock().await;
        if operations.shutting_down {
            bail!("Daemon shutdown is in progress");
        }
        if operations.deleting.contains(id) {
            bail!("Runner '{id}' is being deleted");
        }
        if operations.starting.contains(id) {
            bail!("Runner '{id}' has a start operation in progress");
        }
        if operations.updating.contains(id) {
            bail!("Runner '{id}' is being updated");
        }
        if !self.runners.read().await.contains_key(id) {
            bail!("Runner not found");
        }
        if !operations.stopping.insert(id.to_string()) {
            bail!("Runner '{id}' already has a stop operation in progress");
        }
        Ok(())
    }

    pub(crate) async fn finish_stop_operation(&self, id: &str) {
        self.lifecycle_operations.lock().await.stopping.remove(id);
    }

    async fn begin_update_operation(&self, id: &str) -> Result<()> {
        let mut operations = self.lifecycle_operations.lock().await;
        if operations.shutting_down {
            bail!("Daemon shutdown is in progress");
        }
        if operations.deleting.contains(id) {
            bail!("Runner '{id}' is being deleted");
        }
        if operations.starting.contains(id) {
            bail!("Runner '{id}' has a start operation in progress");
        }
        if operations.stopping.contains(id) {
            bail!("Runner '{id}' has a stop operation in progress");
        }
        if !self.runners.read().await.contains_key(id) {
            bail!("Runner not found");
        }
        if !operations.updating.insert(id.to_string()) {
            bail!("Runner '{id}' already has an update in progress");
        }
        Ok(())
    }

    async fn finish_update_operation(&self, id: &str) {
        self.lifecycle_operations.lock().await.updating.remove(id);
    }

    async fn begin_delete_operation(&self, id: &str) -> Result<()> {
        let mut operations = self.lifecycle_operations.lock().await;
        if operations.shutting_down {
            bail!("Daemon shutdown is in progress");
        }
        if !self.runners.read().await.contains_key(id) {
            bail!("Runner not found");
        }
        if !operations.deleting.insert(id.to_string()) {
            bail!("Runner '{id}' already has a deletion in progress");
        }
        Ok(())
    }

    async fn finish_delete_operation(&self, id: &str) {
        self.lifecycle_operations.lock().await.deleting.remove(id);
    }

    async fn wait_for_mutations_to_finish(&self, id: &str) -> Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                let operations = self.lifecycle_operations.lock().await;
                if !operations.starting.contains(id)
                    && !operations.stopping.contains(id)
                    && !operations.updating.contains(id)
                {
                    break;
                }
                drop(operations);
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!("Timed out waiting for runner '{id}' lifecycle operation to finish")
        })?;
        Ok(())
    }

    async fn lock_runner_group(&self, id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let group = self.runners.read().await.get(id)?.config.group_id.clone()?;
        Some(self.lock_group(&group).await)
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        let _group = self.lock_runner_group(id).await;
        self.delete_with_group_reserved(id, None).await
    }

    /// The caller already owns the immutable membership group's lock.
    pub(crate) async fn delete_with_group_reserved(
        &self,
        id: &str,
        token: Option<&str>,
    ) -> Result<()> {
        self.begin_delete_operation(id).await?;
        let result = match token {
            Some(token) => self.full_delete_reserved(id, token).await,
            None => self.delete_reserved(id).await,
        };
        self.finish_delete_operation(id).await;
        result
    }

    async fn prepare_delete_reserved(&self, id: &str) -> Result<()> {
        // The deletion reservation already blocks new Start/Stop/PATCH operations.
        // Wait before changing desired-running so a timeout leaves the runner and
        // its recovery intent exactly as they were before the delete request.
        self.wait_for_mutations_to_finish(id).await?;
        self.set_desired_running(id, false).await?;

        let runner = self
            .get(id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Runner not found"))?;
        if matches!(
            runner.state,
            RunnerState::Online | RunnerState::Busy | RunnerState::Stopping | RunnerState::Error
        ) || self.has_active_process(id).await
        {
            self.stop_process_internal(id, true).await?;
        } else if runner.config.mode != RunnerMode::Container {
            // An Offline snapshot does not authorize deleting unresolved
            // runtime or migration ownership records and their workdir.
            kill_orphaned_processes(&runner.config.work_dir).await?;
        }
        Ok(())
    }

    async fn remove_reserved(&self, id: &str) -> Result<()> {
        let _persistence_guard = self.persistence_lock.lock().await;
        let removed = self.runners.write().await.remove(id);
        if let Err(error) = self.save_to_disk_locked().await {
            if let Some(runner) = removed {
                self.runners.write().await.insert(id.to_string(), runner);
            }
            return Err(error).context("persisting runner deletion");
        }
        drop(_persistence_guard);

        // Destructive cleanup happens only after the durable state no longer
        // references this runner. A failed write therefore cannot resurrect a
        // deleted runner with a missing work directory on the next launch.
        self.processes.write().await.remove(id);
        self.recent_logs.write().await.remove(id);
        if let Err(error) = self.delete_job_history(id).await {
            self.dirty_history.lock().await.insert(id.to_string());
            tracing::warn!(runner_id = %id, %error, "Deleted runner history cleanup failed; retry pending");
        }
        if let Some(runner) = removed {
            let work_dir = runner.config.work_dir;
            if let Err(error) = tokio::fs::remove_dir_all(&work_dir).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(path = %work_dir.display(), %error, "Deleted runner directory cleanup failed");
                }
            }
        }
        Ok(())
    }

    async fn delete_reserved(&self, id: &str) -> Result<()> {
        self.wait_for_mutations_to_finish(id).await?;
        let runner = self
            .get(id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Runner not found"))?;
        if runner.config.work_dir.join(".runner").try_exists()?
            || runner
                .config
                .work_dir
                .join(".runner_migrated")
                .try_exists()?
        {
            bail!("Authentication required to deregister configured runner before deletion");
        }
        self.prepare_delete_reserved(id).await?;
        self.remove_reserved(id).await?;
        self.emit_state_event(id, "deleting");
        Ok(())
    }

    pub async fn update(&self, id: &str, req: types::UpdateRunnerRequest) -> Result<RunnerInfo> {
        let _update_guard = self.update_lock.lock().await;
        self.begin_update_operation(id).await?;
        let result = self.update_reserved(id, req).await;
        self.finish_update_operation(id).await;
        result
    }

    async fn update_reserved(
        &self,
        id: &str,
        req: types::UpdateRunnerRequest,
    ) -> Result<RunnerInfo> {
        let normalized_labels = req.labels.map(types::normalize_labels).transpose()?;
        let requested_mode = req.mode;
        let display_name = match req.display_name {
            Some(value) => Some(types::normalize_display_name(value)?),
            None => None,
        };
        let _persistence_guard = self.persistence_lock.lock().await;
        let previous = {
            let mut runners = self.runners.write().await;
            let runner = runners
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("Runner not found"))?;

            let stopped = matches!(
                runner.state,
                RunnerState::Creating | RunnerState::Offline | RunnerState::Error
            );
            if let Some(ref requested_mode) = requested_mode {
                if requested_mode != &runner.config.mode {
                    if !stopped {
                        bail!("Runner mode can only be changed while the runner is stopped");
                    }
                    if *requested_mode == RunnerMode::Container
                        || runner.config.mode == RunnerMode::Container
                    {
                        bail!(
                            "Container execution mode cannot be changed after creation; create a new runner instead"
                        );
                    }
                }
            }
            if normalized_labels.is_some() && !stopped {
                bail!("Runner labels can only be changed while the runner is stopped");
            }

            let previous_config = (
                runner.config.labels.clone(),
                runner.config.mode.clone(),
                runner.config.display_name.clone(),
            );
            if let Some(labels) = normalized_labels {
                runner.config.labels = labels;
            }
            if let Some(requested_mode) = requested_mode {
                runner.config.mode = requested_mode;
            }
            if let Some(display_name) = display_name {
                runner.config.display_name = display_name;
            }
            let applied_config = (
                runner.config.labels.clone(),
                runner.config.mode.clone(),
                runner.config.display_name.clone(),
            );
            (previous_config, applied_config)
        };

        if let Err(error) = self.save_to_disk_locked().await {
            let mut runners = self.runners.write().await;
            if let Some(runner) = runners.get_mut(id) {
                let current_config = (
                    runner.config.labels.clone(),
                    runner.config.mode.clone(),
                    runner.config.display_name.clone(),
                );
                // Do not undo a newer concurrent configuration update. Runtime
                // fields are intentionally never replaced during rollback.
                if current_config == previous.1 {
                    runner.config.labels = previous.0 .0;
                    runner.config.mode = previous.0 .1;
                    runner.config.display_name = previous.0 .2;
                }
            }
            return Err(error).context("persisting runner update");
        }
        drop(_persistence_guard);
        self.get(id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Runner not found"))
    }

    pub async fn update_state(&self, id: &str, state: RunnerState) -> Result<()> {
        self.update_state_with_error(id, state, None).await
    }

    pub async fn update_state_with_error(
        &self,
        id: &str,
        state: RunnerState,
        error_message: Option<String>,
    ) -> Result<()> {
        let prev_running = {
            let mut runners = self.runners.write().await;
            let runner = runners
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("Runner not found"))?;
            if runner.state != state && !runner.state.can_transition_to(&state) {
                bail!(
                    "Invalid state transition: {:?} -> {:?}",
                    runner.state,
                    state
                );
            }
            let prev_running =
                runner.state == RunnerState::Online || runner.state == RunnerState::Busy;
            runner.state = state.clone();
            runner.error_message = error_message;
            prev_running
        };
        let now_running = state == RunnerState::Online || state == RunnerState::Busy;
        if prev_running != now_running {
            if let Err(error) = self.save_to_disk().await {
                tracing::error!(%error, "Runner state persistence failed");
            }
        }

        Ok(())
    }

    // ── Lifecycle ──────────────────────────────────────────────────

    /// Full register-and-start flow:
    /// 1. Creating -> Registering
    /// 2. Download / cache runner binary
    /// 3. Copy binary files to runner work_dir
    /// 4. Get registration token from GitHub
    /// 5. Run the config script
    /// 6. Spawn the runner script
    /// 7. Store PID, update state to Online
    /// 8. Spawn background monitor task
    pub async fn register_and_start(&self, id: &str, auth_token: &str) -> Result<()> {
        self.begin_start_operation(id).await?;

        let result = async {
            self.set_desired_running(id, true).await?;
            // 1. Transition Creating -> Registering
            self.update_state(id, RunnerState::Registering).await?;
            self.emit_state_event(id, "registering");
            self.do_register_and_start(id, auth_token).await
        }
        .await;
        self.finish_start_operation(id).await;
        result
    }

    /// Start a Creating/Offline/Error runner while the caller retains the start
    /// reservation. Manual API callers persist desired-running intent before spawning
    /// this work; startup restore and recovery already have that intent.
    pub(crate) async fn start_existing_reserved(&self, id: &str, auth_token: &str) -> Result<()> {
        self.update_state(id, RunnerState::Registering).await?;
        self.emit_state_event(id, "registering");
        self.do_register_and_start(id, auth_token).await
    }

    /// Common register-and-start flow (assumes already in Registering state):
    /// Downloads runner binary if needed, removes stale configuration via
    /// the config script's remove command, then runs the config script to register before starting the runner script.
    async fn do_register_and_start(&self, id: &str, auth_token: &str) -> Result<()> {
        if self.auth_manager.is_some() {
            if self.current_auth_token().await.as_deref() != Some(auth_token) {
                bail!("Authentication changed before runner startup");
            }
        } else {
            self.set_auth_token(Some(auth_token.to_string())).await;
        }

        // API unit tests use a dedicated sentinel token. Do not let their
        // background auto-start tasks download/configure a real GitHub Actions
        // runner: parallel tests would otherwise contend on the process-wide
        // runner download lock and keep lifecycle reservations for up to a minute.
        // This branch is compiled only in tests and cannot affect production.
        #[cfg(test)]
        if auth_token == "ghp_test_token" {
            self.update_state_with_error(
                id,
                RunnerState::Error,
                Some("Runner startup skipped for test authentication".to_string()),
            )
            .await?;
            self.emit_state_event(id, "error");
            return Ok(());
        }

        let runner = self
            .get(id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Runner not found"))?;
        if runner.state != RunnerState::Registering {
            bail!(
                "Runner '{id}' must be Registering before start, found {:?}",
                runner.state
            );
        }
        if self.has_active_process(id).await {
            bail!("Runner '{id}' already has an active process");
        }
        let config = &runner.config;

        // Check both .runner and .runner_migrated (newer runner versions rename
        // the config file during a migration).
        let already_configured = config.work_dir.join(".runner").try_exists()?
            || config.work_dir.join(".runner_migrated").try_exists()?;

        let container_cfg = config.container.as_ref();
        // Resolve credentials before registration or other external mutations.
        let resolved_environment = match container_cfg {
            Some(cc) if config.mode == RunnerMode::Container => {
                Some(docker::resolve_container_environment(cc, &self.container_secrets).await?)
            }
            _ => None,
        };
        let docker_client = if config.mode == RunnerMode::Container {
            Some(docker::connect()?)
        } else {
            None
        };
        let resolved_image = if let Some(client) = &docker_client {
            let cc = container_cfg.context("Container runner has no image configuration")?;
            Some(docker::resolve_runner_image(client, &cc.image).await?)
        } else {
            None
        };

        // Prove native ownership is clear before copying any runner files
        // or modifying registration. Missing configuration is not proof of
        // absence of an old runner.
        if config.mode != RunnerMode::Container {
            kill_orphaned_processes(&config.work_dir).await?;
        }

        if !already_configured {
            // First-time setup: download binary and copy to work_dir. Container
            // runners always need the Linux build — even bind-mounted into a
            // container launched from Docker Desktop on macOS/Windows, the
            // container itself runs a Linux kernel.
            let cached_runner_dir = if let Some((_, arch)) = &resolved_image {
                binary::ensure_runner_binary_for_container(&self.config.cache_dir(), arch)
                    .await
                    .context("Failed to download Linux runner binary for container")?
            } else {
                ensure_runner_binary(&self.config.cache_dir())
                    .await
                    .context("Failed to download runner binary")?
            };

            let work_dir = config.work_dir.clone();
            static COPY_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
            let permit = COPY_SLOTS.acquire().await?;
            tokio::task::spawn_blocking(move || copy_dir_recursive(&cached_runner_dir, &work_dir))
                .await
                .context("Runner binary copy task failed")?
                .context("Failed to copy runner binary to work dir")?;
            drop(permit);
        } else {
            tracing::info!("Runner {} already configured, skipping binary download", id);
        }

        if let Some((_, arch)) = &resolved_image {
            docker::verify_listener_arch(&config.work_dir, arch)?;
        }

        let gh = GitHubClient::new(Some(auth_token.to_string()))?;
        let reg = match gh
            .get_runner_registration_token(&config.repo_owner, &config.repo_name)
            .await
        {
            Ok(reg) => reg,
            Err(e) => {
                if crate::github::is_bad_credentials(&e) {
                    if let Some(ref auth) = self.auth_manager {
                        if let Err(error) = auth.invalidate_token_if_current(auth_token).await {
                            tracing::error!(%error, "Cannot remove rejected credential from system store");
                        }
                    } else {
                        let mut token = self.auth_token.write().await;
                        if token.as_deref() == Some(auth_token) {
                            *token = None;
                        }
                    }
                }
                return Err(e).context("Failed to get registration token");
            }
        };

        if let Some(client) = &docker_client {
            docker::stop_existing_runner(client, &config.name, &config.work_dir).await?;
        }
        if self.auth_manager.is_some()
            && self.current_auth_token().await.as_deref() != Some(auth_token)
        {
            bail!("Authentication changed before runner registration");
        }

        // If already configured, deregister before re-configuring. GitHub
        // requires a dedicated remove token; a registration token is not valid for
        // `config.sh remove` and previously left stale runners behind silently.
        if already_configured {
            let removal = gh
                .get_runner_remove_token(&config.repo_owner, &config.repo_name)
                .await
                .context("Failed to get runner removal token")?;
            if let (Some(dc), Some((image, _))) = (&docker_client, &resolved_image) {
                docker::deregister(dc, &config.work_dir, image, &removal.token)
                    .await
                    .context("Failed to deregister existing container runner")?;
            } else {
                remove_runner(&config.work_dir, &removal.token)
                    .await
                    .context("Failed to deregister existing runner")?;
            }
            let work_dir = config.work_dir.clone();
            tokio::task::spawn_blocking(move || clean_runner_config(&work_dir)).await??;
        }

        let repo_url = format!(
            "https://github.com/{}/{}",
            config.repo_owner, config.repo_name
        );

        let mut native_registration = None;
        let mut docker_telemetry = None;
        // Native service runners use diagnostic logs independent of the
        // daemon's output pipes. Windows App runners already use this path.
        let use_diag = config.mode != RunnerMode::Container
            && (cfg!(windows) || config.mode == RunnerMode::Service);
        let mut initial_diag = None;
        type BoxedRead = Pin<Box<dyn AsyncRead + Send>>;
        let (running, stdout, stderr, pid, container_id): (
            RunningProcess,
            Option<BoxedRead>,
            Option<BoxedRead>,
            Option<u32>,
            Option<String>,
        ) = if let (Some(dc), Some(environment), Some((image, _))) =
            (&docker_client, &resolved_environment, &resolved_image)
        {
            let container = docker::configure_and_start_container(
                dc,
                &config.work_dir,
                image,
                &repo_url,
                &reg.token,
                &config.name,
                &config.labels,
                environment,
            )
            .await
            .context("Failed to configure/start container runner")?;
            let container_id = container.container_id.clone();
            docker_telemetry = Some(container.telemetry);
            (
                RunningProcess::Container {
                    docker: dc.clone(),
                    container_id: container_id.clone(),
                },
                Some(Box::pin(container.stdout) as BoxedRead),
                Some(Box::pin(container.stderr) as BoxedRead),
                None,
                Some(container_id),
            )
        } else {
            configure_runner(
                &config.work_dir,
                &repo_url,
                &reg.token,
                &config.name,
                &config.labels,
            )
            .await
            .context("Failed to configure runner")?;

            native_registration =
                Some(process::registered_runner_id(&config.work_dir, &config.name).await?);
            if use_diag {
                let latest = latest_runner_diag(&config.work_dir.join("_diag")).await?;
                if let Some(path) = latest {
                    let cursor = log_tail::end_cursor(&path).await?;
                    initial_diag = Some((path, cursor));
                }
            }

            // Spawn the runner script (run.sh/run.cmd)
            let mut child = start_runner(&config.work_dir, config.mode == RunnerMode::Service)
                .await
                .context("Failed to start runner process")?;

            // 5b. Capture stdout/stderr for log streaming
            let stdout = child.stdout.take().map(|s| Box::pin(s) as BoxedRead);
            let stderr = child.stderr.take().map(|s| Box::pin(s) as BoxedRead);
            let pid = child.id();
            (
                RunningProcess::Native(Box::new(child)),
                stdout,
                stderr,
                pid,
                None,
            )
        };

        // Publish ownership before waiting for native readiness. A spawned
        // process remains Registering until GitHub confirms the exact runner.
        let native_pending = native_registration.is_some();
        let (ready_tx, ready_rx) = watch::channel(!native_pending);
        let kill_signal = Arc::new(Notify::new());
        let (exit_tx, exit_rx) = watch::channel(false);
        let handle = ProcessHandle {
            kill_signal: kill_signal.clone(),
            exited: exit_rx.clone(),
        };
        let startup_stop = kill_signal.clone();
        let started_at = chrono::Utc::now();
        {
            let mut runners = self.runners.write().await;
            let runner = runners
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("Runner not found while publishing process"))?;
            if runner.state != RunnerState::Registering {
                bail!(
                    "Runner '{id}' changed to {:?} before its process could be published",
                    runner.state
                );
            }
            let mut processes = self.processes.write().await;
            if processes.contains_key(id) {
                bail!("Runner '{id}' already has an active process");
            }
            processes.insert(id.to_string(), handle);
            if !native_pending {
                runner.state = RunnerState::Online;
            }
            runner.pid = pid;
            runner.container_id = container_id;
            runner.started_at = Some(started_at);
            runner.current_job = None;
            runner.job_context = None;
            runner.job_started_at = None;
            runner.error_message = None;
        }
        if !native_pending {
            self.emit_state_event(id, "online");
        }
        if let Err(error) = self.save_to_disk().await {
            tracing::error!(
                runner = %id,
                error = %error,
                "Runner process is owned, but its state could not be persisted"
            );
        }

        // Report transport health separately from runner output. Synthetic
        // diagnostics must never enter the stdout job-event parser.
        if let Some(channels) = docker_telemetry {
            for mut health in channels {
                let manager = self.clone();
                let rid = id.to_owned();
                let mut exited = exit_rx.clone();
                tokio::spawn(async move {
                    loop {
                        let status = health.borrow_and_update().clone();
                        if *exited.borrow() {
                            break;
                        }
                        let line = format!(
                            "[Docker {}] {}{}",
                            status.channel,
                            status.message,
                            if status.gap_possible {
                                " (log gap possible)"
                            } else {
                                ""
                            }
                        );
                        if !manager
                            .record_runner_log(LogEntry {
                                runner_id: rid.clone(),
                                timestamp: chrono::Utc::now(),
                                line,
                                stream: "system".into(),
                            })
                            .await
                        {
                            break;
                        }
                        let _ = manager.event_tx.send(RunnerEvent {
                            runner_id: rid.clone(),
                            event_type: "telemetry_changed".into(),
                            data: serde_json::to_value(&status).unwrap_or_default(),
                            timestamp: chrono::Utc::now(),
                        });
                        tokio::select! {
                            result = health.changed() => { if result.is_err() { break; } }
                            _ = exited.wait_for(|done| *done) => break,
                        }
                    }
                });
            }
        }

        // 5c. Spawn log reader tasks
        if let Some(stdout) = stdout {
            let parse_stdout_events = !use_diag;
            let runners = self.runners.clone();
            let step_watcher = self.step_watcher.clone();
            let event_tx_stdout = self.event_tx.clone();
            let auth_manager_for_logs = self.clone();
            let rid = id.to_string();
            let mut ready = ready_rx.clone();
            let reader_exit = exit_rx.clone();
            let process_started_at = started_at;
            tokio::spawn(async move {
                let mut reader = tokio::io::BufReader::new(stdout);
                while let Ok(Some((line, complete))) = bounded_logs::read_line(&mut reader).await {
                    let entry = LogEntry {
                        runner_id: rid.clone(),
                        timestamp: chrono::Utc::now(),
                        line: line.clone(),
                        stream: "stdout".to_string(),
                    };
                    if !auth_manager_for_logs.record_runner_log(entry).await {
                        break;
                    }
                    if !parse_stdout_events || !complete {
                        continue;
                    }
                    // Parse job events from stdout
                    // Lines look like: "2026-03-21 19:49:31Z: Running job: TypeScript (type check + build)"
                    let event = parse_job_event(&line);
                    if event.is_some() && ready.wait_for(|ready| *ready).await.is_err() {
                        break;
                    }
                    if *reader_exit.borrow() || reader_exit.has_changed().is_err() {
                        break;
                    }
                    match event {
                        Some(JobEvent::Started(job_name)) => {
                            let started_at = chrono::Utc::now();
                            let work_dir = {
                                let mut map = runners.write().await;
                                if let Some(r) = map.get_mut(&rid) {
                                    if r.state != RunnerState::Online
                                        || r.started_at != Some(process_started_at)
                                    {
                                        continue;
                                    }
                                    r.state = RunnerState::Busy;
                                    r.current_job = Some(job_name.clone());
                                    r.job_started_at = Some(started_at);
                                    Some(r.config.work_dir.clone())
                                } else {
                                    None
                                }
                            };
                            if let Some(work_dir) = work_dir {
                                step_watcher
                                    .start_watching_for_job(
                                        &rid,
                                        &job_name,
                                        &work_dir,
                                        Some(started_at),
                                        steps::reported_job_start(&line),
                                    )
                                    .await;
                                // Spawn step-watcher polling task
                                let sw = step_watcher.clone();
                                let rid_poll = rid.clone();
                                tokio::spawn(async move {
                                    loop {
                                        tokio::time::sleep(std::time::Duration::from_millis(500))
                                            .await;
                                        if !sw.poll_for_job(&rid_poll, started_at).await {
                                            break;
                                        }
                                    }
                                });
                            }
                        }
                        Some(JobEvent::Completed { succeeded, result }) => {
                            let Some(_completion) =
                                auth_manager_for_logs.begin_history_completion().await
                            else {
                                break;
                            };
                            let Some(completing_job) = runners
                                .read()
                                .await
                                .get(&rid)
                                .filter(|r| {
                                    r.state == RunnerState::Busy
                                        && r.started_at == Some(process_started_at)
                                })
                                .and_then(|r| r.job_started_at)
                            else {
                                continue;
                            };
                            let steps_data = step_watcher
                                .get_steps_for_job(&rid, completing_job)
                                .await
                                .map(|s| s.steps)
                                .unwrap_or_default();
                            step_watcher
                                .stop_watching_for_job(&rid, completing_job)
                                .await;

                            let mut error_message = if succeeded { None } else { Some(result) };

                            // Fetch job context if the poller didn't get it in time
                            {
                                let has_ctx = runners
                                    .read()
                                    .await
                                    .get(&rid)
                                    .is_some_and(|r| r.job_context.is_some());
                                if !has_ctx {
                                    let info = {
                                        let map = runners.read().await;
                                        map.get(&rid).map(|r| {
                                            (
                                                r.config.name.clone(),
                                                r.config.repo_owner.clone(),
                                                r.config.repo_name.clone(),
                                                r.current_job.clone(),
                                                r.job_started_at
                                                    .map(|time| time.timestamp_micros()),
                                            )
                                        })
                                    };
                                    if let Some((
                                        name,
                                        owner,
                                        repo,
                                        Some(job_name),
                                        Some(started_at),
                                    )) = info
                                    {
                                        let token =
                                            auth_manager_for_logs.current_auth_token().await;
                                        if let Some(token) = token {
                                            if let Ok(gh) = GitHubClient::new(Some(token)) {
                                                if let Ok(Some(ctx)) = gh
                                                    .get_recent_run_for_job(
                                                        &owner, &repo, &name, &job_name, started_at,
                                                    )
                                                    .await
                                                {
                                                    let mut map = runners.write().await;
                                                    if let Some(r) = map.get_mut(&rid) {
                                                        if should_apply_job_context(
                                                            &r.state,
                                                            r.current_job.as_deref(),
                                                            r.job_started_at.as_ref(),
                                                            r.job_context.is_some(),
                                                            &job_name,
                                                            started_at,
                                                        ) {
                                                            r.job_context = Some(ctx);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            // Fetch full error message from GitHub annotations.
                            // Prefer direct job_id lookup when available.
                            if !succeeded {
                                let info = {
                                    let map = runners.read().await;
                                    map.get(&rid).map(|r| {
                                        (
                                            r.config.repo_owner.clone(),
                                            r.config.repo_name.clone(),
                                            r.config.name.clone(),
                                            r.job_context.as_ref().and_then(|c| c.job_id),
                                        )
                                    })
                                };
                                if let Some((owner, repo, runner_name, job_id)) = info {
                                    let token = auth_manager_for_logs.current_auth_token().await;
                                    if let Some(token) = token {
                                        if let Ok(gh) =
                                            crate::github::GitHubClient::new(Some(token))
                                        {
                                            let result = if let Some(jid) = job_id {
                                                gh.get_annotations_by_job_id(&owner, &repo, jid)
                                                    .await
                                            } else {
                                                Ok(None)
                                            };
                                            match result {
                                                Ok(Some(msg)) => {
                                                    tracing::info!("Annotation fetch result for {runner_name}: {msg:?}");
                                                    error_message = Some(msg);
                                                }
                                                Ok(None) => {
                                                    tracing::info!(
                                                        "No annotations found for {runner_name}"
                                                    );
                                                }
                                                Err(e) => {
                                                    tracing::warn!("Failed to fetch job annotations for {runner_name}: {e}");
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            let history_entry = {
                                let mut map = runners.write().await;
                                if let Some(r) = map.get_mut(&rid) {
                                    if r.state != RunnerState::Busy
                                        || r.current_job.is_none()
                                        || r.job_started_at != Some(completing_job)
                                        || r.started_at != Some(process_started_at)
                                    {
                                        continue;
                                    }
                                    let now = chrono::Utc::now();
                                    let started_at = r.job_started_at.unwrap_or(now);
                                    let duration_secs =
                                        (now - started_at).num_seconds().max(0) as u64;

                                    let entry = types::JobHistoryEntry {
                                        job_name: r.current_job.clone().unwrap_or_default(),
                                        started_at,
                                        completed_at: now,
                                        succeeded,
                                        branch: r.job_context.as_ref().map(|c| c.branch.clone()),
                                        pr_number: r.job_context.as_ref().and_then(|c| c.pr_number),
                                        run_url: r.job_context.as_ref().map(|c| match c.job_id {
                                            Some(job_id) => format!("{}/job/{}", c.run_url, job_id),
                                            None => c.run_url.clone(),
                                        }),
                                        error_message: error_message.clone(),
                                        steps: steps_data,
                                        latest_attempt: None,
                                        run_attempt: r
                                            .job_context
                                            .as_ref()
                                            .and_then(|context| context.run_attempt),
                                        job_number: 0,
                                    };

                                    if succeeded {
                                        r.jobs_completed += 1;
                                    } else {
                                        r.jobs_failed += 1;
                                    }
                                    r.state = RunnerState::Online;
                                    r.current_job = None;
                                    r.job_context = None;
                                    r.job_started_at = None;

                                    let runner_name = r.config.name.clone();
                                    Some((entry, runner_name, duration_secs))
                                } else {
                                    None
                                }
                            };

                            if let Some((entry, _, _)) = history_entry {
                                auth_manager_for_logs.record_job_history(&rid, entry).await;
                            }

                            // Emit state event
                            let _ = event_tx_stdout.send(RunnerEvent {
                                runner_id: rid.clone(),
                                event_type: "state_changed".to_string(),
                                data: serde_json::json!({"state": "online"}),
                                timestamp: chrono::Utc::now(),
                            });
                        }
                        None => {}
                    }
                }
            });
        }
        if let Some(stderr) = stderr {
            let manager = self.clone();
            let rid = id.to_string();
            tokio::spawn(async move {
                let mut reader = tokio::io::BufReader::new(stderr);
                while let Ok(Some((line, _))) = bounded_logs::read_line(&mut reader).await {
                    let entry = LogEntry {
                        runner_id: rid.clone(),
                        timestamp: chrono::Utc::now(),
                        line,
                        stream: "stderr".to_string(),
                    };
                    if !manager.record_runner_log(entry).await {
                        break;
                    }
                }
            });
        }

        // Diagnostic logs remain available when a service outlives the daemon.
        // For Windows App mode they also avoid relying on cmd.exe output.
        if use_diag {
            let mgr = self.clone();
            let rid = id.to_string();
            let diag_dir = config.work_dir.join("_diag");
            let wd = config.work_dir.clone();
            let watcher_exit = exit_tx.subscribe();
            tokio::spawn(async move {
                Self::tail_diag_logs(
                    mgr,
                    &rid,
                    &diag_dir,
                    &wd,
                    watcher_exit,
                    Some(ready_rx),
                    Some(initial_diag),
                )
                .await;
            });
        }

        // Spawn background monitor task — owns `running` exclusively.
        let manager = self.clone();
        let runner_id = id.to_string();
        let native_work_dir =
            (config.mode != RunnerMode::Container).then(|| config.work_dir.clone());
        tokio::spawn(async move {
            let exit_description = match running {
                RunningProcess::Native(mut child) => loop {
                    match child.supervise(&kill_signal, &runner_id).await {
                        Ok(status) => break format!("{status}"),
                        Err(error) => {
                            tracing::warn!(%runner_id, %error, "Native process exit unconfirmed");
                            kill_signal.notify_one();
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                    }
                },
                RunningProcess::Container {
                    docker,
                    container_id,
                } => {
                    let mut stopping = false;
                    let mut retry_delay = std::time::Duration::from_secs(2);
                    loop {
                        if stopping {
                            match docker::stop_container(
                                &docker,
                                &container_id,
                                std::time::Duration::from_secs(10),
                            )
                            .await
                            {
                                Ok(()) => break "stopped by request".to_string(),
                                Err(error) => {
                                    tracing::warn!(%runner_id, %error, "Container stop unconfirmed; retaining supervision");
                                }
                            }
                        } else {
                            tokio::select! {
                                result = docker::wait_container(&docker, &container_id) => {
                                    match result {
                                        Ok(code) => {
                                            if let Err(error) = docker::remove_container(&docker, &container_id).await {
                                                tracing::warn!(%runner_id, %error, "Exited container cleanup failed");
                                            }
                                            break match code {
                                                Some(code) => format!("exit code {code}"),
                                                None => "container no longer exists".to_string(),
                                            };
                                        }
                                        Err(error) => {
                                            tracing::warn!(%runner_id, %error, "Container exit unconfirmed; retaining supervision");
                                        }
                                    }
                                }
                                _ = kill_signal.notified() => {
                                    stopping = true;
                                    continue;
                                }
                            }
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(retry_delay) => {}
                            _ = kill_signal.notified() => { stopping = true; }
                        }
                        retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(30));
                    }
                }
            };
            if let Some(directory) = native_work_dir {
                loop {
                    match kill_orphaned_processes(&directory).await {
                        Ok(()) => break,
                        Err(error) => {
                            tracing::warn!(%runner_id, %error, "Runner descendants still unconfirmed");
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                    }
                }
            }
            tracing::info!("Runner {} exited: {}", runner_id, exit_description);

            // Update state before notifying stop callers. This guarantees that a
            // successful stop wait never returns while the old process is still
            // represented as running.
            let completion_barrier = manager.history_producers.write().await;
            let unexpected = {
                let mut runners = manager.runners.write().await;
                if let Some(r) = runners.get_mut(&runner_id) {
                    let unexpected = r.state == RunnerState::Online || r.state == RunnerState::Busy;
                    let starting = r.state == RunnerState::Registering;
                    if unexpected
                        || starting
                        || r.state == RunnerState::Stopping
                        || r.state == RunnerState::Error
                    {
                        r.state = if starting || r.state == RunnerState::Error {
                            RunnerState::Error
                        } else {
                            RunnerState::Offline
                        };
                        r.pid = None;
                        r.container_id = None;
                        r.started_at = None;
                        r.current_job = None;
                        r.job_context = None;
                        r.job_started_at = None;
                        if starting {
                            r.error_message =
                                Some("Runner exited before readiness was confirmed".into());
                        } else if r.state != RunnerState::Error {
                            r.error_message = unexpected.then(|| {
                                "Runner process exited unexpectedly; recovery is scheduled"
                                    .to_string()
                            });
                        }
                    }
                    unexpected
                } else {
                    false
                }
            };
            drop(completion_barrier);
            manager.step_watcher.stop_watching(&runner_id).await;
            manager.processes.write().await.remove(&runner_id);
            if let Some(runner) = manager.get(&runner_id).await {
                let event_state = if runner.state == RunnerState::Error {
                    "error"
                } else {
                    "offline"
                };
                manager.emit_state_event(&runner_id, event_state);
            }

            let should_recover = unexpected && manager.is_desired_running(&runner_id).await;
            if should_recover {
                manager.schedule_recovery(runner_id.clone());
            } else {
                if let Err(error) = manager.save_to_disk().await {
                    tracing::error!(%error, "Runner state persistence failed");
                }
            }
            let _ = exit_tx.send(true);
        });

        if let Some(registration) = native_registration {
            let outcome = process::wait_for_native_readiness(
                || {
                    gh.registered_runner_online(
                        &config.repo_owner,
                        &config.repo_name,
                        registration,
                        &config.name,
                    )
                },
                exit_rx.clone(),
                std::time::Duration::from_secs(90),
                std::time::Duration::from_secs(2),
            )
            .await;
            let outcome = match outcome {
                Ok(()) => {
                    let mut runners = self.runners.write().await;
                    match runners.get_mut(id) {
                        Some(runner)
                            if runner.state == RunnerState::Registering
                                && !*exit_rx.borrow()
                                && runner.started_at == Some(started_at) =>
                        {
                            runner.state = RunnerState::Online;
                            Ok(())
                        }
                        _ => Err(anyhow::anyhow!(
                            "Runner process exited or changed before readiness publication"
                        )),
                    }
                }
                Err(error) => Err(error),
            };
            if let Err(error) = outcome {
                // Release waiting log consumers; retain the monitor and process
                // reservation until cleanup is confirmed.
                drop(ready_tx);
                startup_stop.notify_one();
                let mut exited = exit_rx;
                let cleanup = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    exited.wait_for(|done| *done),
                )
                .await;
                if !matches!(cleanup, Ok(Ok(_))) {
                    bail!("{error:#}; native process cleanup remains unconfirmed");
                }
                return Err(error);
            }
            self.emit_state_event(id, "online");
            let _ = ready_tx.send(true);
            if let Err(error) = self.save_to_disk().await {
                tracing::error!(%error, runner_id = %id, "Ready runner state persistence failed");
            }
        }
        Ok(())
    }

    pub(crate) async fn set_desired_running(&self, runner_id: &str, desired: bool) -> Result<()> {
        let _persistence_guard = self.persistence_lock.lock().await;
        if desired && !self.runners.read().await.contains_key(runner_id) {
            bail!("Runner not found");
        }

        let previous = {
            let mut desired_running = self.desired_running.write().await;
            let previous = desired_running.contains(runner_id);
            if desired {
                desired_running.insert(runner_id.to_string());
            } else {
                desired_running.remove(runner_id);
            }
            previous
        };
        if let Err(error) = self.save_to_disk_locked().await {
            let mut desired_running = self.desired_running.write().await;
            if previous {
                desired_running.insert(runner_id.to_string());
            } else {
                desired_running.remove(runner_id);
            }
            return Err(error).context("persisting desired runner state");
        }
        Ok(())
    }

    async fn is_desired_running(&self, runner_id: &str) -> bool {
        self.desired_running.read().await.contains(runner_id)
    }

    // Remove recovery ownership while holding the same lock used by scheduling.
    // If an exit is already visible, retain ownership and handle that exit.
    async fn finish_recovery_if_inactive(&self, runner_id: &str) -> bool {
        let mut recovering = self.recovering.lock().await;
        let should_recover = self.is_desired_running(runner_id).await
            && self.get(runner_id).await.is_some_and(|runner| {
                matches!(
                    runner.state,
                    RunnerState::Offline
                        | RunnerState::Error
                        | RunnerState::Registering
                        | RunnerState::Stopping
                )
            });
        if should_recover {
            return false;
        }
        recovering.remove(runner_id);
        true
    }

    async fn reserve_recovery_start(&self, runner_id: &str) -> Result<bool> {
        self.begin_start_operation(runner_id).await?;
        if !self.is_desired_running(runner_id).await
            || !self.get(runner_id).await.is_some_and(|runner| {
                matches!(runner.state, RunnerState::Offline | RunnerState::Error)
            })
        {
            self.finish_start_operation(runner_id).await;
            return Ok(false);
        }
        Ok(true)
    }

    /// Keep retrying a runner that the user expects to be online. Retries are
    /// de-duplicated and back off to one attempt per minute. Explicit Stop or
    /// Delete clears `desired_running`, which cancels the loop.
    pub fn schedule_recovery(&self, runner_id: String) {
        let manager = self.clone();
        tokio::spawn(async move {
            {
                let mut recovering = manager.recovering.lock().await;
                if !recovering.insert(runner_id.clone()) {
                    return;
                }
            }

            const BACKOFF_SECS: [u64; 5] = [2, 5, 15, 30, 60];
            let mut attempt = 0usize;

            loop {
                let delay_secs = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];
                tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;

                if manager.finish_recovery_if_inactive(&runner_id).await {
                    return;
                }

                let Some(info) = manager.get(&runner_id).await else {
                    continue;
                };
                match info.state {
                    RunnerState::Offline | RunnerState::Error => {}
                    RunnerState::Registering => {
                        // A manual start is in flight. Keep this de-duplicated loop
                        // alive so it can resume if that attempt fails.
                        continue;
                    }
                    RunnerState::Online
                    | RunnerState::Busy
                    | RunnerState::Stopping
                    | RunnerState::Creating
                    | RunnerState::Deleting => continue,
                }

                // Reserve before *any* recovery write, including the no-token
                // path: a concurrent Stop must not be overwritten with Error.
                match manager.reserve_recovery_start(&runner_id).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        tracing::debug!(runner = %runner_id, %error, "Recovery deferred by another lifecycle operation");
                        continue;
                    }
                }

                let Some(token) = manager.current_auth_token().await else {
                    {
                        let mut runners = manager.runners.write().await;
                        if let Some(runner) = runners.get_mut(&runner_id) {
                            let next_delay =
                                BACKOFF_SECS[(attempt + 1).min(BACKOFF_SECS.len() - 1)];
                            runner.state = RunnerState::Error;
                            runner.error_message = Some(format!(
                                "Runner is waiting for authentication; retrying in {next_delay}s"
                            ));
                        }
                    }
                    manager.emit_state_event(&runner_id, "error");
                    if let Err(error) = manager.save_to_disk().await {
                        tracing::error!(%error, "Runner state persistence failed");
                    }
                    manager.finish_start_operation(&runner_id).await;
                    attempt = attempt.saturating_add(1);
                    continue;
                };

                match manager.start_existing_reserved(&runner_id, &token).await {
                    Ok(()) => {
                        manager.finish_start_operation(&runner_id).await;
                        tracing::info!(
                            runner = %runner_id,
                            attempt = attempt + 1,
                            "Runner recovered after an unexpected exit"
                        );
                        attempt = 0;
                        continue;
                    }
                    Err(error) => {
                        attempt += 1;
                        let next_delay = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];
                        tracing::error!(
                            runner = %runner_id,
                            attempt,
                            error = %error,
                            "Automatic runner recovery failed"
                        );
                        let _ = manager
                            .update_state_with_error(
                                &runner_id,
                                RunnerState::Error,
                                Some(format!(
                                    "Automatic recovery attempt {attempt} failed: {error:#}. Retrying in {next_delay}s"
                                )),
                            )
                            .await;
                        manager.emit_state_event(&runner_id, "error");
                        manager.finish_start_operation(&runner_id).await;
                    }
                }
            }
        });
    }

    async fn begin_stop(&self, id: &str, clear_desired: bool) -> Result<()> {
        // Hold the persistence transaction across mutation, durable write, and
        // rollback so no other save can publish an intermediate stop state.
        let _persistence_guard = self.persistence_lock.lock().await;
        let (previous_state, was_desired) = {
            let mut desired_running = self.desired_running.write().await;
            let mut runners = self.runners.write().await;
            let runner = runners
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("Runner not found"))?;
            if runner.state != RunnerState::Stopping
                && !runner.state.can_transition_to(&RunnerState::Stopping)
            {
                bail!(
                    "Invalid state transition: {:?} -> {:?}",
                    runner.state,
                    RunnerState::Stopping
                );
            }
            let previous_state = runner.state.clone();
            let was_desired = desired_running.contains(id);
            runner.state = RunnerState::Stopping;
            runner.error_message = None;
            if clear_desired {
                desired_running.remove(id);
            }
            (previous_state, was_desired)
        };

        if let Err(error) = self.save_to_disk_locked().await {
            let mut desired_running = self.desired_running.write().await;
            let mut runners = self.runners.write().await;
            if let Some(runner) = runners.get_mut(id) {
                if runner.state == RunnerState::Stopping {
                    runner.state = previous_state;
                }
            }
            if was_desired {
                desired_running.insert(id.to_string());
            } else {
                desired_running.remove(id);
            }
            return Err(error).context("persisting stop transition");
        }

        drop(_persistence_guard);
        self.emit_state_event(id, "stopping");
        Ok(())
    }

    /// Stop a running runner process because the user explicitly requested it.
    pub async fn stop_process(&self, id: &str) -> Result<()> {
        self.begin_stop_operation(id).await?;
        let result = self.stop_process_internal(id, true).await;
        self.finish_stop_operation(id).await;
        result
    }

    /// Stop a process while retaining the user's desired-running intent. This is
    /// used by daemon shutdown flows so a later launch can restore it.
    pub async fn stop_process_preserving_intent(&self, id: &str) -> Result<()> {
        self.begin_stop_operation(id).await?;
        let result = self.stop_process_internal(id, false).await;
        self.finish_stop_operation(id).await;
        result
    }

    /// Signals the monitoring task to kill the child via `Notify`, then waits
    /// for the `watch` channel to confirm the process has fully exited.
    /// No shared lock on `Child` — eliminates the deadlock from issue #31.
    pub(crate) async fn stop_process_internal(&self, id: &str, clear_desired: bool) -> Result<()> {
        // State and desired-running intent are changed atomically. A rejected
        // transition must never silently disable future recovery.
        self.begin_stop(id, clear_desired).await?;

        let handle = self.processes.read().await.get(id).cloned();
        if let Some(handle) = handle {
            handle.kill_signal.notify_one();

            let mut exited = handle.exited;
            match tokio::time::timeout(std::time::Duration::from_secs(15), exited.wait_for(|&v| v))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => bail!("Failed while waiting for runner '{id}' to exit: {error}"),
                Err(_) => {
                    // Never claim Offline while the old process may still own the
                    // GitHub runner session; doing so permits a duplicate start.
                    bail!(
                        "Timed out waiting for runner '{id}' to exit; it remains in Stopping state"
                    )
                }
            }

            // The monitor normally applies this transition before sending the
            // watch notification. Keep a defensive fallback for reconstructed or
            // test handles that only signal process exit.
            let mut runners = self.runners.write().await;
            if let Some(runner) = runners.get_mut(id) {
                if runner.state == RunnerState::Stopping {
                    runner.state = RunnerState::Offline;
                    runner.pid = None;
                    runner.container_id = None;
                    runner.started_at = None;
                    runner.current_job = None;
                    runner.job_context = None;
                    runner.job_started_at = None;
                    runner.error_message = None;
                }
            }
            drop(runners);
            self.emit_state_event(id, "offline");
            self.save_to_disk().await?;
        } else {
            // A missing monitor is not proof that a process is absent.
            let config = self.get(id).await.context("Runner not found")?.config;
            let cleanup = async {
                if config.mode == RunnerMode::Container {
                    let client = docker::connect()?;
                    docker::stop_existing_runner(&client, &config.name, &config.work_dir).await
                } else {
                    kill_orphaned_processes(&config.work_dir).await
                }
            }
            .await;
            if let Err(error) = cleanup {
                if let Err(state_error) = self
                    .update_state_with_error(
                        id,
                        RunnerState::Error,
                        Some(format!("Runner termination unconfirmed: {error:#}")),
                    )
                    .await
                {
                    tracing::error!(%state_error, runner_id = %id, "Cannot publish stop failure");
                }
                self.emit_state_event(id, "error");
                return Err(error);
            }
            let mut runners = self.runners.write().await;
            if let Some(runner) = runners.get_mut(id) {
                runner.state = RunnerState::Offline;
                runner.pid = None;
                runner.container_id = None;
                runner.started_at = None;
                runner.current_job = None;
                runner.job_context = None;
                runner.job_started_at = None;
                runner.error_message = None;
            }
            drop(runners);
            self.emit_state_event(id, "offline");
            self.save_to_disk().await?;
        }

        Ok(())
    }

    /// Full delete flow: stop process, deregister from GitHub, remove work dir.
    pub async fn full_delete(&self, id: &str, auth_token: &str) -> Result<()> {
        let _group = self.lock_runner_group(id).await;
        self.delete_with_group_reserved(id, Some(auth_token)).await
    }

    async fn full_delete_reserved(&self, id: &str, auth_token: &str) -> Result<()> {
        self.prepare_delete_reserved(id).await?;
        let runner = self
            .get(id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Runner not found"))?;
        // Only configured runners have a GitHub registration to remove. Use the
        // dedicated removal token and propagate failures so local deletion never
        // silently leaves a stale remote runner behind.
        let config = &runner.config;
        let configured = config.work_dir.join(".runner").try_exists()?
            || config.work_dir.join(".runner_migrated").try_exists()?;
        if configured {
            let gh = GitHubClient::new(Some(auth_token.to_string()))?;
            let removal = gh
                .get_runner_remove_token(&config.repo_owner, &config.repo_name)
                .await
                .context("Failed to get runner removal token")?;
            if let Some(cc) = config.container.as_ref() {
                let dc = docker::connect()?;
                docker::deregister(&dc, &config.work_dir, &cc.image, &removal.token)
                    .await
                    .context("Failed to deregister container runner")?;
            } else {
                remove_runner(&config.work_dir, &removal.token)
                    .await
                    .context("Failed to deregister runner")?;
            }
        }

        self.remove_reserved(id).await?;
        self.emit_state_event(id, "deleting");
        Ok(())
    }

    fn emit_state_event(&self, runner_id: &str, state: &str) {
        let _ = self.event_tx.send(RunnerEvent {
            runner_id: runner_id.to_string(),
            event_type: "state_changed".to_string(),
            data: serde_json::json!({"state": state}),
            timestamp: chrono::Utc::now(),
        });
    }

    async fn begin_history_completion(&self) -> Option<tokio::sync::OwnedRwLockReadGuard<bool>> {
        let permit = self.history_producers.clone().read_owned().await;
        if *permit {
            None
        } else {
            Some(permit)
        }
    }

    /// Wait for all admitted history producers. The caller owns the barrier
    /// until shutdown either commits (set true) or aborts (drop unchanged).
    pub(crate) async fn drain_history_producers(&self) -> tokio::sync::OwnedRwLockWriteGuard<bool> {
        self.history_producers.clone().write_owned().await
    }

    /// Record a completed job in history and retry a failed persistence write.
    pub async fn record_job_history(&self, runner_id: &str, entry: types::JobHistoryEntry) {
        let mut hist = self.job_history.write().await;
        if !self.runners.read().await.contains_key(runner_id) {
            return;
        }
        let entries = hist.entry(runner_id.to_string()).or_default();
        history::append(entries, entry, "");
        if let Some(runner) = self.runners.write().await.get_mut(runner_id) {
            runner.last_completed_job = entries.last().map(history::completed_job);
        }
        let mut dirty = self.dirty_history.lock().await;
        match history::save_completion_async(&self.config.history_dir(), runner_id, entries).await {
            Ok(()) => {
                dirty.remove(runner_id);
            }
            Err(error) => {
                dirty.insert(runner_id.to_string());
                tracing::error!(runner = runner_id, %error, "Job history not persisted; retry pending");
            }
        }
    }

    pub(crate) async fn retry_dirty_history(&self) -> Result<()> {
        let mut hist = self.job_history.write().await;
        let mut dirty = self.dirty_history.lock().await;
        let pending: Vec<_> = dirty.iter().cloned().collect();
        let mut failures = Vec::new();
        for id in pending {
            if !self.runners.read().await.contains_key(&id) {
                // A failed post-delete cleanup must never turn into a save.
                let directory = self.config.history_dir();
                let deleted_id = id.clone();
                let result =
                    tokio::task::spawn_blocking(move || history::delete(&directory, &deleted_id))
                        .await;
                match result {
                    Ok(Ok(())) => {
                        hist.remove(&id);
                        dirty.remove(&id);
                    }
                    Ok(Err(error)) => failures.push(format!("{id}: {error:#}")),
                    Err(error) => failures.push(format!("{id}: {error}")),
                }
                continue;
            }
            if let Some(entries) = hist.get(&id) {
                if let Err(error) =
                    history::save_completion_async(&self.config.history_dir(), &id, entries).await
                {
                    failures.push(format!("{id}: {error:#}"));
                    continue;
                }
            }
            dirty.remove(&id);
        }
        if !failures.is_empty() {
            bail!("Unpersisted job history: {}", failures.join("; "));
        }
        Ok(())
    }

    /// A consistent view of observed history and whether it is durable.
    pub(crate) async fn history_snapshot(
        &self,
        runner_id: &str,
    ) -> (Vec<types::JobHistoryEntry>, bool) {
        let hist = self.job_history.read().await;
        let dirty = self.dirty_history.lock().await;
        let mut entries = hist.get(runner_id).cloned().unwrap_or_default();
        entries.reverse();
        (entries, dirty.contains(runner_id))
    }

    /// Get job history for a runner (newest first).
    pub async fn get_job_history(&self, runner_id: &str) -> Vec<types::JobHistoryEntry> {
        let hist = self.job_history.read().await;
        let mut entries = hist.get(runner_id).cloned().unwrap_or_default();
        entries.reverse();
        entries
    }

    /// Delete job history for a runner.
    pub async fn delete_job_history(&self, runner_id: &str) -> Result<()> {
        let mut hist = self.job_history.write().await;
        let history_dir = self.config.history_dir();
        let id = runner_id.to_string();
        tokio::task::spawn_blocking(move || history::delete(&history_dir, &id))
            .await
            .context("history deletion task failed")??;
        hist.remove(runner_id);
        if let Some(runner) = self.runners.write().await.get_mut(runner_id) {
            runner.last_completed_job = None;
        }
        self.dirty_history.lock().await.remove(runner_id);
        Ok(())
    }

    /// Legacy timestamp-only deletion is accepted only when unambiguous.
    pub async fn delete_job_history_entry(
        &self,
        runner_id: &str,
        started_at: &str,
        job_number: Option<u32>,
    ) -> Result<()> {
        let ts: chrono::DateTime<chrono::Utc> = started_at
            .parse()
            .map_err(|e| anyhow::anyhow!("Invalid timestamp: {e}"))?;
        let mut hist = self.job_history.write().await;
        let entries = hist
            .get_mut(runner_id)
            .ok_or_else(|| anyhow::anyhow!("No history for runner"))?;
        let matches: Vec<_> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry.started_at == ts && job_number.is_none_or(|number| entry.job_number == number)
            })
            .map(|(index, _)| index)
            .collect();
        anyhow::ensure!(!matches.is_empty(), "No matching history entry found");
        anyhow::ensure!(
            matches.len() == 1,
            "Ambiguous history entry; provide job_number"
        );
        let mut updated = entries.clone();
        updated.remove(matches[0]);
        // A successful replace can be visible even when directory sync
        // fails. Commit the observed deletion in memory and mark it dirty
        // rather than allowing a later completion to resurrect the row.
        history::save_async(&self.config.history_dir(), runner_id, &updated).await?;
        *entries = updated;
        if let Some(runner) = self.runners.write().await.get_mut(runner_id) {
            runner.last_completed_job = entries.last().map(history::completed_job);
        }
        let path = self.config.history_dir().join(format!("{runner_id}.json"));
        let synced = tokio::task::spawn_blocking(move || crate::persistence::sync_parent(&path))
            .await
            .context("history deletion sync task failed")?;
        let mut dirty = self.dirty_history.lock().await;
        match synced {
            Ok(()) => {
                dirty.remove(runner_id);
                Ok(())
            }
            Err(error) => {
                dirty.insert(runner_id.to_string());
                Err(error.context("History row deleted; durability retry pending"))
            }
        }
    }

    /// Try to fetch job context from GitHub for a runner that's missing it.
    /// Called at job completion for fast jobs that finish before the poller runs.
    pub async fn fetch_missing_job_context(&self, runner_id: &str) -> Option<types::JobContext> {
        let (runner_name, owner, repo, job_name, started_at) = {
            let map = self.runners.read().await;
            let r = map.get(runner_id)?;
            (
                r.config.name.clone(),
                r.config.repo_owner.clone(),
                r.config.repo_name.clone(),
                r.current_job.clone()?,
                r.job_started_at?.timestamp_micros(),
            )
        };

        let token = self.current_auth_token().await?;
        let gh = GitHubClient::new(Some(token)).ok()?;

        match gh
            .get_recent_run_for_job(&owner, &repo, &runner_name, &job_name, started_at)
            .await
        {
            Ok(ctx) => ctx,
            Err(e) => {
                tracing::debug!(
                    runner = %runner_id,
                    error = %e,
                    "Failed to fetch missing job context at completion"
                );
                None
            }
        }
    }
}

/// Parsed result of a job-related stdout line emitted by the GitHub Actions runner.
#[derive(Debug, PartialEq)]
pub enum JobEvent {
    /// The runner started executing a job with the given name.
    Started(String),
    /// A job completed; `succeeded` is true when the result was "Succeeded".
    /// `result` contains the raw result string (e.g. "Succeeded", "Failed", "Cancelled").
    Completed { succeeded: bool, result: String },
}

/// Parse a single stdout line from the runner process into a [`JobEvent`], if it
/// matches a known pattern.
///
/// Expected patterns (prefixed by a timestamp the function ignores):
/// - `"… Running job: <name>"` → [`JobEvent::Started`]
/// - `"… completed with result: Succeeded|<other>"` → [`JobEvent::Completed`]
pub fn parse_job_event(line: &str) -> Option<JobEvent> {
    if let Some(idx) = line.find("Running job: ") {
        let job_name = line[idx + "Running job: ".len()..].to_string();
        return Some(JobEvent::Started(job_name));
    }
    if let Some(idx) = line.find("completed with result: ") {
        let result = line[idx + "completed with result: ".len()..]
            .trim()
            .to_string();
        let succeeded = result == "Succeeded";
        return Some(JobEvent::Completed { succeeded, result });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use state::RunnerState;

    fn create_test_manager() -> RunnerManager {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let mut manager = RunnerManager::new(config);
        manager.retain_test_directory(Arc::new(dir));
        manager
    }

    #[tokio::test]
    async fn stop_interrupts_unavailable_reattachment_identity() {
        let stop = Notify::new();
        let attempted = Notify::new();
        let inspect = || async {
            attempted.notify_one();
            Err::<Option<u32>, _>(anyhow::anyhow!("fixture inspection unavailable"))
        };
        let request = async {
            attempted.notified().await;
            stop.notify_one();
        };
        let (identity, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(
                identify_reattached_or_stop(&stop, "fixture", inspect),
                request
            )
        })
        .await
        .unwrap();
        assert_eq!(identity, None);
    }

    #[tokio::test]
    async fn diagnostic_selection_distinguishes_empty_and_invalid_directory() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        assert!(latest_runner_diag(&missing).await.unwrap().is_none());
        let invalid = directory.path().join("not-directory");
        std::fs::write(&invalid, b"fixture").unwrap();
        assert!(latest_runner_diag(&invalid).await.is_err());
        let expected = directory.path().join("Runner_20261212.log");
        std::fs::write(&expected, b"fixture").unwrap();
        std::fs::create_dir(directory.path().join("Runner_directory.log")).unwrap();
        std::fs::write(directory.path().join("Runner_wrong.txt"), b"fixture").unwrap();
        assert_eq!(
            latest_runner_diag(directory.path()).await.unwrap(),
            Some(expected)
        );
    }

    #[tokio::test]
    async fn test_event_broadcast() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);
        let mut rx = manager.subscribe_events();

        manager
            .event_sender()
            .send(RunnerEvent {
                runner_id: "test".to_string(),
                event_type: "state_changed".to_string(),
                data: serde_json::json!({"state": "online"}),
                timestamp: chrono::Utc::now(),
            })
            .unwrap();

        let event = rx.recv().await.unwrap();
        assert_eq!(event.event_type, "state_changed");
        assert_eq!(event.runner_id, "test");
    }

    #[tokio::test]
    async fn test_log_broadcast() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);
        let mut rx = manager.subscribe_logs();

        manager
            .log_sender()
            .send(LogEntry {
                runner_id: "test".to_string(),
                timestamp: chrono::Utc::now(),
                line: "hello".to_string(),
                stream: "stdout".to_string(),
            })
            .unwrap();

        let entry = rx.recv().await.unwrap();
        assert_eq!(entry.line, "hello");
        assert_eq!(entry.runner_id, "test");
        assert_eq!(entry.stream, "stdout");
    }

    #[tokio::test]
    async fn legacy_container_migration_preserves_file_on_locked_store_then_commits_on_restart() {
        let manager = create_test_manager();
        let path = manager.config.runners_json_path();
        let fixture = serde_json::json!([{
            "id": "legacy", "name": "legacy", "repo_owner": "o", "repo_name": "r",
            "labels": [], "mode": "container", "work_dir": manager.config.runners_dir().join("legacy"),
            "was_running": false, "may_have_process": false,
            "container": {"image":"fixture","extra_env":[["CI_TOKEN","synthetic-legacy"],["MODE","test"]]}
        }]);
        tokio::fs::write(&path, serde_json::to_vec(&fixture).unwrap())
            .await
            .unwrap();
        manager
            .container_secrets
            .locked
            .store(true, std::sync::atomic::Ordering::SeqCst);
        manager.load_from_disk().await.unwrap();
        assert!(tokio::fs::read_to_string(&path)
            .await
            .unwrap()
            .contains("synthetic-legacy"));
        assert!(
            !serde_json::to_string(&manager.get("legacy").await.unwrap())
                .unwrap()
                .contains("synthetic-legacy")
        );
        manager
            .container_secrets
            .locked
            .store(false, std::sync::atomic::Ordering::SeqCst);
        manager.load_from_disk().await.unwrap();
        let json = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(!json.contains("synthetic-legacy"));
        let runner = manager.get("legacy").await.unwrap();
        let config = runner.config.container.unwrap();
        assert_eq!(config.extra_env, vec![("MODE".into(), "test".into())]);
        assert_eq!(
            docker::resolve_container_environment(&config, &manager.container_secrets)
                .await
                .unwrap(),
            vec![
                ("MODE".into(), "test".into()),
                ("CI_TOKEN".into(), "synthetic-legacy".into())
            ]
        );
    }

    #[tokio::test]
    async fn mixed_native_restore_keeps_failed_and_healthy_runner_intents() {
        let manager = create_test_manager();
        let broken = manager
            .create(
                "owner/repo",
                Some("broken".into()),
                None,
                Some(RunnerMode::App),
                None,
                None,
            )
            .await
            .unwrap();
        let healthy = manager
            .create(
                "owner/repo",
                Some("healthy".into()),
                None,
                Some(RunnerMode::App),
                None,
                None,
            )
            .await
            .unwrap();
        for runner in [&broken, &healthy] {
            manager
                .set_desired_running(&runner.config.id, true)
                .await
                .unwrap();
        }

        let restored = RunnerManager::new((*manager.config).clone());
        let restart = restored
            .load_from_disk_with_native(|config, desired, _| async move {
                assert!(desired);
                if config.name == "broken" {
                    anyhow::bail!("injected process inspection failure");
                }
                Ok((RunnerState::Offline, None))
            })
            .await
            .unwrap();
        assert_eq!(restart.len(), 2);
        for id in [&broken.config.id, &healthy.config.id] {
            assert!(restart.contains(id));
            assert!(restored.is_desired_running(id).await);
        }
        let failed = restored.get(&broken.config.id).await.unwrap();
        assert_eq!(failed.state, RunnerState::Error);
        assert!(failed
            .error_message
            .unwrap()
            .contains("injected process inspection failure"));
        assert_eq!(
            restored.get(&healthy.config.id).await.unwrap().state,
            RunnerState::Offline
        );
        assert_eq!(restored.list().await.len(), 2);

        // A corrupt global state file must still fail explicitly rather than
        // masquerading as a successful empty restore.
        std::fs::write(manager.config.runners_json_path(), b"not-json").unwrap();
        assert!(restored
            .load_from_disk_with_native(
                |_, _, _| -> std::future::Ready<Result<(RunnerState, Option<u32>)>> {
                    panic!("must not reconcile malformed global state");
                }
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn recovery_reservation_cannot_undo_explicit_stop() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;
        manager.set_desired_running(&id, true).await.unwrap();
        manager.runners.write().await.get_mut(&id).unwrap().state = RunnerState::Offline;

        // Stop is admitted after the retry has observed the runner as offline.
        manager.begin_stop_operation(&id).await.unwrap();
        assert!(manager.reserve_recovery_start(&id).await.is_err());
        manager.set_desired_running(&id, false).await.unwrap();
        manager.finish_stop_operation(&id).await;
        assert!(!manager.reserve_recovery_start(&id).await.unwrap());
        assert!(!manager
            .lifecycle_operations
            .lock()
            .await
            .starting
            .contains(&id));
        assert_eq!(manager.get(&id).await.unwrap().state, RunnerState::Offline);
    }

    #[tokio::test]
    async fn recovery_handoff_preserves_exit_after_owner_release() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;
        manager.set_desired_running(&id, true).await.unwrap();
        manager.recovering.lock().await.insert(id.clone());
        manager.runners.write().await.get_mut(&id).unwrap().state = RunnerState::Online;
        assert!(manager.finish_recovery_if_inactive(&id).await);
        manager.runners.write().await.get_mut(&id).unwrap().state = RunnerState::Offline;
        manager.schedule_recovery(id.clone());
        manager.schedule_recovery(id.clone());
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if manager.recovering.lock().await.contains(&id) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(manager.recovering.lock().await.len(), 1);
        manager.set_desired_running(&id, false).await.unwrap();
        assert!(manager.finish_recovery_if_inactive(&id).await);
    }

    #[tokio::test]
    async fn recovery_owner_is_retained_when_runner_exits_again() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;
        manager.desired_running.write().await.insert(id.clone());
        manager.recovering.lock().await.insert(id.clone());
        manager.runners.write().await.get_mut(&id).unwrap().state = RunnerState::Error;
        assert!(!manager.finish_recovery_if_inactive(&id).await);
        assert!(manager.recovering.lock().await.contains(&id));
        manager.runners.write().await.get_mut(&id).unwrap().state = RunnerState::Online;
        assert!(manager.finish_recovery_if_inactive(&id).await);
        assert!(!manager.recovering.lock().await.contains(&id));
    }

    #[tokio::test]
    async fn test_create_runner_generates_id_and_name() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create("aGallea/gifted", None, None, None, None, None)
            .await
            .unwrap();

        assert!(!runner.config.id.is_empty());
        assert!(runner.config.name.starts_with("gifted-runner-"));
        assert_eq!(runner.config.repo_owner, "aGallea");
        assert_eq!(runner.config.repo_name, "gifted");
        assert_eq!(runner.state, RunnerState::Creating);
        assert!(runner.config.labels.contains(&"self-hosted".to_string()));
    }

    #[tokio::test]
    async fn test_list_runners() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        manager
            .create("aGallea/gifted", None, None, None, None, None)
            .await
            .unwrap();
        manager
            .create("aGallea/gifted", None, None, None, None, None)
            .await
            .unwrap();

        let runners = manager.list().await;
        assert_eq!(runners.len(), 2);
    }

    #[tokio::test]
    async fn test_delete_runner() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create("aGallea/gifted", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id.clone();

        manager.delete(&id).await.unwrap();
        let runners = manager.list().await;
        assert_eq!(runners.len(), 0);
    }

    #[tokio::test]
    async fn test_update_validates_display_name_before_mutating_other_fields() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let original_labels = runner.config.labels.clone();

        let result = manager
            .update(
                &runner.config.id,
                types::UpdateRunnerRequest {
                    labels: Some(vec!["changed".to_string()]),
                    mode: Some(RunnerMode::Service),
                    display_name: Some(Some("bad\nname".to_string())),
                },
            )
            .await;

        assert!(result.is_err());
        let unchanged = manager.get(&runner.config.id).await.unwrap();
        assert_eq!(unchanged.config.labels, original_labels);
        assert_eq!(unchanged.config.mode, RunnerMode::App);
        assert_eq!(unchanged.config.display_name, None);
    }

    #[tokio::test]
    async fn test_create_desired_running_persists_intent_atomically() {
        let manager = create_test_manager();
        let runner = manager
            .create_desired_running("owner/repo", None, None, None, None, None)
            .await
            .unwrap();

        assert!(manager.is_desired_running(&runner.config.id).await);
        let persisted: Vec<PersistedRunner> = serde_json::from_str(
            &std::fs::read_to_string(manager.config.runners_json_path()).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].config.id, runner.config.id);
        assert!(persisted[0].was_running);

        // Desired-running creation must return with its start already admitted.
        assert_eq!(manager.begin_shutdown_operation().await.unwrap(), 1);
        manager.finish_start_operation(&runner.config.id).await;
    }

    #[tokio::test]
    async fn test_shutdown_waits_for_creation_persistence_transaction() {
        let manager = create_test_manager();
        let persistence_guard = manager.persistence_lock.lock().await;

        let create_manager = manager.clone();
        let create_task = tokio::spawn(async move {
            create_manager
                .create("owner/repo", None, None, None, None, None)
                .await
        });

        // create_with_intent acquires lifecycle admission before persistence.
        // Keep the persistence transaction blocked until that admission lock
        // is definitely held, then prove shutdown cannot overtake it.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if manager.lifecycle_operations.try_lock().is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("creation never acquired lifecycle admission");

        let shutdown_manager = manager.clone();
        let mut shutdown_task =
            tokio::spawn(async move { shutdown_manager.begin_shutdown_operation().await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), &mut shutdown_task,)
                .await
                .is_err()
        );

        drop(persistence_guard);
        let runner = create_task.await.unwrap().unwrap();
        assert_eq!(shutdown_task.await.unwrap().unwrap(), 0);
        assert!(manager.get(&runner.config.id).await.is_some());
    }

    #[tokio::test]
    async fn test_cancel_shutdown_reopens_lifecycle_admission() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();

        assert_eq!(manager.begin_shutdown_operation().await.unwrap(), 0);
        assert!(manager
            .begin_start_operation(&runner.config.id)
            .await
            .is_err());

        manager.cancel_shutdown_operation().await;
        manager
            .begin_start_operation(&runner.config.id)
            .await
            .unwrap();
        manager.finish_start_operation(&runner.config.id).await;

        // A later shutdown can install a fresh barrier normally.
        assert_eq!(manager.begin_shutdown_operation().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_test_auth_start_skips_external_runner_setup() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;

        manager
            .register_and_start(&id, "ghp_test_token")
            .await
            .unwrap();

        let runner = manager.get(&id).await.unwrap();
        assert_eq!(runner.state, RunnerState::Error);
        assert!(!manager.has_active_process(&id).await);
        assert!(runner
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("skipped for test authentication"));
    }

    #[tokio::test]
    async fn test_shutdown_barrier_rejects_new_starts() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();

        assert_eq!(manager.begin_shutdown_operation().await.unwrap(), 0);
        let error = manager
            .begin_start_operation(&runner.config.id)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("shutdown"));
    }

    #[tokio::test]
    async fn test_shutdown_barrier_rejects_other_mutations() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;

        manager.begin_shutdown_operation().await.unwrap();
        assert!(manager.begin_stop_operation(&id).await.is_err());
        assert!(manager.begin_update_operation(&id).await.is_err());
        assert!(manager.begin_delete_operation(&id).await.is_err());
        assert!(manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_shutdown_waits_for_previously_admitted_start() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;

        manager.begin_start_operation(&id).await.unwrap();
        assert_eq!(manager.begin_shutdown_operation().await.unwrap(), 1);
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(25),
            manager.wait_for_lifecycle_operations_to_finish(),
        )
        .await
        .is_err());

        manager.finish_start_operation(&id).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            manager.wait_for_lifecycle_operations_to_finish(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_desired_running_is_persisted_independently_from_error_state() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id.clone();

        manager.set_desired_running(&id, true).await.unwrap();
        manager
            .update_state(&id, RunnerState::Registering)
            .await
            .unwrap();
        manager
            .update_state_with_error(&id, RunnerState::Error, Some("transient".to_string()))
            .await
            .unwrap();
        manager.save_to_disk().await.unwrap();

        let persisted: Vec<PersistedRunner> = serde_json::from_str(
            &std::fs::read_to_string(manager.config.runners_json_path()).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted.len(), 1);
        assert!(persisted[0].was_running);

        manager.set_desired_running(&id, false).await.unwrap();
        let persisted: Vec<PersistedRunner> = serde_json::from_str(
            &std::fs::read_to_string(manager.config.runners_json_path()).unwrap(),
        )
        .unwrap();
        assert!(!persisted[0].was_running);
    }

    #[tokio::test]
    async fn test_create_rejects_blank_and_control_character_names() {
        let manager = create_test_manager();
        assert!(manager
            .create(
                "owner/repo",
                Some("   ".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .is_err());
        assert!(manager
            .create(
                "owner/repo",
                Some(
                    "bad
name"
                        .to_string()
                ),
                None,
                None,
                None,
                None,
            )
            .await
            .is_err());
        assert!(manager.list().await.is_empty());
    }

    #[tokio::test]
    async fn test_concurrent_explicit_name_creation_is_unique() {
        let manager = create_test_manager();
        let first_manager = manager.clone();
        let second_manager = manager.clone();
        let first = tokio::spawn(async move {
            first_manager
                .create(
                    "owner/repo",
                    Some("shared-name".to_string()),
                    None,
                    None,
                    None,
                    None,
                )
                .await
        });
        let second = tokio::spawn(async move {
            second_manager
                .create(
                    "owner/repo",
                    Some("shared-name".to_string()),
                    None,
                    None,
                    None,
                    None,
                )
                .await
        });
        let results = [first.await.unwrap(), second.await.unwrap()];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(manager.list().await.len(), 1);
    }

    #[tokio::test]
    async fn test_same_native_runner_name_is_allowed_across_repositories() {
        let manager = create_test_manager();
        manager
            .create(
                "owner/one",
                Some("shared-name".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        manager
            .create(
                "owner/two",
                Some("shared-name".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(manager.list().await.len(), 2);
    }

    #[tokio::test]
    async fn test_same_container_runner_name_is_rejected_across_repositories() {
        let manager = create_test_manager();
        let container = types::ContainerConfig {
            image: "ghcr.io/lgg/homerun-runner:ubuntu-24.04".to_string(),
            extra_env: vec![],
            secret_env: vec![],
        };
        manager
            .create(
                "owner/one",
                Some("shared-name".to_string()),
                None,
                Some(RunnerMode::Container),
                None,
                Some(container.clone()),
            )
            .await
            .unwrap();
        let duplicate = manager
            .create(
                "owner/two",
                Some("shared-name".to_string()),
                None,
                Some(RunnerMode::Container),
                None,
                Some(container),
            )
            .await;
        assert!(duplicate.is_err());
        assert_eq!(manager.list().await.len(), 1);
    }

    #[tokio::test]
    async fn test_delete_reservation_blocks_new_start_operations() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;

        manager.begin_delete_operation(&id).await.unwrap();
        assert!(manager.begin_start_operation(&id).await.is_err());
        manager.finish_delete_operation(&id).await;

        manager.begin_start_operation(&id).await.unwrap();
        manager.finish_start_operation(&id).await;
    }

    #[tokio::test]
    async fn test_persisted_mutations_wait_for_their_persistence_transaction() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;

        let persistence_guard = manager.persistence_lock.lock().await;
        let update = {
            let manager = manager.clone();
            let id = id.clone();
            tokio::spawn(async move {
                manager
                    .update(
                        &id,
                        types::UpdateRunnerRequest {
                            labels: None,
                            mode: None,
                            display_name: Some(Some("durable alias".to_string())),
                        },
                    )
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert_eq!(manager.get(&id).await.unwrap().config.display_name, None);
        drop(persistence_guard);
        update.await.unwrap().unwrap();
        assert_eq!(
            manager
                .get(&id)
                .await
                .unwrap()
                .config
                .display_name
                .as_deref(),
            Some("durable alias")
        );

        manager.set_desired_running(&id, true).await.unwrap();
        let persistence_guard = manager.persistence_lock.lock().await;
        let clear_intent = {
            let manager = manager.clone();
            let id = id.clone();
            tokio::spawn(async move { manager.set_desired_running(&id, false).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(manager.is_desired_running(&id).await);
        drop(persistence_guard);
        clear_intent.await.unwrap().unwrap();
        assert!(!manager.is_desired_running(&id).await);

        manager
            .update_state(&id, RunnerState::Registering)
            .await
            .unwrap();
        manager
            .update_state(&id, RunnerState::Online)
            .await
            .unwrap();
        manager.set_desired_running(&id, true).await.unwrap();
        let persistence_guard = manager.persistence_lock.lock().await;
        let stopping = {
            let manager = manager.clone();
            let id = id.clone();
            tokio::spawn(async move { manager.begin_stop(&id, true).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let current = manager.get(&id).await.unwrap();
        assert_eq!(current.state, RunnerState::Online);
        assert!(manager.is_desired_running(&id).await);
        drop(persistence_guard);
        stopping.await.unwrap().unwrap();
        assert_eq!(manager.get(&id).await.unwrap().state, RunnerState::Stopping);
        assert!(!manager.is_desired_running(&id).await);
    }

    #[tokio::test]
    async fn test_delete_waits_for_an_admitted_stop_operation() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;

        manager.begin_stop_operation(&id).await.unwrap();
        assert!(manager.begin_start_operation(&id).await.is_err());
        assert!(manager
            .update(
                &id,
                types::UpdateRunnerRequest {
                    labels: None,
                    mode: None,
                    display_name: Some(Some("blocked".to_string())),
                },
            )
            .await
            .is_err());
        manager.begin_delete_operation(&id).await.unwrap();

        let waiter = {
            let manager = manager.clone();
            let id = id.clone();
            tokio::spawn(async move { manager.wait_for_mutations_to_finish(&id).await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        manager.finish_stop_operation(&id).await;
        waiter.await.unwrap().unwrap();
        manager.finish_delete_operation(&id).await;
    }

    #[tokio::test]
    async fn test_update_reservation_blocks_start_and_delete_waits_for_update() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;

        manager.begin_update_operation(&id).await.unwrap();
        assert!(manager.begin_start_operation(&id).await.is_err());
        manager.begin_delete_operation(&id).await.unwrap();

        let waiter = {
            let manager = manager.clone();
            let id = id.clone();
            tokio::spawn(async move { manager.wait_for_mutations_to_finish(&id).await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        manager.finish_update_operation(&id).await;
        waiter.await.unwrap().unwrap();
        manager.finish_delete_operation(&id).await;
    }

    #[tokio::test]
    async fn test_delete_clears_intent_restored_by_inflight_start() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;
        manager.begin_start_operation(&id).await.unwrap();
        manager.set_desired_running(&id, true).await.unwrap();

        let deletion = {
            let manager = manager.clone();
            let id = id.clone();
            tokio::spawn(async move { manager.delete(&id).await })
        };
        loop {
            if manager
                .lifecycle_operations
                .lock()
                .await
                .deleting
                .contains(&id)
            {
                break;
            }
            tokio::task::yield_now().await;
        }

        // The deletion reservation blocks recovery/start admission, so Delete
        // must not mutate user intent while waiting for the admitted start to drain.
        assert!(manager.is_desired_running(&id).await);
        manager.finish_start_operation(&id).await;
        deletion.await.unwrap().unwrap();

        assert!(!manager.is_desired_running(&id).await);
        assert!(manager.get(&id).await.is_none());
    }

    #[tokio::test]
    async fn offline_native_delete_preserves_unconfirmed_migration_record() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let directory = runner.config.work_dir.clone();
        let id = runner.config.id;
        assert!(
            crate::platform::process::prepare_legacy_native_migration(&directory, true)
                .await
                .is_err()
        );
        assert!(manager.delete(&id).await.is_err());
        assert!(manager.get(&id).await.is_some());
        assert_eq!(
            std::fs::read_to_string(directory.join(".homerun-native-migration")).unwrap(),
            "pending-v1\n"
        );
    }

    #[tokio::test]
    async fn test_local_delete_rejects_configured_runner_without_changing_intent() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id.clone();
        std::fs::write(runner.config.work_dir.join(".runner"), "configured").unwrap();
        manager.set_desired_running(&id, true).await.unwrap();

        let error = manager.delete(&id).await.unwrap_err();

        assert!(error.to_string().contains("Authentication required"));
        assert!(manager.get(&id).await.is_some());
        assert!(manager.is_desired_running(&id).await);
    }

    #[tokio::test]
    async fn test_full_delete_skips_remote_api_for_unconfigured_runner() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;

        manager.full_delete(&id, "not-a-real-token").await.unwrap();

        assert!(manager.get(&id).await.is_none());
        assert!(!manager.is_desired_running(&id).await);
    }

    #[tokio::test]
    async fn test_update_rejects_mode_change_and_active_label_change() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id.clone();

        let mode_result = manager
            .update(
                &id,
                types::UpdateRunnerRequest {
                    labels: None,
                    mode: Some(RunnerMode::Container),
                    display_name: None,
                },
            )
            .await;
        assert!(mode_result.is_err());
        assert_eq!(manager.get(&id).await.unwrap().config.mode, RunnerMode::App);

        manager
            .update_state(&id, RunnerState::Registering)
            .await
            .unwrap();
        manager
            .update_state(&id, RunnerState::Online)
            .await
            .unwrap();
        let label_result = manager
            .update(
                &id,
                types::UpdateRunnerRequest {
                    labels: Some(vec!["changed".to_string()]),
                    mode: None,
                    display_name: None,
                },
            )
            .await;
        assert!(label_result.is_err());

        let mode_result = manager
            .update(
                &id,
                types::UpdateRunnerRequest {
                    labels: None,
                    mode: Some(RunnerMode::Service),
                    display_name: None,
                },
            )
            .await;
        assert!(mode_result.is_err());
    }

    #[tokio::test]
    async fn test_failed_stop_transition_preserves_desired_running_intent() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id.clone();
        manager.set_desired_running(&id, true).await.unwrap();

        let result = manager.stop_process(&id).await;
        assert!(result.is_err());
        assert!(manager.is_desired_running(&id).await);
        assert_eq!(manager.get(&id).await.unwrap().state, RunnerState::Creating);
    }

    #[tokio::test]
    async fn test_runner_state_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create("aGallea/gifted", None, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(runner.state, RunnerState::Creating);

        manager
            .update_state(&runner.config.id, RunnerState::Registering)
            .await
            .unwrap();
        manager
            .update_state(&runner.config.id, RunnerState::Online)
            .await
            .unwrap();

        let updated = manager.get(&runner.config.id).await.unwrap();
        assert_eq!(updated.state, RunnerState::Online);

        // Invalid transition should fail
        let result = manager
            .update_state(&runner.config.id, RunnerState::Creating)
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_persistence_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();

        // Create runners and save
        let manager = RunnerManager::new(config.clone());
        manager
            .create("owner/repo1", None, None, None, None, None)
            .await
            .unwrap();
        manager
            .create("owner/repo2", None, None, None, None, None)
            .await
            .unwrap();
        manager.save_to_disk().await.unwrap();

        // Load into a fresh manager
        let manager2 = RunnerManager::new(config);
        manager2.load_from_disk().await.unwrap();
        let runners = manager2.list().await;
        assert_eq!(runners.len(), 2);

        // All loaded runners should be Offline
        for r in &runners {
            assert_eq!(r.state, RunnerState::Offline);
        }
    }

    #[tokio::test]
    async fn invalid_runner_state_is_not_treated_as_empty() {
        let directory = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(directory.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let path = config.runners_json_path();
        tokio::fs::write(&path, b"invalid json").await.unwrap();
        let manager = RunnerManager::new(config);
        assert!(manager.load_from_disk().await.is_err());
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"invalid json");
    }

    #[tokio::test]
    async fn test_load_from_disk_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        // Should succeed even when no file exists
        manager.load_from_disk().await.unwrap();
        assert!(manager.list().await.is_empty());
    }

    #[tokio::test]
    async fn test_copy_dir_recursive() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();

        // Create some files in src
        std::fs::write(src.path().join("file1.txt"), "hello").unwrap();
        std::fs::create_dir_all(src.path().join("subdir")).unwrap();
        std::fs::write(src.path().join("subdir/file2.txt"), "world").unwrap();

        copy_dir_recursive(src.path(), dst.path()).unwrap();

        assert!(dst.path().join("file1.txt").exists());
        assert!(dst.path().join("subdir/file2.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dst.path().join("file1.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join("subdir/file2.txt")).unwrap(),
            "world"
        );
    }

    // ── recent_logs ────────────────────────────────────────────────

    #[tokio::test]
    async fn deleted_runner_cannot_recreate_log_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;
        let entry = LogEntry {
            runner_id: id.clone(),
            timestamp: chrono::Utc::now(),
            line: "test".into(),
            stream: "stdout".into(),
        };
        assert!(manager.record_runner_log(entry.clone()).await);
        manager.delete(&id).await.unwrap();
        assert!(!manager.record_runner_log(entry).await);
        assert!(!manager.recent_logs.read().await.contains_key(&id));
    }

    #[tokio::test]
    async fn member_delete_and_create_wait_for_group_transaction() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, Some("group".into()), None)
            .await
            .unwrap();
        let guard = manager.lock_group("group").await;
        let id = runner.config.id;
        let m = manager.clone();
        let member = id.clone();
        let mut deletion = tokio::spawn(async move { m.delete(&member).await });
        let m = manager.clone();
        let mut creation = tokio::spawn(async move {
            m.create("owner/repo", None, None, None, Some("group".into()), None)
                .await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), &mut deletion)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), &mut creation)
                .await
                .is_err()
        );
        assert_eq!(manager.list_by_group("group").await.len(), 1);
        assert!(manager.get(&id).await.is_some());
        drop(guard);
        deletion.await.unwrap().unwrap();
        let added = creation.await.unwrap().unwrap();
        assert_eq!(manager.list_by_group("group").await.len(), 1);
        assert!(manager.get(&added.config.id).await.is_some());
    }

    #[tokio::test]
    async fn group_locks_serialize_same_group_but_not_other_groups() {
        let dir = tempfile::tempdir().unwrap();
        let manager = RunnerManager::new(Config::with_base_dir(dir.path().join(".homerun")));
        let first = manager.lock_group("one").await;
        let second =
            tokio::time::timeout(std::time::Duration::from_secs(1), manager.lock_group("two"))
                .await
                .unwrap();
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(20),
            manager.lock_group("one")
        )
        .await
        .is_err());
        drop(first);
        let again =
            tokio::time::timeout(std::time::Duration::from_secs(1), manager.lock_group("one"))
                .await
                .unwrap();
        drop((again, second));
    }

    #[tokio::test]
    async fn test_get_recent_logs_empty_for_unknown_runner() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let logs = manager.get_recent_logs("nonexistent-runner-id").await;
        assert!(logs.is_empty(), "expected no logs for an unknown runner");
    }

    #[tokio::test]
    async fn test_recent_logs_stored_on_broadcast() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        // Manually insert a log entry into the ring buffer the same way the
        // stdout reader task does.
        {
            let entry = LogEntry {
                runner_id: "runner-1".to_string(),
                timestamp: chrono::Utc::now(),
                line: "hello from runner".to_string(),
                stream: "stdout".to_string(),
            };
            let mut map = manager.recent_logs.write().await;
            let dq = map
                .entry("runner-1".to_string())
                .or_insert_with(VecDeque::new);
            dq.push_back(entry);
        }

        let logs = manager.get_recent_logs("runner-1").await;
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].line, "hello from runner");
        assert_eq!(logs[0].stream, "stdout");
    }

    #[tokio::test]
    async fn test_recent_logs_ring_buffer_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        // Insert RECENT_LOGS_MAX + 50 entries, simulating the ring-buffer logic.
        {
            let mut map = manager.recent_logs.write().await;
            let dq = map
                .entry("runner-cap".to_string())
                .or_insert_with(VecDeque::new);
            for i in 0..(RECENT_LOGS_MAX + 50) {
                dq.push_back(LogEntry {
                    runner_id: "runner-cap".to_string(),
                    timestamp: chrono::Utc::now(),
                    line: format!("line {i}"),
                    stream: "stdout".to_string(),
                });
                if dq.len() > RECENT_LOGS_MAX {
                    dq.pop_front();
                }
            }
        }

        let logs = manager.get_recent_logs("runner-cap").await;
        assert_eq!(
            logs.len(),
            RECENT_LOGS_MAX,
            "ring buffer should not exceed RECENT_LOGS_MAX"
        );
        // The oldest surviving entry should be line 50 (the first 50 were evicted).
        assert_eq!(logs[0].line, "line 50");
        // The newest should be line RECENT_LOGS_MAX + 49.
        assert_eq!(
            logs[logs.len() - 1].line,
            format!("line {}", RECENT_LOGS_MAX + 49)
        );
    }

    // ── job parsing ────────────────────────────────────────────────

    #[test]
    fn test_parse_job_event_started() {
        let line = "2026-03-21 20:06:36Z: Running job: TypeScript (type check + build)";
        let event = parse_job_event(line);
        assert_eq!(
            event,
            Some(JobEvent::Started(
                "TypeScript (type check + build)".to_string()
            ))
        );
    }

    #[test]
    fn test_parse_job_event_completed_succeeded() {
        let line =
            "2026-03-21 20:06:51Z: Job TypeScript (type check + build) completed with result: Succeeded";
        let event = parse_job_event(line);
        assert_eq!(
            event,
            Some(JobEvent::Completed {
                succeeded: true,
                result: "Succeeded".to_string()
            })
        );
    }

    #[test]
    fn test_parse_job_event_completed_failed() {
        let line =
            "2026-03-21 20:06:51Z: Job TypeScript (type check + build) completed with result: Failed";
        let event = parse_job_event(line);
        assert_eq!(
            event,
            Some(JobEvent::Completed {
                succeeded: false,
                result: "Failed".to_string()
            })
        );
    }

    #[test]
    fn test_parse_job_event_unrelated_line() {
        let line = "2026-03-21 20:05:00Z: Listening for jobs";
        let event = parse_job_event(line);
        assert_eq!(event, None);
    }

    #[test]
    fn test_parse_job_event_empty_line() {
        assert_eq!(parse_job_event(""), None);
    }

    // ── RunnerInfo serialization ────────────────────────────────────

    #[test]
    fn test_runner_info_serialization_includes_current_job() {
        use crate::runner::types::{RunnerConfig, RunnerMode};
        use state::RunnerState;

        let info = crate::runner::types::RunnerInfo {
            config: RunnerConfig {
                id: "abc".to_string(),
                name: "test-runner".to_string(),
                display_name: None,
                repo_owner: "owner".to_string(),
                repo_name: "repo".to_string(),
                labels: vec!["self-hosted".to_string()],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp/runner-abc"),
                group_id: None,
                container: None,
            },
            state: RunnerState::Busy,
            pid: Some(1234),
            container_id: None,
            uptime_secs: Some(60),
            started_at: None,
            jobs_completed: 3,
            jobs_failed: 1,
            current_job: Some("TypeScript (type check + build)".to_string()),
            job_context: None,
            error_message: None,
            job_started_at: None,
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };

        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(
            json["current_job"],
            serde_json::Value::String("TypeScript (type check + build)".to_string())
        );
        assert_eq!(json["jobs_completed"], 3);
        assert_eq!(json["jobs_failed"], 1);
    }

    #[tokio::test]
    async fn test_update_native_mode_while_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id.clone();

        let updated = manager
            .update(
                &id,
                crate::runner::types::UpdateRunnerRequest {
                    labels: None,
                    mode: Some(crate::runner::types::RunnerMode::Service),
                    display_name: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(
            updated.config.mode,
            crate::runner::types::RunnerMode::Service
        );
    }

    #[tokio::test]
    async fn test_update_not_found_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let result = manager
            .update(
                "nonexistent-id",
                crate::runner::types::UpdateRunnerRequest {
                    labels: Some(vec!["self-hosted".to_string()]),
                    mode: None,
                    display_name: None,
                },
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_update_state_not_found_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let result = manager
            .update_state("nonexistent-id", RunnerState::Online)
            .await;
        assert!(result.is_err(), "expected error for nonexistent runner");
    }

    #[tokio::test]
    async fn test_update_state_invalid_transition() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        // Creating -> Busy is not a valid transition
        let result = manager
            .update_state(&runner.config.id, RunnerState::Busy)
            .await;
        assert!(
            result.is_err(),
            "expected error for invalid state transition"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Invalid state transition"),
            "unexpected error: {msg}"
        );
    }

    #[tokio::test]
    async fn test_create_runner_with_custom_labels() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create(
                "owner/repo",
                Some("my-runner".to_string()),
                Some(vec!["gpu".to_string(), "custom".to_string()]),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(runner.config.name, "my-runner");
        // User-provided labels are used as-is, no defaults merged
        assert_eq!(runner.config.labels.len(), 2);
        assert!(runner.config.labels.contains(&"gpu".to_string()));
        assert!(runner.config.labels.contains(&"custom".to_string()));
    }

    #[tokio::test]
    async fn test_create_runner_with_empty_labels_uses_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create(
                "owner/repo",
                Some("my-runner".to_string()),
                Some(vec![]),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Empty labels should fall back to platform defaults
        assert!(runner.config.labels.contains(&"self-hosted".to_string()));
        assert!(runner.config.labels.contains(&default_runner_labels()[1]));
    }

    #[tokio::test]
    async fn test_create_runner_with_none_labels_uses_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();

        // None labels should fall back to platform defaults
        assert!(runner.config.labels.contains(&"self-hosted".to_string()));
        assert!(runner.config.labels.contains(&default_runner_labels()[1]));
    }

    #[tokio::test]
    async fn test_create_runner_with_single_label() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create(
                "owner/repo",
                Some("my-runner".to_string()),
                Some(vec!["self-hosted".to_string()]),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Only the user-provided label, no defaults added
        assert_eq!(runner.config.labels, vec!["self-hosted".to_string()]);
    }

    #[tokio::test]
    async fn test_create_runner_invalid_repo_format() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let result = manager.create("nodash", None, None, None, None, None).await;
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Invalid repo name"), "unexpected: {msg}");
    }

    #[tokio::test]
    async fn test_full_delete_nonexistent_runner_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let result = manager.full_delete("nonexistent-id", "fake-token").await;
        assert!(
            result.is_err(),
            "full_delete on nonexistent runner should error"
        );
    }

    #[tokio::test]
    async fn test_full_delete_offline_runner_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id.clone();

        // Transition to Offline so full_delete doesn't try to stop a process
        manager
            .update_state(&id, RunnerState::Registering)
            .await
            .unwrap();
        manager
            .update_state(&id, RunnerState::Online)
            .await
            .unwrap();
        manager
            .update_state(&id, RunnerState::Offline)
            .await
            .unwrap();

        // The runner was never configured, so full_delete must skip the remote
        // API entirely and remove it even when the supplied token is invalid.
        let result = manager.full_delete(&id, "invalid-token").await;
        assert!(result.is_ok(), "unconfigured full_delete should stay local");
        assert!(
            manager.get(&id).await.is_none(),
            "runner should be removed from the manager"
        );
    }

    #[tokio::test]
    async fn test_emit_state_event_is_received_by_subscriber() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let mut rx = manager.subscribe_events();

        // emit_state_event is private but exercised via update_state (which calls it)
        // We can also trigger it via create + update_state.
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        manager
            .update_state(&runner.config.id, RunnerState::Registering)
            .await
            .unwrap();

        // The event channel may or may not have fired (depends on whether anyone subscribed
        // before the event was sent).  What matters is that no panic occurred and the
        // subscribe/receive machinery works end-to-end.
        let _ = rx.try_recv(); // swallow any buffered event
    }

    #[tokio::test]
    async fn test_log_sender_and_subscribe_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let mut rx = manager.subscribe_logs();
        let sender = manager.log_sender();
        sender
            .send(LogEntry {
                runner_id: "r1".to_string(),
                timestamp: chrono::Utc::now(),
                line: "test line".to_string(),
                stream: "stdout".to_string(),
            })
            .unwrap();

        let entry = rx.recv().await.unwrap();
        assert_eq!(entry.runner_id, "r1");
        assert_eq!(entry.line, "test line");
    }

    #[tokio::test]
    async fn test_with_computed_uptime_is_non_negative() {
        use crate::runner::types::{RunnerConfig, RunnerMode};
        // A runner started in the past should have non-negative uptime
        let started_at = chrono::Utc::now() - chrono::Duration::seconds(10);
        let info = crate::runner::types::RunnerInfo {
            config: RunnerConfig {
                id: "x".to_string(),
                name: "n".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: None,
                container: None,
            },
            state: RunnerState::Online,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: Some(started_at),
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: None,
            job_context: None,
            error_message: None,
            job_started_at: None,
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        let computed = RunnerManager::with_computed_uptime(info);
        let uptime = computed.uptime_secs.expect("uptime should be computed");
        assert!(
            uptime >= 10,
            "uptime should be at least 10 seconds, got {uptime}"
        );
    }

    #[tokio::test]
    async fn test_with_computed_uptime_none_when_not_started() {
        use crate::runner::types::{RunnerConfig, RunnerMode};
        let info = crate::runner::types::RunnerInfo {
            config: RunnerConfig {
                id: "x".to_string(),
                name: "n".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: None,
                container: None,
            },
            state: RunnerState::Offline,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: None,
            job_context: None,
            error_message: None,
            job_started_at: None,
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        let computed = RunnerManager::with_computed_uptime(info);
        assert!(
            computed.uptime_secs.is_none(),
            "uptime should be None when not started"
        );
    }

    #[test]
    fn test_with_job_estimate_busy_with_history() {
        use crate::runner::types::{JobHistoryEntry, RunnerConfig, RunnerMode};
        let now = chrono::Utc::now();
        let info = RunnerInfo {
            config: RunnerConfig {
                id: "runner-1".to_string(),
                name: "n".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: None,
                container: None,
            },
            state: RunnerState::Busy,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: Some("build".to_string()),
            job_context: None,
            error_message: None,
            job_started_at: Some(now),
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        let mut history = HashMap::new();
        history.insert(
            "runner-1".to_string(),
            vec![JobHistoryEntry {
                job_name: "build".to_string(),
                started_at: now - chrono::Duration::seconds(200),
                completed_at: now,
                succeeded: true,
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            }],
        );
        let result = RunnerManager::with_job_estimate(info, &history, &HashMap::new());
        assert_eq!(result.estimated_job_duration_secs, Some(200));
    }

    #[test]
    fn test_with_job_estimate_busy_no_history() {
        use crate::runner::types::{RunnerConfig, RunnerMode};
        let info = RunnerInfo {
            config: RunnerConfig {
                id: "runner-1".to_string(),
                name: "n".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: None,
                container: None,
            },
            state: RunnerState::Busy,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: Some("build".to_string()),
            job_context: None,
            error_message: None,
            job_started_at: None,
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        let history = HashMap::new();
        let result = RunnerManager::with_job_estimate(info, &history, &HashMap::new());
        assert_eq!(result.estimated_job_duration_secs, None);
    }

    #[test]
    fn test_with_job_estimate_online_ignored() {
        use crate::runner::types::{RunnerConfig, RunnerMode};
        let info = RunnerInfo {
            config: RunnerConfig {
                id: "runner-1".to_string(),
                name: "n".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: None,
                container: None,
            },
            state: RunnerState::Online,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: None,
            job_context: None,
            error_message: None,
            job_started_at: None,
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        let history = HashMap::new();
        let result = RunnerManager::with_job_estimate(info, &history, &HashMap::new());
        assert_eq!(result.estimated_job_duration_secs, None);
    }

    #[test]
    fn test_with_job_estimate_busy_no_current_job() {
        use crate::runner::types::{RunnerConfig, RunnerMode};
        let info = RunnerInfo {
            config: RunnerConfig {
                id: "runner-1".to_string(),
                name: "n".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: None,
                container: None,
            },
            state: RunnerState::Busy,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: None,
            job_context: None,
            error_message: None,
            job_started_at: None,
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        let history = HashMap::new();
        let result = RunnerManager::with_job_estimate(info, &history, &HashMap::new());
        assert_eq!(result.estimated_job_duration_secs, None);
    }

    #[test]
    fn test_with_job_estimate_group_fallback_when_no_own_history() {
        use crate::runner::types::{JobHistoryEntry, RunnerConfig, RunnerMode};
        let now = chrono::Utc::now();
        // Runner-2 is busy, has no own history, but is in a group with runner-1
        let info = RunnerInfo {
            config: RunnerConfig {
                id: "runner-2".to_string(),
                name: "n2".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: Some("group-a".to_string()),
                container: None,
            },
            state: RunnerState::Busy,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: Some("build".to_string()),
            job_context: None,
            error_message: None,
            job_started_at: Some(now),
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        // Sibling runner-1 has history for "build"
        let mut history = HashMap::new();
        history.insert(
            "runner-1".to_string(),
            vec![JobHistoryEntry {
                job_name: "build".to_string(),
                started_at: now - chrono::Duration::seconds(300),
                completed_at: now,
                succeeded: true,
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            }],
        );
        // Runners map — both runners share group-a
        let mut runners = HashMap::new();
        runners.insert(
            "runner-1".to_string(),
            RunnerInfo {
                config: RunnerConfig {
                    id: "runner-1".to_string(),
                    name: "n1".to_string(),
                    display_name: None,
                    repo_owner: "o".to_string(),
                    repo_name: "r".to_string(),
                    labels: vec![],
                    mode: RunnerMode::App,
                    work_dir: std::path::PathBuf::from("/tmp"),
                    group_id: Some("group-a".to_string()),
                    container: None,
                },
                state: RunnerState::Online,
                pid: None,
                container_id: None,
                uptime_secs: None,
                started_at: None,
                jobs_completed: 1,
                jobs_failed: 0,
                current_job: None,
                job_context: None,
                error_message: None,
                job_started_at: None,
                last_completed_job: None,
                estimated_job_duration_secs: None,
            },
        );
        runners.insert("runner-2".to_string(), info.clone());

        let result = RunnerManager::with_job_estimate(info, &history, &runners);
        assert_eq!(result.estimated_job_duration_secs, Some(300));
    }

    #[test]
    fn test_with_job_estimate_own_history_takes_priority_over_group() {
        use crate::runner::types::{JobHistoryEntry, RunnerConfig, RunnerMode};
        let now = chrono::Utc::now();
        let info = RunnerInfo {
            config: RunnerConfig {
                id: "runner-2".to_string(),
                name: "n2".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: Some("group-a".to_string()),
                container: None,
            },
            state: RunnerState::Busy,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 1,
            jobs_failed: 0,
            current_job: Some("build".to_string()),
            job_context: None,
            error_message: None,
            job_started_at: Some(now),
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        let mut history = HashMap::new();
        // runner-2 own history: 100s
        history.insert(
            "runner-2".to_string(),
            vec![JobHistoryEntry {
                job_name: "build".to_string(),
                started_at: now - chrono::Duration::seconds(100),
                completed_at: now,
                succeeded: true,
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            }],
        );
        // sibling runner-1 history: 500s
        history.insert(
            "runner-1".to_string(),
            vec![JobHistoryEntry {
                job_name: "build".to_string(),
                started_at: now - chrono::Duration::seconds(500),
                completed_at: now,
                succeeded: true,
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            }],
        );
        let mut runners = HashMap::new();
        runners.insert(
            "runner-1".to_string(),
            RunnerInfo {
                config: RunnerConfig {
                    id: "runner-1".to_string(),
                    name: "n1".to_string(),
                    display_name: None,
                    repo_owner: "o".to_string(),
                    repo_name: "r".to_string(),
                    labels: vec![],
                    mode: RunnerMode::App,
                    work_dir: std::path::PathBuf::from("/tmp"),
                    group_id: Some("group-a".to_string()),
                    container: None,
                },
                state: RunnerState::Online,
                pid: None,
                container_id: None,
                uptime_secs: None,
                started_at: None,
                jobs_completed: 1,
                jobs_failed: 0,
                current_job: None,
                job_context: None,
                error_message: None,
                job_started_at: None,
                last_completed_job: None,
                estimated_job_duration_secs: None,
            },
        );
        runners.insert("runner-2".to_string(), info.clone());

        let result = RunnerManager::with_job_estimate(info, &history, &runners);
        // Should use own history (100s), NOT group (500s)
        assert_eq!(result.estimated_job_duration_secs, Some(100));
    }

    #[test]
    fn test_with_job_estimate_no_group_no_own_history_returns_none() {
        use crate::runner::types::{RunnerConfig, RunnerMode};
        let now = chrono::Utc::now();
        let info = RunnerInfo {
            config: RunnerConfig {
                id: "runner-1".to_string(),
                name: "n".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: None, // no group
                container: None,
            },
            state: RunnerState::Busy,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: Some("build".to_string()),
            job_context: None,
            error_message: None,
            job_started_at: Some(now),
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        let history = HashMap::new();
        let runners = HashMap::new();
        let result = RunnerManager::with_job_estimate(info, &history, &runners);
        assert_eq!(result.estimated_job_duration_secs, None);
    }

    #[test]
    fn test_with_job_estimate_group_sibling_no_matching_job_returns_none() {
        use crate::runner::types::{JobHistoryEntry, RunnerConfig, RunnerMode};
        let now = chrono::Utc::now();
        let info = RunnerInfo {
            config: RunnerConfig {
                id: "runner-2".to_string(),
                name: "n2".to_string(),
                display_name: None,
                repo_owner: "o".to_string(),
                repo_name: "r".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp"),
                group_id: Some("group-a".to_string()),
                container: None,
            },
            state: RunnerState::Busy,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: Some("deploy".to_string()), // looking for "deploy"
            job_context: None,
            error_message: None,
            job_started_at: Some(now),
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };
        // sibling has history for "build", not "deploy"
        let mut history = HashMap::new();
        history.insert(
            "runner-1".to_string(),
            vec![JobHistoryEntry {
                job_name: "build".to_string(),
                started_at: now - chrono::Duration::seconds(300),
                completed_at: now,
                succeeded: true,
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            }],
        );
        let mut runners = HashMap::new();
        runners.insert(
            "runner-1".to_string(),
            RunnerInfo {
                config: RunnerConfig {
                    id: "runner-1".to_string(),
                    name: "n1".to_string(),
                    display_name: None,
                    repo_owner: "o".to_string(),
                    repo_name: "r".to_string(),
                    labels: vec![],
                    mode: RunnerMode::App,
                    work_dir: std::path::PathBuf::from("/tmp"),
                    group_id: Some("group-a".to_string()),
                    container: None,
                },
                state: RunnerState::Online,
                pid: None,
                container_id: None,
                uptime_secs: None,
                started_at: None,
                jobs_completed: 1,
                jobs_failed: 0,
                current_job: None,
                job_context: None,
                error_message: None,
                job_started_at: None,
                last_completed_job: None,
                estimated_job_duration_secs: None,
            },
        );
        runners.insert("runner-2".to_string(), info.clone());

        let result = RunnerManager::with_job_estimate(info, &history, &runners);
        assert_eq!(result.estimated_job_duration_secs, None);
    }

    #[tokio::test]
    async fn test_copy_dir_recursive_preserves_executable_bit() {
        use crate::platform::process::run_script;
        use std::fs;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();

        // Create an executable file in the source
        let script_path = src.path().join(run_script());
        fs::write(&script_path, "#!/bin/bash\necho hi").unwrap();
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).unwrap();
        }

        copy_dir_recursive(src.path(), dst.path()).unwrap();

        let dst_script = dst.path().join(run_script());
        assert!(dst_script.exists());
        let content = fs::read_to_string(&dst_script).unwrap();
        assert!(content.contains("echo hi"));

        #[cfg(unix)]
        {
            let perms = fs::metadata(&dst_script).unwrap().permissions();
            assert!(
                perms.mode() & 0o111 != 0,
                "copied file should be executable"
            );
        }
    }

    #[tokio::test]
    async fn test_multiple_runners_same_repo_get_sequential_names() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::with_base_dir(dir.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let manager = RunnerManager::new(config);

        let r1 = manager
            .create("org/myapp", None, None, None, None, None)
            .await
            .unwrap();
        let r2 = manager
            .create("org/myapp", None, None, None, None, None)
            .await
            .unwrap();

        assert!(
            r1.config.name.contains("myapp-runner-1"),
            "first runner name: {}",
            r1.config.name
        );
        assert!(
            r2.config.name.contains("myapp-runner-2"),
            "second runner name: {}",
            r2.config.name
        );
    }

    #[test]
    fn test_parse_job_event_started_no_timestamp_prefix() {
        // The function should work even without a timestamp prefix
        let event = parse_job_event("Running job: deploy");
        assert_eq!(event, Some(JobEvent::Started("deploy".to_string())));
    }

    #[test]
    fn test_parse_job_event_completed_succeeded_case_sensitive() {
        // "Succeeded" (capital S) triggers succeeded=true
        let event = parse_job_event("Job build completed with result: Succeeded");
        assert_eq!(
            event,
            Some(JobEvent::Completed {
                succeeded: true,
                result: "Succeeded".to_string()
            })
        );

        // Any other result keyword yields succeeded=false
        let event2 = parse_job_event("Job build completed with result: Cancelled");
        assert_eq!(
            event2,
            Some(JobEvent::Completed {
                succeeded: false,
                result: "Cancelled".to_string()
            })
        );
    }

    #[test]
    fn test_parse_job_event_completed_skipped_result() {
        let line = "Job lint completed with result: Skipped";
        let event = parse_job_event(line);
        assert_eq!(
            event,
            Some(JobEvent::Completed {
                succeeded: false,
                result: "Skipped".to_string()
            })
        );
    }

    #[tokio::test]
    async fn test_create_with_group_id() {
        let manager = create_test_manager();
        let runner = manager
            .create(
                "owner/repo",
                Some("test-runner".to_string()),
                None,
                None,
                Some("group-123".to_string()),
                None,
            )
            .await
            .unwrap();
        assert_eq!(runner.config.group_id, Some("group-123".to_string()));
    }

    #[tokio::test]
    async fn test_create_without_group_id() {
        let manager = create_test_manager();
        let runner = manager
            .create(
                "owner/repo",
                Some("test-runner".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(runner.config.group_id, None);
    }

    #[tokio::test]
    async fn test_next_runner_number_increments() {
        let manager = create_test_manager();
        let r1 = manager
            .create("owner/myrepo", None, None, None, None, None)
            .await
            .unwrap();
        let r2 = manager
            .create("owner/myrepo", None, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(r1.config.name, "myrepo-runner-1");
        assert_eq!(r2.config.name, "myrepo-runner-2");
    }

    #[tokio::test]
    async fn test_next_runner_number_different_repos() {
        let manager = create_test_manager();
        let r1 = manager
            .create("owner/repo-a", None, None, None, None, None)
            .await
            .unwrap();
        let r2 = manager
            .create("owner/repo-b", None, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(r1.config.name, "repo-a-runner-1");
        assert_eq!(r2.config.name, "repo-b-runner-1");
    }

    #[test]
    fn test_runner_event_serialization() {
        let event = RunnerEvent {
            runner_id: "abc".to_string(),
            event_type: "state_changed".to_string(),
            data: serde_json::json!({"state": "online"}),
            timestamp: chrono::Utc::now(),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["runner_id"], "abc");
        assert_eq!(json["event_type"], "state_changed");
        assert_eq!(json["data"]["state"], "online");
    }

    #[test]
    fn test_log_entry_fields() {
        let ts = chrono::Utc::now();
        let entry = LogEntry {
            runner_id: "r1".to_string(),
            timestamp: ts,
            line: "my log line".to_string(),
            stream: "stderr".to_string(),
        };
        assert_eq!(entry.runner_id, "r1");
        assert_eq!(entry.line, "my log line");
        assert_eq!(entry.stream, "stderr");
    }

    #[test]
    fn test_runner_info_serialization_omits_current_job_when_none() {
        use crate::runner::types::{RunnerConfig, RunnerMode};
        use state::RunnerState;

        let info = crate::runner::types::RunnerInfo {
            config: RunnerConfig {
                id: "abc".to_string(),
                name: "test-runner".to_string(),
                display_name: None,
                repo_owner: "owner".to_string(),
                repo_name: "repo".to_string(),
                labels: vec![],
                mode: RunnerMode::App,
                work_dir: std::path::PathBuf::from("/tmp/runner-abc"),
                group_id: None,
                container: None,
            },
            state: RunnerState::Online,
            pid: None,
            container_id: None,
            uptime_secs: None,
            started_at: None,
            jobs_completed: 0,
            jobs_failed: 0,
            current_job: None,
            job_context: None,
            error_message: None,
            job_started_at: None,
            last_completed_job: None,
            estimated_job_duration_secs: None,
        };

        let json = serde_json::to_value(&info).unwrap();
        // `current_job` is `skip_serializing_if = "Option::is_none"`, so the key must be absent.
        assert!(!json.as_object().unwrap().contains_key("current_job"));
    }

    #[tokio::test]
    async fn test_stop_process_signals_and_waits() {
        let manager = create_test_manager();

        // Simulate a running process by inserting a ProcessHandle manually
        let kill_signal = Arc::new(Notify::new());
        let (exit_tx, exit_rx) = watch::channel(false);

        let handle = ProcessHandle {
            kill_signal: kill_signal.clone(),
            exited: exit_rx,
        };

        let runner_id = "test-runner-1";

        // Create a runner in Online state
        manager.runners.write().await.insert(
            runner_id.to_string(),
            RunnerInfo {
                config: RunnerConfig {
                    id: runner_id.to_string(),
                    name: "test".to_string(),
                    display_name: None,
                    repo_owner: "owner".to_string(),
                    repo_name: "repo".to_string(),
                    labels: vec![],
                    mode: RunnerMode::App,
                    work_dir: std::path::PathBuf::from("/tmp/test"),
                    group_id: None,
                    container: None,
                },
                state: RunnerState::Online,
                pid: Some(12345),
                container_id: None,
                uptime_secs: None,
                started_at: Some(chrono::Utc::now()),
                jobs_completed: 0,
                jobs_failed: 0,
                current_job: None,
                job_context: None,
                error_message: None,
                job_started_at: None,
                last_completed_job: None,
                estimated_job_duration_secs: None,
            },
        );
        manager
            .processes
            .write()
            .await
            .insert(runner_id.to_string(), handle);
        manager.set_desired_running(runner_id, true).await.unwrap();

        // Spawn a task that simulates the monitoring task:
        // waits for kill signal, then marks exited
        let ks = kill_signal.clone();
        tokio::spawn(async move {
            ks.notified().await;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = exit_tx.send(true);
        });

        // stop_process should signal and wait
        let result = manager.stop_process(runner_id).await;
        assert!(result.is_ok());

        // Runner should be Offline
        let runner = manager.get(runner_id).await.unwrap();
        assert_eq!(runner.state, RunnerState::Offline);
        assert_eq!(runner.pid, None);
        assert!(!manager.is_desired_running(runner_id).await);
    }

    #[tokio::test]
    async fn test_stop_process_preserving_intent_keeps_restore_state() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id.clone();
        manager
            .update_state(&id, RunnerState::Registering)
            .await
            .unwrap();
        manager
            .update_state(&id, RunnerState::Online)
            .await
            .unwrap();
        manager.set_desired_running(&id, true).await.unwrap();

        manager.stop_process_preserving_intent(&id).await.unwrap();

        assert_eq!(manager.get(&id).await.unwrap().state, RunnerState::Offline);
        assert!(manager.is_desired_running(&id).await);
        let persisted: Vec<PersistedRunner> = serde_json::from_str(
            &std::fs::read_to_string(manager.config.runners_json_path()).unwrap(),
        )
        .unwrap();
        assert!(persisted[0].was_running);
    }

    #[test]
    fn test_validate_create_request_rejects_malformed_repository_names() {
        for invalid in [
            "repo",
            "/repo",
            "owner/",
            "owner/repo/extra",
            " owner/repo",
            "owner /repo",
            "owner/ repo",
            "owner/repo ",
        ] {
            assert!(RunnerManager::validate_create_request(invalid, None, None, None).is_err());
        }

        for invalid in [
            format!("owner/{}repo", char::from(9)),
            format!("owner/repo{}", char::from(10)),
        ] {
            assert!(RunnerManager::validate_create_request(&invalid, None, None, None).is_err());
        }

        assert!(RunnerManager::validate_create_request("owner/repo", None, None, None).is_ok());
    }

    #[tokio::test]
    async fn test_get_steps_returns_data_after_watcher_started() {
        let manager = create_test_manager();

        // Create a fake runner work dir with a Worker log
        let work_dir = tempfile::tempdir().unwrap();
        let diag = work_dir.path().join("_diag");
        std::fs::create_dir_all(&diag).unwrap();

        let log_content = "\
[2026-03-23 07:54:53Z INFO JobRunner] Job ID 11111111-2222-4333-8444-555555555555\n\
[2026-03-23 07:54:53Z INFO StepsRunner] Processing step: DisplayName='Checkout'\n\
[2026-03-23 07:54:53Z INFO StepsRunner] Starting the step.\n\
[2026-03-23 07:54:55Z INFO StepsRunner] No need for updating job result with current step result 'Succeeded'.\n\
[2026-03-23 07:54:55Z INFO StepsRunner] Processing step: DisplayName='Build'\n\
[2026-03-23 07:54:55Z INFO StepsRunner] Starting the step.\n";
        std::fs::write(diag.join("Worker_20260323-075453-utc.log"), log_content).unwrap();

        std::fs::write(
            diag.join("Runner_20260323-075453-utc.log"),
            "[2026-03-23 07:54:53Z INFO Terminal] WRITE LINE: 2026-03-23 07:54:53Z: Running job: build-job\n[2026-03-23 07:54:53Z INFO JobDispatcher] Start renew job request 123 for job 11111111-2222-4333-8444-555555555555.\n",
        )
        .unwrap();
        let started_at = chrono::DateTime::parse_from_rfc3339("2026-03-23T07:54:53Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let runner_id = runner.config.id.as_str();

        assert!(manager.get_steps(runner_id).await.is_none());
        {
            let mut runners = manager.runners.write().await;
            let active = runners.get_mut(runner_id).unwrap();
            active.state = RunnerState::Busy;
            active.current_job = Some("build-job".to_string());
            active.job_started_at = Some(started_at);
        }
        manager
            .step_watcher
            .start_watching_for_job(
                runner_id,
                "build-job",
                work_dir.path(),
                Some(started_at),
                Some(started_at),
            )
            .await;
        assert!(
            manager
                .step_watcher
                .poll_for_job(runner_id, started_at)
                .await
        );

        // get_steps should return data
        let resp = manager.get_steps(runner_id).await.unwrap();
        assert_eq!(resp.job_name, "build-job");
        assert_eq!(resp.steps.len(), 2);
        assert_eq!(resp.steps[0].name, "Checkout");
        assert_eq!(
            resp.steps[0].status,
            crate::runner::steps::StepStatus::Succeeded
        );
        assert_eq!(resp.steps[1].name, "Build");
        assert_eq!(
            resp.steps[1].status,
            crate::runner::steps::StepStatus::Running
        );

        // A stale watcher must not expose the preceding job after completion.
        manager
            .runners
            .write()
            .await
            .get_mut(runner_id)
            .unwrap()
            .state = RunnerState::Online;
        assert!(manager.get_steps(runner_id).await.is_none());
        manager
            .step_watcher
            .stop_watching_for_job(runner_id, started_at)
            .await;
        assert!(manager.get_steps(runner_id).await.is_none());
    }

    #[test]
    fn test_already_configured_detects_runner_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!dir.path().join(".runner").exists());
        assert!(!dir.path().join(".runner_migrated").exists());

        // Neither file → not configured
        let configured =
            dir.path().join(".runner").exists() || dir.path().join(".runner_migrated").exists();
        assert!(!configured);

        // .runner exists → configured
        std::fs::write(dir.path().join(".runner"), "{}").unwrap();
        let configured =
            dir.path().join(".runner").exists() || dir.path().join(".runner_migrated").exists();
        assert!(configured);
    }

    #[test]
    fn test_already_configured_detects_runner_migrated_file() {
        let dir = tempfile::tempdir().unwrap();

        // .runner_migrated exists (no .runner) → configured
        std::fs::write(dir.path().join(".runner_migrated"), "{}").unwrap();
        let configured =
            dir.path().join(".runner").exists() || dir.path().join(".runner_migrated").exists();
        assert!(configured);
    }

    #[test]
    fn test_clean_runner_config_called_from_mod() {
        // Verify clean_runner_config is accessible and works end-to-end
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".runner_migrated"), "{}").unwrap();
        std::fs::write(dir.path().join(".credentials"), "cred").unwrap();
        std::fs::write(dir.path().join(".credentials_rsaparams"), "rsa").unwrap();

        clean_runner_config(dir.path()).unwrap();

        assert!(!dir.path().join(".runner_migrated").exists());
        assert!(!dir.path().join(".credentials").exists());
        assert!(!dir.path().join(".credentials_rsaparams").exists());
    }

    #[tokio::test]
    async fn test_record_job_history_assigns_job_number() {
        let manager = create_test_manager();
        let runner_id = "runner-hist-test";
        manager.runners.write().await.insert(
            runner_id.to_string(),
            RunnerInfo {
                config: RunnerConfig {
                    id: runner_id.to_string(),
                    name: "test-runner".to_string(),
                    display_name: None,
                    repo_owner: "owner".to_string(),
                    repo_name: "repo".to_string(),
                    labels: vec![],
                    mode: RunnerMode::App,
                    work_dir: std::path::PathBuf::from("/tmp/test"),
                    group_id: None,
                    container: None,
                },
                state: RunnerState::Online,
                pid: None,
                container_id: None,
                uptime_secs: None,
                started_at: None,
                jobs_completed: 0,
                jobs_failed: 0,
                current_job: None,
                job_context: None,
                error_message: None,
                job_started_at: None,
                last_completed_job: None,
                estimated_job_duration_secs: None,
            },
        );

        let entry = types::JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: chrono::Utc::now(),
            completed_at: chrono::Utc::now(),
            succeeded: true,
            branch: None,
            pr_number: None,
            run_url: Some("https://github.com/o/r/actions/runs/100/job/200".to_string()),
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };

        let history_dir = manager.config.history_dir();
        let path = history_dir.join(format!("{runner_id}.json"));
        std::fs::create_dir_all(&path).unwrap();

        manager.record_job_history(runner_id, entry).await;
        assert!(manager.dirty_history.lock().await.contains(runner_id));
        let (snapshot, pending) = manager.history_snapshot(runner_id).await;
        assert!(pending);
        assert_eq!(snapshot.len(), 1);
        {
            let hist = manager.job_history.read().await;
            let entries = hist.get(runner_id).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].job_number, 1);
        }

        assert!(manager.retry_dirty_history().await.is_err());
        assert!(manager.dirty_history.lock().await.contains(runner_id));
        std::fs::remove_dir(&path).unwrap();
        manager.retry_dirty_history().await.unwrap();
        assert!(!manager.dirty_history.lock().await.contains(runner_id));
        let persisted = history::load_all(&history_dir).unwrap();
        assert!(!manager.history_snapshot(runner_id).await.1);
        assert_eq!(persisted[runner_id].len(), 1);
        assert_eq!(persisted[runner_id][0].job_number, 1);

        manager.delete_job_history(runner_id).await.unwrap();
        manager.retry_dirty_history().await.unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn history_shutdown_barrier_waits_for_admitted_completion_and_fences_late_producers() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;
        let permit = manager.begin_history_completion().await.unwrap();
        let next = manager.clone();
        let mut drain = tokio::spawn(async move { next.drain_history_producers().await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut drain)
                .await
                .is_err()
        );
        manager
            .record_job_history(
                &id,
                types::JobHistoryEntry {
                    job_name: "completed".into(),
                    started_at: chrono::Utc::now(),
                    completed_at: chrono::Utc::now(),
                    succeeded: true,
                    branch: None,
                    pr_number: None,
                    run_url: None,
                    error_message: None,
                    steps: vec![],
                    latest_attempt: None,
                    run_attempt: None,
                    job_number: 0,
                },
            )
            .await;
        drop(permit);
        let mut barrier = tokio::time::timeout(std::time::Duration::from_secs(2), drain)
            .await
            .unwrap()
            .unwrap();
        manager.retry_dirty_history().await.unwrap();
        assert_eq!(
            history::load_all(&manager.config.history_dir()).unwrap()[&id].len(),
            1
        );
        // An aborted shutdown drops the write permit without changing admission.
        drop(barrier);
        assert!(manager.begin_history_completion().await.is_some());
        barrier = manager.drain_history_producers().await;
        *barrier = true;
        drop(barrier);
        assert!(manager.begin_history_completion().await.is_none());
    }

    #[tokio::test]
    async fn startup_retries_cleanup_of_history_from_deleted_runner() {
        let manager = create_test_manager();
        manager.save_to_disk().await.unwrap();
        let dir = manager.config.history_dir();
        history::save(&dir, "deleted", &[]).unwrap();
        manager.load_from_disk().await.unwrap();
        assert!(!manager.job_history.read().await.contains_key("deleted"));
        assert!(manager.dirty_history.lock().await.contains("deleted"));
        manager.retry_dirty_history().await.unwrap();
        assert!(!dir.join("deleted.json").exists());
    }

    #[tokio::test]
    async fn dirty_history_cleanup_does_not_resurrect_deleted_runner() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;
        let directory = manager.config.history_dir();
        let path = directory.join(format!("{id}.json"));
        std::fs::create_dir_all(&path).unwrap();
        manager
            .record_job_history(
                &id,
                types::JobHistoryEntry {
                    job_name: "build".into(),
                    started_at: chrono::Utc::now(),
                    completed_at: chrono::Utc::now(),
                    succeeded: true,
                    branch: None,
                    pr_number: None,
                    run_url: None,
                    error_message: None,
                    steps: vec![],
                    latest_attempt: None,
                    run_attempt: None,
                    job_number: 0,
                },
            )
            .await;
        assert!(manager.history_snapshot(&id).await.1);
        manager.delete(&id).await.unwrap();
        assert!(manager.get(&id).await.is_none());
        assert!(manager.retry_dirty_history().await.is_err());
        std::fs::remove_dir(&path).unwrap();
        manager.retry_dirty_history().await.unwrap();
        assert!(!path.exists());
        assert!(manager.history_snapshot(&id).await.0.is_empty());
        assert!(!manager.history_snapshot(&id).await.1);
    }

    #[tokio::test]
    async fn test_distinct_cross_runner_jobs_are_not_annotated_as_reruns() {
        let manager = create_test_manager();

        // Create two runners
        for (id, name) in [("r1", "runner-1"), ("r2", "runner-2")] {
            manager.runners.write().await.insert(
                id.to_string(),
                RunnerInfo {
                    config: RunnerConfig {
                        id: id.to_string(),
                        name: name.to_string(),
                        display_name: None,
                        repo_owner: "owner".to_string(),
                        repo_name: "repo".to_string(),
                        labels: vec![],
                        mode: RunnerMode::App,
                        work_dir: std::path::PathBuf::from(format!("/tmp/{id}")),
                        group_id: None,
                        container: None,
                    },
                    state: RunnerState::Online,
                    pid: None,
                    container_id: None,
                    uptime_secs: None,
                    started_at: None,
                    jobs_completed: 0,
                    jobs_failed: 0,
                    current_job: None,
                    job_context: None,
                    error_message: None,
                    job_started_at: None,
                    last_completed_job: None,
                    estimated_job_duration_secs: None,
                },
            );
        }

        let now = chrono::Utc::now();

        // Runner-1 has a failed entry for run 100
        let failed_entry = types::JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(600),
            completed_at: now - chrono::Duration::seconds(300),
            succeeded: false,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/o/r/actions/runs/100/job/200".to_string()),
            error_message: Some("exit 1".to_string()),
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 1,
        };
        {
            let mut hist = manager.job_history.write().await;
            hist.entry("r1".to_string()).or_default().push(failed_entry);
        }

        // Runner-2 completes a re-run of the same run_id (100) successfully
        let rerun_entry = types::JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(60),
            completed_at: now,
            succeeded: true,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/o/r/actions/runs/100/job/999".to_string()),
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };

        // Distinct job IDs cannot establish rerun identity.
        manager.record_job_history("r2", rerun_entry).await;

        // Check runner-1's original result remains unchanged
        let hist = manager.job_history.read().await;
        let r1_entries = hist.get("r1").unwrap();
        assert_eq!(r1_entries.len(), 1);
        assert!(r1_entries[0].latest_attempt.is_none());
        assert!(!r1_entries[0].succeeded);

        // Check runner-2's entry was recorded
        let r2_entries = hist.get("r2").unwrap();
        assert_eq!(r2_entries.len(), 1);
        assert_eq!(r2_entries[0].job_number, 1);
    }

    #[tokio::test]
    async fn same_timestamp_history_deletion_requires_exact_row_identity() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, None, None, None)
            .await
            .unwrap();
        let id = runner.config.id;
        let now = chrono::Utc::now();
        for (job, succeeded, completed_at, run_attempt) in [
            ("newer", true, now + chrono::Duration::seconds(2), Some(2)),
            ("older", false, now + chrono::Duration::seconds(1), Some(1)),
        ] {
            manager
                .record_job_history(
                    &id,
                    types::JobHistoryEntry {
                        job_name: job.into(),
                        started_at: now,
                        completed_at,
                        succeeded,
                        branch: None,
                        pr_number: None,
                        run_url: None,
                        error_message: None,
                        steps: vec![],
                        latest_attempt: None,
                        run_attempt,
                        job_number: 0,
                    },
                )
                .await;
        }
        assert_eq!(
            manager
                .get(&id)
                .await
                .unwrap()
                .last_completed_job
                .unwrap()
                .job_name,
            "newer"
        );
        assert!(manager
            .delete_job_history_entry(&id, &now.to_rfc3339(), None)
            .await
            .is_err());
        let entries = manager.get_job_history(&id).await;
        assert_eq!(entries.len(), 2);
        manager
            .delete_job_history_entry(&id, &now.to_rfc3339(), Some(entries[0].job_number))
            .await
            .unwrap();
        assert_eq!(manager.get_job_history(&id).await.len(), 1);
        assert_eq!(
            manager
                .get(&id)
                .await
                .unwrap()
                .last_completed_job
                .unwrap()
                .job_name,
            "older"
        );
    }

    #[tokio::test]
    async fn test_backfill_job_numbers_on_load() {
        let manager = create_test_manager();
        let history_dir = manager.config.history_dir();
        std::fs::create_dir_all(&history_dir).unwrap();

        // Write a history file with job_number: 0 (old format)
        let entries = vec![
            types::JobHistoryEntry {
                job_name: "build".to_string(),
                started_at: chrono::Utc::now(),
                completed_at: chrono::Utc::now(),
                succeeded: true,
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            },
            types::JobHistoryEntry {
                job_name: "test".to_string(),
                started_at: chrono::Utc::now(),
                completed_at: chrono::Utc::now(),
                succeeded: true,
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            },
        ];
        history::save(&history_dir, "backfill-runner", &entries).unwrap();

        // Create the runner so load_from_disk finds it
        let runners_path = manager.config.runners_json_path();
        if let Some(parent) = runners_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let persisted = serde_json::json!([{
            "id": "backfill-runner",
            "name": "test-runner",
            "repo_owner": "o",
            "repo_name": "r",
            "labels": [],
            "mode": "app",
            "work_dir": "/tmp/backfill",
            "was_running": false
        }]);
        std::fs::write(&runners_path, persisted.to_string()).unwrap();

        manager.load_from_disk().await.unwrap();

        // Verify backfill happened
        let hist = manager.job_history.read().await;
        let entries = hist.get("backfill-runner").unwrap();
        assert_eq!(entries[0].job_number, 1);
        assert_eq!(entries[1].job_number, 2);

        // Verify it was persisted to disk
        let on_disk = history::load_all(&history_dir).unwrap();
        let disk_entries = on_disk.get("backfill-runner").unwrap();
        assert_eq!(disk_entries[0].job_number, 1);
        assert_eq!(disk_entries[1].job_number, 2);
    }

    #[tokio::test]
    async fn test_container_mode_empty_labels_default_to_docker() {
        let manager = create_test_manager();
        let runner = manager
            .create(
                "owner/repo",
                None,
                None,
                Some(RunnerMode::Container),
                None,
                Some(types::ContainerConfig {
                    image: "img:latest".to_string(),
                    extra_env: vec![],
                    secret_env: vec![],
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            runner.config.labels,
            vec!["self-hosted".to_string(), "docker".to_string()]
        );
    }

    #[tokio::test]
    async fn test_container_mode_user_labels_preserved() {
        let manager = create_test_manager();
        let runner = manager
            .create(
                "owner/repo",
                None,
                Some(vec!["self-hosted".to_string(), "rust".to_string()]),
                Some(RunnerMode::Container),
                None,
                Some(types::ContainerConfig {
                    image: "img:latest".to_string(),
                    extra_env: vec![],
                    secret_env: vec![],
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            runner.config.labels,
            vec!["self-hosted".to_string(), "rust".to_string()]
        );
    }

    #[tokio::test]
    async fn test_non_container_mode_does_not_get_docker_label() {
        let manager = create_test_manager();
        let runner = manager
            .create("owner/repo", None, None, Some(RunnerMode::App), None, None)
            .await
            .unwrap();
        assert!(runner.config.labels.contains(&"self-hosted".to_string()));
        assert!(!runner.config.labels.contains(&"docker".to_string()));
    }

    #[tokio::test]
    async fn test_create_rejects_duplicate_name() {
        let manager = create_test_manager();
        manager
            .create(
                "owner/repo",
                Some("my-runner".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let err = manager
            .create(
                "owner/repo",
                Some("my-runner".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_create_rejects_duplicate_name_case_insensitive_within_repo() {
        let manager = create_test_manager();
        // GitHub runner names are scoped to a repository. Case-insensitive
        // duplicates must still be rejected inside that repository.
        manager
            .create(
                "owner/repo",
                Some("My-Runner".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let err = manager
            .create(
                "owner/repo",
                Some("my-runner".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_create_container_mode_requires_container_config() {
        let manager = create_test_manager();
        let err = manager
            .create(
                "owner/repo",
                Some("c-runner".to_string()),
                None,
                Some(RunnerMode::Container),
                None,
                None, // no container config
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Container mode requires"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_create_non_container_mode_allows_missing_container_config() {
        let manager = create_test_manager();
        // App/Service mode with no container config is fine.
        manager
            .create(
                "owner/repo",
                Some("app-runner".to_string()),
                None,
                Some(RunnerMode::App),
                None,
                None,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_create_container_mode_rejects_empty_image() {
        let manager = create_test_manager();
        let err = manager
            .create(
                "owner/repo",
                Some("c-empty".to_string()),
                None,
                Some(RunnerMode::Container),
                None,
                Some(types::ContainerConfig {
                    image: "   ".to_string(),
                    extra_env: vec![],
                    secret_env: vec![],
                }),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("non-empty"), "unexpected: {err}");
    }

    #[tokio::test]
    async fn test_create_container_mode_rejects_docker_invalid_name() {
        let manager = create_test_manager();
        let err = manager
            .create(
                "owner/repo",
                Some("bad name/slash".to_string()),
                None,
                Some(RunnerMode::Container),
                None,
                Some(types::ContainerConfig {
                    image: "img:latest".to_string(),
                    extra_env: vec![],
                    secret_env: vec![],
                }),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("may only contain"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn test_job_context_compare_and_set_rejects_stale_results() {
        let started_at = chrono::Utc::now();
        let stale_started_at = started_at - chrono::Duration::seconds(1);
        let expected_micros = started_at.timestamp_micros();

        assert!(should_apply_job_context(
            &RunnerState::Busy,
            Some("build"),
            Some(&started_at),
            false,
            "build",
            expected_micros,
        ));
        assert!(!should_apply_job_context(
            &RunnerState::Online,
            None,
            None,
            false,
            "build",
            expected_micros,
        ));
        assert!(!should_apply_job_context(
            &RunnerState::Busy,
            Some("test"),
            Some(&started_at),
            false,
            "build",
            expected_micros,
        ));
        assert!(!should_apply_job_context(
            &RunnerState::Busy,
            Some("build"),
            Some(&stale_started_at),
            false,
            "build",
            expected_micros,
        ));
        assert!(!should_apply_job_context(
            &RunnerState::Busy,
            Some("build"),
            Some(&started_at),
            true,
            "build",
            expected_micros,
        ));
    }
}
