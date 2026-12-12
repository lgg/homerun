/// Platform-aware IPC primitives for the daemon server.
///
/// On Unix, the daemon listens on a Unix domain socket (`daemon.sock`).
/// On Windows, each account has its own SID-scoped named pipe.
#[cfg(windows)]
#[path = "../../../ipc_identity.rs"]
mod ipc_identity;
#[cfg(windows)]
pub fn pipe_name() -> std::io::Result<String> {
    ipc_identity::pipe_name()
}

#[cfg(windows)]
pub(crate) fn current_user_sid() -> std::io::Result<String> {
    ipc_identity::current_user_sid()
}

/// Check whether a daemon is already reachable on the platform IPC endpoint.
#[cfg(windows)]
pub async fn is_daemon_reachable(pipe_name: &str) -> bool {
    match ipc_identity::open_verified_pipe(pipe_name) {
        Ok(_) => true,
        Err(error) => !matches!(error.raw_os_error(), Some(2 | 3)),
    }
}

#[cfg(unix)]
pub async fn is_daemon_reachable(socket_path: &std::path::Path) -> bool {
    tokio::net::UnixStream::connect(socket_path).await.is_ok()
}

#[cfg(unix)]
pub mod unix_socket {
    use std::{io, time::Duration};
    use tokio::net::{unix::SocketAddr, UnixListener, UnixStream};

    /// Reject foreign-account peers before handing a connection to HTTP.
    /// Directory/socket permissions are still required; checking the peer
    /// provides an independent kernel-enforced account check.
    pub struct SameUserUnixListener {
        listener: UnixListener,
        uid: u32,
    }

    fn verify_uid(expected: u32, actual: u32) -> io::Result<()> {
        if actual != expected {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "IPC connection is from another Unix account",
            ));
        }
        Ok(())
    }

    impl SameUserUnixListener {
        pub fn new(listener: UnixListener) -> Self {
            Self {
                listener,
                uid: unsafe { libc::geteuid() },
            }
        }
    }

    impl axum::serve::Listener for SameUserUnixListener {
        type Io = UnixStream;
        type Addr = SocketAddr;

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            let mut delay = Duration::from_millis(50);
            loop {
                match self.listener.accept().await {
                    Ok((stream, address)) => {
                        match stream
                            .peer_cred()
                            .and_then(|peer| verify_uid(self.uid, peer.uid()))
                        {
                            Ok(()) => return (stream, address),
                            Err(error) => {
                                // Do not expose HTTP handlers to an unverified peer.
                                drop(stream);
                                tracing::warn!(%error, "Rejected Unix IPC connection");
                            }
                        }
                    }
                    Err(error) => tracing::warn!(%error, "Unix IPC accept failed"),
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
        }

        fn local_addr(&self) -> io::Result<Self::Addr> {
            self.listener.local_addr()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use axum::serve::Listener;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[tokio::test]
        async fn same_account_is_accepted_and_mismatched_uid_is_rejected() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("peer.sock");
            let mut listener = SameUserUnixListener::new(UnixListener::bind(&path).unwrap());
            assert!(verify_uid(listener.uid, listener.uid).is_ok());
            assert_eq!(
                verify_uid(listener.uid, listener.uid.wrapping_add(1))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            let mut client = UnixStream::connect(&path).await.unwrap();
            let (mut server, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap();
            client.write_all(b"ping").await.unwrap();
            let mut message = [0; 4];
            server.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"ping");
        }
    }
}

// ---------------------------------------------------------------------------
// Windows: NamedPipeListener that implements axum's `Listener` trait
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub mod named_pipe {
    use std::io;
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

    fn create_pipe(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        // The ACL grants access only to the current account SID. Every new
        // instance uses the same explicit protected DACL, not the token default.
        let sid = super::ipc_identity::current_user_sid()?;
        let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid})")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let result = unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    name,
                    (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                )
        };
        unsafe {
            LocalFree(descriptor);
        }
        result
    }

    /// A listener that accepts connections on a Windows named pipe.
    ///
    /// Each call to [`accept_client`] waits for a client to connect, then creates a
    /// fresh pipe instance so the next client can connect immediately.
    pub struct NamedPipeListener {
        pipe_name: String,
        current: NamedPipeServer,
    }

    impl NamedPipeListener {
        /// Create a new listener bound to `pipe_name`.
        ///
        /// `first_pipe_instance(true)` ensures we fail fast if another daemon
        /// already owns this pipe.
        pub fn bind(pipe_name: &str) -> io::Result<Self> {
            let server = create_pipe(pipe_name, true)?;
            Ok(Self {
                pipe_name: pipe_name.to_string(),
                current: server,
            })
        }

        /// Wait for a client to connect, then return the connected pipe.
        async fn accept_client(&mut self) -> io::Result<NamedPipeServer> {
            // Wait for a client on the current instance.
            if let Err(error) = self.current.connect().await {
                if let Ok(replacement) = create_pipe(&self.pipe_name, false) {
                    self.current = replacement;
                } else if let Err(reset_error) = self.current.disconnect() {
                    tracing::warn!(%reset_error, "Cannot reset named pipe");
                }
                return Err(error);
            }
            // Reserve the next listener before handing off the connected pipe.
            let new_server = match create_pipe(&self.pipe_name, false) {
                Ok(server) => server,
                Err(error) => {
                    if let Err(disconnect_error) = self.current.disconnect() {
                        tracing::warn!(%disconnect_error, "Cannot reset named pipe");
                    }
                    return Err(error);
                }
            };
            let connected = std::mem::replace(&mut self.current, new_server);
            Ok(connected)
        }

        /// Return the pipe name this listener is bound to.
        pub fn pipe_name(&self) -> &str {
            &self.pipe_name
        }
    }

    // -- Implement axum 0.8 `Listener` so we can pass this to `axum::serve` --

    impl axum::serve::Listener for NamedPipeListener {
        type Io = NamedPipeServer;
        type Addr = String;

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            let mut delay = std::time::Duration::from_millis(50);
            loop {
                match self.accept_client().await {
                    Ok(server) => return (server, self.pipe_name.clone()),
                    Err(e) => {
                        tracing::error!("Named-pipe accept error: {e}");
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(std::time::Duration::from_secs(5));
                    }
                }
            }
        }

        fn local_addr(&self) -> io::Result<Self::Addr> {
            Ok(self.pipe_name.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn test_pipe_name_format() {
        let name = super::pipe_name().unwrap();
        assert!(name.starts_with(r"\\.\pipe\homerun-daemon-S-"));
        assert_eq!(name, super::pipe_name().unwrap());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn same_account_reconnects_and_second_owner_is_rejected() {
        use axum::serve::Listener;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let name = format!(
            r"{}-test-{}",
            super::pipe_name().unwrap(),
            uuid::Uuid::new_v4()
        );
        let mut listener = super::named_pipe::NamedPipeListener::bind(&name).unwrap();
        assert!(super::named_pipe::NamedPipeListener::bind(&name).is_err());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for _ in 0..2 {
                let mut client = super::ipc_identity::open_verified_pipe(&name).unwrap();
                let (mut server, address) = listener.accept().await;
                assert_eq!(address, name);
                client.write_all(b"ping").await.unwrap();
                let mut message = [0; 4];
                server.read_exact(&mut message).await.unwrap();
                assert_eq!(&message, b"ping");
                server.write_all(b"pong").await.unwrap();
                client.read_exact(&mut message).await.unwrap();
                assert_eq!(&message, b"pong");
            }
        })
        .await
        .unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_is_daemon_reachable_returns_false_when_no_daemon() {
        // A random pipe name that definitely isn't running
        let reachable =
            super::is_daemon_reachable(r"\\.\pipe\homerun-daemon-test-nonexistent").await;
        assert!(!reachable);
    }
}
