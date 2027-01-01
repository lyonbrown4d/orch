//! Windows process liveness and recovery must use the same kernel handle.
//! A PID can still appear in a process enumeration while its image is gone.
use super::{Outcome, native::Identity};
use std::{
    ffi::OsString,
    io,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        QueryFullProcessImageNameW, WaitForSingleObject,
    },
};

fn open(pid: u32) -> Outcome<Option<OwnedHandle>> {
    // SAFETY: non-inheritable handle returned by OpenProcess, owned exactly once.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(format!("open service process {pid}: {e}"));
    }
    // SAFETY: successful OpenProcess returns a valid closeable process handle.
    Ok(Some(unsafe { OwnedHandle::from_raw_handle(raw) }))
}

fn exited(handle: &impl AsRawHandle, ms: u32) -> Outcome<bool> {
    // SAFETY: handle is held alive for this call and has SYNCHRONIZE rights.
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(format!("wait for process: {}", io::Error::last_os_error())),
    }
}

// During teardown the image can disappear shortly before the process handle
// becomes signaled. Only a confirmed exit can replace an identification error.
fn query_failure(
    pid: u32,
    error: io::Error,
    wait: impl FnOnce(u32) -> Outcome<bool>,
) -> Outcome<Option<Identity>> {
    let timeout = if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
        250
    } else {
        0
    };
    if wait(timeout)? {
        return Ok(None);
    }
    Err(format!("identify service process {pid}: {error}"))
}

fn identify(handle: &impl AsRawHandle, pid: u32) -> Outcome<Option<Identity>> {
    if exited(handle, 0)? {
        return Ok(None);
    }
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let mut path = vec![0u16; 32768];
    let mut size = path.len() as u32;
    let raw = handle.as_raw_handle();
    // SAFETY: each FILETIME has its own storage. The image buffer has size UTF-16 units.
    let ok = unsafe {
        GetProcessTimes(raw, &mut creation, &mut exit, &mut kernel, &mut user) != 0
            && QueryFullProcessImageNameW(raw, 0, path.as_mut_ptr(), &mut size) != 0
    };
    if !ok {
        return query_failure(pid, io::Error::last_os_error(), |ms| exited(handle, ms));
    }
    if exited(handle, 0)? {
        return Ok(None);
    }
    Ok(Some(Identity {
        pid,
        started: ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64,
        exe: PathBuf::from(OsString::from_wide(&path[..size as usize])),
    }))
}

pub(super) fn child_identity(child: &Child) -> Outcome<Option<Identity>> {
    identify(child, child.id())
}

pub(super) fn current(pid: u32) -> Outcome<Option<Identity>> {
    let Some(handle) = open(pid)? else {
        return Ok(None);
    };
    identify(&handle, pid)
}

pub(super) fn stop(saved: &Identity) -> Outcome<()> {
    let Some(handle) = open(saved.pid)? else {
        return Ok(());
    };
    if identify(&handle, saved.pid)?.as_ref() != Some(saved) {
        return Ok(());
    }
    // Keep this verified handle open across taskkill /T to prevent PID reuse.
    let system = std::env::var_os("SystemRoot").ok_or("SystemRoot missing")?;
    let output = Command::new(PathBuf::from(system).join("System32/taskkill.exe"))
        .args(["/PID", &saved.pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("terminate process tree: {e}"))?;
    if exited(&handle, 10000)? {
        return Ok(());
    }
    Err(format!(
        "process {} did not exit: {}",
        saved.pid,
        String::from_utf8_lossy(&output.stderr)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denied() -> io::Error {
        io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)
    }

    #[test]
    fn image_disappearing_before_exit_waits_for_the_process_signal() {
        let result = query_failure(42, denied(), |timeout| {
            assert_eq!(timeout, 250);
            Ok(true)
        });
        assert_eq!(result.unwrap(), None);
    }

    #[test]
    fn access_denied_without_confirmed_exit_still_fails() {
        let reason = query_failure(42, denied(), |_| Ok(false)).unwrap_err();
        assert_eq!(reason, format!("identify service process 42: {}", denied()));
        let failed = query_failure(42, denied(), |_| Err("wait failed".into()));
        assert_eq!(failed.unwrap_err(), "wait failed");
    }
}
