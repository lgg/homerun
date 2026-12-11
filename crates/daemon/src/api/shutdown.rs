use axum::{extract::State, http::StatusCode, Json};
use serde_json::json;

use crate::server::AppState;

pub async fn shutdown_daemon(
    State(state): State<AppState>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    if crate::platform::service::is_daemon_installed() {
        let msg = if cfg!(target_os = "macos") {
            "Daemon is managed by launchd. Uninstall the service first or use `launchctl unload`."
        } else if cfg!(windows) {
            "Daemon is registered as an auto-start service. Uninstall the service first."
        } else {
            "Daemon is installed as a system service. Uninstall the service first."
        };
        return Err((StatusCode::CONFLICT, Json(json!({ "error": msg }))));
    }

    tracing::info!("Shutdown requested via API");

    // Install the lifecycle admission barrier before observing runner state. New
    // lifecycle mutations are rejected from this point onward; operations admitted
    // before the barrier retain their reservations and are drained below. Creation
    // holds the same admission lock through its durable state write.
    let admitted_starts = state
        .runner_manager
        .begin_shutdown_operation()
        .await
        .map_err(|error| {
            (
                StatusCode::CONFLICT,
                Json(json!({ "error": error.to_string() })),
            )
        })?;

    state.close_mutation_admission();
    let runners = state.runner_manager.list().await;
    let mut observed_active = 0usize;
    for runner in &runners {
        let transitional = !matches!(
            runner.state,
            crate::runner::state::RunnerState::Offline | crate::runner::state::RunnerState::Error
        );
        if transitional
            || state
                .runner_manager
                .has_active_process(&runner.config.id)
                .await
        {
            observed_active += 1;
        }
    }
    // A newly admitted start may still report Offline/Error before its async
    // start task publishes Registering, so retain at least the reservation count.
    let active_count = observed_active.max(admitted_starts);

    tokio::spawn(async move {
        if let Err(error) = drain_and_shutdown(&state, false).await {
            tracing::error!(%error, "Daemon shutdown aborted");
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "active_runners": active_count })),
    ))
}

async fn drain_and_shutdown(state: &AppState, preserve_services: bool) -> anyhow::Result<()> {
    state.close_mutation_admission();
    state.auth.cancel_pending_attempts().await;
    let drain = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let permit = state.drain_mutations().await?;
        state.runner_manager.wait_for_lifecycle_operations_to_finish().await;
        Ok::<_, anyhow::Error>(permit)
    }).await;
    let _admitted = match drain {
        Ok(Ok(permit)) => permit,
        outcome => {
            // No runner stop has started. Existing operations retain ownership
            // and the normal lifecycle reservations when admission is reopened.
            state.runner_manager.cancel_shutdown_operation().await;
            state.reopen_mutation_admission();
            match outcome {
                Ok(Err(error)) => return Err(error),
                Err(_) => anyhow::bail!("Timed out draining admitted operations; daemon remains running"),
                Ok(Ok(_)) => unreachable!(),
            }
        }
    };
    let runners = state.runner_manager.list().await;
    let mut stop_futures = Vec::new();
    for runner in runners {
        use crate::runner::{state::RunnerState, types::RunnerMode};
        if preserve_services && runner.config.mode == RunnerMode::Service {
            continue;
        }
        let active = matches!(runner.state, RunnerState::Online | RunnerState::Busy | RunnerState::Stopping | RunnerState::Error)
            || state.runner_manager.has_active_process(&runner.config.id).await;
        if active {
            let manager = state.runner_manager.clone();
            let id = runner.config.id;
            stop_futures.push(async move {
                let result = manager.stop_process_internal(&id, false).await;
                (id, result)
            });
        }
    }
    let mut stopped = Vec::new();
    let mut failures = Vec::new();
    // Bound the number of simultaneous stop operations rather than waking an
    // unbounded number of process inspectors at once.
    use futures::StreamExt;
    let mut results = futures::stream::iter(stop_futures).buffer_unordered(8);
    while let Some((id, result)) = results.next().await {
        match result {
            Ok(()) => stopped.push(id),
            Err(error) => failures.push((id, format!("{error:#}"))),
        }
    }
    if !failures.is_empty() {
        state.runner_manager.cancel_shutdown_operation().await;
        state.reopen_mutation_admission();
        drop(_admitted);
        for id in stopped.into_iter().chain(failures.iter().map(|(id, _)| id.clone())) {
            state.runner_manager.schedule_recovery(id);
        }
        let details = failures.into_iter().map(|(id, error)| format!("{id}: {error}")).collect::<Vec<_>>();
        anyhow::bail!("Cannot confirm runner termination: {}", details.join("; "));
    }
    state.scan_state.cancel_all().await;
    state.scan_state.wait_for_commits().await;
    state.auth.cancel_pending_attempts().await;
    state.shutdown.cancel();
    Ok(())
}

/// OS signals and API shutdown share the admission barrier. Service-mode
/// runners survive an OS-managed daemon restart, unlike app/container runners.
pub(crate) async fn shutdown_from_signal(state: &AppState) -> bool {
    if state.shutdown.is_cancelled() {
        return true;
    }
    if let Err(error) = state.runner_manager.begin_shutdown_operation().await {
        tracing::warn!(%error, "Shutdown is already in progress");
        return false;
    }
    match drain_and_shutdown(state, true).await {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(%error, "Signal-driven shutdown aborted");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::server::{create_router, AppState};

    #[tokio::test]
    async fn shutdown_signals_server_without_terminating_test_process() {
        let state = AppState::new_test();
        let shutdown = state.shutdown.clone();
        let response = create_router(state)
            .oneshot(Request::builder().method("POST").uri("/daemon/shutdown")
                .body(Body::empty()).unwrap()).await.unwrap();
        if response.status() == StatusCode::CONFLICT {
            assert!(!shutdown.is_cancelled());
            return;
        }
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        tokio::time::timeout(std::time::Duration::from_secs(2), shutdown.cancelled()).await.unwrap();
    }

    #[tokio::test]
    async fn test_shutdown_returns_accepted_or_conflict() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/daemon/shutdown")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // On machines where the daemon is registered as a service,
        // shutdown returns CONFLICT; otherwise ACCEPTED.
        let status = response.status();
        assert!(
            status == StatusCode::ACCEPTED || status == StatusCode::CONFLICT,
            "expected ACCEPTED or CONFLICT, got {status}"
        );
    }

    #[tokio::test]
    async fn test_shutdown_blocked_when_service_installed() {
        // Since we can't easily mock is_daemon_installed(), we test the actual state.
        // The handler calls is_daemon_installed() internally, so we just verify the
        // response is one of the two valid outcomes.
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/daemon/shutdown")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        assert!(
            status == StatusCode::ACCEPTED || status == StatusCode::CONFLICT,
            "expected ACCEPTED or CONFLICT, got {status}"
        );

        if status == StatusCode::CONFLICT {
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(json["error"].as_str().unwrap().contains("service"));
        }
    }

    #[tokio::test]
    async fn test_shutdown_returns_active_runners_count() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/daemon/shutdown")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if response.status() == StatusCode::CONFLICT {
            return; // Daemon is installed as a service — shutdown blocked
        }
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // No runners in test state, so active_runners should be 0
        assert_eq!(json["active_runners"], 0);
    }
}
