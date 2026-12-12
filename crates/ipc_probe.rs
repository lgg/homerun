//! Conservative admission probe: only confirmed absence/refusal allows spawn.
#[cfg(windows)]
pub(super) fn windows_pipe_absent(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(2 | 3))
}

#[cfg(unix)]
fn verify_peer_uid(expected: u32, actual: u32) -> std::io::Result<()> {
    if expected != actual {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Daemon IPC belongs to another Unix account",
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub(super) async fn connect_verified(
    socket: &std::path::Path,
) -> std::io::Result<tokio::net::UnixStream> {
    use tokio::net::UnixStream;

    // Ask the kernel for this process's effective account through a local
    // socket pair. This avoids trusting HOME metadata, a socket pathname,
    // or an environment variable as proof of the daemon's identity.
    let (own, _peer) = UnixStream::pair()?;
    let expected = own.peer_cred()?.uid();
    let stream = UnixStream::connect(socket).await?;
    verify_peer_uid(expected, stream.peer_cred()?.uid())?;
    Ok(stream)
}

#[cfg(unix)]
pub(super) async fn may_start(socket: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::symlink_metadata(socket) {
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        Ok(meta) if meta.file_type().is_socket() => matches!(
            connect_verified(socket).await,
            Err(error) if matches!(error.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound)
        ),
        Ok(_) => false,
    }
}

#[cfg(windows)]
pub(super) async fn may_start(pipe: &str) -> bool {
    match super::ipc_identity::open_verified_pipe(pipe) {
        Ok(_) => false,
        Err(error) => windows_pipe_absent(&error),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn foreign_peer_is_not_a_valid_daemon() {
        assert!(super::verify_peer_uid(1000, 1000).is_ok());
        assert_eq!(
            super::verify_peer_uid(1000, 1001).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied,
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verified_connection_accepts_same_account_socket() {
        use std::os::unix::fs::DirBuilderExt;
        #[cfg(target_os = "macos")]
        let temp_root = std::path::PathBuf::from("/tmp");
        #[cfg(not(target_os = "macos"))]
        let temp_root = std::env::temp_dir();
        let directory = temp_root.join(format!(
            "homerun-ipc-peer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let path = directory.join("s");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let connection = super::connect_verified(&path).await;
        drop(listener);
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(connection.is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn busy_denied_and_unknown_pipe_errors_are_not_absence() {
        for code in [5, 231, 121, 233] {
            assert!(!super::windows_pipe_absent(
                &std::io::Error::from_raw_os_error(code)
            ));
        }
        assert!(super::windows_pipe_absent(
            &std::io::Error::from_raw_os_error(2)
        ));
        assert!(super::windows_pipe_absent(
            &std::io::Error::from_raw_os_error(3)
        ));
    }
}
