use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::api::{service as api_service, updates as api_updates};
#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use axum::{
    routing::{delete, get, patch, post},
    Json, Router,
};
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::RwLock;

use crate::api;
use crate::auth::AuthManager;
use crate::config::Config;
use crate::logging::DaemonLogState;
use crate::metrics::MetricsCollector;
use crate::notifications::NotificationManager;
use crate::runner::RunnerManager;

type MetricsCache = Arc<tokio::sync::Mutex<Option<(std::time::Instant, serde_json::Value)>>>;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<Config>>,
    pub auth: AuthManager,
    pub runner_manager: RunnerManager,
    pub metrics: Arc<MetricsCollector>,
    pub metrics_cache: MetricsCache,
    pub notifications: Arc<NotificationManager>,
    pub daemon_logs: DaemonLogState,
    pub scan_state: crate::api::scanner::ScanState,
    pub(crate) service: api_service::ServiceController,
    pub(crate) rerun_gate: crate::api::history::RerunGate,
    #[cfg(test)]
    pub(crate) rerun_fixture: Option<String>,
    pub daemon_start_time: std::time::Instant,
    pub daemon_pid: u32,
    pub shutdown: tokio_util::sync::CancellationToken,
    mutation_slots: Arc<tokio::sync::Semaphore>,
    mutations_closed: Arc<AtomicBool>,
}

impl AppState {
    pub fn new(config: Config, daemon_logs: DaemonLogState) -> Self {
        let notifications = Arc::new(NotificationManager::with_preferences(
            config.preferences.notify_status_changes,
            config.preferences.notify_job_completions,
        ));
        let auth = AuthManager::new();
        let mut runner_manager = RunnerManager::new(config.clone());
        runner_manager.set_auth_manager(auth.clone());
        Self {
            config: Arc::new(RwLock::new(config)),
            auth,
            runner_manager,
            metrics: Arc::new(MetricsCollector::new()),
            metrics_cache: Arc::new(tokio::sync::Mutex::new(None)),
            notifications,
            daemon_logs,
            scan_state: crate::api::scanner::ScanState::new(),
            service: api_service::ServiceController::default(),
            rerun_gate: crate::api::history::RerunGate::default(),
            #[cfg(test)]
            rerun_fixture: None,
            daemon_start_time: std::time::Instant::now(),
            daemon_pid: std::process::id(),
            shutdown: tokio_util::sync::CancellationToken::new(),
            mutation_slots: Arc::new(tokio::sync::Semaphore::new(32)),
            mutations_closed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn close_mutation_admission(&self) {
        self.mutations_closed.store(true, Ordering::SeqCst);
    }

    pub(crate) fn reopen_mutation_admission(&self) {
        self.mutations_closed.store(false, Ordering::SeqCst);
    }

    pub(crate) async fn drain_mutations(&self) -> Result<tokio::sync::OwnedSemaphorePermit> {
        Ok(self.mutation_slots.clone().acquire_many_owned(32).await?)
    }

    #[cfg(test)]
    pub fn new_test() -> Self {
        let directory = Arc::new(tempfile::tempdir().unwrap());
        let config = Config::with_base_dir(directory.path().join(".homerun"));
        config.ensure_dirs().unwrap();
        let daemon_logs = DaemonLogState::new(&config.log_dir());
        let mut state = Self::new(config, daemon_logs);
        state.runner_manager.retain_test_directory(directory);
        state.service = api_service::ServiceController::test_default();
        state
    }

    /// Create a test AppState with a pre-authenticated AuthManager.
    #[cfg(test)]
    pub fn new_test_authenticated() -> Self {
        let mut state = Self::new_test();
        state.auth = AuthManager::new_test_authenticated();
        state.runner_manager.set_auth_manager(state.auth.clone());
        state
    }
}

/// Once admitted, state-changing HTTP operations own their work independently
/// of the connection. A client timeout cannot drop a persistence transaction
/// or strand a lifecycle reservation. Streaming scans retain their own cancellation.
async fn complete_mutation(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::{
        http::{Method, StatusCode},
        response::IntoResponse,
    };
    let path = request.uri().path();
    let mutation = matches!(
        *request.method(),
        Method::POST | Method::PATCH | Method::PUT | Method::DELETE
    ) && !path.starts_with("/scan/")
        && !path.ends_with("/run-status");
    if !mutation {
        return next.run(request).await;
    }
    if state.shutdown.is_cancelled() || state.mutations_closed.load(Ordering::SeqCst) {
        return (StatusCode::SERVICE_UNAVAILABLE, "Daemon is shutting down").into_response();
    }
    let Ok(permit) = state.mutation_slots.clone().try_acquire_owned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many active operations",
        )
            .into_response();
    };
    match tokio::spawn(async move {
        let _permit = permit;
        if state.shutdown.is_cancelled() || state.mutations_closed.load(Ordering::SeqCst) {
            return (StatusCode::SERVICE_UNAVAILABLE, "Daemon is shutting down").into_response();
        }
        next.run(request).await
    })
    .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "State-changing request task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Operation result is unknown",
            )
                .into_response()
        }
    }
}

pub fn create_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/auth/token", post(api::auth::login_with_token))
        .route("/auth", delete(api::auth::logout))
        .route("/auth/status", get(api::auth::status))
        .route("/auth/device", post(api::auth::start_device_flow))
        .route("/auth/device/poll", post(api::auth::poll_device_flow))
        .route("/repos", get(api::repos::list_repos))
        .route(
            "/runners",
            get(api::runners::list_runners).post(api::runners::create_runner),
        )
        .route(
            "/runners/{id}",
            get(api::runners::get_runner)
                .patch(api::runners::update_runner)
                .delete(api::runners::delete_runner),
        )
        .route("/runners/{id}/start", post(api::runners::start_runner))
        .route("/runners/{id}/stop", post(api::runners::stop_runner))
        .route("/runners/{id}/restart", post(api::runners::restart_runner))
        .route("/runners/batch", post(api::groups::create_batch))
        .route(
            "/runners/groups/{group_id}/start",
            post(api::groups::start_group),
        )
        .route(
            "/runners/groups/{group_id}/stop",
            post(api::groups::stop_group),
        )
        .route(
            "/runners/groups/{group_id}/restart",
            post(api::groups::restart_group),
        )
        .route(
            "/runners/groups/{group_id}",
            patch(api::groups::scale_group).delete(api::groups::delete_group),
        )
        .route(
            "/runners/{id}/history",
            get(api::history::get_runner_history).delete(api::history::clear_runner_history),
        )
        .route(
            "/runners/{id}/history/snapshot",
            get(api::history::get_history_snapshot),
        )
        .route(
            "/runners/{id}/history/entry",
            delete(api::history::delete_history_entry),
        )
        .route("/runners/{id}/rerun", post(api::history::rerun_workflow))
        .route(
            "/runners/{id}/run-status",
            post(api::history::get_run_status),
        )
        .route("/runners/{id}/logs", get(api::logs::stream_logs))
        .route("/runners/{id}/logs/recent", get(api::logs::recent_logs))
        .route("/runners/{id}/steps", get(api::steps::get_steps))
        .route(
            "/runners/{id}/steps/{step_number}/logs",
            get(api::steps::get_step_logs),
        )
        .route("/daemon/logs", get(api::daemon_logs::stream_daemon_logs))
        .route(
            "/daemon/logs/recent",
            get(api::daemon_logs::recent_daemon_logs),
        )
        .route("/events", get(api::events::events_ws))
        .route("/metrics", get(api::metrics::get_metrics))
        .route("/scan/local", post(api::scanner::scan_local_handler))
        .route("/scan/remote", post(api::scanner::scan_remote_handler))
        .route("/scan/local/stream", post(api::scanner::scan_local_stream))
        .route(
            "/scan/remote/stream",
            post(api::scanner::scan_remote_stream),
        )
        .route("/scan/cancel", post(api::scanner::cancel_scan))
        .route("/scan/results", get(api::scanner::get_scan_results))
        .route("/service/install", post(api_service::install_service))
        .route("/service/uninstall", post(api_service::uninstall_service))
        .route("/service/status", get(api_service::service_status))
        .route("/updates/check", get(api_updates::check_updates))
        .route("/system/docker-status", get(api::system::docker_status))
        .route(
            "/system/container-secrets/{name}",
            axum::routing::put(api::system::put_container_secret)
                .delete(api::system::delete_container_secret),
        )
        .route(
            "/preferences",
            get(api::preferences::get_preferences)
                .put(api::preferences::update_preferences)
                .patch(api::preferences::patch_preferences),
        )
        .route("/daemon/shutdown", post(api::shutdown::shutdown_daemon))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            complete_mutation,
        ))
        .with_state(state)
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
    }))
}

pub struct DaemonInstanceLock {
    _file: std::fs::File,
}

pub fn acquire_instance_lock(config: &Config) -> Result<DaemonInstanceLock> {
    // Acquire ownership before opening or rotating logs as well as restoring state.
    // The persistent lock file is never unlinked, so contenders lock the same inode.
    let lock_path = config.config_path().with_extension("daemon.lock");
    let daemon_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    daemon_lock
        .try_lock()
        .map_err(|error| anyhow::anyhow!("Cannot acquire daemon instance lock: {error}"))?;
    Ok(DaemonInstanceLock { _file: daemon_lock })
}

#[cfg(unix)]
fn socket_identity(path: &std::path::Path) -> Result<Option<(u64, u64)>> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            anyhow::ensure!(
                meta.file_type().is_socket(),
                "IPC path is not a Unix socket: {}",
                path.display()
            );
            Ok(Some((meta.dev(), meta.ino())))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn remove_owned_socket(path: &std::path::Path, expected: (u64, u64)) -> Result<()> {
    match socket_identity(path)? {
        None => Ok(()),
        Some(current) if current == expected => Ok(std::fs::remove_file(path)?),
        Some(_) => anyhow::bail!("IPC socket identity changed; refusing removal"),
    }
}

#[cfg(unix)]
async fn prepare_unix_socket(path: &std::path::Path) -> Result<()> {
    if let Some(identity) = socket_identity(path)? {
        match tokio::net::UnixStream::connect(path).await {
            Ok(_) => anyhow::bail!("Daemon IPC endpoint is already active"),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                remove_owned_socket(path, identity)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Packaged-runtime acceptance check. The directory must be new and the
/// endpoint is isolated from the real daemon, credential store and services.
pub async fn package_smoke(directory: std::path::PathBuf) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    std::fs::create_dir(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    let config = Config::with_base_dir(directory);
    config.ensure_dirs()?;
    let _instance = acquire_instance_lock(&config)?;
    config.save(&config.config_path())?;
    anyhow::ensure!(
        Config::load(&config.config_path())? == config,
        "Packaged configuration roundtrip failed"
    );
    let state = AppState::new(config.clone(), DaemonLogState::new(&config.log_dir()));
    state.runner_manager.load_from_disk().await?;
    anyhow::ensure!(
        state.runner_manager.list().await.is_empty(),
        "Isolated smoke runner state is not empty"
    );
    let router = Router::new().route("/health", get(health));
    #[cfg(unix)]
    let (listener, socket) = {
        let path = config.socket_path();
        let listener = UnixListener::bind(&path)?;
        (listener, path)
    };
    #[cfg(windows)]
    let (listener, pipe) = {
        let name = format!(
            "{}-package-smoke-{}",
            config.pipe_name()?,
            uuid::Uuid::new_v4()
        );
        (
            crate::platform::ipc::named_pipe::NamedPipeListener::bind(&name)?,
            name,
        )
    };
    let stop = tokio_util::sync::CancellationToken::new();
    let stop_server = stop.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(stop_server.cancelled_owned())
            .await
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        #[cfg(unix)]
        let mut connection = tokio::net::UnixStream::connect(&socket).await?;
        #[cfg(windows)]
        let mut connection = tokio::net::windows::named_pipe::ClientOptions::new().open(&pipe)?;
        connection
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut bytes = Vec::new();
        (&mut connection)
            .take(16 * 1024)
            .read_to_end(&mut bytes)
            .await?;
        let response = String::from_utf8(bytes)?;
        let (header, body) = response
            .split_once("\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("Invalid IPC response"))?;
        anyhow::ensure!(
            header.starts_with("HTTP/1.1 200 "),
            "Packaged health request failed"
        );
        let body: serde_json::Value = serde_json::from_str(body)?;
        anyhow::ensure!(
            body["status"] == "ok"
                && body["version"] == env!("CARGO_PKG_VERSION")
                && body["pid"] == std::process::id(),
            "Packaged health identity mismatch"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
    #[cfg(unix)]
    std::fs::remove_file(socket)?;
    result.map_err(|_| anyhow::anyhow!("Packaged smoke server did not stop"))???;
    outcome.map_err(|_| anyhow::anyhow!("Packaged IPC health check timed out"))??;
    println!(
        "HomeRun package smoke passed: {}",
        env!("CARGO_PKG_VERSION")
    );
    Ok(())
}

pub async fn serve(
    config: Config,
    daemon_logs: DaemonLogState,
    _instance: &DaemonInstanceLock,
) -> Result<()> {
    // --- Platform-specific: extract IPC address & check for running daemon ---

    #[cfg(unix)]
    let socket_path = config.socket_path();

    #[cfg(unix)]
    prepare_unix_socket(&socket_path).await?;

    #[cfg(windows)]
    let pipe_name = config.pipe_name()?;

    #[cfg(windows)]
    {
        if crate::platform::ipc::is_daemon_reachable(&pipe_name).await {
            anyhow::bail!(
                "Daemon already running (pipe {} is active). Stop the existing daemon first.",
                pipe_name
            );
        }
    }

    #[cfg(unix)]
    let (listener, owned_socket) = {
        use std::os::unix::fs::PermissionsExt;
        let listener = UnixListener::bind(&socket_path)?;
        let identity = socket_identity(&socket_path)?.context("Bound IPC socket disappeared")?;
        if let Err(error) =
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
        {
            if let Err(cleanup) = remove_owned_socket(&socket_path, identity) {
                tracing::warn!(%cleanup, "Cannot remove unsecured IPC socket");
            }
            return Err(error.into());
        }
        (listener, identity)
    };
    #[cfg(windows)]
    let listener = crate::platform::ipc::named_pipe::NamedPipeListener::bind(&pipe_name)?;

    // --- Shared business logic: state, auth, runner restoration ---

    let state = AppState::new(config, daemon_logs);

    // Restore auth token from credential store
    if let Err(e) = state.auth.try_restore().await {
        tracing::warn!("Failed to restore auth from the credential store: {}", e);
    }

    // Load persisted runner configs from disk.
    // Returns IDs of runners that were previously running but whose process is dead.
    // Runners whose process is still alive are reattached automatically.
    let need_restart = state.runner_manager.load_from_disk().await?;

    // Monitor reattached runners (still-alive orphaned processes)
    {
        let runners = state.runner_manager.list().await;
        for runner in &runners {
            if runner.state == crate::runner::state::RunnerState::Online {
                if let Some(pid) = runner.pid {
                    tracing::info!(
                        "Reattached to running process for {} (PID {})",
                        runner.config.name,
                        pid
                    );
                    state
                        .runner_manager
                        .monitor_orphaned_process(&runner.config.id, pid)
                        .await;
                }
            }
        }
    }

    // Restore previously-running runners (dead processes) if preference is enabled
    let restore = state
        .config
        .read()
        .await
        .preferences
        .start_runners_on_launch;
    if restore && !need_restart.is_empty() {
        let token = state.auth.token().await;
        tracing::info!(
            "Restoring {} previously-running runner(s)",
            need_restart.len()
        );
        if token.is_none() {
            tracing::warn!(
                "Cannot restore runners immediately: no auth token is available; recovery will retry after sign-in"
            );
        }

        for runner_id in need_restart {
            let manager = state.runner_manager.clone();
            if let Some(token) = token.clone() {
                tokio::spawn(async move {
                    if let Err(error) = manager.begin_start_operation(&runner_id).await {
                        tracing::warn!(
                            runner = %runner_id,
                            error = %error,
                            "Startup restore deferred by another lifecycle operation"
                        );
                        manager.schedule_recovery(runner_id);
                        return;
                    }

                    if let Err(error) = manager.start_existing_reserved(&runner_id, &token).await {
                        tracing::error!(
                            runner = %runner_id,
                            error = %error,
                            "Failed to restore runner"
                        );
                        let _ = manager
                            .update_state_with_error(
                                &runner_id,
                                crate::runner::state::RunnerState::Error,
                                Some(format!("{error:#}")),
                            )
                            .await;
                        manager.schedule_recovery(runner_id.clone());
                    }
                    manager.finish_start_operation(&runner_id).await;
                });
            } else {
                manager.schedule_recovery(runner_id);
            }
        }
    }

    // Start background poller for job context (branch/PR info)
    state.runner_manager.start_job_context_poller();

    let shutdown_state = state.clone();
    let mutation_slots = state.mutation_slots.clone();
    let app = create_router(state);

    // --- Serve and drain connections ---

    #[cfg(unix)]
    {
        tracing::info!("Listening on Unix socket: {}", socket_path.display());

        let listener = crate::platform::ipc::unix_socket::SameUserUnixListener::new(listener);
        let server = axum::serve(listener, app);

        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let shutdown_signal = async move {
            loop {
                tokio::select! {
                    _ = shutdown_state.shutdown.cancelled() => break,
                    signal = sigterm.recv() => {
                        if signal.is_none() {
                            tracing::warn!("SIGTERM handler closed");
                            shutdown_state.shutdown.cancelled().await;
                            break;
                        }
                    }
                    signal = tokio::signal::ctrl_c() => {
                        if let Err(error) = signal {
                            tracing::error!(%error, "Ctrl-C handler failed");
                            shutdown_state.shutdown.cancelled().await;
                            break;
                        }
                    }
                }
                if api::shutdown::shutdown_from_signal(&shutdown_state).await {
                    break;
                }
            }
        };

        server.with_graceful_shutdown(shutdown_signal).await?;

        if let Err(error) = remove_owned_socket(&socket_path, owned_socket) {
            tracing::warn!(%error, "Cannot remove daemon socket");
        }
    }

    #[cfg(windows)]
    {
        tracing::info!("Listening on named pipe: {}", pipe_name);

        let server = axum::serve(listener, app);

        let shutdown_signal = async move {
            loop {
                tokio::select! {
                    _ = shutdown_state.shutdown.cancelled() => break,
                    signal = tokio::signal::ctrl_c() => {
                        if let Err(error) = signal {
                            tracing::error!(%error, "Ctrl-C handler failed");
                            shutdown_state.shutdown.cancelled().await;
                            break;
                        }
                    }
                }
                if api::shutdown::shutdown_from_signal(&shutdown_state).await {
                    break;
                }
            }
        };

        server.with_graceful_shutdown(shutdown_signal).await?;

        // Named pipes are kernel objects — no file cleanup needed.
    }

    // A disconnected client may have left an admitted mutation running.
    // Wait for its owned task before dropping the instance lock and runtime.
    let _drained = mutation_slots.acquire_many_owned(32).await?;
    tracing::info!("Daemon shut down gracefully");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_socket_cleanup_refuses_live_files_and_replaced_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        std::fs::write(&path, "preserve").unwrap();
        assert!(prepare_unix_socket(&path).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "preserve");
        std::fs::remove_file(&path).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        let owned = socket_identity(&path).unwrap().unwrap();
        assert!(prepare_unix_socket(&path).await.is_err());
        assert_eq!(socket_identity(&path).unwrap(), Some(owned));
        drop(listener);
        prepare_unix_socket(&path).await.unwrap();
        assert!(!path.exists());
        let replacement = UnixListener::bind(&path).unwrap();
        let actual = socket_identity(&path).unwrap().unwrap();
        assert!(remove_owned_socket(&path, (actual.0, actual.1.wrapping_add(1))).is_err());
        assert_eq!(socket_identity(&path).unwrap(), Some(actual));
        drop(replacement);
    }

    #[tokio::test]
    async fn closed_admission_rejects_mutations_without_invoking_handler() {
        use axum::{body::Body, http::Request, routing::post};
        use tower::ServiceExt;
        let state = AppState::new_test();
        state.close_mutation_admission();
        let invoked = Arc::new(AtomicBool::new(false));
        let handler_invoked = invoked.clone();
        let app = Router::new()
            .route(
                "/mutation",
                post(move || {
                    let handler_invoked = handler_invoked.clone();
                    async move {
                        handler_invoked.store(true, Ordering::SeqCst);
                    }
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                state,
                complete_mutation,
            ));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mutation")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!invoked.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn disconnected_mutation_keeps_its_owned_task() {
        use axum::{body::Body, http::Request, routing::post};
        use tower::ServiceExt;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let completed = Arc::new(tokio::sync::Notify::new());
        let state = AppState::new_test();
        let handler = {
            let entered = entered.clone();
            let release = release.clone();
            let completed = completed.clone();
            move || {
                let entered = entered.clone();
                let release = release.clone();
                let completed = completed.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    completed.notify_one();
                }
            }
        };
        let app = Router::new().route("/mutation", post(handler)).layer(
            axum::middleware::from_fn_with_state(state, complete_mutation),
        );
        let request = tokio::spawn(
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mutation")
                    .body(Body::empty())
                    .unwrap(),
            ),
        );
        entered.notified().await;
        request.abort();
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), completed.notified())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_health_endpoint() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_health_endpoint_contains_status_ok() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["status"], "ok");
        assert!(json.get("version").is_some());
    }

    #[tokio::test]
    async fn test_auth_status_unauthenticated() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/auth/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["authenticated"] == false);
        assert!(json["user"].is_null());
    }

    #[tokio::test]
    async fn test_unknown_route_returns_404() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/nonexistent-route")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_health_includes_pid() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            json["pid"].is_number(),
            "pid should be a number in health response"
        );
    }

    #[tokio::test]
    async fn test_app_state_new_test_creates_valid_state() {
        let state = AppState::new_test();
        // Verify the state has sensible defaults
        assert!(!state.auth.status().await.authenticated);
        let runners = state.runner_manager.list().await;
        assert!(runners.is_empty());
    }
}

#[cfg(test)]
#[tokio::test]
async fn fixture_directory_lives_until_last_manager_clone() {
    let state = AppState::new_test();
    let base = state.config.read().await.base_dir().to_path_buf();
    let manager = state.runner_manager.clone();
    assert!(base.exists());
    drop(state);
    assert!(base.exists());
    drop(manager);
    assert!(!base.exists());
}
