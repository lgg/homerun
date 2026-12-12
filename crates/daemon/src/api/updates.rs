use axum::{extract::State, http::StatusCode, Json};

use crate::server::AppState;
use crate::updater;

#[derive(Debug, serde::Serialize)]
pub struct RunnerVersionStatus {
    pub runner_id: String,
    /// Version recorded in the installed listener's on-disk manifest.
    pub installed: Option<String>,
    pub update_available: Option<bool>,
    pub error: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct UpdateCheckResponse {
    /// True if any installed runner is confirmed behind; null if unknown.
    pub update_available: Option<bool>,
    /// Common installed version, only when every runner has the same known version.
    pub current: Option<String>,
    /// Legacy cache version, never used to infer installed versions.
    pub cached: Option<String>,
    pub latest: Option<String>,
    pub latest_error: Option<String>,
    pub runners: Vec<RunnerVersionStatus>,
    /// All verified platform-specific cache entries, independent of installed versions.
    pub(crate) verified_caches: Vec<crate::runner::binary::VerifiedCache>,
}

fn compare_versions(
    cached: Option<String>,
    latest: Result<String, String>,
    mut runners: Vec<RunnerVersionStatus>,
) -> UpdateCheckResponse {
    let (latest, latest_error) = match latest {
        Ok(version) => (Some(version), None),
        Err(error) => (None, Some(error)),
    };
    for runner in &mut runners {
        runner.update_available = runner
            .installed
            .as_deref()
            .zip(latest.as_deref())
            .map(|(installed, latest)| updater::is_newer_runner_version(installed, latest));
    }
    let current = runners
        .first()
        .and_then(|first| first.installed.clone())
        .filter(|version| {
            runners
                .iter()
                .all(|runner| runner.installed.as_ref() == Some(version))
        });
    let update_available = if runners
        .iter()
        .any(|runner| runner.update_available == Some(true))
    {
        Some(true)
    } else if !runners.is_empty()
        && runners
            .iter()
            .all(|runner| runner.update_available == Some(false))
    {
        Some(false)
    } else {
        None
    };
    UpdateCheckResponse {
        update_available,
        current,
        cached,
        latest,
        latest_error,
        runners,
        verified_caches: Vec::new(),
    }
}

pub async fn check_updates(
    State(state): State<AppState>,
) -> Result<(StatusCode, Json<UpdateCheckResponse>), (StatusCode, String)> {
    let cache_dir = state.config.read().await.cache_dir();
    let runners = state.runner_manager.list().await;
    let (cached, verified_caches, mut versions) = tokio::task::spawn_blocking(move || {
        let cached = updater::try_read_cached_version(&cache_dir)?;
        let verified_caches = crate::runner::binary::verified_cache_inventory(&cache_dir)?;
        let versions: Vec<_> = runners
            .into_iter()
            .map(|runner| {
                let (installed, error) =
                    match updater::installed_runner_version(&runner.config.work_dir) {
                        Ok(version) => (version, None),
                        Err(error) => (None, Some(error.to_string())),
                    };
                RunnerVersionStatus {
                    runner_id: runner.config.id,
                    installed,
                    update_available: None,
                    error,
                }
            })
            .collect();
        Ok::<_, anyhow::Error>((cached, verified_caches, versions))
    })
    .await
    .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    versions.sort_by(|left, right| left.runner_id.cmp(&right.runner_id));

    let latest = updater::fetch_latest_version()
        .await
        .map_err(|error| error.to_string());
    let mut response = compare_versions(cached, latest, versions);
    response.verified_caches = verified_caches;
    let status = if response.latest.is_some() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    Ok((status, Json(response)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::create_router;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn runner(id: &str, installed: Option<&str>) -> RunnerVersionStatus {
        RunnerVersionStatus {
            runner_id: id.into(),
            installed: installed.map(str::to_owned),
            update_available: None,
            error: None,
        }
    }

    #[test]
    fn compares_actual_installed_versions_and_ignores_cache_for_availability() {
        let result = compare_versions(
            Some("2.999.0".into()),
            Ok("2.322.0".into()),
            vec![
                runner("older", Some("2.321.0")),
                runner("newer", Some("2.323.0")),
            ],
        );
        assert_eq!(result.update_available, Some(true));
        assert_eq!(result.current, None);
        assert_eq!(result.runners[0].update_available, Some(true));
        assert_eq!(result.runners[1].update_available, Some(false));
        assert_eq!(result.cached.as_deref(), Some("2.999.0"));
    }

    #[test]
    fn missing_cache_and_unknown_installed_version_do_not_imply_update() {
        let result = compare_versions(None, Ok("2.322.0".into()), vec![runner("unknown", None)]);
        assert_eq!(result.update_available, None);
        assert_eq!(result.runners[0].update_available, None);
        let empty = compare_versions(None, Ok("2.322.0".into()), Vec::new());
        assert_eq!(empty.update_available, None);
        let known = compare_versions(
            None,
            Ok("2.322.0".into()),
            vec![runner("current", Some("2.322.0"))],
        );
        assert_eq!(known.update_available, Some(false));
        assert_eq!(known.current.as_deref(), Some("2.322.0"));
    }

    #[test]
    fn offline_lookup_preserves_installed_version_without_claiming_comparison() {
        let response = compare_versions(
            None,
            Err("offline".into()),
            vec![runner("r1", Some("2.321.0"))],
        );
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["current"], "2.321.0");
        assert_eq!(value["runners"][0]["installed"], "2.321.0");
        assert!(value["latest"].is_null());
        assert!(value["update_available"].is_null());
        assert_eq!(value["latest_error"], "offline");
    }

    #[tokio::test]
    async fn malformed_cache_is_reported_before_network_lookup() {
        let state = AppState::new_test();
        let cache_dir = state.config.read().await.cache_dir();
        std::fs::write(cache_dir.join("cached_runner_version.txt"), "invalid").unwrap();
        let response = create_router(state)
            .oneshot(
                Request::builder()
                    .uri("/updates/check")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
