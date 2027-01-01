//! Outbound-only compute worker.
//!
//! The caller supplies the maximum capacity reserved for compute. These values
//! constrain admission. They are not promises of per-process OS limits.
//! Set ORCH_CA_FILE to a PEM root when the server uses a private CA.
mod client;
mod logs;

use client::Control;
use logs::Logs;
use orch_model::{Ack, Finish, Heartbeat, Lease, Node, Submit};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    task::{JoinSet, spawn_blocking},
    time::{Instant, sleep, timeout_at},
};

const HEARTBEAT: Duration = Duration::from_secs(3);
const DISCONNECT: Duration = Duration::from_secs(20);

pub struct Config {
    pub server: String,
    pub token: String,
    pub node_id: String,
    pub root: PathBuf,
    pub cpu: u32,
    pub memory_mb: u64,
    pub concurrency: usize,
    pub toolchains: Vec<String>,
}

fn describe(config: &Config) -> Node {
    let reason = orch_executor::available().err();
    Node {
        id: config.node_id.clone(),
        os: match std::env::consts::OS {
            "macos" => "darwin",
            other => other,
        }
        .into(),
        arch: match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        }
        .into(),
        cpu: config.cpu,
        memory_mb: config.memory_mb,
        sandbox: reason.is_none(),
        reason,
        toolchains: config.toolchains.clone(),
    }
}

pub async fn run(config: Config) -> Result<(), String> {
    run_until(config, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

pub async fn run_until(config: Config, shutdown: impl Future<Output = ()>) -> Result<(), String> {
    if config.node_id.trim().is_empty()
        || config.node_id.len() > 128
        || config.cpu == 0
        || config.memory_mb == 0
        || config.concurrency == 0
    {
        return Err("worker requires node ID and positive CPU, memory and concurrency".into());
    }
    let control = Control::new(&config)?;
    let node = describe(&config);
    fs::create_dir_all(config.root.join("attempts")).map_err(|e| format!("worker state: {e}"))?;
    let root = fs::canonicalize(config.root).map_err(|e| format!("worker root: {e}"))?;
    let mut tasks = JoinSet::<(u32, u64, Result<(), String>)>::new();
    let (mut cpu, mut memory) = (config.cpu, config.memory_mb);
    let stopping = Arc::new(AtomicBool::new(false));
    let mut next = Instant::now();
    tokio::pin!(shutdown);
    loop {
        let room = tasks.len() < config.concurrency && cpu > 0 && memory > 0;
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                let (cores, mb, outcome) = result.map_err(|e| format!("worker aborted: {e}"))?;
                cpu += cores;
                memory += mb;
                if let Err(e) = outcome { eprintln!("{e}"); }
            }
            _ = tokio::time::sleep_until(next), if room => {
                // Do not cancel an in-flight acquisition when an older job finishes.
                let reply: Result<Option<Lease>, _> = tokio::select! {
                    _ = &mut shutdown => break,
                    reply = control.post("poll", &node) => reply,
                };
                match reply {
                    Ok(Some(lease)) => {
                        let request = &lease.submit;
                        let (cores, mb) = (request.cpu, request.memory_mb);
                        if !node.sandbox || cores == 0 || cores > cpu || mb == 0 || mb > memory
                            || request.os.as_ref().is_some_and(|os| os != &node.os)
                            || request.arch.as_ref().is_some_and(|arch| arch != &node.arch)
                            || !request.toolchains.iter().all(|label|node.toolchains.contains(label)) {
                            let rejected = failed(lease.id, lease.attempt, "worker cannot admit this request".into());
                            let _ = control.post::<_, Ack>("finish", &rejected).await;
                            continue;
                        }
                        cpu -= cores;
                        memory -= mb;
                        let (client, path, stop) = (control.clone(), root.clone(), stopping.clone());
                        tasks.spawn(async move {
                            (cores, mb, handle(client, &path, lease, stop).await)
                        });
                        next = Instant::now();
                    }
                    Ok(None) => next = Instant::now() + Duration::from_secs(1),
                    Err(e) => {
                        eprintln!("{e}");
                        next = Instant::now() + HEARTBEAT;
                    }
                }
            }
        }
    }
    stopping.store(true, Ordering::Release);
    while let Some(task) = tasks.join_next().await {
        let (_, _, result) = task.map_err(|e| format!("worker stopped: {e}"))?;
        if let Err(e) = result {
            eprintln!("{e}");
        }
    }
    Ok(())
}

// Use an irreversible local claim. Even if the worker dies after launching
// the command, redelivery of the same attempt must never start it again.
fn claim(root: &Path, id: &str, attempt: &str) -> Result<(), String> {
    let key = Sha256::new()
        .chain_update((id.len() as u64).to_le_bytes())
        .chain_update(id)
        .chain_update(attempt)
        .finalize();
    let dir = root.join("attempts");
    let path = dir.join(format!("{key:x}"));
    let marker = File::create_new(path).map_err(|e| format!("cannot claim attempt {id}: {e}"))?;
    marker
        .sync_all()
        .map_err(|e| format!("syncing attempt: {e}"))?;
    #[cfg(unix)]
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("syncing marker directory: {e}"))?;
    Ok(())
}

struct Cancellation(Arc<AtomicBool>);

impl Drop for Cancellation {
    fn drop(&mut self) {
        // Dropping an async task does not stop spawn_blocking.
        self.0.store(true, Ordering::Release);
    }
}

struct Session {
    id: String,
    attempt: String,
    logs: Arc<Mutex<Logs>>,
    cancel: Cancellation,
    control: Control,
}

impl Session {
    async fn renew(&self) -> Result<(), String> {
        let body = {
            let logs = self.logs.lock().unwrap();
            Heartbeat {
                id: self.id.clone(),
                attempt: self.attempt.clone(),
                offset: logs.offset,
                logs: logs.batch(),
            }
        };
        let ack: Ack = self.control.post("heartbeat", &body).await?;
        if ack.cancel {
            self.cancel.0.store(true, Ordering::Release);
        }
        self.logs
            .lock()
            .unwrap()
            .acknowledge(ack.offset, body.logs.len())
    }

    async fn finish(&self, finish: &Finish) -> Result<(), String> {
        // Final acknowledgements advance the lease while draining queued logs.
        let mut deadline = Instant::now() + DISCONNECT;
        let mut retries = 2;
        loop {
            if Instant::now() >= deadline {
                return Err("lease expired during completion".into());
            }
            match timeout_at(deadline, self.renew()).await {
                Ok(Ok(())) => {
                    deadline = Instant::now() + DISCONNECT;
                    if !self.logs.lock().unwrap().empty() {
                        continue;
                    }
                }
                Ok(Err(_)) => {
                    sleep(Duration::from_secs(1)).await;
                    continue;
                }
                Err(_) => return Err("lease expired while flushing logs".into()),
            }
            // Finish is idempotent for this attempt. Never repeat execution
            // when only the response to a successful upload went missing.
            match self.control.post::<_, Ack>("finish", finish).await {
                Ok(_) => return Ok(()),
                Err(error) if retries == 0 => return Err(error),
                Err(_) => {
                    retries -= 1;
                    sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

async fn handle(
    control: Control,
    root: &Path,
    lease: Lease,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let Lease {
        id,
        attempt,
        submit,
    } = lease;
    claim(root, &id, &attempt)?;
    let session = Session {
        id,
        attempt,
        control,
        cancel: Cancellation(Arc::new(AtomicBool::new(false))),
        logs: Arc::new(Mutex::new(Logs::default())),
    };
    // An old lease may have expired during transfer. Confirm before doing work.
    let mut deadline = Instant::now() + DISCONNECT;
    loop {
        if Instant::now() >= deadline {
            return Err(format!("unconfirmed lease for {}", session.id));
        }
        match timeout_at(deadline, session.renew()).await {
            Ok(Ok(())) => break,
            Ok(Err(_)) => sleep(Duration::from_secs(1)).await,
            Err(_) => return Err(format!("unconfirmed lease for {}", session.id)),
        }
    }
    if stop.load(Ordering::Acquire) {
        session.cancel.0.store(true, Ordering::Release);
    }
    let cancel = session.cancel.0.clone();
    let logs = session.logs.clone();
    let dir = root.to_owned();
    let mut work = spawn_blocking(move || execute(&dir, submit, cancel, logs));
    deadline = Instant::now() + DISCONNECT;
    let result = loop {
        let delay = if session.logs.lock().unwrap().empty() {
            HEARTBEAT
        } else {
            Duration::from_millis(100)
        };
        tokio::select! {
            outcome = &mut work => break outcome,
            _ = tokio::time::sleep_until(deadline) => {
                session.cancel.0.store(true, Ordering::Release);
                break work.await;
            }
            _ = sleep(delay) => {}
        }
        if stop.load(Ordering::Acquire) {
            session.cancel.0.store(true, Ordering::Release);
        }
        match timeout_at(deadline, session.renew()).await {
            Ok(Ok(())) => deadline = Instant::now() + DISCONNECT,
            Ok(Err(e)) => {
                eprintln!("{e}");
                sleep(Duration::from_millis(500)).await;
            }
            Err(_) => {
                session.cancel.0.store(true, Ordering::Release);
                break work.await;
            }
        }
    };
    let finish = match result.map_err(|e| format!("executor failed: {e}"))? {
        Ok((exit_code, artifacts)) => Finish {
            id: session.id.clone(),
            attempt: session.attempt.clone(),
            exit_code: Some(exit_code),
            error: None,
            timed_out: false,
            artifacts,
        },
        Err(error) => failed(session.id.clone(), session.attempt.clone(), error),
    };
    session.finish(&finish).await
}

fn failed(id: String, attempt: String, error: String) -> Finish {
    Finish {
        id,
        attempt,
        exit_code: None,
        timed_out: error == "timed out",
        error: Some(error),
        artifacts: None,
    }
}

fn execute(
    root: &Path,
    submit: Submit,
    cancel: Arc<AtomicBool>,
    logs: Arc<Mutex<Logs>>,
) -> Result<(i32, Option<orch_workspace::Snapshot>), String> {
    if submit.argv.is_empty() || !(1..=86400).contains(&submit.timeout_secs) {
        return Err("invalid command or timeout".into());
    }
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    let dir = tempfile::tempdir_in(root).map_err(|e| format!("creating job workspace: {e}"))?;
    // materialize verifies file hashes and the snapshot identifier before writing.
    orch_workspace::materialize(&submit.snapshot, dir.path())?;
    drop(submit.snapshot);
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    let exit = orch_executor::execute(
        dir.path(),
        &submit.argv,
        Duration::from_secs(submit.timeout_secs),
        cancel,
        move |line| logs.lock().unwrap().push(line),
    )?;
    let artifacts = if submit.artifacts.is_empty() {
        None
    } else {
        Some(orch_workspace::artifacts(dir.path(), &submit.artifacts)?)
    };
    dir.close()
        .map_err(|e| format!("cleaning workspace: {e}"))?;
    Ok((exit, artifacts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_are_durable_unique_and_never_trust_identifiers_as_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("attempts")).unwrap();
        claim(dir.path(), "../job", "a").unwrap();
        assert!(claim(dir.path(), "../job", "a").is_err());
        claim(dir.path(), "../job", "b").unwrap();
        assert_eq!(
            fs::read_dir(dir.path().join("attempts")).unwrap().count(),
            2
        );
    }
}
