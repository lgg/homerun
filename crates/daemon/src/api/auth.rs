use axum::{extract::State, http::StatusCode, Json};
use serde::Deserialize;

use crate::auth::{AuthFailure, AuthStatus, DeviceFlowResponse};
use crate::server::AppState;

fn auth_error(error: anyhow::Error) -> (StatusCode, String) {
    let kind = error
        .downcast_ref::<AuthFailure>()
        .copied()
        .unwrap_or_else(|| {
            if error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)
            {
                AuthFailure::Timeout
            } else {
                AuthFailure::Upstream
            }
        });
    let status = match kind {
        AuthFailure::InvalidCredential => StatusCode::UNAUTHORIZED,
        AuthFailure::Denied => StatusCode::FORBIDDEN,
        AuthFailure::Expired => StatusCode::GONE,
        AuthFailure::Superseded => StatusCode::CONFLICT,
        AuthFailure::Upstream => StatusCode::BAD_GATEWAY,
        AuthFailure::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        AuthFailure::Timeout => StatusCode::GATEWAY_TIMEOUT,
    };
    (status, kind.to_string())
}

#[derive(Deserialize)]
pub struct TokenRequest {
    pub token: String,
}

pub async fn login_with_token(
    State(state): State<AppState>,
    Json(body): Json<TokenRequest>,
) -> Result<Json<AuthStatus>, (StatusCode, String)> {
    match state.auth.login_with_pat(&body.token).await {
        Ok(_) => Ok(Json(state.auth.status().await)),
        Err(e) => Err(auth_error(e)),
    }
}

pub async fn logout(State(state): State<AppState>) -> Result<StatusCode, (StatusCode, String)> {
    match state.auth.logout().await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

pub async fn status(State(state): State<AppState>) -> Json<AuthStatus> {
    Json(state.auth.status().await)
}

pub async fn start_device_flow(
    State(state): State<AppState>,
) -> Result<Json<DeviceFlowResponse>, (StatusCode, String)> {
    match state.auth.start_device_flow().await {
        Ok(flow) => Ok(Json(flow)),
        Err(e) => Err(auth_error(e)),
    }
}

#[derive(Deserialize)]
pub struct PollDeviceRequest {
    pub device_code: String,
    pub interval: Option<u64>,
}

pub async fn poll_device_flow(
    State(state): State<AppState>,
    Json(body): Json<PollDeviceRequest>,
) -> Result<Json<AuthStatus>, (StatusCode, String)> {
    let interval = body.interval.unwrap_or(5);
    match state
        .auth
        .poll_device_flow(&body.device_code, interval)
        .await
    {
        Ok(_) => Ok(Json(state.auth.status().await)),
        Err(e) => Err(auth_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use crate::server::{create_router, AppState};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[test]
    fn auth_failure_categories_map_to_distinct_http_statuses() {
        use super::{auth_error, AuthFailure};
        for (error, expected) in [
            (AuthFailure::InvalidCredential, StatusCode::UNAUTHORIZED),
            (AuthFailure::Denied, StatusCode::FORBIDDEN),
            (AuthFailure::Expired, StatusCode::GONE),
            (AuthFailure::Superseded, StatusCode::CONFLICT),
            (AuthFailure::Upstream, StatusCode::BAD_GATEWAY),
            (AuthFailure::Storage, StatusCode::INTERNAL_SERVER_ERROR),
            (AuthFailure::Timeout, StatusCode::GATEWAY_TIMEOUT),
        ] {
            assert_eq!(auth_error(error.into()).0, expected);
        }
    }

    #[tokio::test]
    async fn test_auth_status_unauthenticated() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/auth/status")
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
        assert!(json["authenticated"] == false);
        assert!(json["user"].is_null());
    }

    #[tokio::test]
    async fn test_login_with_invalid_token_returns_401() {
        // Providing a bogus token should fail GitHub validation → 401
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/auth/token")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"token":"ghp_invalidtoken12345"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_login_missing_token_field_returns_422() {
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/auth/token")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn test_logout_when_not_authenticated() {
        // logout should succeed even when not logged in (keychain delete on missing entry is ok)
        let app = create_router(AppState::new_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/auth")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
}
