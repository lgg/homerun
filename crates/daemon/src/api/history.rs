use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;

use crate::github::GitHubClient;
use crate::runner::types::JobHistoryEntry;
use crate::server::AppState;

pub async fn get_runner_history(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<JobHistoryEntry>>, (StatusCode, String)> {
    // Verify runner exists
    state
        .runner_manager
        .get(&id)
        .await
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("Runner '{id}' not found")))?;

    let history = state.runner_manager.get_job_history(&id).await;
    Ok(Json(history))
}

#[derive(serde::Serialize)]
pub struct HistorySnapshot {
    entries: Vec<JobHistoryEntry>,
    persistence_pending: bool,
}

pub async fn get_history_snapshot(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<HistorySnapshot>, (StatusCode, String)> {
    state.runner_manager.get(&id).await
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("Runner '{id}' not found")))?;
    let (entries, persistence_pending) = state.runner_manager.history_snapshot(&id).await;
    Ok(Json(HistorySnapshot { entries, persistence_pending }))
}

pub async fn clear_runner_history(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    state
        .runner_manager
        .get(&id)
        .await
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("Runner '{id}' not found")))?;

    state
        .runner_manager
        .delete_job_history(&id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct DeleteHistoryEntryRequest {
    pub started_at: String,
    #[serde(default)]
    pub job_number: Option<u32>,
}

pub async fn delete_history_entry(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<DeleteHistoryEntryRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    state
        .runner_manager
        .get(&id)
        .await
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("Runner '{id}' not found")))?;

    state
        .runner_manager
        .delete_job_history_entry(&id, &req.started_at, req.job_number)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct RerunRequest {
    pub run_url: String,
    #[serde(default)]
    pub expected_attempt: Option<u32>,
}

type RunKey = (String, String, u64);
type ApiError = (StatusCode, String);

#[derive(Clone, Default)]
pub(crate) struct RerunGate {
    entries: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<RunKey, GateEntry>>>,
}

#[derive(Default)]
struct GateEntry {
    in_flight: bool,
    last_submitted: Option<(u32, std::time::Instant)>,
}

struct RerunReservation {
    gate: RerunGate,
    key: RunKey,
}

impl RerunGate {
    fn reserve(&self, key: RunKey, attempt: u32) -> Result<RerunReservation, ApiError> {
        let mut entries = self.entries.lock().map_err(|_| (
            StatusCode::INTERNAL_SERVER_ERROR, "Rerun admission unavailable".into(),
        ))?;
        // Bound memory; an uncertain/accepted submission blocks stale attempts
        // for the lifetime of the normal reconciliation window.
        let retention = std::time::Duration::from_secs(24 * 60 * 60);
        entries.retain(|_, entry| entry.in_flight
            || entry.last_submitted.is_some_and(|(_, at)| at.elapsed() < retention));
        if !entries.contains_key(&key) && entries.len() >= 4096 {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "Rerun admission capacity reached".into()));
        }
        let entry = entries.entry(key.clone()).or_default();
        if entry.in_flight || entry.last_submitted.is_some_and(|(previous, _)| attempt <= previous) {
            return Err((StatusCode::CONFLICT, "Workflow attempt already submitted or being checked".into()));
        }
        entry.in_flight = true;
        Ok(RerunReservation { gate: self.clone(), key })
    }
}

impl RerunReservation {
    fn mark_submitted(&self, attempt: u32) -> Result<(), ApiError> {
        let mut entries = self.gate.entries.lock().map_err(|_| (
            StatusCode::INTERNAL_SERVER_ERROR, "Rerun admission unavailable".into(),
        ))?;
        let entry = entries.get_mut(&self.key).ok_or_else(|| (
            StatusCode::INTERNAL_SERVER_ERROR, "Rerun reservation lost".into(),
        ))?;
        entry.last_submitted = Some((attempt, std::time::Instant::now()));
        Ok(())
    }

    fn reject_submission(&self, attempt: u32) {
        if let Ok(mut entries) = self.gate.entries.lock() {
            if let Some(entry) = entries.get_mut(&self.key) {
                if entry.last_submitted.is_some_and(|(previous, _)| previous == attempt) {
                    entry.last_submitted = None;
                }
            }
        }
    }
}

impl Drop for RerunReservation {
    fn drop(&mut self) {
        if let Ok(mut entries) = self.gate.entries.lock() {
            if let Some(entry) = entries.get_mut(&self.key) {
                entry.in_flight = false;
                if entry.last_submitted.is_none() {
                    entries.remove(&self.key);
                }
            }
        }
    }
}

fn positive_decimal_id(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok().filter(|id| *id > 0)
}

/// Extract the numeric run ID from a GitHub Actions run or job URL.
fn parse_run_id(run_url: &str, expected_owner: &str, expected_repo: &str) -> Option<u64> {
    let url = reqwest::Url::parse(run_url).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let parts: Vec<_> = url.path_segments()?.collect();
    let (owner, repo, id) = match parts.as_slice() {
        [owner, repo, "actions", "runs", id] => (*owner, *repo, *id),
        [owner, repo, "actions", "runs", id, "job", job] => {
            positive_decimal_id(job)?;
            (*owner, *repo, *id)
        }
        _ => return None,
    };
    if !owner.eq_ignore_ascii_case(expected_owner) || !repo.eq_ignore_ascii_case(expected_repo) {
        return None;
    }
    positive_decimal_id(id)
}

pub async fn rerun_workflow(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RerunRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let runner = state
        .runner_manager
        .get(&id)
        .await
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("Runner '{id}' not found")))?;

    let run_id = parse_run_id(
        &req.run_url,
        &runner.config.repo_owner,
        &runner.config.repo_name,
    )
    .ok_or_else(|| (StatusCode::BAD_REQUEST, "Invalid run_url".to_string()))?;

    let token = state.auth.token().await.ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            "No auth token available".to_string(),
        )
    })?;

    let gh = GitHubClient::new(Some(token)).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to create GitHub client: {e}"),
        )
    })?;

    let expected = req.expected_attempt.filter(|attempt| *attempt > 0).ok_or_else(|| (
        StatusCode::BAD_REQUEST, "expected_attempt is required".into(),
    ))?;
    let key = (runner.config.repo_owner.to_ascii_lowercase(), runner.config.repo_name.to_ascii_lowercase(), run_id);
    let reservation = state.rerun_gate.reserve(key, expected)?;
    let (status, _, attempt) = gh.get_run_status(&runner.config.repo_owner, &runner.config.repo_name, run_id)
        .await
        .map_err(|error| (StatusCode::BAD_GATEWAY, format!("Cannot confirm current workflow attempt: {error}")))?;
    if status != "completed" || attempt != expected {
        return Err((StatusCode::CONFLICT, "Workflow attempt changed or is not completed".into()));
    }
    // A lost transport response might have accepted the rerun. Record the
    // submission before sending and only clear it for a definitive rejection.
    reservation.mark_submitted(attempt)?;
    if let Err(error) = gh.rerun_workflow(&runner.config.repo_owner, &runner.config.repo_name, run_id).await {
        if error.downcast_ref::<reqwest::Error>().and_then(|e| e.status())
            .is_some_and(|status| status.is_client_error() && status.as_u16() != 408)
        {
            reservation.reject_submission(attempt);
        }
        return Err((StatusCode::BAD_GATEWAY, format!("Failed to confirm re-run workflow: {error}")));
    }

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct RunStatusRequest {
    pub run_url: String,
}

#[derive(Debug, serde::Serialize)]
pub struct RunStatusResponse {
    pub status: String,
    pub conclusion: Option<String>,
    pub run_attempt: u32,
}

pub async fn get_run_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RunStatusRequest>,
) -> Result<Json<RunStatusResponse>, (StatusCode, String)> {
    let runner = state
        .runner_manager
        .get(&id)
        .await
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("Runner '{id}' not found")))?;

    let run_id = parse_run_id(
        &req.run_url,
        &runner.config.repo_owner,
        &runner.config.repo_name,
    )
    .ok_or_else(|| (StatusCode::BAD_REQUEST, "Invalid run_url".to_string()))?;

    let token = state.auth.token().await.ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            "No auth token available".to_string(),
        )
    })?;

    let gh = GitHubClient::new(Some(token)).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to create GitHub client: {e}"),
        )
    })?;

    let (status, conclusion, run_attempt) = gh
        .get_run_status(&runner.config.repo_owner, &runner.config.repo_name, run_id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get run status: {e}"),
            )
        })?;

    Ok(Json(RunStatusResponse {
        status,
        conclusion,
        run_attempt,
    }))
}

#[cfg(test)]
mod tests {
    use crate::server::{create_router, AppState};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::parse_run_id;

    #[test]
    fn rerun_gate_serializes_clients_and_fences_stale_attempts() {
        let gate = super::RerunGate::default();
        let key = ("owner".into(), "repo".into(), 123);
        let first = gate.reserve(key.clone(), 2).unwrap();
        assert_eq!(gate.reserve(key.clone(), 2).err().unwrap().0, StatusCode::CONFLICT);
        first.mark_submitted(2).unwrap();
        drop(first);
        assert_eq!(gate.reserve(key.clone(), 2).err().unwrap().0, StatusCode::CONFLICT);
        let next = gate.reserve(key.clone(), 3).unwrap();
        next.mark_submitted(3).unwrap();
        next.reject_submission(3);
        drop(next);
        assert!(gate.reserve(key, 3).is_ok());
    }

    #[test]
    fn cancelled_preflight_releases_admission() {
        let gate = super::RerunGate::default();
        let key = ("owner".into(), "repo".into(), 123);
        drop(gate.reserve(key.clone(), 1).unwrap());
        assert!(gate.reserve(key, 1).is_ok());
    }

    #[test]
    fn status_response_includes_current_attempt() {
        let response = super::RunStatusResponse {
            status: "completed".into(),
            conclusion: Some("success".into()),
            run_attempt: 3,
        };
        let json = serde_json::to_value(response).unwrap();
        assert_eq!(json["run_attempt"], 3);
    }

    #[test]
    fn test_parse_run_id_simple_url() {
        let url = "https://github.com/owner/repo/actions/runs/12345";
        assert_eq!(parse_run_id(url, "owner", "repo"), Some(12345));
    }

    #[test]
    fn test_parse_run_id_with_job_suffix() {
        let url = "https://github.com/owner/repo/actions/runs/12345/job/67890";
        assert_eq!(parse_run_id(url, "owner", "repo"), Some(12345));
    }

    #[test]
    fn test_parse_run_id_invalid_url() {
        assert_eq!(parse_run_id("not-a-url", "owner", "repo"), None);
    }

    #[test]
    fn rejects_run_ids_from_other_hosts_and_non_action_paths() {
        assert_eq!(
            parse_run_id(
                "https://example.com/owner/repo/actions/runs/123",
                "owner",
                "repo"
            ),
            None
        );
        assert_eq!(
            parse_run_id("https://github.com/owner/repo/runs/123", "owner", "repo"),
            None
        );
        assert_eq!(
            parse_run_id(
                "https://github.com/owner/repo/actions/runs/0",
                "owner",
                "repo"
            ),
            None
        );
        assert_eq!(
            parse_run_id(
                "https://github.com/other/repo/actions/runs/123",
                "owner",
                "repo"
            ),
            None
        );
        assert_eq!(
            parse_run_id(
                "https://github.com/OWNER/REPO/actions/runs/123",
                "owner",
                "repo"
            ),
            Some(123)
        );
    }

    #[test]
    fn rejects_malformed_run_and_job_identifiers() {
        for suffix in [
            "+123",
            "18446744073709551616",
            "123/job/0",
            "123/job/not-a-job",
            "123/job/+456",
            "123/job/18446744073709551616",
            "123/job/456/extra",
        ] {
            let url = format!("https://github.com/owner/repo/actions/runs/{suffix}");
            assert_eq!(parse_run_id(&url, "owner", "repo"), None, "{url}");
        }
    }

    #[test]
    fn test_parse_run_id_no_runs_segment() {
        assert_eq!(
            parse_run_id("https://github.com/owner/repo", "owner", "repo"),
            None
        );
    }

    #[tokio::test]
    async fn test_rerun_runner_not_found() {
        let state = AppState::new_test();
        let app = create_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/runners/nonexistent-id/rerun")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"run_url":"https://github.com/o/r/actions/runs/123"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_rerun_invalid_url() {
        let state = AppState::new_test_authenticated();
        // Create a runner first
        let app = create_router(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/runners")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"repo_full_name":"owner/repo"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let runner: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = runner["config"]["id"].as_str().unwrap();

        let app = create_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/runners/{id}/rerun"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"run_url":"not-a-valid-url"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_run_status_runner_not_found() {
        let state = AppState::new_test();
        let app = create_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/runners/nonexistent-id/run-status")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"run_url":"https://github.com/o/r/actions/runs/123"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_run_status_invalid_url() {
        let state = AppState::new_test_authenticated();
        let app = create_router(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/runners")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"repo_full_name":"owner/repo"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let runner: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = runner["config"]["id"].as_str().unwrap();

        let app = create_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/runners/{id}/run-status"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"run_url":"not-valid"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_history_runner_not_found() {
        let state = AppState::new_test();
        let app = create_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/runners/nonexistent-id/history")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_history_empty_for_new_runner() {
        let state = AppState::new_test_authenticated();

        // Create a runner
        let app = create_router(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/runners")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"repo_full_name":"owner/repo"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let runner: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = runner["config"]["id"].as_str().unwrap();

        // Get history — should be an empty array
        let app = create_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/runners/{id}/history"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let history: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(history.is_array());
        assert_eq!(history.as_array().unwrap().len(), 0);
    }
}
