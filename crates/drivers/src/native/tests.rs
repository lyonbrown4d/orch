use super::{current, logs, running};
#[cfg(windows)]
use super::{is_alive, read_identity};
use crate::{Driver, Outcome, Spec, err};
#[cfg(windows)]
use std::process::Command;
use std::{
    fs::{self, File},
    thread,
    time::Duration,
};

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
