//! Services retain the plain Raft KV. Compute and snapshot volumes also get
//! the content plane and its publication barrier.
use crate::{
    api::{Error, Result},
    config::Config,
    volumes,
};
use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use orch_consensus::Kv as Control;
use orch_storage::{Report, Storage};
use std::time::Duration;

#[derive(Clone)]
pub(crate) struct Kv {
    control: Control,
    storage: Option<Storage>,
}

impl std::ops::Deref for Kv {
    type Target = Control;
    fn deref(&self) -> &Control {
        &self.control
    }
}

type Change = (String, Option<String>);
impl Kv {
    pub(crate) fn new(control: Control, storage: Option<Storage>) -> Self {
        Self { control, storage }
    }
    pub(crate) fn storage(&self) -> Option<&Storage> {
        self.storage.as_ref()
    }

    pub(crate) async fn compare_and_swap(
        &self,
        mut checks: Vec<Change>,
        writes: Vec<Change>,
    ) -> std::result::Result<bool, String> {
        if self.storage.is_some()
            && !orch_storage::fence_publication(&mut checks, &writes).map_err(|e| e.to_string())?
        {
            return Ok(false);
        }
        self.control.compare_and_swap(checks, writes).await
    }

    #[cfg(test)]
    pub(crate) async fn open(config: orch_consensus::Config) -> std::result::Result<Self, String> {
        Ok(Self::new(Control::open(config).await?, None))
    }
    #[cfg(test)]
    pub(crate) async fn with_local_storage(self, path: &std::path::Path) -> Self {
        let bind = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let cfg = orch_storage::Config {
            node: "local".into(),
            bind,
            peers: [("local".into(), bind)].into(),
            secret: uuid::Uuid::new_v4().to_string(),
            capacity: 128 * 1024 * 1024,
            replicas: 1,
            dir: path.join("blobs"),
            interval_secs: 30,
            gc_grace_secs: 60,
        };
        Self::new(self.control, Some(Storage::open(cfg, false).await.unwrap()))
    }
}

pub(crate) async fn start(cfg: &Config) -> anyhow::Result<(Option<Storage>, Duration)> {
    let Some(path) = &cfg.storage else {
        return Ok((None, Duration::ZERO));
    };
    let settings = orch_storage::Config::load(path, &cfg.data_dir, cfg.allow_remote)?;
    anyhow::ensure!(settings.node == cfg.node, "storage node must match --node");
    let period = Duration::from_secs(settings.interval_secs);
    let storage = Storage::open(settings, cfg.allow_remote).await?;
    Ok((Some(storage), period))
}

pub(crate) fn monitor(kv: Kv, period: Duration) -> Option<tokio::task::JoinHandle<()>> {
    let storage = kv.storage.clone()?;
    Some(tokio::spawn(async move {
        loop {
            tokio::time::sleep(period).await;
            if kv.leader() != Some(kv.id()) {
                continue;
            }
            match storage.reconcile(&kv).await {
                Ok(r) if r.degraded > 0 => tracing::warn!(
                    degraded = r.degraded,
                    repaired = r.repaired,
                    "storage below replica target"
                ),
                Ok(r) => tracing::debug!(
                    tracked = r.tracked,
                    repaired = r.repaired,
                    removed = r.removed,
                    "storage reconciled"
                ),
                Err(err) => tracing::warn!(%err,"storage reconciliation deferred"),
            }
        }
    }))
}

fn enabled(kv: &Kv) -> Result<&Storage> {
    kv.storage()
        .ok_or_else(|| Error::from("snapshot storage disabled".to_owned()))
}

fn unavailable(err: anyhow::Error) -> Error {
    tracing::warn!(%err,"storage operation failed");
    Error::from("storage unavailable".to_owned())
}

async fn status(State(kv): State<Kv>) -> Result<Json<Report>> {
    enabled(&kv)?
        .status(&kv)
        .await
        .map(Json)
        .map_err(unavailable)
}

async fn reconcile(State(kv): State<Kv>) -> Result<Json<Report>> {
    enabled(&kv)?
        .reconcile(&kv)
        .await
        .map(Json)
        .map_err(unavailable)
}

pub(crate) fn routes(kv: Kv) -> Router {
    Router::new()
        .route("/api/v1/storage", get(status))
        .route("/api/v1/storage/reconcile", post(reconcile))
        .merge(volumes::routes())
        .with_state(kv)
}
