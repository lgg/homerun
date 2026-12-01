use axum::{extract::State, Json};

use crate::metrics::RunnerMetrics;
use crate::runner::docker;
use crate::server::AppState;

pub async fn get_metrics(State(state): State<AppState>) -> Json<serde_json::Value> {
    let runners = state.runner_manager.list().await;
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
        return Json(serde_json::json!({"error": "Metrics collection failed"}));
    };

    // Container-backed runners aren't in the sysinfo process tree — fetch
    // their usage from the Docker stats API instead.
    let container_runners: Vec<_> = runners
        .iter()
        .filter_map(|r| {
            r.container_id
                .as_ref()
                .map(|cid| (r.config.id.clone(), cid.clone()))
        })
        .collect();
    if !container_runners.is_empty() {
        if let Ok(dc) = docker::connect() {
            // Each container_stats is an await round-trip to the Docker daemon;
            // fetch them concurrently so the endpoint's latency doesn't grow
            // linearly with the number of container runners. (The Docker handle
            // is cheap to clone — it's an Arc internally.)
            let stats_futures = container_runners
                .into_iter()
                .map(|(runner_id, container_id)| {
                    let dc = dc.clone();
                    async move {
                        tokio::time::timeout(
                            std::time::Duration::from_secs(3),
                            docker::container_stats(&dc, &container_id),
                        )
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .map(|stats| RunnerMetrics {
                                runner_id,
                                cpu_percent: stats.cpu_percent,
                                memory_bytes: stats.memory_bytes,
                            })
                    }
                });
            let results = futures::future::join_all(stats_futures).await;
            runner_metrics.extend(results.into_iter().flatten());
        }
    }

    Json(serde_json::json!({ "system": system, "runners": runner_metrics, "daemon": daemon }))
}

#[cfg(test)]
mod tests {
    use crate::server::{create_router, AppState};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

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
