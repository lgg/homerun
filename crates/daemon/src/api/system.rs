use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};

use crate::runner::docker;

#[derive(serde::Serialize)]
pub struct DockerStatusResponse {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Preflight check the frontend uses to decide whether to offer the
/// "Container" runner mode at all — fails closed with a clear message
/// rather than letting a user hit a confusing error mid-creation.
pub async fn docker_status() -> Json<DockerStatusResponse> {
    match docker::docker_status().await {
        Ok(()) => Json(DockerStatusResponse {
            available: true,
            error: None,
        }),
        Err(e) => Json(DockerStatusResponse {
            available: false,
            error: Some(e.to_string()),
        }),
    }
}

#[derive(serde::Deserialize)]
pub struct ContainerSecretInput {
    value: String,
}

// Local IPC only. There is deliberately no read/list endpoint for values.
pub async fn put_container_secret(
    State(state): State<crate::server::AppState>,
    Path(name): Path<String>,
    Json(input): Json<ContainerSecretInput>,
) -> Result<StatusCode, (StatusCode, &'static str)> {
    if !crate::auth::keychain::valid_container_secret_name(&name)
        || input.value.is_empty()
        || input.value.len() > 2048
        || input.value.contains(['\0', '\r', '\n'])
    {
        return Err((StatusCode::BAD_REQUEST, "Invalid container secret"));
    }
    state
        .runner_manager
        .container_secrets
        .put(&name, &input.value)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot store container secret",
            )
        })?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_container_secret(
    State(state): State<crate::server::AppState>,
    Path(name): Path<String>,
) -> Result<StatusCode, (StatusCode, &'static str)> {
    if !crate::auth::keychain::valid_container_secret_name(&name) {
        return Err((StatusCode::BAD_REQUEST, "Invalid container secret name"));
    }
    state
        .runner_manager
        .container_secrets
        .delete(&name)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot delete container secret",
            )
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use crate::server::{create_router, AppState};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn container_secret_api_never_returns_value_and_has_no_read_route() {
        let state = AppState::new_test();
        let app = create_router(state.clone());
        let path = "/system/container-secrets/fixture";
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"value":"synthetic-private-value"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            state
                .runner_manager
                .container_secrets
                .get("fixture")
                .await
                .unwrap()
                .as_deref(),
            Some("synthetic-private-value")
        );
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(state
            .runner_manager
            .container_secrets
            .get("fixture")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_docker_status_returns_ok() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/system/docker-status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Always 200 — availability is reported in the body, not the status code.
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_docker_status_response_is_valid_json() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/system/docker-status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["available"].is_boolean());
    }

    #[test]
    fn test_docker_status_response_serialization_omits_error_when_available() {
        let resp = super::DockerStatusResponse {
            available: true,
            error: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("error"));
    }
}
