use tauri::State;

use crate::client::{
    AuthStatus, BatchCreateResponse, CreateBatchRequest, CreateRunnerRequest, DaemonLogEntry,
    DeviceFlowResponse, DiscoveredRepo, DockerStatusResponse, GroupActionResponse, JobHistoryEntry,
    LogEntry, MetricsResponse, Preferences, RepoInfo, RunStatusResponse, RunnerInfo,
    ScaleGroupResponse, ScanResults, StepLogsResponse, StepsResponse,
};
use crate::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownErrorDisposition {
    ServiceManaged,
    AlreadyStopped,
    Fatal,
}

fn classify_shutdown_error(message: &str, endpoint_present: bool) -> ShutdownErrorDisposition {
    if message.contains("launchd")
        || message.contains("Uninstall the service")
        || message.contains("auto-start service")
        || message.contains("system service")
    {
        ShutdownErrorDisposition::ServiceManaged
    } else if endpoint_present {
        ShutdownErrorDisposition::Fatal
    } else {
        ShutdownErrorDisposition::AlreadyStopped
    }
}

// Serialize lifecycle commands from all desktop windows, including startup.
pub(crate) static DAEMON_LIFECYCLE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) async fn do_start_daemon(
    app_handle: tauri::AppHandle,
    client: crate::client::DaemonClient,
) -> Result<bool, String> {
    use std::time::Duration;
    use tauri_plugin_shell::{process::CommandEvent, ShellExt};

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    if !matches!(
        tokio::time::timeout_at(deadline, client.may_start_daemon()).await,
        Ok(true)
    ) {
        return match tokio::time::timeout_at(deadline, client.health()).await {
            Ok(Ok(_)) => Err("Daemon is already running".into()),
            _ => Err(
                "Daemon IPC is present or inaccessible; startup not attempted, refresh health"
                    .into(),
            ),
        };
    }

    let sidecar = app_handle
        .shell()
        .sidecar("homerund")
        .map_err(|e| format!("Failed to find sidecar: {e}"))?;

    let (mut events, _child) = sidecar
        .spawn()
        .map_err(|e| format!("Failed to spawn daemon: {e}"))?;

    // Keep draining sidecar events for its lifetime without buffering
    // output or retaining raw lines that may contain sensitive details.
    let (exit_tx, mut exit_rx) = tokio::sync::watch::channel(None::<String>);
    tauri::async_runtime::spawn(async move {
        while let Some(event) = events.recv().await {
            if let CommandEvent::Terminated(payload) = event {
                drop(exit_tx.send_replace(Some(format!(
                    "Daemon exited before startup confirmation (code {:?}, signal {:?})",
                    payload.code, payload.signal
                ))));
                return;
            }
        }
        drop(exit_tx.send_replace(Some(
            "Daemon event channel closed; startup unconfirmed".into(),
        )));
    });

    loop {
        let probe_deadline = deadline.min(tokio::time::Instant::now() + Duration::from_millis(500));
        if matches!(
            tokio::time::timeout_at(probe_deadline, client.health()).await,
            Ok(Ok(_))
        ) {
            return Ok(true);
        }
        if let Some(message) = exit_rx.borrow_and_update().clone() {
            return Err(message);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(
                "Daemon startup not confirmed within 5 seconds; refresh health before retrying — check logs at ~/.homerun/logs/"
                    .to_string(),
            );
        }
        tokio::time::sleep_until(
            deadline.min(tokio::time::Instant::now() + Duration::from_millis(200)),
        )
        .await;
    }
}

#[tauri::command]
pub async fn start_daemon(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let _lifecycle = DAEMON_LIFECYCLE.lock().await;
    let client = state.client.lock().await.clone_connection();
    do_start_daemon(app_handle, client).await
}

/// Helper: stop the daemon (not a Tauri command — avoids State<> lifetime issues)
async fn remove_startup_service(
    _app: &tauri::AppHandle,
    client: &crate::client::DaemonClient,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use tauri_plugin_shell::ShellExt;
        let _ = client;
        let command = _app
            .shell()
            .sidecar("homerund")
            .map_err(|error| error.to_string())?
            .args(["--uninstall-service"]);
        let output = tokio::time::timeout(std::time::Duration::from_secs(320), command.output())
            .await
            .map_err(|_| {
                "LaunchAgent removal not confirmed; inspect status before retrying".to_owned()
            })?
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "LaunchAgent removal failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    client.uninstall_service().await
}

async fn do_stop_daemon(
    app: &tauri::AppHandle,
    client: crate::client::DaemonClient,
) -> Result<bool, String> {
    let active_runners = match client.shutdown().await {
        Ok(count) => count,
        Err(error) => {
            let message = error.to_string();
            match classify_shutdown_error(&message, client.socket_exists()) {
                ShutdownErrorDisposition::ServiceManaged => {
                    let retry_client = client.clone_connection();
                    remove_startup_service(app, &retry_client)
                        .await
                        .map_err(|error| {
                            format!("Failed to uninstall daemon startup service: {error}")
                        })?;
                    match retry_client.shutdown().await {
                        Ok(count) => count,
                        Err(retry_error) => {
                            let retry_message = retry_error.to_string();
                            if classify_shutdown_error(&retry_message, retry_client.socket_exists())
                                == ShutdownErrorDisposition::AlreadyStopped
                            {
                                return Ok(true);
                            }
                            return Err(format!(
                                "Failed to stop daemon after uninstalling startup service: {retry_message}"
                            ));
                        }
                    }
                }
                ShutdownErrorDisposition::AlreadyStopped => return Ok(true),
                ShutdownErrorDisposition::Fatal => {
                    return Err(format!("Failed to stop daemon: {message}"));
                }
            }
        }
    };

    let timeout_secs: u64 = 5 + if active_runners > 0 { 15 } else { 0 };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        if !client.socket_exists() {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Daemon shutdown could not be confirmed before the deadline".to_string());
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

#[tauri::command]
pub async fn stop_daemon(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let _lifecycle = DAEMON_LIFECYCLE.lock().await;
    let client = state.client.lock().await.clone_connection();
    do_stop_daemon(&app_handle, client).await
}

#[tauri::command]
pub async fn restart_daemon(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let _lifecycle = DAEMON_LIFECYCLE.lock().await;
    let client = state.client.lock().await.clone_connection();
    do_stop_daemon(&app_handle, client.clone_connection()).await?;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    do_start_daemon(app_handle, client).await
}

#[tauri::command]
pub async fn health_check(state: State<'_, AppState>) -> Result<bool, String> {
    // Use a fresh client to avoid mutex contention with other commands
    // that may be hanging when the daemon is down.
    let check_client = state.client.lock().await.clone_connection();
    match tokio::time::timeout(std::time::Duration::from_secs(2), check_client.health()).await {
        Ok(Ok(_)) => Ok(true),
        _ => Ok(false),
    }
}

#[tauri::command]
pub async fn list_runners(state: State<'_, AppState>) -> Result<Vec<RunnerInfo>, String> {
    let client = state.client.lock().await.clone_connection();
    client.list_runners().await
}

#[tauri::command]
pub async fn create_runner(
    state: State<'_, AppState>,
    req: CreateRunnerRequest,
) -> Result<RunnerInfo, String> {
    let client = state.client.lock().await.clone_connection();
    client.create_runner(&req).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn update_runner_display_name(
    state: State<'_, AppState>,
    id: String,
    display_name: Option<String>,
) -> Result<RunnerInfo, String> {
    let client = state.client.lock().await.clone_connection();
    client
        .update_runner_display_name(&id, display_name.as_deref())
        .await
}

#[tauri::command]
pub async fn delete_runner(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let client = state.client.lock().await.clone_connection();
    client.delete_runner(&id).await
}

#[tauri::command]
pub async fn start_runner(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let client = state.client.lock().await.clone_connection();
    client.start_runner(&id).await
}

#[tauri::command]
pub async fn stop_runner(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let client = state.client.lock().await.clone_connection();
    client.stop_runner(&id).await
}

#[tauri::command]
pub async fn restart_runner(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let client = state.client.lock().await.clone_connection();
    client.restart_runner(&id).await
}

#[tauri::command]
pub async fn auth_status(state: State<'_, AppState>) -> Result<AuthStatus, String> {
    let client = state.client.lock().await.clone_connection();
    client.auth_status().await
}

#[tauri::command]
pub async fn login_with_token(
    state: State<'_, AppState>,
    token: String,
) -> Result<AuthStatus, String> {
    let client = state.client.lock().await.clone_connection();
    client.login_with_token(&token).await
}

#[tauri::command]
pub async fn logout(state: State<'_, AppState>) -> Result<(), String> {
    let client = state.client.lock().await.clone_connection();
    client.logout().await
}

#[tauri::command]
pub async fn list_repos(state: State<'_, AppState>) -> Result<Vec<RepoInfo>, String> {
    let client = state.client.lock().await.clone_connection();
    client.list_repos().await
}

#[tauri::command]
pub async fn get_metrics(state: State<'_, AppState>) -> Result<MetricsResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.get_metrics().await
}

#[tauri::command]
pub async fn docker_status(state: State<'_, AppState>) -> Result<DockerStatusResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.docker_status().await
}

#[tauri::command]
pub async fn start_device_flow(state: State<'_, AppState>) -> Result<DeviceFlowResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.start_device_flow().await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn poll_device_flow(
    state: State<'_, AppState>,
    device_code: String,
    interval: u64,
) -> Result<AuthStatus, String> {
    // Clone connection info, then drop the lock immediately so other commands
    // are not blocked during the long-running poll.
    let poll_client = state.client.lock().await.clone_connection();
    poll_client.poll_device_flow(&device_code, interval).await
}

/// Check whether the daemon socket file exists (fast, no network call).
#[tauri::command]
pub async fn daemon_available(state: State<'_, AppState>) -> Result<bool, String> {
    let client = state.client.lock().await.clone_connection();
    Ok(client.socket_exists())
}

#[tauri::command]
pub async fn service_status(state: State<'_, AppState>) -> Result<bool, String> {
    let client = state.client.lock().await.clone_connection();
    client.service_status().await
}

#[tauri::command]
pub async fn install_service(state: State<'_, AppState>) -> Result<(), String> {
    let client = state.client.lock().await.clone_connection();
    client.install_service().await
}

#[tauri::command]
pub async fn uninstall_service(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _lifecycle = DAEMON_LIFECYCLE.lock().await;
    let client = state.client.lock().await.clone_connection();
    remove_startup_service(&app_handle, &client).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_runner_logs(
    state: State<'_, AppState>,
    runner_id: String,
) -> Result<Vec<LogEntry>, String> {
    let client = state.client.lock().await.clone_connection();
    client.get_runner_logs(&runner_id).await
}

#[tauri::command]
pub async fn create_batch(
    state: State<'_, AppState>,
    req: CreateBatchRequest,
) -> Result<BatchCreateResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.create_batch(&req).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn start_group(
    state: State<'_, AppState>,
    group_id: String,
) -> Result<GroupActionResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.start_group(&group_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn stop_group(
    state: State<'_, AppState>,
    group_id: String,
) -> Result<GroupActionResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.stop_group(&group_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn restart_group(
    state: State<'_, AppState>,
    group_id: String,
) -> Result<GroupActionResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.restart_group(&group_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn delete_group(
    state: State<'_, AppState>,
    group_id: String,
) -> Result<GroupActionResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.delete_group(&group_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn scale_group(
    state: State<'_, AppState>,
    group_id: String,
    count: u8,
) -> Result<ScaleGroupResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.scale_group(&group_id, count).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_preferences(state: State<'_, AppState>) -> Result<Preferences, String> {
    let client = state.client.lock().await.clone_connection();
    client.get_preferences().await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn update_preferences(
    state: State<'_, AppState>,
    prefs: serde_json::Value,
) -> Result<Preferences, String> {
    let client = state.client.lock().await.clone_connection();
    client.update_preferences(&prefs).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn scan_local(
    state: State<'_, AppState>,
    path: String,
) -> Result<Vec<DiscoveredRepo>, String> {
    let client = state.client.lock().await.clone_connection();
    client.scan_local(&path).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn scan_remote(state: State<'_, AppState>) -> Result<Vec<DiscoveredRepo>, String> {
    let client = state.client.lock().await.clone_connection();
    client.scan_remote().await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_runner_steps(
    state: State<'_, AppState>,
    runner_id: String,
) -> Result<StepsResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.get_runner_steps(&runner_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_step_logs(
    state: State<'_, AppState>,
    runner_id: String,
    step_number: u16,
) -> Result<StepLogsResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.get_step_logs(&runner_id, step_number).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_runner_history(
    state: State<'_, AppState>,
    runner_id: String,
) -> Result<Vec<JobHistoryEntry>, String> {
    let client = state.client.lock().await.clone_connection();
    client.get_runner_history(&runner_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_history_snapshot(
    state: State<'_, AppState>,
    runner_id: String,
) -> Result<crate::client::HistorySnapshot, String> {
    let client = state.client.lock().await.clone_connection();
    client.get_history_snapshot(&runner_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn rerun_workflow(
    state: State<'_, AppState>,
    runner_id: String,
    run_url: String,
    expected_attempt: u32,
) -> Result<(), String> {
    let client = state.client.lock().await.clone_connection();
    client
        .rerun_workflow(&runner_id, &run_url, expected_attempt)
        .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_run_status(
    state: State<'_, AppState>,
    runner_id: String,
    run_url: String,
) -> Result<RunStatusResponse, String> {
    let client = state.client.lock().await.clone_connection();
    client.get_run_status(&runner_id, &run_url).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn clear_runner_history(
    state: State<'_, AppState>,
    runner_id: String,
) -> Result<(), String> {
    let client = state.client.lock().await.clone_connection();
    client.clear_runner_history(&runner_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn delete_history_entry(
    state: State<'_, AppState>,
    runner_id: String,
    started_at: String,
    job_number: Option<u32>,
) -> Result<(), String> {
    let client = state.client.lock().await.clone_connection();
    client
        .delete_history_entry(&runner_id, &started_at, job_number)
        .await
}

#[tauri::command]
pub async fn get_daemon_logs_recent(
    state: State<'_, AppState>,
    level: Option<String>,
    limit: Option<usize>,
    search: Option<String>,
) -> Result<Vec<DaemonLogEntry>, String> {
    let client = state.client.lock().await.clone_connection();
    client
        .get_daemon_logs_recent(level.as_deref(), limit, search.as_deref())
        .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn update_tray_icon(app_handle: tauri::AppHandle, state: String) -> Result<(), String> {
    crate::tray::update_icon(&app_handle, &state)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn toggle_mini_window(app_handle: tauri::AppHandle) -> Result<(), String> {
    crate::window::toggle_mini_window(&app_handle)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn show_main_window(app_handle: tauri::AppHandle) -> Result<(), String> {
    crate::window::show_main_window(&app_handle)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn hide_all_windows(app_handle: tauri::AppHandle) -> Result<(), String> {
    crate::window::hide_all_windows(&app_handle)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn save_mini_position(
    app_handle: tauri::AppHandle,
    x: f64,
    y: f64,
) -> Result<(), String> {
    crate::window::save_mini_pos(&app_handle, x, y)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_mini_position(app_handle: tauri::AppHandle) -> Result<Option<(f64, f64)>, String> {
    Ok(crate::window::load_mini_position(&app_handle).map(|p| (p.x, p.y)))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn quit_app(app_handle: tauri::AppHandle) -> Result<(), String> {
    crate::window::allow_main_window_close();
    app_handle.exit(0);
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn start_scan(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
    workspace_path: Option<String>,
    authenticated: bool,
) -> Result<Vec<String>, String> {
    use tauri::Emitter;
    use uuid::Uuid;

    let base_client = state.client.lock().await.clone_connection();
    let mut scan_ids = Vec::new();

    if let Some(path) = workspace_path.filter(|path| !path.trim().is_empty()) {
        let scan_id = Uuid::new_v4().to_string();
        scan_ids.push(scan_id.clone());
        let app = app_handle.clone();
        let error_app = app_handle.clone();
        let scan_client = base_client.clone_connection();
        tokio::spawn(async move {
            let body = serde_json::json!({ "path": path, "scan_id": scan_id }).to_string();
            let event_scan_id = scan_id.clone();
            let result = scan_client
                .stream_scan_progress("/scan/local/stream", body, &scan_id, move |data| {
                    if let Err(error) = app.emit("scan-progress", data) {
                        eprintln!("Failed to deliver scan progress: {error}");
                    }
                })
                .await;
            if let Err(error) = result {
                let payload = serde_json::json!({
                    "type": "failed",
                    "scan_id": event_scan_id,
                    "scan_type": "local",
                    "message": error,
                })
                .to_string();
                let _ = error_app.emit("scan-progress", payload);
            }
        });
    }

    if authenticated {
        let scan_id = Uuid::new_v4().to_string();
        scan_ids.push(scan_id.clone());
        let app = app_handle.clone();
        let error_app = app_handle.clone();
        let scan_client = base_client.clone_connection();
        tokio::spawn(async move {
            let body = serde_json::json!({ "scan_id": scan_id }).to_string();
            let event_scan_id = scan_id.clone();
            let result = scan_client
                .stream_scan_progress("/scan/remote/stream", body, &scan_id, move |data| {
                    if let Err(error) = app.emit("scan-progress", data) {
                        eprintln!("Failed to deliver scan progress: {error}");
                    }
                })
                .await;
            if let Err(error) = result {
                let payload = serde_json::json!({
                    "type": "failed",
                    "scan_id": event_scan_id,
                    "scan_type": "remote",
                    "message": error,
                })
                .to_string();
                let _ = error_app.emit("scan-progress", payload);
            }
        });
    }

    if scan_ids.is_empty() {
        return Err("Configure a workspace path or authenticate before scanning".to_string());
    }
    Ok(scan_ids)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_scan(
    state: State<'_, AppState>,
    scan_id: String,
) -> Result<serde_json::Value, String> {
    let client = state.client.lock().await.clone_connection();
    client.cancel_scan(&scan_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_scan_results(state: State<'_, AppState>) -> Result<Option<ScanResults>, String> {
    let client = state.client.lock().await.clone_connection();
    client.get_scan_results().await
}

#[tauri::command(rename_all = "snake_case")]
pub fn send_notification(
    app_handle: tauri::AppHandle,
    title: String,
    body: String,
) -> Result<(), String> {
    use tauri_plugin_notification::NotificationExt;

    app_handle
        .notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|e| format!("Failed to send notification: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_errors_only_count_as_stopped_when_health_is_gone() {
        assert_eq!(
            classify_shutdown_error("connection refused", false),
            ShutdownErrorDisposition::AlreadyStopped
        );
        assert_eq!(
            classify_shutdown_error("temporary transport failure", true),
            ShutdownErrorDisposition::Fatal
        );
        assert_eq!(
            classify_shutdown_error("Uninstall the service first", true),
            ShutdownErrorDisposition::ServiceManaged
        );
    }
}
