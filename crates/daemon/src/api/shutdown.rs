use axum::{extract::State, http::StatusCode, Json};
use serde_json::json;

use crate::server::AppState;

pub async fn shutdown_daemon(
    State(state): State<AppState>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let installed = state.service.installed().await.map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Cannot inspect daemon service: {error}") })),
        )
    })?;
    shutdown_with_service_status(state, installed).await
}

async fn shutdown_with_service_status(
    state: AppState,
    installed: bool,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    if installed {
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
        state
            .runner_manager
            .wait_for_lifecycle_operations_to_finish()
            .await;
        Ok::<_, anyhow::Error>(permit)
    })
    .await;
    let admitted = match drain {
        Ok(Ok(permit)) => permit,
        outcome => {
            // No runner stop has started. Existing operations retain ownership
            // and the normal lifecycle reservations when admission is reopened.
            state.runner_manager.cancel_shutdown_operation().await;
            state.reopen_mutation_admission();
            match outcome {
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    anyhow::bail!("Timed out draining admitted operations; daemon remains running")
                }
                Ok(Ok(_)) => unreachable!(),
            }
        }
    };

    // An install request admitted before shutdown could have committed
    // after the initial service-status check. Recheck after draining all
    // durable mutations, before stopping any runner.
    if !preserve_services {
        let service = state.service.installed().await;
        let failure = match service {
            Ok(false) => None,
            Ok(true) => Some(anyhow::anyhow!(
                "Daemon service was installed during shutdown admission; daemon remains running"
            )),
            Err(error) => {
                Some(error.context("Cannot confirm daemon service state before shutdown"))
            }
        };
        if let Some(error) = failure {
            state.runner_manager.cancel_shutdown_operation().await;
            state.reopen_mutation_admission();
            drop(admitted);
            return Err(error);
        }
    }

    let runners = state.runner_manager.list().await;
    let mut stop_futures = Vec::new();
    for runner in runners {
        use crate::runner::{state::RunnerState, types::RunnerMode};
        // Only preserve a live runner when the next daemon can reattach
        // and terminate its persisted scope with identity-bound signals.
        if preserve_services
            && runner.config.mode == RunnerMode::Service
            && crate::platform::process::supports_live_native_reattachment()
        {
            continue;
        }
        let active = matches!(
            runner.state,
            RunnerState::Online | RunnerState::Busy | RunnerState::Stopping | RunnerState::Error
        ) || state
            .runner_manager
            .has_active_process(&runner.config.id)
            .await;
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
        drop(admitted);
        for id in stopped
            .into_iter()
            .chain(failures.iter().map(|(id, _)| id.clone()))
        {
            state.runner_manager.schedule_recovery(id);
        }
        let details = failures
            .into_iter()
            .map(|(id, error)| format!("{id}: {error}"))
            .collect::<Vec<_>>();
        anyhow::bail!("Cannot confirm runner termination: {}", details.join("; "));
    }
    state.scan_state.cancel_all().await;
    state.scan_state.wait_for_commits().await;
    state.auth.cancel_pending_attempts().await;
    // Finish producers that already observed completions, including service
    // mode runners that survive shutdown. Hold the barrier until cancellation.
    let history = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        state.runner_manager.drain_history_producers(),
    )
    .await;
    let history = match history {
        Ok(mut barrier) => match state.runner_manager.retry_dirty_history().await {
            Ok(()) => {
                *barrier = true;
                Ok(barrier)
            }
            Err(error) => Err(error.context("Cannot persist job history; daemon remains running")),
        },
        Err(_) => Err(anyhow::anyhow!(
            "Timed out draining history producers; daemon remains running"
        )),
    };
    let _history_barrier = match history {
        Ok(barrier) => barrier,
        Err(error) => {
            state.runner_manager.cancel_shutdown_operation().await;
            state.scan_state.reopen_after_aborted_shutdown().await;
            state.reopen_mutation_admission();
            drop(admitted);
            for id in stopped {
                state.runner_manager.schedule_recovery(id);
            }
            return Err(error);
        }
    };
    state.shutdown.cancel();
    Ok(())
}

/// OS signals and API shutdown share the admission barrier. Service runners
/// may survive an OS-managed restart when identity-bound reattachment is
/// supported. Otherwise stop them cleanly and preserve desired-running intent.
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

    #[tokio::test]
    async fn shutdown_signals_server_without_terminating_test_process() {
        let state = AppState::new_test();
        let shutdown = state.shutdown.clone();
        let (status, body) = shutdown_with_service_status(state, false).await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body.0["active_runners"], 0);
        tokio::time::timeout(std::time::Duration::from_secs(2), shutdown.cancelled())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn shutdown_blocked_when_service_installed() {
        let state = AppState::new_test();
        let shutdown = state.shutdown.clone();
        let (status, body) = shutdown_with_service_status(state.clone(), true)
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        let message = body.0["error"].as_str().unwrap();
        assert!(message.contains("service") || message.contains("launchd"));
        assert!(!shutdown.is_cancelled());

        // Rejection must not leave the lifecycle admission barrier closed.
        let (status, _) = shutdown_with_service_status(state, false).await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        tokio::time::timeout(std::time::Duration::from_secs(2), shutdown.cancelled())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn installed_service_after_initial_check_aborts_before_stopping_runners() {
        let state = AppState::new_test();
        assert!(!state.service.installed().await.unwrap());
        state
            .runner_manager
            .begin_shutdown_operation()
            .await
            .unwrap();
        // Model an install admitted before the mutation barrier closed.
        let axum::Json(installed) = crate::api::service::install_service(State(state.clone()))
            .await
            .unwrap();
        assert_eq!(installed["status"], "installed");
        let error = drain_and_shutdown(&state, false).await.unwrap_err();
        assert!(error.to_string().contains("installed during shutdown"));
        assert!(!state.shutdown.is_cancelled());
        assert!(state.service.installed().await.unwrap());
        // Both lifecycle and ordinary mutation admission must be reopened.
        state
            .runner_manager
            .begin_shutdown_operation()
            .await
            .unwrap();
        state.runner_manager.cancel_shutdown_operation().await;
        let axum::Json(uninstalled) = crate::api::service::uninstall_service(State(state.clone()))
            .await
            .unwrap();
        assert_eq!(uninstalled["status"], "uninstalled");
        let (status, _) = shutdown_with_service_status(state.clone(), false)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            state.shutdown.cancelled(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn duplicate_shutdown_cannot_acquire_lifecycle_admission() {
        let state = AppState::new_test();
        state
            .runner_manager
            .begin_shutdown_operation()
            .await
            .unwrap();
        let (status, _) = shutdown_with_service_status(state.clone(), false)
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(!state.shutdown.is_cancelled());
        state.runner_manager.cancel_shutdown_operation().await;
    }

    #[tokio::test]
    async fn shutdown_http_route_matches_service_status() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let state = AppState::new_test();
        let installed = state.service.installed().await.unwrap();
        let response = crate::server::create_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/daemon/shutdown")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let expected = if installed {
            StatusCode::CONFLICT
        } else {
            StatusCode::ACCEPTED
        };
        assert_eq!(response.status(), expected);
    }
}
