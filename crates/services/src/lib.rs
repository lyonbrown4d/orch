//! Durable service control. Commit desired intent and pending removals before
//! touching providers, then publish only observed healthy endpoints.
mod commands;
mod lifecycle;
mod model;
mod placement;
mod probes;
mod reconcile;
mod record;
mod state;
#[cfg(test)]
mod tests;
mod volume;
mod worker;

pub use model::{App, Instance, View, Workload};
use orch_consensus::Kv;
use orch_drivers::Driver;
pub use probes::{Health, Probe};
use record::Record;
use state::Store;
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::Path,
    sync::{Arc, RwLock, Weak},
    time::Duration,
};
use tokio::sync::Mutex;
pub use worker::{DriverRequest, DriverResponse};

const KEY: &str = "services-v1";
pub type Route = (String, String, Vec<SocketAddr>);

#[derive(Clone)]
pub struct Engine(Arc<Inner>);
struct Inner {
    kv: Kv,
    compute_budget: Option<(u32, u64)>,
    node: String,
    dns_zone: String,
    driver: Driver,
    changes: Mutex<()>,
    driver_locks: Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
    probes: probes::Registry,
    routes: RwLock<Vec<Route>>,
    peers: RwLock<BTreeMap<String, worker::Peer>>,
    http: reqwest::Client,
}

fn decode(raw: Option<&str>) -> Result<Store, String> {
    serde_json::from_str(raw.unwrap_or("{}")).map_err(|e| format!("invalid service registry: {e}"))
}

impl Engine {
    pub fn open(dir: &Path, node_id: &str, kv: Kv) -> Result<Self, String> {
        Self::open_with_compute_budget(dir, node_id, kv, None)
    }

    /// Reserve the co-located compute worker's entire CPU (cores) and memory
    /// (MiB) allowance, even when that worker has no active leases.
    pub fn open_with_compute_budget(
        dir: &Path,
        node_id: &str,
        kv: Kv,
        compute_budget: Option<(u32, u64)>,
    ) -> Result<Self, String> {
        Self::open_with_dns_zone(dir, node_id, kv, compute_budget, "orch")
    }

    /// Use the controller's normalized service zone for records and containers.
    pub fn open_with_dns_zone(
        dir: &Path,
        node_id: &str,
        kv: Kv,
        compute_budget: Option<(u32, u64)>,
        dns_zone: &str,
    ) -> Result<Self, String> {
        if !model::valid_name(node_id) {
            return Err("invalid local node name".into());
        }
        let mut http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(4));
        if let Some(path) = std::env::var_os("ORCH_CA_FILE") {
            let pem = std::fs::read(path).map_err(|e| format!("reading ORCH_CA_FILE: {e}"))?;
            let roots = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|e| format!("invalid ORCH_CA_FILE: {e}"))?;
            if roots.is_empty() {
                return Err("no CA certificates in ORCH_CA_FILE".into());
            }
            for root in roots {
                http = http.add_root_certificate(root);
            }
        }
        Ok(Self(Arc::new(Inner {
            driver: Driver::new(dir.join("services")).with_dns_zone(dns_zone),
            dns_zone: dns_zone.to_owned(),
            compute_budget,
            kv,
            node: node_id.into(),
            changes: Default::default(),
            driver_locks: Default::default(),
            probes: Default::default(),
            routes: Default::default(),
            peers: Default::default(),
            http: http.build().map_err(|e| e.to_string())?,
        })))
    }
    async fn read(&self) -> Result<(Option<String>, Store), String> {
        let raw = self.0.kv.get(KEY).await?;
        let db = decode(raw.as_deref())?;
        Ok((raw, db))
    }
    fn publish(&self, db: &Store) -> Result<(), String> {
        let peers = self.0.peers.read().map_err(|_| "poisoned peers")?;
        *self
            .0
            .routes
            .write()
            .map_err(|_| "route cache unavailable")? = db
            .values()
            .flat_map(|r| r.routes(&self.0.node, &peers, &self.0.dns_zone))
            .collect();
        Ok(())
    }
    async fn save(&self, raw: &mut Option<String>, db: &Store) -> Result<(), String> {
        let next = serde_json::to_string(db).map_err(|e| e.to_string())?;
        if raw.as_ref() != Some(&next) {
            if !self.0.kv.replace(KEY, raw.clone(), next.clone()).await? {
                return Err("service registry changed, retry operation".into());
            }
            *raw = Some(next);
        }
        self.publish(db)
    }
    pub async fn refresh_routes(&self) -> Result<(), String> {
        self.refresh_peer_addresses().await?;
        let Ok(_guard) = self.0.changes.try_lock() else {
            return Ok(());
        };
        let raw = self.0.kv.get_local(KEY).await?;
        self.publish(&decode(raw.as_deref())?)
    }
    pub fn routes(&self) -> Vec<Route> {
        self.0.routes.read().map(|r| r.clone()).unwrap_or_default()
    }
    pub async fn list(&self) -> Result<Vec<View>, String> {
        Ok(self.read().await?.1.values().map(Record::view).collect())
    }
    pub async fn events(&self) -> Result<Vec<serde_json::Value>, String> {
        Ok(self.read().await?.1.events.into_iter().rev().collect())
    }
    pub async fn revisions(&self, name: &str) -> Result<Vec<u64>, String> {
        let (_, db) = self.read().await?;
        let r = db.get(name).ok_or("unknown app")?;
        Ok(std::iter::once(r.revision)
            .chain(r.history.iter().rev().map(|(n, _)| *n))
            .collect())
    }
    pub async fn volumes(&self) -> Result<Vec<serde_json::Value>, String> {
        Ok(volume::bindings(&self.read().await?.1))
    }
    pub async fn logs(&self, name: &str, workload: &str, tail: usize) -> Result<String, String> {
        let (_, db) = self.read().await?;
        let r = db.get(name).ok_or("unknown app")?;
        let w = r
            .app
            .workloads
            .iter()
            .find(|w| w.name == workload)
            .ok_or("unknown workload")?;
        let (node, w) = r.serving(w);
        Ok(self.dispatch(node, "logs", name, w, tail).await?.logs)
    }
}
