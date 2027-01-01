//! Re-check the stored process identity before each stop signal.
use super::{Identity, Outcome, identity, is_alive, lookup};
use std::thread;
use std::time::{Duration, Instant};
use sysinfo::{Pid, Signal};

pub(super) fn stop(n: &str, saved: &Identity, grace: Duration) -> Outcome<()> {
    for (signal, timeout) in [
        (Signal::Term, grace),
        (Signal::Kill, Duration::from_secs(5)),
    ] {
        let system = lookup(saved.pid);
        if identity(&system, saved.pid)?.as_ref() != Some(saved) {
            return Ok(());
        }
        let process = system
            .process(Pid::from_u32(saved.pid))
            .ok_or("process not found")?;
        if !process.kill_with(signal).unwrap_or(false) {
            if signal == Signal::Term {
                continue;
            }
            if is_alive(saved)? {
                return Err(format!("failed to terminate {n}"));
            }
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !is_alive(saved)? {
                return Ok(());
            }
            thread::sleep(
                Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
    if is_alive(saved)? {
        return Err(format!("{n} did not exit after forced termination"));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    #[test]
    fn ignores_stale_identity_and_escalates_after_term() {
        let root = tempfile::tempdir().unwrap();
        let mut child = Command::new("/bin/sh")
            .current_dir(root.path())
            .args(["-c", "trap '' TERM; printf ready; read -r line"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0u8; 5];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready");
        let mut saved = super::super::current(child.id()).unwrap().unwrap();
        saved.started += 1;
        stop("fixture", &saved, Duration::ZERO).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        saved.started -= 1;
        let result = stop("fixture", &saved, Duration::from_millis(50));
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().unwrap();
        result.unwrap();
        assert_eq!(status.signal(), Some(9));
    }
}
