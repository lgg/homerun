use axum::{
    extract::State,
    http::StatusCode,
    response::sse::{Event, KeepAlive, Sse},
    Json,
};
use futures::stream::StreamExt;
use serde::Deserialize;
use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::github::GitHubClient;
use crate::scanner::persistence::{self, ScanResults};
use crate::scanner::{
    merge_results, scan_local_with_progress, scan_remote_with_progress, DiscoveredRepo,
    ScanOutcome, ScanProgressEvent,
};
use crate::server::AppState;

struct ActiveScan {
    kind: String,
    cancel: CancellationToken,
    committing: bool,
}

#[derive(Default)]
struct ScanRegistry {
    closed: bool,
    active: HashMap<String, ActiveScan>,
}

#[derive(Clone, Default)]
pub struct ScanState {
    active_scans: Arc<Mutex<ScanRegistry>>,
    persistence_lock: Arc<Mutex<()>>,
}

impl ScanState {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn register(
        &self,
        scan_id: String,
        scan_type: &str,
        cancel: CancellationToken,
    ) -> Result<(), (StatusCode, String)> {
        let mut registry = self.active_scans.lock().await;
        if registry.closed {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "Scanner is shutting down".into(),
            ));
        }
        if registry.active.contains_key(&scan_id)
            || registry.active.values().any(|scan| scan.kind == scan_type)
        {
            return Err((
                StatusCode::CONFLICT,
                "A scan of this type or ID is already active".into(),
            ));
        }
        registry.active.insert(
            scan_id,
            ActiveScan {
                kind: scan_type.to_owned(),
                cancel,
                committing: false,
            },
        );
        Ok(())
    }

    pub async fn cancel(&self, scan_id: &str) -> bool {
        let registry = self.active_scans.lock().await;
        match registry.active.get(scan_id) {
            Some(scan) if !scan.committing => {
                scan.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    pub async fn cancel_all(&self) {
        let mut registry = self.active_scans.lock().await;
        registry.closed = true;
        for scan in registry.active.values() {
            if !scan.committing {
                scan.cancel.cancel();
            }
        }
    }

    /// A shutdown aborted after cancelling scans must reopen admission.
    /// Keep cancelled/committing reservations until their original tasks exit;
    /// otherwise an older task could remove a replacement with the same ID.
    pub(crate) async fn reopen_after_aborted_shutdown(&self) {
        self.active_scans.lock().await.closed = false;
    }

    pub async fn wait_for_commits(&self) {
        // cancel_all closes admission before this barrier is used. Any commit
        // admitted earlier keeps the persistence guard until the atomic write
        // finishes; no new commit can begin once the registry is closed.
        let _guard = self.persistence_lock.lock().await;
    }

    async fn begin_commit(&self, scan_id: &str) -> bool {
        let mut registry = self.active_scans.lock().await;
        if registry.closed {
            return false;
        }
        match registry.active.get_mut(scan_id) {
            Some(scan) if !scan.cancel.is_cancelled() && !scan.committing => {
                scan.committing = true;
                true
            }
            _ => false,
        }
    }

    pub async fn remove(&self, scan_id: &str) {
        self.active_scans.lock().await.active.remove(scan_id);
    }

    #[cfg(test)]
    async fn contains(&self, scan_id: &str) -> bool {
        self.active_scans.lock().await.active.contains_key(scan_id)
    }
}

#[derive(Deserialize)]
pub struct LocalScanRequest {
    pub path: PathBuf,
    pub labels: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct RemoteScanRequest {
    pub labels: Option<Vec<String>>,
}

async fn legacy_scan<F, Fut>(
    registry: ScanState,
    kind: &'static str,
    scan: F,
) -> Result<Json<Vec<DiscoveredRepo>>, (StatusCode, String)>
where
    F: FnOnce(String, CancellationToken) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<ScanOutcome>> + Send + 'static,
{
    let id = Uuid::new_v4().to_string();
    let cancel = CancellationToken::new();
    registry.register(id.clone(), kind, cancel.clone()).await?;
    let (mut tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let work = scan(id.clone(), cancel.clone());
        let result = tokio::select! {
            result = work => match result {
                Ok(outcome) if outcome.cancelled || cancel.is_cancelled() => {
                    Err((StatusCode::SERVICE_UNAVAILABLE, "Scan cancelled".to_string()))
                }
                Ok(outcome) if outcome.checked != outcome.total || !outcome.failed_repos.is_empty() => {
                    Err((StatusCode::INTERNAL_SERVER_ERROR, "Scan incomplete".to_string()))
                }
                Ok(outcome) => Ok(Json(outcome.results)),
                Err(error) => Err((StatusCode::INTERNAL_SERVER_ERROR, error.to_string())),
            },
            _ = cancel.cancelled() => Err((StatusCode::SERVICE_UNAVAILABLE, "Scan cancelled".to_string())),
            _ = tx.closed() => {
                cancel.cancel();
                registry.remove(&id).await;
                return;
            }
        };
        registry.remove(&id).await;
        let _ = tx.send(result);
    });
    rx.await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
}

pub async fn scan_local_handler(
    State(state): State<AppState>,
    Json(body): Json<LocalScanRequest>,
) -> Result<Json<Vec<DiscoveredRepo>>, (StatusCode, String)> {
    let labels = match body.labels {
        Some(l) if !l.is_empty() => l,
        _ => state.config.read().await.preferences.scan_labels.clone(),
    };
    legacy_scan(state.scan_state, "local", move |id, cancel| async move {
        scan_local_with_progress(&body.path, &labels, &id, cancel, |_| async { Ok(()) }).await
    })
    .await
}

pub async fn scan_remote_handler(
    State(state): State<AppState>,
    body: Option<Json<RemoteScanRequest>>,
) -> Result<Json<Vec<DiscoveredRepo>>, (StatusCode, String)> {
    let token = state.auth.token().await;
    let client = GitHubClient::new(token).map_err(|e| (StatusCode::UNAUTHORIZED, e.to_string()))?;
    let labels = match body.and_then(|b| b.0.labels).filter(|l| !l.is_empty()) {
        Some(l) => l,
        None => state.config.read().await.preferences.scan_labels.clone(),
    };
    legacy_scan(state.scan_state, "remote", move |id, cancel| async move {
        scan_remote_with_progress(&client, &labels, &id, cancel, |_| async { Ok(()) }).await
    })
    .await
}

#[derive(Deserialize)]
pub struct LocalStreamRequest {
    pub path: PathBuf,
    pub scan_id: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct StreamRequest {
    pub scan_id: Option<String>,
}

fn stream_event(event: ScanProgressEvent) -> Result<Event, Infallible> {
    Ok(Event::default()
        .data(serde_json::to_string(&event).expect("scan progress events must serialize")))
}

async fn persist_scan_outcome(
    state: &ScanState,
    path: &std::path::Path,
    scan_type: &str,
    scan_id: &str,
    outcome: &ScanOutcome,
) -> anyhow::Result<bool> {
    if outcome.cancelled || outcome.checked != outcome.total {
        anyhow::bail!("Incomplete scan; previous results preserved");
    }
    if !outcome.failed_repos.is_empty() {
        anyhow::bail!(
            "Partial scan: {} repository checks failed; previous results preserved",
            outcome.failed_repos.len()
        );
    }
    let _guard = state.persistence_lock.lock().await;
    let existing = persistence::load_scan_results(path)
        .await?
        .unwrap_or(ScanResults {
            last_scan_at: chrono::Utc::now(),
            local_results: Vec::new(),
            remote_results: Vec::new(),
            merged_results: Vec::new(),
        });

    let (local_results, remote_results) = if scan_type == "local" {
        (outcome.results.clone(), existing.remote_results)
    } else {
        (existing.local_results, outcome.results.clone())
    };
    let merged_results = merge_results(local_results.clone(), remote_results.clone());
    // Cancellation and commit admission share the registry lock. Once admitted,
    // a commit is durable work, and cancellation no longer reports success.
    if !state.begin_commit(scan_id).await {
        return Ok(false);
    }
    persistence::save_scan_results(
        path,
        &ScanResults {
            last_scan_at: chrono::Utc::now(),
            local_results,
            remote_results,
            merged_results,
        },
    )
    .await?;
    Ok(true)
}

async fn send_scan_progress(
    tx: &mpsc::Sender<ScanProgressEvent>,
    event: ScanProgressEvent,
) -> anyhow::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(30), tx.send(event))
        .await
        .map_err(|_| anyhow::anyhow!("Scan client is not consuming progress"))?
        .map_err(|_| anyhow::anyhow!("Scan client disconnected"))
}

async fn finish_scan(
    state: &ScanState,
    path: &std::path::Path,
    scan_type: &str,
    scan_id: &str,
    cancel: &CancellationToken,
    result: anyhow::Result<ScanOutcome>,
    tx: &mpsc::Sender<ScanProgressEvent>,
) {
    let event = match result {
        Ok(outcome) if outcome.cancelled || cancel.is_cancelled() => ScanProgressEvent::Cancelled {
            scan_id: scan_id.to_owned(),
            scan_type: scan_type.to_owned(),
            checked: outcome.checked,
            total: outcome.total,
        },
        Ok(outcome) => {
            match persist_scan_outcome(state, path, scan_type, scan_id, &outcome).await {
                Ok(false) => ScanProgressEvent::Cancelled {
                    scan_id: scan_id.to_owned(),
                    scan_type: scan_type.to_owned(),
                    checked: outcome.checked,
                    total: outcome.total,
                },
                Ok(true) => ScanProgressEvent::Done {
                    scan_id: scan_id.to_owned(),
                    scan_type: scan_type.to_owned(),
                    total_found: outcome.results.len(),
                    total_checked: outcome.checked,
                },
                Err(error) => ScanProgressEvent::Failed {
                    scan_id: scan_id.to_owned(),
                    scan_type: scan_type.to_owned(),
                    message: format!("{error:#}"),
                },
            }
        }
        Err(error) => ScanProgressEvent::Failed {
            scan_id: scan_id.to_owned(),
            scan_type: scan_type.to_owned(),
            message: format!("{error:#}"),
        },
    };
    if let Err(error) = send_scan_progress(tx, event).await {
        tracing::debug!(%scan_id, %error, "Cannot deliver terminal scan event");
    }
    state.remove(scan_id).await;
}

pub async fn scan_local_stream(
    State(state): State<AppState>,
    Json(body): Json<LocalStreamRequest>,
) -> Result<Sse<impl futures::stream::Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)>
{
    let labels = state.config.read().await.preferences.scan_labels.clone();
    let results_path = state.config.read().await.scan_results_path();
    let scan_id = body
        .scan_id
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let cancel = CancellationToken::new();
    state
        .scan_state
        .register(scan_id.clone(), "local", cancel.clone())
        .await?;

    let scan_state = state.scan_state.clone();
    let (tx, rx) = mpsc::channel::<ScanProgressEvent>(64);
    let progress_tx = tx.clone();
    let task_scan_id = scan_id.clone();

    tokio::spawn(async move {
        let scan = scan_local_with_progress(
            &body.path,
            &labels,
            &task_scan_id,
            cancel.clone(),
            move |event| {
                let tx = progress_tx.clone();
                async move { send_scan_progress(&tx, event).await }
            },
        );
        let result = tokio::select! {
            result = scan => result,
            _ = tx.closed() => {
                scan_state.remove(&task_scan_id).await;
                return;
            }
        };

        finish_scan(
            &scan_state,
            &results_path,
            "local",
            &task_scan_id,
            &cancel,
            result,
            &tx,
        )
        .await;
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(stream_event);
    let stream = futures::StreamExt::take_until(stream, state.shutdown.cancelled_owned());
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

pub async fn scan_remote_stream(
    State(state): State<AppState>,
    body: Option<Json<StreamRequest>>,
) -> Result<Sse<impl futures::stream::Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)>
{
    let token = state.auth.token().await;
    let client = GitHubClient::new(token).map_err(|e| (StatusCode::UNAUTHORIZED, e.to_string()))?;
    let labels = state.config.read().await.preferences.scan_labels.clone();
    let results_path = state.config.read().await.scan_results_path();
    let scan_id = body
        .and_then(|body| body.0.scan_id)
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let cancel = CancellationToken::new();
    state
        .scan_state
        .register(scan_id.clone(), "remote", cancel.clone())
        .await?;

    let scan_state = state.scan_state.clone();
    let (tx, rx) = mpsc::channel::<ScanProgressEvent>(64);
    let progress_tx = tx.clone();
    let task_scan_id = scan_id.clone();

    tokio::spawn(async move {
        let scan = scan_remote_with_progress(
            &client,
            &labels,
            &task_scan_id,
            cancel.clone(),
            move |event| {
                let tx = progress_tx.clone();
                async move { send_scan_progress(&tx, event).await }
            },
        );
        let result = tokio::select! {
            result = scan => result,
            _ = tx.closed() => {
                scan_state.remove(&task_scan_id).await;
                return;
            }
        };

        finish_scan(
            &scan_state,
            &results_path,
            "remote",
            &task_scan_id,
            &cancel,
            result,
            &tx,
        )
        .await;
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(stream_event);
    let stream = futures::StreamExt::take_until(stream, state.shutdown.cancelled_owned());
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

#[derive(Deserialize)]
pub struct CancelRequest {
    pub scan_id: String,
}

pub async fn cancel_scan(
    State(state): State<AppState>,
    Json(body): Json<CancelRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let cancelled = state.scan_state.cancel(&body.scan_id).await;
    Ok(Json(serde_json::json!({ "cancelled": cancelled })))
}

pub async fn get_scan_results(
    State(state): State<AppState>,
) -> Result<Json<Option<ScanResults>>, (StatusCode, String)> {
    let path = state.config.read().await.scan_results_path();
    let results = persistence::load_scan_results(&path)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(results))
}

#[cfg(test)]
mod tests {
    use super::{persist_scan_outcome, persistence, ScanOutcome, ScanResults, ScanState};
    use crate::server::{create_router, AppState};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    #[tokio::test]
    async fn partial_scan_does_not_overwrite_previous_results() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("scan.json");
        let original = ScanResults {
            last_scan_at: chrono::Utc::now(),
            local_results: Vec::new(),
            remote_results: Vec::new(),
            merged_results: Vec::new(),
        };
        persistence::save_scan_results(&path, &original)
            .await
            .unwrap();
        let before = tokio::fs::read(&path).await.unwrap();
        let outcome = ScanOutcome {
            results: Vec::new(),
            checked: 1,
            total: 1,
            cancelled: false,
            failed_repos: vec!["owner/repo".into()],
        };
        assert!(
            persist_scan_outcome(&ScanState::new(), &path, "local", "partial", &outcome)
                .await
                .is_err()
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), before);
    }

    #[tokio::test]
    async fn cancelled_scan_cannot_commit_and_committing_scan_cannot_be_cancelled() {
        let state = ScanState::new();
        let token = tokio_util::sync::CancellationToken::new();
        state
            .register("first".into(), "local", token)
            .await
            .unwrap();
        assert!(state.cancel("first").await);
        assert!(!state.begin_commit("first").await);
        state.remove("first").await;
        let token = tokio_util::sync::CancellationToken::new();
        state
            .register("second".into(), "local", token)
            .await
            .unwrap();
        assert!(state.begin_commit("second").await);
        assert!(!state.cancel("second").await);
        state.cancel_all().await;
        assert!(state
            .register(
                "third".into(),
                "remote",
                tokio_util::sync::CancellationToken::new()
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn aborted_shutdown_reopens_scan_admission_without_reusing_active_ids() {
        let state = ScanState::new();
        let token = tokio_util::sync::CancellationToken::new();
        state
            .register("old".into(), "local", token.clone())
            .await
            .unwrap();
        state.cancel_all().await;
        state.wait_for_commits().await;
        state.reopen_after_aborted_shutdown().await;
        assert!(token.is_cancelled());
        assert!(!state.begin_commit("old").await);
        assert!(state
            .register(
                "old".into(),
                "remote",
                tokio_util::sync::CancellationToken::new()
            )
            .await
            .is_err());
        assert!(state
            .register(
                "other".into(),
                "local",
                tokio_util::sync::CancellationToken::new()
            )
            .await
            .is_err());
        state.remove("old").await;
        state
            .register(
                "new".into(),
                "local",
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(state.begin_commit("new").await);
    }

    #[tokio::test]
    async fn legacy_scan_shares_admission_and_shutdown_cancellation() {
        let registry = ScanState::new();
        let other = registry.clone();
        let (entered, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(super::legacy_scan(
            registry.clone(),
            "local",
            move |_, _| async move {
                entered.send(()).unwrap();
                std::future::pending::<anyhow::Result<ScanOutcome>>().await
            },
        ));
        ready.await.unwrap();
        let rejected = other
            .register("stream".to_string(), "local", CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(rejected.0, StatusCode::CONFLICT);
        registry.cancel_all().await;
        let result = task.await.unwrap().unwrap_err();
        assert_eq!(result.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(registry.active_scans.lock().await.active.is_empty());
    }

    #[tokio::test]
    async fn test_scan_local_with_temp_dir_returns_ok() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let body = serde_json::json!({ "path": path }).to_string();

        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scan/local")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_scan_local_returns_json_array() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let body = serde_json::json!({ "path": path }).to_string();

        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scan/local")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json.is_array());
    }

    #[tokio::test]
    async fn test_scan_remote_unauthenticated_returns_401() {
        // No token set → GitHubClient::new(None) → UNAUTHORIZED
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scan/remote")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_scan_local_accepts_labels_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let body = serde_json::json!({
            "path": path,
            "labels": ["gpu"]
        })
        .to_string();

        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scan/local")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_scan_local_missing_path_field_returns_error() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scan/local")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        // Missing required `path` field → 422 Unprocessable Entity
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn test_scan_state_registers_and_cancels_by_id() {
        let state = super::ScanState::new();
        let token = tokio_util::sync::CancellationToken::new();
        state
            .register("scan-1".to_string(), "local", token.clone())
            .await
            .unwrap();
        assert!(state
            .register("scan-1".to_string(), "remote", token.clone())
            .await
            .is_err());
        assert!(state
            .register("scan-2".to_string(), "local", token.clone())
            .await
            .is_err());

        assert!(state.contains("scan-1").await);
        assert!(state.cancel("scan-1").await);
        assert!(token.is_cancelled());
        state.remove("scan-1").await;
        assert!(!state.contains("scan-1").await);
    }

    #[tokio::test]
    async fn test_get_scan_results_empty_returns_null() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/scan/results")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json.is_null());
    }
}
