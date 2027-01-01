mod api;
mod compute;
mod config;
mod content;
mod gateway;
mod jobs;
mod service_api;
mod volumes;

use anyhow::{Context, Result};
use orch_consensus::Kv;
use orch_discovery::Discovery;

fn worker(cfg: &config::Config, server: String) -> Result<orch_worker::Config> {
    Ok(orch_worker::Config {
        server,
        token: cfg.worker_token.clone().context("set ORCH_WORKER_TOKEN")?,
        node_id: cfg.node.clone(),
        root: cfg.data_dir.join("compute"),
        cpu: cfg.cpu,
        memory_mb: cfg.memory_mb,
        concurrency: cfg.concurrency,
        toolchains: cfg.toolchains.clone(),
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = config::load()?;
    let _telemetry = orch_observability::init()?;
    let (storage, period) = compute::start(&cfg).await?;
    let result = serve(cfg, storage.clone(), period).await;
    if let Some(storage) = storage {
        storage.shutdown().await?;
    }
    result
}

async fn serve(
    mut cfg: config::Config,
    storage: Option<orch_storage::Storage>,
    period: std::time::Duration,
) -> Result<()> {
    if cfg.worker_only {
        return orch_worker::run(worker(
            &cfg,
            cfg.controller
                .clone()
                .context("worker needs --controller")?,
        )?)
        .await
        .map_err(anyhow::Error::msg);
    }
    orch_drivers::policy::configure(&cfg.providers).map_err(anyhow::Error::msg)?;
    let listener = tokio::net::TcpListener::bind(cfg.bind)
        .await
        .context("bind control plane")?;
    let addr = listener.local_addr()?;
    let scheme = if std::env::var_os("ORCH_TLS_CERT").is_some() {
        "https"
    } else {
        "http"
    };
    let local = if cfg.local_worker {
        if cfg.worker_token.is_none() {
            cfg.worker_token = Some(uuid::Uuid::new_v4().simple().to_string())
        }
        let url = cfg
            .public_url
            .clone()
            .unwrap_or_else(|| format!("{scheme}://{addr}"));
        Some(worker(&cfg, url)?)
    } else {
        None
    };
    let store = match &cfg.raft {
        Some(path) => serde_json::from_slice(&std::fs::read(path).context("read --raft JSON")?)
            .context("parse --raft JSON")?,
        None => orch_consensus::Config::single(cfg.data_dir.join("raft")),
    };
    let kv = Kv::open_with_policy(store, cfg.allow_remote)
        .await
        .map_err(anyhow::Error::msg)?;
    let discovery = if let Some(bind) = cfg.gossip {
        let d = orch_discovery::Config {
            bind,
            node: cfg.node.clone(),
            advertise: cfg.gossip_advertise,
            seeds: cfg.seeds.iter().map(ToString::to_string).collect(),
            api_url: cfg.public_url.clone().unwrap_or_default(),
            raft_addr: kv
                .peer_addr(kv.id())
                .map(|v| v.to_string())
                .unwrap_or_default(),
            secret_key: cfg.gossip_secret.clone().context("missing gossip secret")?,
            auto_join_raft: cfg.gossip_auto_join,
        };
        Some(
            Discovery::start(d, kv.clone())
                .await
                .map_err(anyhow::Error::msg)?,
        )
    } else {
        None
    };
    let announcement = cfg.public_url.clone().filter(|_| cfg.advertise);
    let compute = compute::Kv::new(kv.clone(), storage);
    let router = api::build(cfg, kv.clone(), discovery, compute.clone()).await?;
    let _advertisement = announcement
        .as_deref()
        .map(orch_rendezvous::advertise)
        .transpose()?;
    let monitor = compute::monitor(compute.clone(), period);
    let sweep = tokio::spawn(jobs::reap(compute));
    tracing::info!(%addr,%scheme,"orch listening");
    let result = if let Some(w) = local {
        let (stop, drain) = tokio::sync::oneshot::channel::<()>();
        let mut task = tokio::spawn(orch_worker::run_until(w, async move {
            let _ = drain.await;
        }));
        tokio::select! {
            result=gateway::serve(listener,router)=>{
                let _=stop.send(());
                let _=tokio::time::timeout(std::time::Duration::from_secs(10),task).await;
                result
            }
            done=&mut task=>done?.map_err(anyhow::Error::msg),
        }
    } else {
        gateway::serve(listener, router).await
    };
    sweep.abort();
    if let Some(monitor) = monitor {
        monitor.abort();
        let _ = monitor.await;
    }
    kv.shutdown().await.map_err(anyhow::Error::msg)?;
    result
}
