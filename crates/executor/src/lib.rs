//! Native, non-interactive job execution on a trusted worker.
//!
//! The worker must supply a private directory it owns. It is the only job-selected
//! writable grant. Toolchain grants are supplied by the worker administrator.

use mxc_sdk::v1::{
    self, ContainerRequest, FilesystemPolicy, NetworkAction, NetworkEgressPolicy,
    NetworkIngressPolicy, NetworkPolicy, WaitResult,
};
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

// MXC's POSIX backends use sh -c. Quote even simple arguments so the first
// argument cannot be interpreted as a shell keyword or assignment.
#[cfg(any(not(windows), test))]
fn posix_arg(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

// ProcessContainer starts a Windows command line directly. Escape according
// to the CRT argv convention, including backslashes before the closing quote.
#[cfg(any(windows, test))]
fn windows_arg(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        let count = if ch == '"' { slashes * 2 + 1 } else { slashes };
        out.extend(std::iter::repeat_n('\\', count));
        out.push(ch);
        slashes = 0;
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

// CreateProcessW searches the parent's current directory and PATH before the
// child environment becomes active. Resolve program names against the same
// explicit roots as the child, without probing network or device paths.
#[cfg(windows)]
fn windows_program(name: &str, search: &[PathBuf], root: &Path) -> Result<String, String> {
    use std::path::Component;
    let program = Path::new(name);
    if name.contains([':', '"'])
        || program
            .components()
            .any(|c| !matches!(c, Component::CurDir | Component::Normal(_)))
    {
        return Err("Windows requires a tool name or workspace-relative executable".into());
    }
    let mut exe = program.to_path_buf();
    if exe.extension().is_none() {
        exe.set_extension("exe");
    }
    if !exe
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return Err("Windows requires an .exe program".into());
    }
    let roots = if program.components().count() > 1 {
        vec![root.to_owned()]
    } else {
        search.to_vec()
    };
    for dir in roots {
        let path = dir.join(&exe);
        if path.is_file() {
            let resolved =
                dunce::canonicalize(&path).map_err(|e| format!("resolve program: {e}"))?;
            if resolved.starts_with(&dir) {
                return utf8(&resolved);
            }
        }
    }
    Err("program not found in sandbox toolchain roots".into())
}

fn command_line(argv: &[String], _search: &[PathBuf], _root: &Path) -> Result<String, String> {
    if argv.first().is_none_or(|arg| arg.trim().is_empty())
        || argv.iter().any(|arg| arg.contains('\0'))
    {
        return Err("expected non-empty program and NUL-free arguments".into());
    }
    #[cfg(windows)]
    {
        let mut args = vec![windows_arg(&windows_program(&argv[0], _search, _root)?)];
        args.extend(argv[1..].iter().map(|arg| windows_arg(arg)));
        Ok(args.join(" "))
    }
    #[cfg(not(windows))]
    {
        Ok(argv
            .iter()
            .map(|arg| posix_arg(arg))
            .collect::<Vec<_>>()
            .join(" "))
    }
}

fn request(
    root: &Path,
    home: &Path,
    argv: &[String],
    timeout: Duration,
    toolchains: Option<&std::ffi::OsStr>,
) -> Result<ContainerRequest, String> {
    let millis = u32::try_from(timeout.as_millis())
        .ok()
        .filter(|v| *v > 0 && *v < u32::MAX)
        .ok_or("timeout outside MXC limits")?;
    let mut search = Vec::<PathBuf>::new();
    let mut readonly_paths = Vec::new();
    // Never grant the worker's entire PATH, home directory or caches.
    if let Some(roots) = toolchains {
        for configured in env::split_paths(roots) {
            if !configured.is_absolute() {
                return Err("ORCH_TOOLCHAIN_ROOTS entries must be absolute".into());
            }
            let tool = directory(&configured)?;
            if [root, home]
                .iter()
                .any(|p| p.starts_with(&tool) || tool.starts_with(p))
            {
                return Err("toolchain overlaps writable job directory".into());
            }
            readonly_paths.push(utf8(&tool)?);
            search.push(tool.join("bin"));
            search.push(tool);
        }
    }
    let working_directory = utf8(root)?;
    let home = utf8(home)?;
    let mut environment = ["HOME", "TMPDIR", "TEMP", "TMP"]
        .map(|k| (k.to_string(), home.clone()))
        .to_vec();
    #[cfg(windows)]
    {
        let windows = env::var("SystemRoot").map_err(|_| "missing SystemRoot")?;
        // SystemRoot can be spelled C:\WINDOWS while the final path from
        // GetFinalPathNameByHandleW uses C:\Windows. Compare canonical paths.
        let system = directory(&Path::new(&windows).join("System32"))?;
        environment.push(("SystemRoot".into(), windows.clone()));
        environment.push(("WINDIR".into(), windows));
        environment.push(("ComSpec".into(), utf8(&system.join("cmd.exe"))?));
        environment.push(("PATHEXT".into(), ".COM;.EXE;.BAT;.CMD".into()));
        for key in ["USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
            environment.push((key.into(), home.clone()));
        }
        search.push(system);
    }
    #[cfg(unix)]
    search.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
    let command = command_line(argv, &search, root)?;
    let path = env::join_paths(search).map_err(|e| format!("assemble toolchain path: {e}"))?;
    environment.push((
        "PATH".into(),
        path.into_string().map_err(|_| "non-Unicode PATH")?,
    ));
    Ok(ContainerRequest {
        working_directory: Some(working_directory.clone()),
        environment: Some(environment),
        inherit_default_environment: Some(false),
        timeout_ms: Some(millis),
        filesystem: Some(FilesystemPolicy {
            readwrite_paths: vec![working_directory, home],
            readonly_paths,
            ..Default::default()
        }),
        network: Some(NetworkPolicy {
            egress: Some(NetworkEgressPolicy {
                default: Some(NetworkAction::Deny),
                allow: None,
                deny: None,
            }),
            ingress: Some(NetworkIngressPolicy {
                default: Some(NetworkAction::Deny),
                host_loopback: Some(NetworkAction::Deny),
            }),
            runtime_config: None,
        }),
        ..ContainerRequest::new(command)
    })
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
    let req = request(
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
    fn request_is_offline_and_separates_home_and_toolchain() {
        let base = tempfile::tempdir().unwrap();
        let base = directory(base.path()).unwrap();
        let [root, home, tool] = ["work", "scratch", "tools"].map(|name| {
            let path = base.join(name);
            std::fs::create_dir(&path).unwrap();
            path
        });
        std::fs::write(tool.join("build.exe"), b"fixture only").unwrap();
        let args = ["build.exe".to_owned()];
        let make = |tools: &Path| {
            request(
                &root,
                &home,
                &args,
                Duration::from_secs(5),
                Some(tools.as_os_str()),
            )
        };
        assert!(make(&base).is_err());
        let req = make(&tool).unwrap();
        assert_eq!(req.inherit_default_environment, Some(false));
        assert_eq!(req.timeout_ms, Some(5_000));
        let fs = req.filesystem.unwrap();
        assert_eq!(
            fs.readwrite_paths,
            [utf8(&root).unwrap(), utf8(&home).unwrap()]
        );
        assert_eq!(fs.readonly_paths, [utf8(&tool).unwrap()]);
        let network = req.network.unwrap();
        assert_eq!(network.egress.unwrap().default, Some(NetworkAction::Deny));
        let ingress = network.ingress.unwrap();
        assert_eq!(ingress.default, Some(NetworkAction::Deny));
        assert_eq!(ingress.host_loopback, Some(NetworkAction::Deny));
    }

    #[test]
    fn arguments_are_literal_and_preserve_empty_values() {
        assert_eq!(posix_arg("$(pwd); a'b"), "'$(pwd); a'\\''b'");
        assert_eq!(posix_arg(""), "''");
        assert_eq!(windows_arg(""), "\"\"");
        assert_eq!(windows_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(windows_arg("a b\\"), "\"a b\\\\\"");
        assert!(command_line(&[], &[], Path::new(".")).is_err());
        assert!(command_line(&["test".into(), "n\0ul".into()], &[], Path::new(".")).is_err());
    }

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
