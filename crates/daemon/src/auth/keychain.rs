use anyhow::Result;

#[cfg(not(test))]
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

#[cfg(test)]
pub async fn store_token(_service: &str, _account: &str, _token: &str) -> Result<()> {
    Ok(())
}

#[cfg(not(test))]
pub async fn get_token(service: &str, account: &str) -> Result<Option<String>> {
    if let Some(token) = native_get(service, account).await? {
        if let Err(error) = remove_legacy().await {
            tracing::error!(%error, "Legacy plaintext credential cleanup requires attention");
        }
        return Ok(Some(token));
    }
    let token = match tokio::fs::read_to_string(legacy_path()?).await {
        Ok(token) => token.trim().to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Cannot read legacy credential"),
    };
    if token.is_empty() {
        remove_legacy().await?;
        return Ok(None);
    }
    // Migration never removes the old credential before the native store accepts it.
    store_token(service, account, &token).await?;
    Ok(Some(token))
}

#[cfg(test)]
pub async fn get_token(_service: &str, _account: &str) -> Result<Option<String>> {
    Ok(None)
}

#[cfg(not(test))]
pub async fn delete_token(service: &str, account: &str) -> Result<()> {
    remove_legacy().await?;
    native_delete(service, account).await
}

#[cfg(test)]
pub async fn delete_token(_service: &str, _account: &str) -> Result<()> {
    Ok(())
}

#[cfg(all(not(test), target_os = "macos"))]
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

#[cfg(all(not(test), windows))]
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

#[cfg(all(not(test), any(windows, target_os = "macos")))]
async fn native_store(service: &str, account: &str, token: &str) -> Result<()> {
    let (service, account, token) = (service.to_owned(), account.to_owned(), token.to_owned());
    tokio::task::spawn_blocking(move || native::store(&service, &account, &token))
        .await
        .context("Credential write task failed")?
}

#[cfg(all(not(test), any(windows, target_os = "macos")))]
async fn native_get(service: &str, account: &str) -> Result<Option<String>> {
    let (service, account) = (service.to_owned(), account.to_owned());
    tokio::task::spawn_blocking(move || native::get(&service, &account))
        .await
        .context("Credential read task failed")?
}

#[cfg(all(not(test), any(windows, target_os = "macos")))]
async fn native_delete(service: &str, account: &str) -> Result<()> {
    let (service, account) = (service.to_owned(), account.to_owned());
    tokio::task::spawn_blocking(move || native::delete(&service, &account))
        .await
        .context("Credential deletion task failed")?
}

#[cfg(all(not(test), not(any(windows, target_os = "macos"))))]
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

#[cfg(all(not(test), not(any(windows, target_os = "macos"))))]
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

#[cfg(all(not(test), not(any(windows, target_os = "macos"))))]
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

#[cfg(all(not(test), not(any(windows, target_os = "macos"))))]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_isolated_test_backend_does_not_touch_real_credentials() {
        store_token("test", "account", "token").await.unwrap();
        assert_eq!(get_token("test", "account").await.unwrap(), None);
        delete_token("test", "account").await.unwrap();
    }
}
