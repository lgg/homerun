pub mod keychain;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};

const KEYCHAIN_SERVICE: &str = "com.homerun.daemon";
const KEYCHAIN_ACCOUNT: &str = "github-token";
const GITHUB_CLIENT_ID: &str = "Ov23liUGCrUgXVf9nTRd";
const DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const DEVICE_FLOW_TIMEOUT_SECS: u64 = 300;

fn effective_device_flow_expiry(expires_in: u64) -> u64 {
    expires_in.min(DEVICE_FLOW_TIMEOUT_SECS)
}

#[cfg(test)]
#[test]
fn device_flow_expiry_respects_server_limit() {
    assert_eq!(effective_device_flow_expiry(900), 300);
    assert_eq!(effective_device_flow_expiry(120), 120);
    assert_eq!(effective_device_flow_expiry(0), 0);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubUser {
    pub login: String,
    pub avatar_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceFlowResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// Internal response from GitHub's device flow access token poll endpoint.
#[derive(Debug, Deserialize)]
struct PollResponse {
    access_token: Option<String>,
    error: Option<String>,
    #[allow(dead_code)]
    error_description: Option<String>,
    interval: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthStatus {
    pub authenticated: bool,
    pub user: Option<GitHubUser>,
}

struct AuthState {
    token: String,
    user: GitHubUser,
}

struct PendingDeviceFlow {
    code: String,
    generation: u64,
    deadline: tokio::time::Instant,
    interval: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthFailure {
    InvalidCredential,
    Denied,
    Expired,
    Superseded,
    Upstream,
    Storage,
    Timeout,
}

impl std::fmt::Display for AuthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidCredential => "Invalid GitHub credential",
            Self::Denied => "Authorization denied by user.",
            Self::Expired => "Device flow code expired. Please start again.",
            Self::Superseded => "Authentication attempt was cancelled or superseded",
            Self::Upstream => "GitHub authorization service failed",
            Self::Storage => "Credential store operation failed",
            Self::Timeout => "GitHub authorization request timed out",
        })
    }
}

impl std::error::Error for AuthFailure {}

#[derive(Clone)]
pub struct AuthManager {
    credentials: keychain::CredentialStore,
    #[cfg(test)]
    validation: Arc<Mutex<std::result::Result<GitHubUser, AuthFailure>>>,
    state: Arc<RwLock<Option<AuthState>>>,
    generation: Arc<AtomicU64>,
    commit_lock: Arc<Mutex<()>>,
    pending_device_flow: Arc<Mutex<Option<PendingDeviceFlow>>>,
}

impl Default for AuthManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthManager {
    pub fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(None)),
            generation: Arc::new(AtomicU64::new(0)),
            commit_lock: Arc::new(Mutex::new(())),
            pending_device_flow: Arc::new(Mutex::new(None)),
            credentials: keychain::CredentialStore::default(),
            #[cfg(test)]
            validation: Arc::new(Mutex::new(Err(AuthFailure::InvalidCredential))),
        }
    }

    /// Create an AuthManager that is already authenticated, for testing.
    #[doc(hidden)]
    pub fn new_test_authenticated() -> Self {
        Self {
            state: Arc::new(RwLock::new(Some(AuthState {
                token: "ghp_test_token".to_string(),
                user: GitHubUser {
                    login: "test-user".to_string(),
                    avatar_url: "https://example.com/avatar.png".to_string(),
                },
            }))),
            generation: Arc::new(AtomicU64::new(0)),
            commit_lock: Arc::new(Mutex::new(())),
            pending_device_flow: Arc::new(Mutex::new(None)),
            credentials: keychain::CredentialStore::default(),
            #[cfg(test)]
            validation: Arc::new(Mutex::new(Err(AuthFailure::InvalidCredential))),
        }
    }

    fn begin_auth_attempt(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub async fn cancel_pending_attempts(&self) {
        let _commit = self.commit_lock.lock().await;
        self.begin_auth_attempt();
        *self.pending_device_flow.lock().await = None;
    }

    async fn reserve_attempt(&self) -> u64 {
        let _commit = self.commit_lock.lock().await;
        *self.pending_device_flow.lock().await = None;
        self.begin_auth_attempt()
    }

    fn is_current_attempt(&self, generation: u64) -> bool {
        self.generation.load(Ordering::SeqCst) == generation
    }

    /// Attempt to restore a previously saved token from the credential store on startup.
    pub async fn try_restore(&self) -> Result<()> {
        let generation = self.reserve_attempt().await;
        let token = {
            let _commit = self.commit_lock.lock().await;
            if !self.is_current_attempt(generation) {
                return Ok(());
            }
            self.credentials
                .get(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
                .await
                .map_err(|_| AuthFailure::Storage)?
        };
        let Some(token) = token else {
            return Ok(());
        };
        match self.validate_token(&token).await {
            Ok(user) => {
                let _commit = self.commit_lock.lock().await;
                if !self.is_current_attempt(generation) {
                    return Ok(());
                }
                tracing::info!("Restored GitHub authentication from the credential store");
                *self.state.write().await = Some(AuthState { token, user });
            }
            Err(error) => {
                // Keep the stored credential because this can be a transient network failure,
                // but do not let an older restore attempt erase a newer login.
                let _commit = self.commit_lock.lock().await;
                if self.is_current_attempt(generation) {
                    tracing::warn!(
                        "Could not validate stored token (keeping it for the next restart): {error}"
                    );
                    *self.state.write().await = None;
                }
            }
        }
        Ok(())
    }

    /// Validate the PAT via the GitHub API, store it in the credential store, and update state.
    pub async fn login_with_pat(&self, token: &str) -> Result<GitHubUser> {
        let generation = self.reserve_attempt().await;
        let user = self.validate_token(token).await?;
        let _commit = self.commit_lock.lock().await;
        if !self.is_current_attempt(generation) {
            return Err(AuthFailure::Superseded.into());
        }
        self.credentials
            .store(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, token)
            .await
            .map_err(|_| AuthFailure::Storage)?;
        *self.state.write().await = Some(AuthState {
            token: token.to_string(),
            user: user.clone(),
        });
        Ok(user)
    }

    /// Remove the token from the credential store and clear in-memory state.
    pub async fn logout(&self) -> Result<()> {
        let _commit = self.commit_lock.lock().await;
        self.begin_auth_attempt();
        *self.pending_device_flow.lock().await = None;
        self.credentials
            .delete(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
            .await
            .map_err(|_| AuthFailure::Storage)?;
        *self.state.write().await = None;
        Ok(())
    }

    /// A delayed HTTP 401 may refer to a credential that has already been replaced.
    pub async fn invalidate_token_if_current(&self, rejected: &str) -> Result<bool> {
        let _commit = self.commit_lock.lock().await;
        if self.token().await.as_deref() != Some(rejected) {
            return Ok(false);
        }
        // Do not supersede a newer login that is still being validated.
        *self.state.write().await = None;
        self.credentials
            .delete(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
            .await
            .map_err(|_| AuthFailure::Storage)?;
        Ok(true)
    }

    pub async fn status(&self) -> AuthStatus {
        match &*self.state.read().await {
            Some(state) => AuthStatus {
                authenticated: true,
                user: Some(state.user.clone()),
            },
            None => AuthStatus {
                authenticated: false,
                user: None,
            },
        }
    }

    pub async fn token(&self) -> Option<String> {
        self.state
            .read()
            .await
            .as_ref()
            .map(|state| state.token.clone())
    }

    /// Initiate a GitHub Device Flow. Returns the user_code and verification_uri
    /// that should be shown to the user.
    pub async fn start_device_flow(&self) -> Result<DeviceFlowResponse> {
        // A newly requested code supersedes any older poll immediately, even
        // while GitHub is still returning this new code.
        let generation = self.reserve_attempt().await;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()?;
        let requested_at = tokio::time::Instant::now();
        let response = client
            .post(DEVICE_CODE_URL)
            .header("Accept", "application/json")
            .form(&[("client_id", GITHUB_CLIENT_ID), ("scope", "repo")])
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow!(
                "GitHub device flow initiation failed: {}",
                response.status()
            ));
        }

        let mut flow: DeviceFlowResponse = response.json().await?;
        let deadline = requested_at
            + std::time::Duration::from_secs(effective_device_flow_expiry(flow.expires_in));
        let _commit = self.commit_lock.lock().await;
        if !self.is_current_attempt(generation) {
            return Err(AuthFailure::Superseded.into());
        }
        flow.expires_in = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_secs();
        if flow.device_code.is_empty() || flow.interval == 0 {
            return Err(AuthFailure::Upstream.into());
        }
        if flow.expires_in == 0 {
            return Err(AuthFailure::Expired.into());
        }
        *self.pending_device_flow.lock().await = Some(PendingDeviceFlow {
            code: flow.device_code.clone(),
            generation,
            deadline,
            interval: flow.interval,
        });
        Ok(flow)
    }

    /// Poll GitHub until the device is authorized or until timeout.
    /// On success, stores the token in the credential store and returns the GitHubUser.
    async fn claim_device_flow(&self, device_code: &str) -> Result<PendingDeviceFlow> {
        let _commit = self.commit_lock.lock().await;
        let mut pending = self.pending_device_flow.lock().await;
        let flow = pending.as_ref().ok_or(AuthFailure::Superseded)?;
        if flow.code != device_code || !self.is_current_attempt(flow.generation) {
            return Err(AuthFailure::Superseded.into());
        }
        if tokio::time::Instant::now() >= flow.deadline {
            *pending = None;
            return Err(AuthFailure::Expired.into());
        }
        pending.take().ok_or_else(|| AuthFailure::Superseded.into())
    }

    pub async fn poll_device_flow(&self, device_code: &str, _interval: u64) -> Result<GitHubUser> {
        self.poll_device_flow_at(device_code, ACCESS_TOKEN_URL)
            .await
    }

    async fn poll_device_flow_at(&self, device_code: &str, endpoint: &str) -> Result<GitHubUser> {
        let flow = self.claim_device_flow(device_code).await?;
        let generation = flow.generation;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()?;
        let deadline = flow.deadline;
        let mut poll_interval = flow.interval;

        loop {
            if !self.is_current_attempt(generation) {
                return Err(AuthFailure::Superseded.into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AuthFailure::Expired.into());
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(std::time::Duration::from_secs(poll_interval).min(remaining)).await;
            if tokio::time::Instant::now() >= deadline {
                return Err(AuthFailure::Expired.into());
            }
            if !self.is_current_attempt(generation) {
                return Err(AuthFailure::Superseded.into());
            }

            let poll: PollResponse = tokio::time::timeout_at(deadline, async {
                let response = client
                    .post(endpoint)
                    .header("Accept", "application/json")
                    .form(&[
                        ("client_id", GITHUB_CLIENT_ID),
                        ("device_code", device_code),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ])
                    .send()
                    .await?;
                response.error_for_status()?.json().await
            })
            .await
            .map_err(|_| AuthFailure::Expired)??;
            if !self.is_current_attempt(generation) {
                return Err(AuthFailure::Superseded.into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AuthFailure::Expired.into());
            }

            if let Some(token) = poll.access_token {
                let user = tokio::time::timeout_at(deadline, self.validate_token(&token))
                    .await
                    .map_err(|_| AuthFailure::Expired)??;
                let _commit = tokio::time::timeout_at(deadline, self.commit_lock.lock())
                    .await
                    .map_err(|_| AuthFailure::Expired)?;
                if tokio::time::Instant::now() >= deadline {
                    return Err(AuthFailure::Expired.into());
                }
                if !self.is_current_attempt(generation) {
                    return Err(AuthFailure::Superseded.into());
                }
                self.credentials
                    .store(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, &token)
                    .await
                    .map_err(|_| AuthFailure::Storage)?;
                tracing::info!("Token stored in the HomeRun credential store");
                *self.state.write().await = Some(AuthState {
                    token,
                    user: user.clone(),
                });
                return Ok(user);
            }

            match poll.error.as_deref() {
                Some("authorization_pending") => {}
                Some("slow_down") => {
                    poll_interval = poll
                        .interval
                        .unwrap_or(0)
                        .max(poll_interval.saturating_add(5));
                }
                Some("expired_token") => {
                    return Err(AuthFailure::Expired.into());
                }
                Some("access_denied") => {
                    return Err(AuthFailure::Denied.into());
                }
                Some(_) => return Err(AuthFailure::Upstream.into()),
                None => return Err(AuthFailure::Upstream.into()),
            }
        }
    }

    #[cfg(test)]
    async fn validate_token(&self, _token: &str) -> Result<GitHubUser> {
        self.validation.lock().await.clone().map_err(Into::into)
    }

    #[cfg(not(test))]
    async fn validate_token(&self, token: &str) -> Result<GitHubUser> {
        if token.trim().is_empty() {
            return Err(AuthFailure::InvalidCredential.into());
        }
        let octocrab = octocrab::Octocrab::builder()
            .personal_token(token.to_string())
            .build()
            .map_err(|_| AuthFailure::InvalidCredential)?;
        let user = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            octocrab.current().user(),
        )
        .await
        .map_err(|_| AuthFailure::Timeout)?
        .map_err(|error| match &error {
            octocrab::Error::GitHub { source, .. } if source.status_code.as_u16() == 401 => {
                AuthFailure::InvalidCredential
            }
            _ => AuthFailure::Upstream,
        })?;
        Ok(GitHubUser {
            login: user.login,
            avatar_url: user.avatar_url.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    /// Helper to create an AuthManager that is already in an authenticated state,
    /// bypassing the GitHub API call.
    fn authenticated_manager(login: &str) -> AuthManager {
        let user = GitHubUser {
            login: login.to_string(),
            avatar_url: "https://example.com/avatar.png".to_string(),
        };
        AuthManager {
            state: Arc::new(RwLock::new(Some(AuthState {
                token: "ghp_fake_test_token".to_string(),
                user,
            }))),
            generation: Arc::new(AtomicU64::new(0)),
            commit_lock: Arc::new(Mutex::new(())),
            pending_device_flow: Arc::new(Mutex::new(None)),
            credentials: keychain::CredentialStore::default(),
            #[cfg(test)]
            validation: Arc::new(Mutex::new(Err(AuthFailure::InvalidCredential))),
        }
    }

    #[tokio::test]
    async fn test_auth_manager_new_is_not_authenticated() {
        let manager = AuthManager::new();
        let status = manager.status().await;
        assert!(!status.authenticated);
        assert!(status.user.is_none());
    }

    #[tokio::test]
    async fn test_auth_manager_default_is_not_authenticated() {
        let manager = AuthManager::default();
        let status = manager.status().await;
        assert!(!status.authenticated);
    }

    #[tokio::test]
    async fn test_token_returns_none_when_not_logged_in() {
        let manager = AuthManager::new();
        let token = manager.token().await;
        assert!(token.is_none());
    }

    #[tokio::test]
    async fn test_login_with_invalid_pat_fails() {
        let manager = AuthManager::new();
        let result = manager.login_with_pat("ghp_invalidtoken_for_testing").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_logout_when_not_logged_in() {
        let manager = AuthManager::new();
        manager.logout().await.unwrap();
        assert!(!manager.status().await.authenticated);
    }

    #[tokio::test]
    async fn test_status_returns_correct_structure_when_unauthenticated() {
        let manager = AuthManager::new();
        let status = manager.status().await;
        assert!(!status.authenticated);
        assert!(status.user.is_none());
    }

    #[tokio::test]
    async fn test_status_authenticated_returns_true_and_user() {
        let manager = authenticated_manager("octocat");
        let status = manager.status().await;
        assert!(status.authenticated);
        let user = status.user.unwrap();
        assert_eq!(user.login, "octocat");
    }

    #[tokio::test]
    async fn test_token_returns_some_when_authenticated() {
        let manager = authenticated_manager("octocat");
        let token = manager.token().await;
        assert_eq!(token, Some("ghp_fake_test_token".to_string()));
    }

    #[tokio::test]
    async fn test_logout_clears_state_when_authenticated() {
        let manager = authenticated_manager("octocat");
        // Verify authenticated first
        assert!(manager.status().await.authenticated);
        manager.logout().await.unwrap();
        let status = manager.status().await;
        assert!(!status.authenticated);
    }

    #[tokio::test]
    async fn test_github_user_clone() {
        let user = GitHubUser {
            login: "testuser".to_string(),
            avatar_url: "https://example.com/avatar.png".to_string(),
        };
        let cloned = user.clone();
        assert_eq!(cloned.login, "testuser");
        assert_eq!(cloned.avatar_url, "https://example.com/avatar.png");
    }

    #[tokio::test]
    async fn test_auth_status_serialization() {
        let status = AuthStatus {
            authenticated: true,
            user: Some(GitHubUser {
                login: "testuser".to_string(),
                avatar_url: "https://example.com/avatar.png".to_string(),
            }),
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.contains("\"authenticated\":true"));
        assert!(json.contains("testuser"));
    }

    /// Validate that `login_with_pat` with an invalid token fails and leaves
    /// the manager in an unauthenticated state.
    #[tokio::test]
    async fn test_login_with_invalid_pat_leaves_state_unauthenticated() {
        let manager = AuthManager::new();
        let error = manager.login_with_pat("invalid").await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<AuthFailure>(),
            Some(&AuthFailure::InvalidCredential)
        );
        assert!(!manager.status().await.authenticated);
        assert_eq!(
            manager
                .credentials
                .get(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
                .await
                .unwrap(),
            None
        );
    }

    /// Validate that `validate_token` (indirectly via login_with_pat) returns
    /// a meaningful error message for an invalid token.
    #[tokio::test]
    async fn failed_secure_store_mutations_preserve_confirmed_auth() {
        let manager = AuthManager::new();
        *manager.validation.lock().await = Ok(GitHubUser {
            login: "test".into(),
            avatar_url: String::new(),
        });
        manager.login_with_pat("first").await.unwrap();
        manager
            .credentials
            .fail_writes
            .store(true, Ordering::SeqCst);
        let error = manager.login_with_pat("replacement").await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<AuthFailure>(),
            Some(&AuthFailure::Storage)
        );
        assert!(manager.logout().await.is_err());
        assert_eq!(manager.token().await.as_deref(), Some("first"));
        assert_eq!(
            manager
                .credentials
                .get(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
                .await
                .unwrap()
                .as_deref(),
            Some("first")
        );
    }

    #[tokio::test]
    async fn test_login_with_pat_error_is_descriptive() {
        let manager = AuthManager::new();
        let err = manager
            .login_with_pat("ghp_fake_invalid_token_for_testing")
            .await
            .unwrap_err();
        // The error should come from the octocrab/GitHub API layer
        let msg = err.to_string();
        assert!(!msg.is_empty(), "error message should not be empty");
    }

    /// Test that `try_restore` succeeds (returns Ok) even when there is no
    /// stored token in the keychain — it should be a no-op in that case.
    #[tokio::test]
    async fn test_try_restore_with_no_stored_token_returns_ok() {
        let manager = AuthManager::new();
        manager.try_restore().await.unwrap();
        assert!(!manager.status().await.authenticated);
    }

    /// Test that `AuthStatus` correctly deserializes from JSON.
    #[test]
    fn test_auth_status_deserialization() {
        let json = r#"{"authenticated":false,"user":null}"#;
        let status: AuthStatus = serde_json::from_str(json).unwrap();
        assert!(!status.authenticated);
        assert!(status.user.is_none());
    }

    /// Test that `AuthStatus` with a user deserializes correctly.
    #[test]
    fn test_auth_status_deserialization_with_user() {
        let json = r#"{"authenticated":true,"user":{"login":"alice","avatar_url":"https://example.com/a.png"}}"#;
        let status: AuthStatus = serde_json::from_str(json).unwrap();
        assert!(status.authenticated);
        let user = status.user.unwrap();
        assert_eq!(user.login, "alice");
    }

    /// Test that `GitHubUser` serializes to JSON correctly.
    #[test]
    fn test_github_user_serialization() {
        let user = GitHubUser {
            login: "bob".to_string(),
            avatar_url: "https://example.com/bob.png".to_string(),
        };
        let json = serde_json::to_string(&user).unwrap();
        assert!(json.contains("\"login\":\"bob\""));
        assert!(json.contains("avatar_url"));
    }

    /// Verify that multiple clones of AuthManager share the same underlying state.
    #[tokio::test]
    async fn test_auth_manager_clone_shares_state() {
        let manager = authenticated_manager("shared_user");
        let clone = manager.clone();

        // Both should see the authenticated state
        assert!(manager.status().await.authenticated);
        assert!(clone.status().await.authenticated);

        // Logout via clone, original should also see unauthenticated
        let _ = clone.logout().await;
        assert!(!manager.status().await.authenticated);
    }

    /// Test that token() returns the correct token after being authenticated via helper.
    #[tokio::test]
    async fn test_token_value_matches_stored_token() {
        let manager = authenticated_manager("tokenuser");
        let token = manager.token().await;
        assert_eq!(token.as_deref(), Some("ghp_fake_test_token"));
    }

    /// Test that status() returns the correct user login after being authenticated.
    #[tokio::test]
    async fn test_status_user_login_matches() {
        let manager = authenticated_manager("specific_login_name");
        let status = manager.status().await;
        assert_eq!(status.user.unwrap().login, "specific_login_name");
    }

    async fn device_fixture(manager: &AuthManager, seconds: u64) {
        let generation = manager.reserve_attempt().await;
        *manager.pending_device_flow.lock().await = Some(PendingDeviceFlow {
            code: "fixture".into(),
            generation,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(seconds),
            interval: 1,
        });
        *manager.validation.lock().await = Ok(GitHubUser {
            login: "fixture".into(),
            avatar_url: String::new(),
        });
    }

    #[tokio::test]
    async fn device_poll_transport_cannot_outlive_code() {
        use axum::{routing::post, Router};
        let manager = AuthManager::new();
        device_fixture(&manager, 3).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let received = Arc::new(tokio::sync::Notify::new());
        let signal = received.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/",
                    post(move || {
                        let signal = signal.clone();
                        async move {
                            signal.notify_one();
                            std::future::pending::<()>().await;
                            axum::Json(serde_json::json!({"access_token": "fixture"}))
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let endpoint = format!("http://{address}");
        let m = manager.clone();
        let task = tokio::spawn(async move { m.poll_device_flow_at("fixture", &endpoint).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), received.notified())
            .await
            .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(4), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result.unwrap_err().downcast_ref::<AuthFailure>(),
            Some(&AuthFailure::Expired)
        );
        assert!(!manager.status().await.authenticated);
        assert!(manager
            .credentials
            .get(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
            .await
            .unwrap()
            .is_none());
        server.abort();
    }

    #[tokio::test]
    async fn device_poll_maps_denial_expiry_and_success_from_real_http() {
        use axum::{routing::post, Router};
        for (body, expected) in [
            (
                serde_json::json!({"error":"access_denied"}),
                Some(AuthFailure::Denied),
            ),
            (
                serde_json::json!({"error":"expired_token"}),
                Some(AuthFailure::Expired),
            ),
            (
                serde_json::json!({"error":"unknown"}),
                Some(AuthFailure::Upstream),
            ),
            (serde_json::json!({"access_token":"synthetic"}), None),
        ] {
            let manager = AuthManager::new();
            device_fixture(&manager, 10).await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    Router::new().route(
                        "/",
                        post(move || {
                            let body = body.clone();
                            async move { axum::Json(body) }
                        }),
                    ),
                )
                .await
                .unwrap();
            });
            let result = manager
                .poll_device_flow_at("fixture", &format!("http://{addr}"))
                .await;
            match expected {
                Some(error) => {
                    assert_eq!(
                        result.unwrap_err().downcast_ref::<AuthFailure>(),
                        Some(&error)
                    );
                    assert!(!manager.status().await.authenticated);
                }
                None => {
                    assert_eq!(result.unwrap().login, "fixture");
                    assert_eq!(
                        manager
                            .credentials
                            .get(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
                            .await
                            .unwrap()
                            .as_deref(),
                        Some("synthetic")
                    );
                }
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn stale_device_code_cannot_claim_or_supersede_new_flow() {
        let manager = AuthManager::new();
        let generation = manager.reserve_attempt().await;
        *manager.pending_device_flow.lock().await = Some(PendingDeviceFlow {
            code: "new".into(),
            generation,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            interval: 5,
        });
        assert!(manager.claim_device_flow("old").await.is_err());
        assert!(manager.is_current_attempt(generation));
        assert!(manager.claim_device_flow("new").await.is_ok());
        assert!(manager.claim_device_flow("new").await.is_err());
    }

    #[tokio::test]
    async fn delayed_bad_credentials_does_not_invalidate_replacement() {
        let manager = authenticated_manager("current");
        assert!(!manager
            .invalidate_token_if_current("old-token")
            .await
            .unwrap());
        assert!(manager.status().await.authenticated);
        assert!(manager
            .invalidate_token_if_current("ghp_fake_test_token")
            .await
            .unwrap());
        assert!(!manager.status().await.authenticated);
    }

    #[tokio::test]
    async fn test_logout_invalidates_in_flight_auth_attempt() {
        let manager = authenticated_manager("octocat");
        let attempt = manager.begin_auth_attempt();
        manager.logout().await.unwrap();
        assert!(!manager.is_current_attempt(attempt));
        assert!(manager.token().await.is_none());
    }
}
