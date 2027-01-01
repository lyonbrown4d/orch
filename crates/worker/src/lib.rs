//! Outbound-only compute worker.
//!
//! The caller supplies the maximum capacity reserved for compute. These values
//! constrain admission. They are not promises of per-process OS limits.
//! Set ORCH_CA_FILE to a PEM root when the server uses a private CA.
mod client;
mod execution;
mod lease;
mod logs;
mod recovery;
mod transfer;
mod utilization;

use client::Control;
use execution::failed;
use lease::handle;
use orch_model::{Lease, Node, Poll};
use recovery::Outbox;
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

const WAIT_MS: u64 = 8000;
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

async fn describe(config: &Config, root: PathBuf) -> Node {
    let requested = config.toolchains.clone();
    let preflight =
        tokio::task::spawn_blocking(move || orch_executor::preflight(&root, &requested))
            .await
            .unwrap_or_else(|e| Err(format!("sandbox preflight failed: {e}")));
    let (toolchains, reason) = match preflight {
        Ok(tools) => (tools, None),
        Err(error) => (Vec::new(), Some(error)),
    };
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
        toolchains,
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
    fs::create_dir_all(config.root.join("attempts")).map_err(|e| format!("worker state: {e}"))?;
    let root = fs::canonicalize(&config.root).map_err(|e| format!("worker root: {e}"))?;
    let outbox = Arc::new(
        Outbox::open(&root, control.base(), &config.node_id)
            .map_err(|e| format!("opening worker outbox: {e}"))?,
    );
    let poll = Poll {
        node: describe(&config, root.clone()).await,
        session: uuid::Uuid::new_v4().to_string(),
        concurrency: Some(config.concurrency),
    };
    let node = &poll.node;
    let mut reporter = JoinSet::new();
    reporter.spawn(outbox.clone().run(control.clone()));
    let mut tasks = JoinSet::<(u32, u64, Result<(), String>)>::new();
    let (mut cpu, mut memory) = (config.cpu, config.memory_mb);
    let stopping = Arc::new(AtomicBool::new(false));
    let mut next = Instant::now();
    let mut cache = transfer::Cache::default();
    tokio::pin!(shutdown);
    'worker: loop {
        // Keep one acquisition alive across task completions. Dropping a
        // server-side CAS in flight would strand the resulting reservation.
        let (started, reply) = {
            let acquire = async {
                tokio::time::sleep_until(next).await;
                let started = Instant::now();
                let reply: Result<Option<Lease>, String> =
                    cache.poll(&control, &poll, WAIT_MS).await;
                (started, reply)
            };
            tokio::pin!(acquire);
            loop {
                let room = tasks.len() < config.concurrency && cpu > 0 && memory > 0;
                tokio::select! {
                    biased;
                    _ = &mut shutdown => break 'worker,
                    Some(outcome) = reporter.join_next() => {
                        return Err(format!("worker result delivery stopped: {outcome:?}"));
                    }
                    Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                        let (cores, mb, outcome) = result.map_err(|e| format!("worker aborted: {e}"))?;
                        cpu += cores;
                        memory += mb;
                        if let Err(e) = outcome { eprintln!("{e}"); }
                    }
                    reply = &mut acquire, if room => break reply,
                }
            }
        };
        match reply {
            Ok(Some(lease)) => {
                let request = &lease.submit;
                let (cores, mb) = (request.cpu, request.memory_mb);
                if !node.sandbox
                    || cores == 0
                    || cores > cpu
                    || mb == 0
                    || mb > memory
                    || request.os.as_ref().is_some_and(|os| os != &node.os)
                    || request.arch.as_ref().is_some_and(|arch| arch != &node.arch)
                    || !request
                        .toolchains
                        .iter()
                        .all(|label| node.toolchains.contains(label))
                {
                    let rejected = failed(
                        lease.id,
                        lease.attempt,
                        "worker cannot admit this request".into(),
                    );
                    // A duplicate lease may already be running on this host.
                    if execution::claim(&root, &rejected.id, &rejected.attempt).is_ok() {
                        outbox.complete(rejected, logs::Logs::default()).await?;
                    }
                    continue;
                }
                cpu -= cores;
                memory -= mb;
                let (client, path, stop) = (control.clone(), root.clone(), stopping.clone());
                let reports = outbox.clone();
                tasks.spawn(async move {
                    (cores, mb, handle(client, &path, lease, stop, reports).await)
                });
                next = Instant::now();
            }
            // Old controllers ignore wait_ms. Rate-limit only fast empty
            // responses, without adding idle time after a normal long poll.
            Ok(None) => next = started + Duration::from_millis(500),
            Err(e) => {
                eprintln!("{e}");
                next = Instant::now() + HEARTBEAT;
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
    reporter.shutdown().await;
    // Reports still on disk survive a bounded shutdown and resume on restart.
    let _ = tokio::time::timeout(Duration::from_secs(8), outbox.flush(&control)).await;
    Ok(())
}
