//! Native, non-interactive job execution on a trusted worker.
//!
//! The worker must supply a private directory it owns. It is the only job-selected
//! writable grant. Toolchain grants are supplied by the worker administrator.

mod command;
mod policy;

use mxc_sdk::v1::{self, WaitResult};
use std::{
    env,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Only advertise the OS-native backend. Other installed MXC backends (e.g.
/// LXC) are not a substitute for the capabilities required by these jobs.
pub fn available() -> Result<(), String> {
    let backend = match env::consts::OS {
        "windows" => "processcontainer",
        "macos" => "seatbelt",
        "linux" => "bubblewrap",
        os => return Err(format!("MXC is not supported on {os}")),
    };
    let support = v1::platform_support();
    if support.available_methods.iter().any(|s| s == backend) {
        Ok(())
    } else {
        Err(support
            .reason
            .unwrap_or_else(|| format!("MXC {backend} unavailable")))
    }
}

fn utf8(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "MXC requires Unicode paths".into())
}

fn directory(path: &Path) -> Result<PathBuf, String> {
    let path = dunce::canonicalize(path).map_err(|e| format!("resolve directory: {e}"))?;
    if !path.is_dir() || path.parent().is_none() {
        return Err("expected a dedicated directory below a filesystem root".into());
    }
    Ok(path)
}

const LINE_BYTES: usize = 4096;

// Drain both streams even for binary output or output with no newlines.
fn pump(mut stream: impl Read, source: &str, log: impl Fn(String)) -> io::Result<()> {
    let mut chunk = [0; LINE_BYTES];
    let mut pending = Vec::with_capacity(LINE_BYTES);
    let emit = |line: &[u8]| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        log(format!("[{source}] {}", String::from_utf8_lossy(line)));
    };
    loop {
        let n = match stream.read(&mut chunk) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if n == 0 {
            if !pending.is_empty() {
                emit(&pending);
            }
            return Ok(());
        }
        for &byte in &chunk[..n] {
            if byte == b'\n' {
                emit(&pending);
                pending.clear();
            } else {
                if pending.len() == LINE_BYTES {
                    emit(&pending);
                    pending.clear();
                }
                pending.push(byte);
            }
        }
    }
}

fn monitor(
    process: &mut v1::MxcProcess,
    started: Instant,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<i32, String> {
    loop {
        match process.try_wait_detailed() {
            Ok(Some(WaitResult::Exited(code))) => return Ok(code),
            Ok(Some(WaitResult::TimedOut)) => return Err("timed out".into()),
            Ok(None) => {}
            Err(e) => {
                let _ = process.kill();
                return Err(format!("MXC wait failed: {e}"));
            }
        }
        let cancelled = cancel.load(Ordering::Acquire);
        if cancelled || started.elapsed() >= timeout {
            let termination = if cancelled {
                process.kill()
            } else {
                process.kill_for_timeout()
            };
            termination.map_err(|e| format!("MXC termination failed: {e}"))?;
            process
                .wait_detailed()
                .map_err(|e| format!("MXC cleanup failed: {e}"))?;
            return Err(if cancelled { "cancelled" } else { "timed out" }.into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Run a single isolated job. A nonzero exit is a valid job result, distinct
/// from a policy/launch failure. The sink runs concurrently from both readers.
/// Call from a blocking worker with a bounded, nonblocking log sink.
pub fn execute(
    root: &Path,
    argv: &[String],
    timeout: Duration,
    cancel: Arc<AtomicBool>,
    log: impl Fn(String) + Send + Sync + 'static,
) -> Result<i32, String> {
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    available()?;
    let root = directory(root)?;
    let home = tempfile::Builder::new()
        .prefix("orch-home-")
        .tempdir()
        .map_err(|e| format!("create isolated home: {e}"))?;
    let req = policy::request(
        &root,
        &directory(home.path())?,
        argv,
        timeout,
        env::var_os("ORCH_TOOLCHAIN_ROOTS").as_deref(),
    )?;
    #[cfg(windows)]
    {
        let probe = v1::probe(Some(&req)).map_err(|e| format!("MXC probe: {e}"))?;
        if probe.tier != Some("base-container") {
            return Err(probe
                .error
                .unwrap_or_else(|| "MXC requires native PSEC".into()));
        }
    }
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    let started = Instant::now();
    let mut process = v1::spawn(req, Default::default()).map_err(|e| format!("MXC launch: {e}"))?;
    drop(process.take_stdin());
    let streams = [
        ("stdout", process.stdout_closer(), process.take_stdout()),
        ("stderr", process.stderr_closer(), process.take_stderr()),
    ];
    let log = Arc::new(log);
    let mut readers = Vec::new();
    for (name, closer, stream) in streams {
        let stream = stream.ok_or_else(|| format!("MXC missing {name}"))?;
        let log = Arc::clone(&log);
        let reader = thread::Builder::new()
            .name(format!("orch-{name}"))
            .spawn(move || pump(stream, name, |s| log(s)))
            .map_err(|e| format!("start {name} pump: {e}"))?;
        readers.push((closer, reader));
    }
    let outcome = monitor(&mut process, started, timeout, &cancel);
    // Descendants can hold a pipe after their parent exits. Bound the drain,
    // then close blocked reads via MXC rather than waiting forever on EOF.
    let draining = Instant::now();
    while readers.iter().any(|(_, t)| !t.is_finished())
        && draining.elapsed() < Duration::from_secs(1)
    {
        thread::sleep(Duration::from_millis(10));
    }
    for (closer, reader) in readers {
        if !reader.is_finished() {
            if let Some(closer) = closer {
                closer.close();
            } else {
                return outcome.and(Err("MXC stream remained open after process exit".into()));
            }
        }
        let result = reader.join();
        if outcome.is_ok() {
            result
                .map_err(|_| "MXC log reader panicked")?
                .map_err(|e| format!("read MXC output: {e}"))?;
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn cancel_before_launch_needs_no_runtime() {
        let result = execute(
            Path::new("."),
            &[],
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(true)),
            |_| panic!("unexpected log"),
        );
        assert_eq!(result, Err("cancelled".into()));
    }

    #[test]
    fn bounded_streaming_without_trailing_newline() {
        let lines = RefCell::new(Vec::new());
        let input = format!("first\r\n{}\nlast", "x".repeat(LINE_BYTES + 1));
        pump(input.as_bytes(), "stderr", |s| lines.borrow_mut().push(s)).unwrap();
        let lines = lines.into_inner();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "[stderr] first");
        assert_eq!(lines[2], "[stderr] x");
        assert_eq!(lines[3], "[stderr] last");
    }
}
