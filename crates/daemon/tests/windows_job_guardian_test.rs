#![cfg(windows)]

// Exercise the real packaged daemon's hidden guardian entrypoint, not a
// duplicate in-process guardian. All child processes are isolated fixtures.
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use windows_sys::Win32::{
    Foundation::HANDLE,
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation, OpenJobObjectW,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        SystemServices::{JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE},
        Threading::{
            OpenProcess, CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        },
    },
};

fn handle(raw: HANDLE) -> OwnedHandle {
    assert!(!raw.is_null(), "{}", std::io::Error::last_os_error());
    unsafe { OwnedHandle::from_raw_handle(raw) }
}

fn active(job: &OwnedHandle) -> u32 {
    let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
    assert_ne!(
        unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                std::mem::size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        },
        0
    );
    info.ActiveProcesses
}

#[tokio::test]
async fn guardian_keeps_job_alive_across_daemon_handle_loss_and_allows_reopen() {
    let scope = uuid::Uuid::new_v4().to_string();
    let pipe = homerund::platform::ipc::pipe_name().unwrap();
    let sid = pipe.strip_prefix(r"\\.\pipe\homerun-daemon-").unwrap();
    let name: Vec<u16> = format!("Global\\HomeRun.Job.{sid}.{scope}")
        .encode_utf16()
        .chain([0])
        .collect();
    let job = handle(unsafe { CreateJobObjectW(std::ptr::null(), name.as_ptr()) });
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    assert_ne!(
        unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        },
        0
    );
    let mut root = tokio::process::Command::new("cmd.exe")
        .args(["/D", "/C", "ping -n 40 127.0.0.1 >NUL"])
        .creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // A single executable is enough for the negative membership check.
    // Avoid leaving a shell-spawned grandchild behind during fixture cleanup.
    let mut unrelated = tokio::process::Command::new("ping.exe")
        .args(["-n", "40", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = root.id().unwrap();
    let process = handle(unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) });
    assert_ne!(
        unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) },
        0
    );
    let mut guardian = tokio::process::Command::new(env!("CARGO_BIN_EXE_homerund"))
        .args(["--native-job-guardian", &scope, &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut reply = [0; 6];
    tokio::time::timeout(
        Duration::from_secs(8),
        guardian.stdout.as_mut().unwrap().read_exact(&mut reply),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&reply, b"READY\n");
    drop(job);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        root.try_wait().unwrap().is_none(),
        "guardian must retain the last Job handle"
    );

    let recovered = handle(unsafe {
        OpenJobObjectW(JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE, 0, name.as_ptr())
    });
    assert!(active(&recovered) > 0);
    let other = handle(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            unrelated.id().unwrap(),
        )
    });
    let mut member = 1;
    assert_ne!(
        unsafe {
            IsProcessInJob(
                other.as_raw_handle(),
                recovered.as_raw_handle(),
                &mut member,
            )
        },
        0
    );
    assert_eq!(member, 0);
    assert_ne!(
        unsafe { TerminateJobObject(recovered.as_raw_handle(), 1) },
        0
    );
    tokio::time::timeout(Duration::from_secs(10), root.wait())
        .await
        .unwrap()
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), guardian.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    assert_eq!(active(&recovered), 0);
    assert!(unrelated.try_wait().unwrap().is_none());
    unrelated.kill().await.unwrap();
}
