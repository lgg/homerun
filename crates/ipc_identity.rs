//! Windows account identity shared by daemon, TUI and desktop discovery.
use std::io;
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

struct Token(HANDLE);
impl Drop for Token {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub(super) fn current_user_sid() -> io::Result<String> {
    process_sid(unsafe { GetCurrentProcess() })
}

fn process_sid(process: HANDLE) -> io::Result<String> {
    let mut handle = std::ptr::null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Token(handle);
    let mut length = 0u32;
    unsafe {
        GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut length);
    }
    if length < std::mem::size_of::<TOKEN_USER>() as u32 || length > 65536 {
        return Err(io::Error::other("Invalid Windows token information size"));
    }
    // Allocate pointer-aligned storage for TOKEN_USER and its SID.
    let mut buffer = vec![0usize; (length as usize).div_ceil(std::mem::size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            length,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = unsafe {
        let mut length = 0;
        while length < 256 && *sid.add(length) != 0 {
            length += 1;
        }
        if length == 256 {
            Err(io::Error::other("Invalid Windows SID string"))
        } else {
            String::from_utf16(std::slice::from_raw_parts(sid, length)).map_err(io::Error::other)
        }
    };
    unsafe {
        LocalFree(sid.cast());
    }
    let result = result?;
    if !result.starts_with("S-")
        || !result[2..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
    {
        return Err(io::Error::other("Invalid Windows SID"));
    }
    Ok(result)
}

pub(super) fn pipe_name() -> io::Result<String> {
    Ok(format!(r"\\.\pipe\homerun-daemon-{}", current_user_sid()?))
}

#[cfg(test)]
#[test]
fn endpoint_is_stable_and_account_scoped() {
    let sid = current_user_sid().unwrap();
    let name = pipe_name().unwrap();
    assert!(name.ends_with(&sid));
    assert_eq!(name, pipe_name().unwrap());
}

pub(super) fn open_verified_pipe(
    name: &str,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;

    // SECURITY_IDENTIFICATION: allow identification, never impersonation.
    // Tokio adds SECURITY_SQOS_PRESENT when setting the QoS flags.
    let client = tokio::net::windows::named_pipe::ClientOptions::new()
        .security_qos_flags(0x0001_0000)
        .open(name)?;
    let verified = (|| -> io::Result<()> {
        let handle = client.as_raw_handle() as HANDLE;
        let mut pid = 0u32;
        if unsafe { GetNamedPipeServerProcessId(handle, &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Cannot verify daemon pipe owner",
            ));
        }
        let process = Token(process);
        let server_sid = process_sid(process.0)?;
        let mut confirmed_pid = 0u32;
        if unsafe { GetNamedPipeServerProcessId(handle, &mut confirmed_pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if confirmed_pid != pid || server_sid != current_user_sid()? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Daemon pipe belongs to another account",
            ));
        }
        Ok(())
    })();
    // Once opened, even a disappearing server is not evidence of absence.
    verified.map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error))?;
    Ok(client)
}
