use super::*;
use std::fs::OpenOptions;
#[cfg(not(windows))]
use sysinfo::{Pid, ProcessStatus, ProcessesToUpdate, Signal, System};

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
pub(super) struct Identity {
    pub(super) pid: u32,
    pub(super) started: u64,
    pub(super) exe: PathBuf,
}

#[cfg(not(windows))]
fn lookup(pid: u32) -> System {
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(pid)]), true);
    system
}

#[cfg(not(windows))]
fn identity(system: &System, pid: u32) -> Outcome<Option<Identity>> {
    let Some(proc) = system.process(Pid::from_u32(pid)) else {
        return Ok(None);
    };
    if matches!(proc.status(), ProcessStatus::Zombie | ProcessStatus::Dead) {
        return Ok(None);
    }
    let exe = proc
        .exe()
        .ok_or("cannot determine process executable")?
        .to_path_buf();
    if proc.start_time() == 0 || exe.as_os_str().is_empty() {
        return Err("cannot determine process identity".into());
    }
    Ok(Some(Identity {
        pid,
        started: proc.start_time(),
        exe,
    }))
}

fn read_identity(path: &Path) -> Outcome<Option<Identity>> {
    match File::open(path) {
        Ok(file) => serde_json::from_reader(file).map(Some).map_err(err),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(e)),
    }
}

fn current(pid: u32) -> Outcome<Option<Identity>> {
    #[cfg(windows)]
    {
        winproc::current(pid)
    }
    #[cfg(not(windows))]
    {
        identity(&lookup(pid), pid)
    }
}

fn is_alive(saved: &Identity) -> Outcome<bool> {
    Ok(saved.started != 0 && current(saved.pid)?.as_ref() == Some(saved))
}

pub(super) fn exit_code(n: &str, root: &Path) -> Outcome<Option<i32>> {
    let Some(saved) = read_identity(&root.join(format!("{n}.pid.json")))? else {
        return Ok(None);
    };
    if is_alive(&saved)? {
        return Ok(None);
    }
    let path = root.join(format!("{n}.exit"));
    // An exited process may become invisible before the waiter has run.
    for _ in 0..20 {
        match fs::read(&path) {
            Ok(bytes) if bytes.len() == 4 => {
                let data: [u8; 4] = bytes.try_into().map_err(|_| "invalid process exit code")?;
                return Ok(Some(i32::from_le_bytes(data)));
            }
            Ok(_) => thread::sleep(Duration::from_millis(5)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(err(e)),
        }
    }
    Ok(None)
}

pub(super) fn running(n: &str, root: &Path) -> Outcome<bool> {
    match read_identity(&root.join(format!("{n}.pid.json")))? {
        Some(saved) => is_alive(&saved),
        None => Ok(false),
    }
}

pub(super) fn start(n: &str, s: &Spec, root: &Path) -> Outcome<()> {
    let mut cmd = if s.runtime == "firecracker" {
        if !cfg!(target_os = "linux") {
            return Err("Firecracker requires Linux with KVM".into());
        }
        let mut cmd = Command::new("firecracker");
        cmd.args(["--no-api", "--config-file", &s.image]);
        cmd
    } else {
        let mut cmd = Command::new(&s.command[0]);
        cmd.args(&s.command[1..]);
        cmd
    };
    configure(&mut cmd, s);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(format!("{n}.log")))
        .map_err(err)?;
    // Keep the open handle, never reopen the path from the waiter. Replacing
    // this file on restart ensures an old waiter cannot overwrite a new exit.
    let mut exit = tempfile::NamedTempFile::new_in(root)
        .map_err(err)?
        .persist(root.join(format!("{n}.exit")))
        .map_err(err)?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(file.try_clone().map_err(err)?)
        .stderr(file)
        .spawn()
        .map_err(|e| format!("start {n}: {e}"))?;
    let save = (|| {
        let pid = child.id();
        let identity = current(pid);
        let saved = if child.try_wait().map_err(err)?.is_some() {
            // Even a command that exits before identification has a result.
            Identity {
                pid,
                started: 0,
                exe: PathBuf::new(),
            }
        } else {
            identity?.ok_or("service exited during launch")?
        };
        let mut temp = tempfile::NamedTempFile::new_in(root).map_err(err)?;
        serde_json::to_writer(&mut temp, &saved).map_err(err)?;
        temp.as_file().sync_all().map_err(err)?;
        temp.persist(root.join(format!("{n}.pid.json")))
            .map_err(err)?;
        Ok::<(), String>(())
    })();
    if save.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return save;
    }
    thread::spawn(move || {
        use std::io::Write;
        if let Ok(status) = child.wait() {
            let _ = exit.write_all(&status.code().unwrap_or(-1).to_le_bytes());
        }
    });
    Ok(())
}

pub(super) fn configure(cmd: &mut Command, s: &Spec) {
    // Keep service credentials separate from the daemon's environment.
    cmd.env_clear();
    for key in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "LANG", "TZ"] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd.envs(&s.env);
    if !s.cwd.is_empty() {
        cmd.current_dir(&s.cwd);
    }
}

pub(super) fn stop(n: &str, root: &Path) -> Outcome<()> {
    let file = root.join(format!("{n}.pid.json"));
    let Some(saved) = read_identity(&file)? else {
        return Ok(());
    };
    if saved.started != 0 {
        #[cfg(windows)]
        winproc::stop(&saved)?;
        #[cfg(not(windows))]
        stop_unix(n, &saved)?;
    }
    fs::remove_file(file).map_err(err)?;
    match fs::remove_file(root.join(format!("{n}.exit"))) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(err(e)),
        _ => Ok(()),
    }
}

#[cfg(not(windows))]
fn stop_unix(n: &str, saved: &Identity) -> Outcome<()> {
    let system = lookup(saved.pid);
    if identity(&system, saved.pid)?.as_ref() == Some(saved) {
        let proc = system
            .process(Pid::from_u32(saved.pid))
            .ok_or("process not found")?;
        if !proc.kill_with(Signal::Term).unwrap_or_else(|| proc.kill()) && is_alive(saved)? {
            return Err(format!("failed to terminate {n}"));
        }
        let begin = Instant::now();
        while is_alive(saved)? {
            if begin.elapsed() > Duration::from_secs(10) {
                return Err(format!("{n} did not exit before deadline"));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

pub(super) fn logs(n: &str, root: &Path, lines: usize) -> Outcome<String> {
    let raw = tail(File::open(root.join(format!("{n}.log"))).map_err(err)?)?;
    let mut output: Vec<_> = raw.lines().rev().take(lines).collect();
    output.reverse();
    Ok(output.join("\n"))
}

fn unit_state(n: &str) -> Outcome<String> {
    if !cfg!(target_os = "linux") {
        return Err("systemd requires Linux".into());
    }
    let state = run(Command::new("systemctl").args([
        "show",
        "-p",
        "ActiveState,Description,LoadState",
        &format!("{n}.service"),
    ]))?;
    let fields: BTreeMap<_, _> = state.lines().filter_map(|s| s.split_once('=')).collect();
    if fields.get("LoadState") == Some(&"not-found") {
        return Ok("inactive".into());
    }
    let description = format!("orch managed service {n}");
    if fields.get("Description").copied() != Some(description.as_str()) {
        return Err(format!("refusing to manage unrelated unit {n}"));
    }
    fields
        .get("ActiveState")
        .map(|s| s.to_string())
        .ok_or_else(|| "missing systemd unit state".to_owned())
}

pub(super) fn unit_running(n: &str) -> Outcome<bool> {
    Ok(matches!(
        unit_state(n)?.as_str(),
        "active" | "activating" | "reloading"
    ))
}

pub(super) fn unit_stop(n: &str) -> Outcome<()> {
    if unit_state(n)? != "inactive" {
        run(Command::new("systemctl").args(["stop", &format!("{n}.service")]))?;
    }
    Ok(())
}

pub(super) fn unit_start(n: &str, s: &Spec) -> Outcome<()> {
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--collect",
        "--service-type=exec",
        "--expand-environment=no",
        &format!("--description=orch managed service {n}"),
        "--unit",
        &format!("{n}.service"),
    ]);
    if !s.cwd.is_empty() {
        cmd.arg(format!("--working-directory={}", s.cwd));
    }
    if s.cpu_millis > 0 {
        cmd.arg(format!(
            "--property=CPUQuota={}%",
            s.cpu_millis.div_ceil(10)
        ));
    }
    if s.memory_bytes > 0 {
        cmd.arg(format!("--property=MemoryMax={}", s.memory_bytes));
    }
    for (key, value) in &s.env {
        cmd.arg(format!("--setenv={key}={value}"));
    }
    run(cmd.arg("--").args(&s.command))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fast_exit_is_reaped_and_stop_is_idempotent() -> Outcome<()> {
        let root = tempfile::tempdir().map_err(err)?;
        let driver = Driver::new(root.path());
        let spec = Spec {
            runtime: "process".into(),
            command: vec![
                std::env::current_exe()
                    .map_err(err)?
                    .to_string_lossy()
                    .into_owned(),
                "--list".into(),
            ],
            ..Spec::default()
        };
        driver.start("fast", &spec)?;
        for _ in 0..100 {
            if !driver.running("fast", &spec)? {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert!(!driver.running("fast", &spec)?);
        assert_eq!(driver.exit_code("fast", &spec)?, Some(0));
        driver.stop("fast", &spec)?;
        assert_eq!(driver.exit_code("fast", &spec)?, None);
        driver.stop("fast", &spec)
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "child fixture for the Windows process tree regression"]
    fn spawn_child_fixture() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "native::tests::process_fixture"])
            .spawn()
            .unwrap();
        fs::write(
            "child.json",
            serde_json::to_vec(&current(child.id()).unwrap().unwrap()).unwrap(),
        )
        .unwrap();
        let _ = child.wait();
    }

    #[cfg(windows)]
    #[test]
    fn windows_stop_cleans_up_children() -> Outcome<()> {
        let root = tempfile::tempdir().map_err(err)?;
        let driver = Driver::new(root.path());
        let spec = Spec {
            runtime: "process".into(),
            cwd: root.path().to_string_lossy().into_owned(),
            command: vec![
                std::env::current_exe()
                    .map_err(err)?
                    .to_string_lossy()
                    .into_owned(),
                "--ignored".into(),
                "--exact".into(),
                "native::tests::spawn_child_fixture".into(),
            ],
            ..Spec::default()
        };
        driver.start("tree", &spec)?;
        let mut child = None;
        for _ in 0..100 {
            if let Ok(Some(saved)) = read_identity(&root.path().join("child.json")) {
                child = Some(saved);
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        driver.stop("tree", &spec)?;
        let saved = child.ok_or("child failed to start")?;
        for _ in 0..100 {
            if !is_alive(&saved)? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(30));
        }
        Err("service child survived stop".into())
    }
    #[test]
    #[ignore = "executed as a child by process_lifecycle"]
    fn process_fixture() {
        println!("service ready");
        thread::sleep(Duration::from_secs(20));
    }

    #[test]
    fn process_lifecycle() -> Outcome<()> {
        let root = tempfile::tempdir().map_err(err)?;
        let driver = Driver::new(root.path());
        let spec = Spec {
            runtime: "process".into(),
            command: vec![
                std::env::current_exe()
                    .map_err(err)?
                    .to_string_lossy()
                    .into_owned(),
                "--ignored".into(),
                "--exact".into(),
                "native::tests::process_fixture".into(),
                "--nocapture".into(),
            ],
            ..Spec::default()
        };
        driver.start("test", &spec)?;
        // A new driver must recover the existing PID and avoid duplicate starts.
        let recovered = Driver::new(root.path());
        let result = (|| {
            if !recovered.running("test", &spec)? {
                return Err("lost process".to_owned());
            }
            recovered.start("test", &spec)?;
            for _ in 0..100 {
                if recovered.logs("test", &spec, 20)?.contains("service ready") {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err("service did not write its readiness message".to_owned())
        })();
        recovered.stop("test", &spec)?;
        result?;
        assert!(!driver.running("test", &spec)?);
        driver.stop("test", &spec)
    }

    #[test]
    fn stale_pid_never_matches_this_process() {
        let root = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let mut saved = current(pid).unwrap().unwrap();
        saved.started += 1;
        let file = File::create(root.path().join("unit.pid.json")).unwrap();
        serde_json::to_writer(file, &saved).unwrap();
        assert!(!running("unit", root.path()).unwrap());
    }
    #[test]
    fn read_tail() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("unit.log"), "first\nsecond\nthird\n").unwrap();
        assert_eq!(logs("unit", root.path(), 2).unwrap(), "second\nthird");
    }
}
