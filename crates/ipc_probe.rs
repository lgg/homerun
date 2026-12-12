//! Conservative admission probe: only confirmed absence/refusal allows spawn.
#[cfg(windows)]
pub(super) fn windows_pipe_absent(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(2 | 3))
}

#[cfg(unix)]
pub(super) async fn may_start(socket: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::symlink_metadata(socket) {
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        Ok(meta) if meta.file_type().is_socket() => matches!(
            tokio::net::UnixStream::connect(socket).await,
            Err(error) if matches!(error.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound)
        ),
        Ok(_) => false,
    }
}

#[cfg(windows)]
pub(super) async fn may_start(pipe: &str) -> bool {
    match tokio::net::windows::named_pipe::ClientOptions::new().open(pipe) {
        Ok(_) => false,
        Err(error) => windows_pipe_absent(&error),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn busy_denied_and_unknown_pipe_errors_are_not_absence() {
        for code in [5, 231, 121, 233] {
            assert!(!super::windows_pipe_absent(&std::io::Error::from_raw_os_error(code)));
        }
        assert!(super::windows_pipe_absent(&std::io::Error::from_raw_os_error(2)));
        assert!(super::windows_pipe_absent(&std::io::Error::from_raw_os_error(3)));
    }
}
