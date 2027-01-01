//! Outbound-only compute worker.
//!
//! The caller supplies the maximum capacity reserved for compute. These values
//! constrain admission. They are not promises of per-process OS limits.
//! Set ORCH_CA_FILE to a PEM root when the server uses a private CA.
mod client;
mod execution;
mod lease;
mod logs;

use client::Control;
use execution::failed;
use lease::handle;
use orch_model::{Ack, Lease, Node};
use std::{
    fs,
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{task::JoinSet, time::Instant};

const HEARTBEAT: Duration = Duration::from_secs(3);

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
