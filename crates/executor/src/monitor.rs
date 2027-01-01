//! Distinguish a failed command from a sandbox whose exit could not be proven.
use mxc_sdk::v1::{MxcProcess, WaitResult};
use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub enum ExecutionError {
    /// Rejected before spawn, or the sandbox confirmed exit.
    Failed(String),
    /// Never release a reservation based on this result.
    Unconfirmed(String),
}

impl From<String> for ExecutionError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<&str> for ExecutionError {
    fn from(error: &str) -> Self {
        Self::Failed(error.into())
    }
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(reason) => formatter.write_str(reason),
            Self::Unconfirmed(reason) => write!(formatter, "termination unconfirmed: {reason}"),
        }
    }
}

impl std::error::Error for ExecutionError {}

fn after_stop(reason: String, confirmation: Result<(), String>) -> ExecutionError {
    match confirmation {
        Ok(()) => ExecutionError::Failed(reason),
        Err(error) => ExecutionError::Unconfirmed(format!("{reason}: {error}")),
    }
}

fn stop(process: &mut MxcProcess, timed_out: bool) -> Result<(), String> {
    let termination = if timed_out {
        process.kill_for_timeout()
    } else {
        process.kill()
    };
    if let Err(error) = termination {
        // An exit can race a kill. A successful kill request on its own
        // is also insufficient, since termination may be asynchronous.
        return match process.try_wait_detailed() {
            Ok(Some(_)) => Ok(()),
            _ => Err(format!("MXC termination failed: {error}")),
        };
    }
    process
        .wait_detailed()
        .map(|_| ())
        .map_err(|e| format!("MXC cleanup failed: {e}"))
}

pub(super) fn abort(process: &mut MxcProcess, reason: String) -> ExecutionError {
    after_stop(reason, stop(process, false))
}

pub(super) fn wait(
    process: &mut MxcProcess,
    started: Instant,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<i32, ExecutionError> {
    loop {
        match process.try_wait_detailed() {
            Ok(Some(WaitResult::Exited(code))) => return Ok(code),
            Ok(Some(WaitResult::TimedOut)) => return Err("timed out".into()),
            Ok(None) => {}
            Err(e) => return Err(abort(process, format!("MXC wait failed: {e}"))),
        }
        let cancelled = cancel.load(Ordering::Acquire);
        if cancelled || started.elapsed() >= timeout {
            let reason = if cancelled { "cancelled" } else { "timed out" };
            return Err(after_stop(reason.into(), stop(process, !cancelled)));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kill_request_without_an_exit_ack_is_not_a_finished_timeout() {
        let reason = "timed out";
        assert!(matches!(
            after_stop(reason.into(), Err("lost ack".into())),
            ExecutionError::Unconfirmed(_)
        ));
        assert!(
            matches!(after_stop(reason.into(), Ok(())), ExecutionError::Failed(e) if e == reason)
        );
    }
}
