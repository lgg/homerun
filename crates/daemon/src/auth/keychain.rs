use anyhow::Result;

use anyhow::Context;

#[cfg(not(test))]
fn legacy_path() -> Result<std::path::PathBuf> {
    Ok(dirs::home_dir()
        .context("No home directory for credential migration")?
        .join(".homerun")
        .join("auth.json"))
}

#[cfg(not(test))]
async fn remove_legacy() -> Result<()> {
    match tokio::fs::remove_file(legacy_path()?).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Cannot remove legacy plaintext credential"),
    }
}

#[cfg(not(test))]
pub async fn store_token(service: &str, account: &str, token: &str) -> Result<()> {
    native_store(service, account, token).await?;
    // The secure write has committed. Report cleanup separately instead of
    // returning an apparent failed login after replacing the stored token.
    if let Err(error) = remove_legacy().await {
        tracing::error!(%error, "Credential saved securely, but legacy plaintext cleanup requires attention");
    }
    Ok(())
}

/// Restore a legacy credential only after a confirmed missing secure value.
/// The caller supplies the real native write/readback or an isolated fixture.
async fn restore_legacy<F, Fut>(
    path: &std::path::Path,
    secure: Result<Option<String>>,
    persist_and_verify: F,
) -> Result<Option<String>>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    async fn cleanup(path: &std::path::Path) -> Result<()> {
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("Cannot remove legacy plaintext credential"),
        }
    }
    if let Some(token) = secure? {
        if let Err(error) = cleanup(path).await {
            tracing::error!(%error, "Legacy plaintext credential cleanup requires attention");
        }
        return Ok(Some(token));
    }
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Cannot read legacy credential"),
    };
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    file.take(16 * 1024 + 1).read_to_end(&mut bytes).await?;
    anyhow::ensure!(
        bytes.len() <= 16 * 1024,
        "Legacy credential exceeds size limit"
    );
    let token = String::from_utf8(bytes).context("Invalid legacy credential encoding")?;
    let token = token.trim().to_owned();
    if token.is_empty() {
        cleanup(path).await?;
        return Ok(None);
    }
    persist_and_verify(token.clone()).await?;
    if let Err(error) = cleanup(path).await {
        tracing::error!(%error, "Credential migrated securely, but legacy plaintext cleanup requires attention");
    }
    Ok(Some(token))
}

#[cfg(not(test))]
pub async fn get_token(service: &str, account: &str) -> Result<Option<String>> {
    let path = legacy_path()?;
    restore_legacy(
        &path,
        native_get(service, account).await,
        |value| async move {
            native_store(service, account, &value).await?;
            anyhow::ensure!(
                native_get(service, account).await?.as_deref() == Some(value.as_str()),
                "Cannot verify migrated native credential"
            );
            Ok(())
        },
    )
    .await
}

#[cfg(not(test))]
pub async fn delete_token(service: &str, account: &str) -> Result<()> {
    remove_legacy().await?;
    native_delete(service, account).await
}

#[cfg(target_os = "macos")]
mod native {
    use anyhow::Result;
    use security_framework::passwords::{
        delete_generic_password, generic_password, set_generic_password, PasswordOptions,
    };

    // Security.framework errSecItemNotFound.
    const ITEM_NOT_FOUND: i32 = -25300;

    pub fn store(service: &str, account: &str, token: &str) -> Result<()> {
        set_generic_password(service, account, token.as_bytes())?;
        Ok(())
    }

    pub fn get(service: &str, account: &str) -> Result<Option<String>> {
        match generic_password(PasswordOptions::new_generic_password(service, account)) {
            Ok(bytes) => Ok(Some(String::from_utf8(bytes)?)),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn delete(service: &str, account: &str) -> Result<()> {
        match delete_generic_password(service, account) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(windows)]
mod native {
    use anyhow::{Context, Result};
    use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn target(service: &str, account: &str) -> Vec<u16> {
        wide(&format!("{service}/{account}"))
    }

    fn missing(error: &std::io::Error) -> bool {
        error.raw_os_error() == Some(ERROR_NOT_FOUND as i32)
    }

    pub fn store(service: &str, account: &str, token: &str) -> Result<()> {
        let mut target = target(service, account);
        let mut username = wide(account);
        let mut bytes = token.as_bytes().to_vec();
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: u32::try_from(bytes.len())?,
            CredentialBlob: bytes.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: username.as_mut_ptr(),
            ..Default::default()
        };
        // All buffers outlive CredWriteW; the API copies the credential.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(std::io::Error::last_os_error()).context("Credential Manager write failed");
        }
        Ok(())
    }

    pub fn get(service: &str, account: &str) -> Result<Option<String>> {
        let target = target(service, account);
        let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
            let error = std::io::Error::last_os_error();
            return if missing(&error) {
                Ok(None)
            } else {
                Err(error.into())
            };
        }
        if credential.is_null() {
            anyhow::bail!("Credential Manager returned a null credential");
        }
        // CredReadW owns one allocation; copy its blob before CredFree.
        let bytes = unsafe {
            let value = &*credential;
            let bytes = if value.CredentialBlobSize == 0 {
                Vec::new()
            } else if value.CredentialBlob.is_null() {
                CredFree(credential.cast());
                anyhow::bail!("Credential Manager returned a null password");
            } else {
                std::slice::from_raw_parts(value.CredentialBlob, value.CredentialBlobSize as usize)
                    .to_vec()
            };
            CredFree(credential.cast());
            bytes
        };
        Ok(Some(String::from_utf8(bytes)?))
    }

    pub fn delete(service: &str, account: &str) -> Result<()> {
        let target = target(service, account);
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let error = std::io::Error::last_os_error();
            if !missing(&error) {
                return Err(error.into());
            }
        }
        Ok(())
    }
}

#[cfg(any(windows, target_os = "macos"))]
async fn native_store(service: &str, account: &str, token: &str) -> Result<()> {
    let (service, account, token) = (service.to_owned(), account.to_owned(), token.to_owned());
    tokio::task::spawn_blocking(move || native::store(&service, &account, &token))
        .await
        .context("Credential write task failed")?
}

#[cfg(any(windows, target_os = "macos"))]
async fn native_get(service: &str, account: &str) -> Result<Option<String>> {
    let (service, account) = (service.to_owned(), account.to_owned());
    tokio::task::spawn_blocking(move || native::get(&service, &account))
        .await
        .context("Credential read task failed")?
}

#[cfg(any(windows, target_os = "macos"))]
async fn native_delete(service: &str, account: &str) -> Result<()> {
    let (service, account) = (service.to_owned(), account.to_owned());
    tokio::task::spawn_blocking(move || native::delete(&service, &account))
        .await
        .context("Credential deletion task failed")?
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn secret_tool(
    operation: &str,
    service: &str,
    account: &str,
    token: Option<&str>,
) -> Result<std::process::Output> {
    use tokio::io::AsyncWriteExt;
    let mut command = tokio::process::Command::new("secret-tool");
    command.arg(operation);
    if token.is_some() {
        command.arg("--label=HomeRun GitHub token");
    } else if operation == "search" {
        command.args(["--all", "--unlock"]);
    }
    command
        .args(["service", service, "account", account])
        .stdin(if token.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().context(
        "Secret Service requires secret-tool (libsecret-tools) and an unlocked user keyring",
    )?;
    tokio::time::timeout(std::time::Duration::from_secs(30), async move {
        if let Some(token) = token {
            let mut input = child
                .stdin
                .take()
                .context("Secret Service input unavailable")?;
            input.write_all(token.as_bytes()).await?;
            input.shutdown().await?;
        }
        Ok(child.wait_with_output().await?)
    })
    .await
    .context("Secret Service request timed out")?
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn native_store(service: &str, account: &str, token: &str) -> Result<()> {
    let result = secret_tool("store", service, account, Some(token)).await?;
    if !result.status.success() {
        anyhow::bail!(
            "Secret Service could not save the token ({})",
            result.status
        );
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn native_get(service: &str, account: &str) -> Result<Option<String>> {
    let result = secret_tool("lookup", service, account, None).await?;
    if result.status.success() {
        let token = String::from_utf8(result.stdout)?
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if token.is_empty() {
            anyhow::bail!("Secret Service returned an empty credential");
        }
        return Ok(Some(token));
    }
    if result.status.code() == Some(1) && result.stderr.is_empty() && result.stdout.is_empty() {
        // A lookup can fail for a locked collection. Require a second search
        // with unlocking enabled before accepting an empty result.
        let search = secret_tool("search", service, account, None).await?;
        if search.status.success() && search.stdout.is_empty() && search.stderr.is_empty() {
            return Ok(None);
        }
        if search.status.success() && !search.stdout.is_empty() {
            let retry = secret_tool("lookup", service, account, None).await?;
            if retry.status.success() {
                let token = String::from_utf8(retry.stdout)?
                    .trim_end_matches(['\r', '\n'])
                    .to_owned();
                if !token.is_empty() {
                    return Ok(Some(token));
                }
            }
        }
        anyhow::bail!("Secret Service credential presence could not be verified");
    }
    anyhow::bail!("Secret Service lookup failed ({})", result.status)
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn native_delete(service: &str, account: &str) -> Result<()> {
    // Lookup requests an unlock before clear, which only removes unlocked items.
    if native_get(service, account).await?.is_none() {
        return Ok(());
    }
    let result = secret_tool("clear", service, account, None).await?;
    if !result.status.success() && !(result.status.code() == Some(1) && result.stderr.is_empty()) {
        anyhow::bail!("Secret Service deletion failed ({})", result.status);
    }
    if native_get(service, account).await?.is_some() {
        anyhow::bail!("Secret Service credential remains after deletion");
    }
    Ok(())
}

/// A credential store belongs to one AuthManager and all its clones.
/// Test instances use an isolated transactional memory store, never a global
/// no-op backend or the host's real credential.
#[derive(Clone, Default)]
pub(super) struct CredentialStore {
    #[cfg(test)]
    values: std::sync::Arc<tokio::sync::Mutex<std::collections::HashMap<(String, String), String>>>,
    #[cfg(test)]
    pub(super) fail_writes: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl CredentialStore {
    pub(super) async fn store(&self, service: &str, account: &str, value: &str) -> Result<()> {
        #[cfg(not(test))]
        {
            store_token(service, account, value).await
        }
        #[cfg(test)]
        {
            if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("Injected credential write failure");
            }
            self.values
                .lock()
                .await
                .insert((service.into(), account.into()), value.into());
            Ok(())
        }
    }

    pub(super) async fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        #[cfg(not(test))]
        {
            get_token(service, account).await
        }
        #[cfg(test)]
        {
            Ok(self
                .values
                .lock()
                .await
                .get(&(service.into(), account.into()))
                .cloned())
        }
    }

    pub(super) async fn delete(&self, service: &str, account: &str) -> Result<()> {
        #[cfg(not(test))]
        {
            delete_token(service, account).await
        }
        #[cfg(test)]
        {
            if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("Injected credential deletion failure");
            }
            self.values
                .lock()
                .await
                .remove(&(service.into(), account.into()));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_restore_never_deletes_plaintext_on_locked_store_or_failed_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        tokio::fs::write(&path, "synthetic-legacy\n").await.unwrap();
        let locked = restore_legacy(&path, Err(anyhow::anyhow!("locked")), |_| async {
            panic!("must not attempt migration if secure presence is unknown");
        })
        .await;
        assert!(locked.is_err());
        assert!(path.exists());
        let failed = restore_legacy(&path, Ok(None), |_| async {
            anyhow::bail!("injected write or readback failure");
        })
        .await;
        assert!(failed.is_err());
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "synthetic-legacy\n"
        );
        let store = CredentialStore::default();
        let clone = store.clone();
        let result = restore_legacy(&path, Ok(None), |value| async move {
            clone.store("fixture", "account", &value).await?;
            anyhow::ensure!(
                clone.get("fixture", "account").await?.as_deref() == Some(value.as_str())
            );
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(result.as_deref(), Some("synthetic-legacy"));
        assert!(!path.exists());
        assert_eq!(store.get("fixture", "account").await.unwrap(), result);
        tokio::fs::write(&path, "outdated").await.unwrap();
        let result = restore_legacy(&path, Ok(Some("secure-new".into())), |_| async {
            panic!("existing secure credential must win");
        })
        .await
        .unwrap();
        assert_eq!(result.as_deref(), Some("secure-new"));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn test_isolated_store_roundtrip_and_failed_mutations() {
        let store = CredentialStore::default();
        let other = CredentialStore::default();
        store.store("test", "account", "token").await.unwrap();
        assert_eq!(
            store
                .clone()
                .get("test", "account")
                .await
                .unwrap()
                .as_deref(),
            Some("token")
        );
        assert_eq!(store.get("test", "other").await.unwrap(), None);
        assert_eq!(other.get("test", "account").await.unwrap(), None);
        store
            .fail_writes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(store.store("test", "account", "replacement").await.is_err());
        assert!(store.delete("test", "account").await.is_err());
        assert_eq!(
            store.get("test", "account").await.unwrap().as_deref(),
            Some("token")
        );
        store
            .fail_writes
            .store(false, std::sync::atomic::Ordering::SeqCst);
        store.delete("test", "account").await.unwrap();
        assert_eq!(store.get("test", "account").await.unwrap(), None);
    }

    // Explicit opt-in because it requires a real unlocked native credential
    // store. Unique synthetic service/account; never touches GitHub auth.
    #[tokio::test]
    #[ignore = "requires an unlocked native credential store; run on an isolated test account"]
    async fn native_credential_contract() {
        let service = format!("com.homerun.test.{}", uuid::Uuid::new_v4());
        let account = "synthetic";
        let result = async {
            assert_eq!(native_get(&service, account).await?, None);
            native_store(&service, account, "synthetic-value").await?;
            let actual = native_get(&service, account).await?;
            anyhow::ensure!(
                actual.as_deref() == Some("synthetic-value"),
                "Native roundtrip failed"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let cleanup = native_delete(&service, account).await;
        cleanup.unwrap();
        result.unwrap();
        assert_eq!(native_get(&service, account).await.unwrap(), None);
    }
}

// Keep container secrets in a distinct native credential namespace. The
// legacy GitHub token migration must never run for these references.
#[cfg(not(test))]
const CONTAINER_SECRET_SERVICE: &str = "com.homerun.container-env";

#[derive(Clone, Default)]
pub(crate) struct ContainerSecretStore {
    #[cfg(test)]
    values: std::sync::Arc<tokio::sync::Mutex<std::collections::HashMap<String, String>>>,
    #[cfg(test)]
    pub(crate) locked: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) fn valid_container_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

pub(crate) fn validate_container_secret(name: &str, value: &str) -> Result<()> {
    anyhow::ensure!(
        valid_container_secret_name(name)
            && !value.is_empty()
            && value.len() <= 2048
            && !value.contains(['\0', '\r', '\n']),
        "Invalid container secret name or value"
    );
    Ok(())
}

impl ContainerSecretStore {
    pub(crate) async fn put(&self, name: &str, value: &str) -> Result<()> {
        validate_container_secret(name, value)?;
        #[cfg(not(test))]
        {
            native_store(CONTAINER_SECRET_SERVICE, name, value).await
        }
        #[cfg(test)]
        {
            anyhow::ensure!(
                !self.locked.load(std::sync::atomic::Ordering::SeqCst),
                "Injected locked store"
            );
            self.values
                .lock()
                .await
                .insert(name.to_owned(), value.to_owned());
            Ok(())
        }
    }

    pub(crate) async fn get(&self, name: &str) -> Result<Option<String>> {
        if !valid_container_secret_name(name) {
            anyhow::bail!("Invalid container secret reference");
        }
        #[cfg(not(test))]
        {
            native_get(CONTAINER_SECRET_SERVICE, name).await
        }
        #[cfg(test)]
        {
            anyhow::ensure!(
                !self.locked.load(std::sync::atomic::Ordering::SeqCst),
                "Injected locked store"
            );
            Ok(self.values.lock().await.get(name).cloned())
        }
    }

    pub(crate) async fn delete(&self, name: &str) -> Result<()> {
        if !valid_container_secret_name(name) {
            anyhow::bail!("Invalid container secret reference");
        }
        #[cfg(not(test))]
        {
            native_delete(CONTAINER_SECRET_SERVICE, name).await
        }
        #[cfg(test)]
        {
            anyhow::ensure!(
                !self.locked.load(std::sync::atomic::Ordering::SeqCst),
                "Injected locked store"
            );
            self.values.lock().await.remove(name);
            Ok(())
        }
    }
}
