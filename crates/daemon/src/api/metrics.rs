use axum::{extract::State, http::StatusCode, Json};

use crate::metrics::RunnerMetrics;
use crate::runner::docker;
use crate::server::AppState;

fn metrics_unavailable(error: impl std::fmt::Display) -> (StatusCode, String) {
    tracing::warn!(%error, "Cannot collect complete container metrics");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        format!("Container metrics unavailable: {error}"),
    )
}

pub async fn get_metrics(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let mut cache = state.metrics_cache.lock().await;
    if let Some((collected_at, snapshot)) = cache.as_ref() {
        if collected_at.elapsed() < std::time::Duration::from_secs(2) {
            return Ok(Json(snapshot.clone()));
        }
    }
    let container_runners = state.runner_manager.runner_containers().await;
    let runner_pids = state.runner_manager.runner_pids_and_names().await;
    let collector = state.metrics.clone();
    let uptime = state.daemon_start_time.elapsed();
    let daemon_pid = state.daemon_pid;
    let snapshot = tokio::task::spawn_blocking(move || {
        let system = collector.system_snapshot();
        collector.refresh_processes();
        let daemon = collector.daemon_metrics(daemon_pid, uptime, &runner_pids);
        let runner_metrics: Vec<RunnerMetrics> = daemon
            .child_processes
            .iter()
            .map(|child| RunnerMetrics {
                runner_id: child.runner_id.clone(),
                cpu_percent: child.cpu_percent,
                memory_bytes: child.memory_bytes,
            })
            .collect();
        (system, runner_metrics, daemon)
    })
    .await;
    let Ok((system, mut runner_metrics, daemon)) = snapshot else {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Metrics collection failed".to_string(),
        ));
    };

    if !container_runners.is_empty() {
        let dc = docker::connect().map_err(metrics_unavailable)?;
        let stats_futures = container_runners
            .into_iter()
            .map(|(runner_id, container_id)| {
                let dc = dc.clone();
                async move {
                    let stats = tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        docker::container_stats(&dc, &container_id),
                    )
                    .await
                    .map_err(metrics_unavailable)?
                    .map_err(metrics_unavailable)?;
                    Ok::<_, (StatusCode, String)>(RunnerMetrics {
                        runner_id,
                        cpu_percent: stats.cpu_percent,
                        memory_bytes: stats.memory_bytes,
                    })
                }
            });
        // A partial collection must not replace the last complete snapshot.
        use futures::{StreamExt, TryStreamExt};
        let stats: Vec<RunnerMetrics> = futures::stream::iter(stats_futures)
            .buffer_unordered(8)
            .try_collect()
            .await?;
        runner_metrics.extend(stats);
    }

    let snapshot =
        serde_json::json!({ "system": system, "runners": runner_metrics, "daemon": daemon });
    *cache = Some((std::time::Instant::now(), snapshot.clone()));
    Ok(Json(snapshot))
}

#[cfg(test)]
mod tests {
    use crate::server::{create_router, AppState};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[test]
    fn collection_failure_is_not_reported_as_empty_success() {
        let (status, message) = super::metrics_unavailable("Docker stats timed out");
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(message.contains("Docker stats timed out"));
    }

    #[tokio::test]
    async fn test_get_metrics_returns_ok() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_get_metrics_has_system_and_runners_keys() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json.get("system").is_some(),
            "response should have 'system' key"
        );
        assert!(
            json.get("runners").is_some(),
            "response should have 'runners' key"
        );
        assert!(json["runners"].is_array());
        assert!(
            json.get("daemon").is_some(),
            "response should have 'daemon' key"
        );
    }

    #[tokio::test]
    async fn test_get_metrics_system_fields() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let system = &json["system"];
        assert!(system.get("cpu_percent").is_some());
        assert!(system.get("memory_used_bytes").is_some());
        assert!(system.get("memory_total_bytes").is_some());
        assert!(system.get("disk_used_bytes").is_some());
        assert!(system.get("disk_total_bytes").is_some());
    }
}
