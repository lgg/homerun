use axum::{extract::State, http::StatusCode, Json};
use serde_json::json;
use std::sync::Arc;

use crate::server::AppState;

pub(crate) trait ServiceOperations: Send + Sync {
    fn install(&self) -> anyhow::Result<()>;
    fn uninstall(&self) -> anyhow::Result<()>;
    fn installed(&self) -> anyhow::Result<bool>;
}

struct PlatformService;

impl ServiceOperations for PlatformService {
    fn install(&self) -> anyhow::Result<()> {
        crate::platform::service::install_daemon_service(&std::env::current_exe()?)
    }

    fn uninstall(&self) -> anyhow::Result<()> {
        crate::platform::service::uninstall_daemon_service()
    }

    fn installed(&self) -> anyhow::Result<bool> {
        crate::platform::service::try_is_daemon_installed()
    }
}

#[derive(Clone)]
pub(crate) struct ServiceController {
    backend: Arc<dyn ServiceOperations>,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl Default for ServiceController {
    fn default() -> Self {
        Self::new(Arc::new(PlatformService))
    }
}

impl ServiceController {
    pub(crate) fn new(backend: Arc<dyn ServiceOperations>) -> Self {
        Self {
            backend,
            lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    async fn execute<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&dyn ServiceOperations) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let guard = self.lock.clone().lock_owned().await;
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            operation(backend.as_ref())
        })
        .await?
    }

    pub(crate) async fn installed(&self) -> anyhow::Result<bool> {
        self.execute(|backend| backend.installed()).await
    }

    async fn change(&self, install: bool) -> anyhow::Result<()> {
        self.execute(move |backend| {
            if install {
                backend.install()?;
            } else {
                backend.uninstall()?;
            }
            if backend.installed()? != install {
                anyhow::bail!("Service operation did not achieve the requested state");
            }
            Ok(())
        })
        .await
    }

    #[cfg(test)]
    pub(crate) fn test_default() -> Self {
        Self::new(Arc::new(FakeService::default()))
    }
}

type ApiResult = Result<Json<serde_json::Value>, (StatusCode, String)>;

fn service_error(error: anyhow::Error) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

pub async fn install_service(State(state): State<AppState>) -> ApiResult {
    state.service.change(true).await.map_err(service_error)?;
    Ok(Json(json!({ "status": "installed" })))
}

pub async fn uninstall_service(State(state): State<AppState>) -> ApiResult {
    state.service.change(false).await.map_err(service_error)?;
    Ok(Json(json!({ "status": "uninstalled" })))
}

pub async fn service_status(State(state): State<AppState>) -> ApiResult {
    let installed = state.service.installed().await.map_err(service_error)?;
    Ok(Json(json!({ "installed": installed })))
}

#[cfg(test)]
#[derive(Default)]
struct FakeService {
    installed: std::sync::atomic::AtomicBool,
    fail: bool,
    ignore_change: bool,
}

#[cfg(test)]
impl ServiceOperations for FakeService {
    fn install(&self) -> anyhow::Result<()> {
        if self.fail {
            anyhow::bail!("injected install failure");
        }
        if !self.ignore_change {
            self.installed
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }

    fn uninstall(&self) -> anyhow::Result<()> {
        if self.fail {
            anyhow::bail!("injected uninstall failure");
        }
        if !self.ignore_change {
            self.installed
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }

    fn installed(&self) -> anyhow::Result<bool> {
        Ok(self.installed.load(std::sync::atomic::Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::create_router;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    async fn request(
        app: &axum::Router,
        method: &str,
        path: &str,
    ) -> (StatusCode, serde_json::Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))),
        )
    }

    #[tokio::test]
    async fn install_and_uninstall_change_verified_state() {
        let app = create_router(AppState::new_test());
        assert_eq!(
            request(&app, "GET", "/service/status").await,
            (StatusCode::OK, json!({"installed": false}))
        );
        assert_eq!(
            request(&app, "POST", "/service/install").await,
            (StatusCode::OK, json!({"status": "installed"}))
        );
        assert_eq!(
            request(&app, "GET", "/service/status").await,
            (StatusCode::OK, json!({"installed": true}))
        );
        assert_eq!(
            request(&app, "POST", "/service/uninstall").await,
            (StatusCode::OK, json!({"status": "uninstalled"}))
        );
        assert_eq!(
            request(&app, "GET", "/service/status").await,
            (StatusCode::OK, json!({"installed": false}))
        );
    }

    #[tokio::test]
    async fn failed_and_noop_install_never_report_success() {
        for backend in [
            FakeService {
                fail: true,
                ..Default::default()
            },
            FakeService {
                ignore_change: true,
                ..Default::default()
            },
        ] {
            let mut state = AppState::new_test();
            state.service = ServiceController::new(Arc::new(backend));
            let app = create_router(state);
            assert_eq!(
                request(&app, "POST", "/service/install").await.0,
                StatusCode::INTERNAL_SERVER_ERROR
            );
            assert_eq!(
                request(&app, "GET", "/service/status").await.1,
                json!({"installed": false})
            );
        }
    }

    #[tokio::test]
    async fn failed_uninstall_preserves_installed_state() {
        let mut state = AppState::new_test();
        state.service = ServiceController::new(Arc::new(FakeService {
            installed: std::sync::atomic::AtomicBool::new(true),
            fail: true,
            ignore_change: false,
        }));
        let app = create_router(state);
        assert_eq!(
            request(&app, "POST", "/service/uninstall").await.0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            request(&app, "GET", "/service/status").await.1,
            json!({"installed": true})
        );
    }
}
