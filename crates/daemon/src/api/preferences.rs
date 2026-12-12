use axum::{extract::State, http::StatusCode, Json};

use crate::config::Preferences;
use crate::server::AppState;

pub async fn get_preferences(State(state): State<AppState>) -> Json<Preferences> {
    let config = state.config.read().await;
    Json(config.preferences.clone())
}

pub async fn update_preferences(
    State(state): State<AppState>,
    Json(prefs): Json<Preferences>,
) -> Result<Json<Preferences>, (StatusCode, String)> {
    mutate_preferences(state, |_| Ok(prefs)).await
}

pub async fn patch_preferences(
    State(state): State<AppState>,
    Json(patch): Json<serde_json::Value>,
) -> Result<Json<Preferences>, (StatusCode, String)> {
    mutate_preferences(state, |current| {
        let changes = patch.as_object().ok_or((
            StatusCode::BAD_REQUEST,
            "Preferences patch must be an object".to_string(),
        ))?;
        let mut merged = serde_json::to_value(current)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
        for (key, value) in changes {
            let field = merged.get_mut(key).ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("Unknown preference: {key}"),
                )
            })?;
            *field = value.clone();
        }
        serde_json::from_value(merged).map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))
    })
    .await
}

async fn mutate_preferences(
    state: AppState,
    change: impl FnOnce(&Preferences) -> Result<Preferences, (StatusCode, String)>,
) -> Result<Json<Preferences>, (StatusCode, String)> {
    let mut config = state.config.write().await;
    let prefs = change(&config.preferences)?;
    let mut updated = config.clone();
    updated.preferences = prefs.clone();

    let snapshot = updated.clone();
    tokio::task::spawn_blocking(move || snapshot.save(&snapshot.config_path()))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    *config = updated;

    state
        .notifications
        .set_status_changes(prefs.notify_status_changes);
    state
        .notifications
        .set_job_completions(prefs.notify_job_completions);
    drop(config);

    Ok(Json(prefs))
}

#[cfg(test)]
mod tests {
    use crate::server::{create_router, AppState};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_get_preferences_returns_defaults() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/preferences")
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
        assert_eq!(json["start_runners_on_launch"], false);
        assert_eq!(json["notify_status_changes"], true);
        assert_eq!(json["notify_job_completions"], true);
        assert_eq!(json["hide_offline_runners_in_mini_view"], false);
        assert_eq!(json["sort_runners_by_activity"], false);
    }

    #[tokio::test]
    async fn test_update_preferences_persists() {
        let state = AppState::new_test();
        let app = create_router(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/preferences")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"start_runners_on_launch":true,"notify_status_changes":false,"notify_job_completions":true,"hide_offline_runners_in_mini_view":true,"sort_runners_by_activity":true}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["start_runners_on_launch"], true);
        assert_eq!(json["notify_status_changes"], false);
        assert_eq!(json["hide_offline_runners_in_mini_view"], true);
        assert_eq!(json["sort_runners_by_activity"], true);
        let config = state.config.read().await;
        let saved = crate::config::Config::load(&config.config_path()).unwrap();
        assert_eq!(saved.preferences, config.preferences);
        assert_eq!(serde_json::to_value(&saved.preferences).unwrap(), json);
    }

    #[tokio::test]
    async fn patches_preserve_other_fields_and_reject_unknown_keys() {
        let state = AppState::new_test();
        let first = super::patch_preferences(
            axum::extract::State(state.clone()),
            axum::Json(serde_json::json!({"workspace_path": "/saved", "scan_labels": ["custom"]})),
        );
        let second = super::patch_preferences(
            axum::extract::State(state.clone()),
            axum::Json(serde_json::json!({"notify_job_completions": false})),
        );
        let (first, second) = tokio::join!(first, second);
        assert!(first.is_ok());
        assert!(second.is_ok());
        let config = state.config.read().await.clone();
        assert_eq!(config.preferences.workspace_path.as_deref(), Some("/saved"));
        assert_eq!(config.preferences.scan_labels, vec!["custom".to_string()]);
        assert!(!config.preferences.notify_job_completions);
        assert_eq!(
            crate::config::Config::load(&config.config_path()).unwrap(),
            config
        );
        let invalid = super::patch_preferences(
            axum::extract::State(state.clone()),
            axum::Json(serde_json::json!({"unknown": true})),
        )
        .await;
        assert_eq!(invalid.unwrap_err().0, StatusCode::BAD_REQUEST);
        assert_eq!(*state.config.read().await, config);
    }

    #[tokio::test]
    async fn failed_preferences_write_preserves_live_state() {
        let state = AppState::new_test();
        let (path, previous) = {
            let config = state.config.read().await;
            (config.config_path(), config.preferences.clone())
        };
        std::fs::create_dir(&path).unwrap();
        let mut changed = previous.clone();
        changed.notify_status_changes = !previous.notify_status_changes;
        let result =
            super::update_preferences(axum::extract::State(state.clone()), axum::Json(changed))
                .await;
        assert_eq!(result.unwrap_err().0, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(state.config.read().await.preferences, previous);
        assert!(path.is_dir());
    }
}
