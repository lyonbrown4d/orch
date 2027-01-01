//! Durable service control. Commit desired intent and pending removals before
//! touching providers, then publish only observed healthy endpoints.
mod lifecycle;
mod model;
mod placement;
mod state;
#[cfg(test)]
mod tests;
mod worker;

pub use model::{App, Instance, View, Workload};
use orch_consensus::Kv;
use orch_drivers::Driver;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::Path,
    sync::{Arc, RwLock, Weak},
    time::Duration,
};
use tokio::sync::Mutex;
pub use worker::{DriverRequest, DriverResponse};

const KEY: &str = "services-v1";
pub type Route = (String, String, Vec<SocketAddr>);
use state::{Retry, Store, now_ms};

#[derive(Clone, Serialize, Deserialize, Default)]
struct Record {
    app: App,
    revision: u64,
    history: Vec<(u64, App)>,
    enabled: bool,
    #[serde(default)]
    suspended: BTreeSet<String>,
    #[serde(default)]
    completed: BTreeSet<String>,
    deleting: bool,
    nodes: BTreeMap<String, String>,
    addresses: BTreeMap<String, String>,
    errors: Vec<String>,
    retiring: Vec<(String, Workload)>,
    // A manual failover may proceed without a reachable source. Keep its
    // identity reserved until a later reconciliation confirms shutdown.
    #[serde(default)]
    detached: Vec<(String, Workload)>,
    retries: BTreeMap<String, Retry>,
    pending_update: bool,
}

impl Record {
    fn active(&self, name: &str) -> bool {
        self.enabled && !self.suspended.contains(name) && !self.completed.contains(name)
    }
    // Keep the last observation of every unaffected instance while a sibling
    // is being replaced. A changed assignment must pass readiness again.
    fn retain_assignments(&mut self, next: &App, nodes: &BTreeMap<String, String>, keep: bool) {
        let unchanged: BTreeSet<_> = next
            .workloads
            .iter()
            .filter(|w| {
                keep && self.nodes.get(&w.name) == nodes.get(&w.name)
                    && self.app.workloads.contains(w)
            })
            .map(|w| w.name.as_str())
            .collect();
        self.addresses
            .retain(|name, _| unchanged.contains(name.as_str()));
        self.retries
            .retain(|name, _| unchanged.contains(name.as_str()));
        self.completed
            .retain(|name| unchanged.contains(name.as_str()));
        self.suspended
            .retain(|name| unchanged.contains(name.as_str()));
    }
    fn instance_state(&self, name: &str) -> &'static str {
        if self.retiring.iter().any(|(_, w)| w.name == name) {
            "stopping"
        } else if !self.enabled || self.suspended.contains(name) {
            "stopped"
        } else if self.completed.contains(name) {
            "completed"
        } else if self.addresses.contains_key(name) {
            "running"
        } else if self.retries.get(name).is_some_and(|r| r.pending) {
            "failed"
        } else {
            "starting"
        }
    }
    fn state(&self) -> &'static str {
        if !self.errors.is_empty() {
            "degraded"
        } else if self.deleting {
            "deleting"
        } else if !self.retiring.is_empty() {
            "stopping"
        } else if !self.enabled || self.suspended.len() == self.app.workloads.len() {
            "stopped"
        } else if self.completed.len() == self.app.workloads.len() {
            "completed"
        } else if !self.suspended.is_empty() {
            "partial"
        } else if self.addresses.len() + self.completed.len() == self.app.workloads.len() {
            "running"
        } else {
            "starting"
        }
    }
    fn view(&self) -> View {
        View {
            name: self.app.name.clone(),
            revision: self.revision,
            state: self.state().into(),
            errors: self.errors.clone(),
            workloads: self
                .app
                .workloads
                .iter()
                .map(|w| Instance {
                    name: w.name.clone(),
                    state: self.instance_state(&w.name).into(),
                    runtime: w.spec.runtime.clone(),
                    node: self.nodes[&w.name].clone(),
                    healthy: self.addresses.contains_key(&w.name),
                    address: self.addresses.get(&w.name).cloned().unwrap_or_default(),
                    restarts: self.retries.get(&w.name).map_or(0, |r| r.count),
                })
                .collect(),
        }
    }
    fn endpoint(
        &self,
        w: &Workload,
        local: &str,
        peers: &BTreeMap<String, worker::Peer>,
    ) -> Option<SocketAddr> {
        let ip = self
            .addresses
            .get(&w.name)?
            .parse::<std::net::IpAddr>()
            .ok()?;
        let node = self.nodes.get(&w.name)?;
        if node != local {
            let mut published = false;
            for (&port, &guest) in &w.spec.ports {
                if guest != w.port {
                    continue;
                }
                published = true;
                let bind = w
                    .spec
                    .container
                    .host_ips
                    .get(&port)
                    .and_then(|address| address.parse::<std::net::IpAddr>().ok());
                // A loopback-only publication is private to the worker.
                if bind.is_some_and(|addr| addr.is_loopback()) {
                    continue;
                }
                let host = bind
                    .filter(|addr| !addr.is_unspecified())
                    .or_else(|| peers.get(node)?.ip);
                if let Some(host) = host {
                    return Some(SocketAddr::new(host, port));
                }
            }
            if published {
                return None;
            }
            if ip.is_loopback() {
                return Some(SocketAddr::new(peers.get(node)?.ip?, w.port));
            }
        }
        Some(SocketAddr::new(ip, w.port))
    }
    fn routes(&self, local: &str, peers: &BTreeMap<String, worker::Peer>) -> Vec<Route> {
        let mut routes = Vec::new();
        for w in &self.app.workloads {
            let socket = self.endpoint(w, local, peers);
            if let Some(socket) = socket {
                routes.push((
                    format!("{}.{}.orch", w.name, self.app.name),
                    String::new(),
                    vec![socket],
                ));
            }
            // An empty HTTP pool still owns its prefix. Dropping the prefix
            // would silently forward private paths to a broader route.
            if !w.host.is_empty() && (!w.path.is_empty() || socket.is_some()) {
                routes.push((w.host.clone(), w.path.clone(), socket.into_iter().collect()));
            }
        }
        routes
    }
}

#[derive(Clone)]
pub struct Engine(Arc<Inner>);
struct Inner {
    kv: Kv,
    node: String,
    driver: Driver,
    changes: Mutex<()>,
    driver_locks: Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
    routes: RwLock<Vec<Route>>,
    peers: RwLock<BTreeMap<String, worker::Peer>>,
    http: reqwest::Client,
}

fn decode(raw: Option<&str>) -> Result<Store, String> {
    serde_json::from_str(raw.unwrap_or("{}")).map_err(|e| format!("invalid service registry: {e}"))
}

impl Engine {
    pub fn open(dir: &Path, node_id: &str, kv: Kv) -> Result<Self, String> {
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
            driver: Driver::new(dir.join("services")),
            kv,
            node: node_id.into(),
            changes: Default::default(),
            driver_locks: Default::default(),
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
            .flat_map(|r| r.routes(&self.0.node, &peers))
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
        let mut out = Vec::new();
        for (name, r) in self.read().await?.1.apps {
            for w in &r.app.workloads {
                let state = if r.addresses.contains_key(&w.name) {
                    "bound"
                } else if r.active(&w.name) {
                    "pending"
                } else {
                    "released"
                };
                for (source, target) in &w.spec.volumes {
                    out.push(serde_json::json!({"app":name,"workload":w.name,"node":r.nodes[&w.name],"source":source,"target":target,"state":state}));
                }
            }
        }
        Ok(out)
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
        Ok(self
            .dispatch(&r.nodes[workload], "logs", name, w, tail)
            .await?
            .logs)
    }
    pub async fn apply(&self, app: App) -> Result<View, String> {
        let name = app.name.clone();
        self.change(&name, "apply", Some(app), None).await
    }
    pub async fn action(
        &self,
        name: &str,
        action: &str,
        target: Option<&str>,
    ) -> Result<View, String> {
        if !matches!(
            action,
            "start"
                | "stop"
                | "restart"
                | "delete"
                | "migrate"
                | "failover"
                | "rebalance"
                | "rollback"
        ) {
            return Err("unknown service operation".into());
        }
        if action == "migrate" && target.is_none() {
            return Err("migration needs a destination node".into());
        }
        self.change(name, action, None, target).await
    }
    async fn change(
        &self,
        name: &str,
        action: &str,
        app: Option<App>,
        target: Option<&str>,
    ) -> Result<View, String> {
        let _guard = self.0.changes.lock().await;
        let (mut raw, mut db) = self.read().await?;
        let mut record = db.get(name).cloned().unwrap_or_default();
        if record.revision == 0 && app.is_none() {
            return Err("unknown app".into());
        }
        if db.keys().any(|k| k != name && k.eq_ignore_ascii_case(name)) {
            return Err("app name collision".into());
        }
        if record.deleting && action != "delete" {
            return Err("app deletion still pending".into());
        }
        if !record.retiring.is_empty() && !matches!(action, "delete" | "stop") {
            return Err("workloads still pending shutdown; retry after reconciliation".into());
        }
        let app = match action {
            "rollback" => record.history.last().ok_or("no prior revision")?.1.clone(),
            _ => app.unwrap_or_else(|| record.app.clone()),
        };
        app.validate()?;
        if action == "apply" && record.enabled && record.app == app {
            // Replayed requests must neither reschedule healthy instances nor
            // reset the backoff or restart budget of a failed generation.
            if record.state() == "running" {
                return Ok(record.view());
            }
            return self.drive(name, &mut raw, &mut db).await;
        }
        if action == "stop" && record.state() == "stopped" && record.detached.is_empty() {
            return Ok(record.view());
        }
        let enabled = !matches!(action, "stop" | "delete");
        let nodes = if enabled {
            self.place(&db, &app, action, target).await?
        } else {
            record.nodes.clone()
        };
        let updating = action == "apply" && record.state() == "running";
        if enabled
            && nodes == record.nodes
            && record.state() == "running"
            && matches!(action, "start" | "migrate" | "rebalance" | "failover")
        {
            return Ok(record.view());
        }
        if record.enabled {
            for w in record.app.ordered()?.into_iter().rev() {
                if !enabled
                    || action == "restart"
                    || nodes.get(&w.name) != record.nodes.get(&w.name)
                    || !app
                        .workloads
                        .iter()
                        .any(|next| next.name == w.name && next.spec == w.spec)
                {
                    let old = (record.nodes[&w.name].clone(), w.clone());
                    if action == "failover"
                        && w.spec.volumes.is_empty()
                        && w.kind != "stateful"
                        && !record.addresses.contains_key(&w.name)
                    {
                        record.detached.push(old);
                    } else if !record.retiring.contains(&old) {
                        record.retiring.push(old);
                    }
                }
            }
        }
        record.retain_assignments(&app, &nodes, enabled && action != "restart");
        if record.app != app {
            record.pending_update = updating;
            if record.revision > 0 {
                if record.history.len() >= 10 {
                    record.history.remove(0);
                }
                record.history.push((record.revision, record.app));
            }
            record.revision += 1;
            record.app = app;
        }
        record.nodes = nodes;
        record.enabled = enabled;
        record.deleting = action == "delete";
        if !enabled || action == "restart" {
            record.pending_update = false;
        }
        if action == "start" {
            record.retries.clear();
            record.suspended.clear();
            record.completed.clear();
        }
        record.errors.clear();
        db.note(&record, action, None);
        db.insert(name.to_string(), record);
        self.save(&mut raw, &db).await?;
        self.drive(name, &mut raw, &mut db).await
    }
    pub async fn reconcile(&self) -> Result<(), String> {
        let _guard = self.0.changes.lock().await;
        let (mut raw, mut db) = self.read().await?;
        self.publish(&db)?;
        let mut errors = Vec::new();
        for name in db.keys().cloned().collect::<Vec<_>>() {
            if let Err(error) = self.drive(&name, &mut raw, &mut db).await {
                // A failed rollback plan must not starve unrelated services.
                // Reload instead of reusing any uncommitted mutations.
                errors.push(format!("{name}: {error}"));
                (raw, db) = self.read().await?;
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join(", "))
        }
    }
    async fn drive(
        &self,
        name: &str,
        raw: &mut Option<String>,
        db: &mut Store,
    ) -> Result<View, String> {
        let view = self.drive_once(name, raw, db, None).await?;
        let Some(r) = db.get(name) else {
            return Ok(view);
        };
        if !r.pending_update
            || !r.retiring.is_empty()
            || r.errors.is_empty()
            || !r
                .app
                .workloads
                .iter()
                .any(|w| w.auto_rollback && r.active(&w.name) && !r.addresses.contains_key(&w.name))
        {
            return Ok(view);
        }
        let mut r = r.clone();
        let prior = r.history.last().ok_or("no rollback revision")?.1.clone();
        let nodes = self.place(db, &prior, "rollback", None).await?;
        for w in r.app.ordered()?.into_iter().rev() {
            if !prior
                .workloads
                .iter()
                .any(|prev| prev.name == w.name && prev.spec == w.spec)
                || nodes.get(&w.name) != r.nodes.get(&w.name)
            {
                r.retiring.push((r.nodes[&w.name].clone(), w.clone()));
            }
        }
        if r.history.len() >= 10 {
            r.history.remove(0);
        }
        r.retain_assignments(&prior, &nodes, true);
        r.history.push((r.revision, r.app));
        r.revision += 1;
        r.app = prior;
        r.nodes = nodes;
        r.errors.clear();
        r.pending_update = false;
        db.note(&r, "auto_rollback", None);
        db.insert(name.into(), r);
        self.save(raw, db).await?;
        let restored = self.drive_once(name, raw, db, None).await?;
        if restored.state == "running" {
            return Err(format!(
                "rollout failed, rolled back to revision {}: {}",
                restored.revision,
                view.errors.join(", ")
            ));
        }
        Ok(restored)
    }
    async fn drive_once(
        &self,
        name: &str,
        raw: &mut Option<String>,
        db: &mut Store,
        only: Option<&str>,
    ) -> Result<View, String> {
        let mut r = db[name].clone();
        if let Some(selected) = only {
            r.errors
                .retain(|error| error.split_whitespace().next() != Some(selected));
        } else {
            r.errors.clear();
        }
        for (node, w) in std::mem::take(&mut r.detached) {
            if only.is_some_and(|selected| selected != w.name) {
                r.detached.push((node, w));
                continue;
            }
            self.confirm(raw).await?;
            if self.dispatch(&node, "stop", name, &w, 0).await.is_err() {
                if !r.enabled {
                    r.errors
                        .push(format!("{} on {node} still awaiting cleanup", w.name));
                }
                r.detached.push((node, w));
            } else {
                db.note_source(&r, "source_stopped", &node, &w);
            }
        }
        // Record stop completion before attempting replacements. After a crash
        // a pending stop is safe to retry, never against the new generation.
        while let Some((node, w)) = r.retiring.first() {
            self.confirm(raw).await?;
            if let Err(e) = self.dispatch(node, "stop", name, w, 0).await {
                r.errors.push(format!("stop {} on {node}: {e}", w.name));
                break;
            }
            r.retiring.remove(0);
            db.insert(name.into(), r.clone());
            self.save(raw, db).await?;
        }
        if r.deleting && r.retiring.is_empty() && r.detached.is_empty() {
            db.note(&r, "deleted", None);
            db.remove(name);
            self.save(raw, db).await?;
            return Ok(View {
                state: "deleted".into(),
                ..r.view()
            });
        }
        if r.enabled && r.retiring.is_empty() {
            for w in r.app.ordered()? {
                if only.is_some_and(|selected| selected != w.name) || !r.active(&w.name) {
                    continue;
                }
                let was_healthy = r.addresses.remove(&w.name).is_some();
                if let Some(dep) = w
                    .depends_on
                    .iter()
                    .find(|d| !r.addresses.contains_key(*d) && !r.completed.contains(*d))
                {
                    r.errors.push(format!("{} waiting for {dep}", w.name));
                    continue;
                }
                let node = &r.nodes[&w.name];
                let mut retry = r.retries.get(&w.name).cloned().unwrap_or_default();
                let mut op = if was_healthy || retry.pending {
                    "probe"
                } else {
                    "ensure"
                };
                if op == "ensure" && w.effective_restart() != "always" {
                    // Persist the launch attempt before executing a one-shot
                    // job. Recovery must inspect its exit status first.
                    r.retries.entry(w.name.clone()).or_default().pending = true;
                    db.insert(name.into(), r.clone());
                    self.save(raw, db).await?;
                }
                self.confirm(raw).await?;
                let mut outcome = self.dispatch(node, op, name, w, 0).await;
                // A missing worker is not evidence of a dead process. Probe
                // first, even at the limit, so a returning healthy worker
                // rejoins routes without burning a restart attempt.
                if op == "probe"
                    && let Ok(probe) = &outcome
                    && let Some(reason) = &probe.unhealthy
                {
                    if !retry.pending {
                        db.note(&r, "failed", Some(&w.name));
                        retry.pending = true;
                        retry.next_ms = now_ms().saturating_add(w.restart_delay_secs * 1000);
                        r.retries.insert(w.name.clone(), retry.clone());
                    }
                    if w.effective_restart() == "never" {
                        r.errors
                            .push(format!("{} restart disabled: {reason}", w.name));
                        continue;
                    }
                    if w.max_restarts > 0 && retry.count >= w.max_restarts {
                        r.errors
                            .push(format!("{} reached restart limit: {reason}", w.name));
                        continue;
                    }
                    if now_ms() < retry.next_ms {
                        r.errors
                            .push(format!("{} waiting for restart delay: {reason}", w.name));
                        continue;
                    }
                    db.note(&r, "restarting", Some(&w.name));
                    retry.count = retry.count.saturating_add(1);
                    retry.next_ms = now_ms().saturating_add(w.restart_delay_secs * 1000);
                    r.retries.insert(w.name.clone(), retry.clone());
                    db.insert(name.into(), r.clone());
                    self.save(raw, db).await?;
                    self.confirm(raw).await?;
                    op = "recover";
                    outcome = self.dispatch(node, op, name, w, 0).await;
                }
                match outcome.and_then(|mut response| match response.unhealthy.take() {
                    Some(reason) => Err(reason),
                    None => Ok(response),
                }) {
                    Ok(result) if result.completed => {
                        r.completed.insert(w.name.clone());
                        r.retries.entry(w.name.clone()).or_default().pending = false;
                        db.note(&r, "completed", Some(&w.name));
                    }
                    Ok(result) => {
                        if !was_healthy || retry.pending {
                            db.note(&r, "running", Some(&w.name));
                        }
                        if let Some(s) = r.retries.get_mut(&w.name) {
                            s.pending = false;
                        }
                        r.addresses.insert(w.name.clone(), result.address);
                    }
                    Err(e) => {
                        if !retry.pending || op != "probe" {
                            db.note(&r, "failed", Some(&w.name));
                        }
                        let s = r.retries.entry(w.name.clone()).or_default();
                        if !s.pending || op != "probe" {
                            s.next_ms = now_ms().saturating_add(w.restart_delay_secs * 1000);
                        }
                        s.pending = true;
                        r.errors.push(format!("{} on {node}: {e}", w.name));
                    }
                }
            }
            if r.errors.is_empty() {
                r.pending_update = false;
            }
        }
        let view = r.view();
        db.insert(name.into(), r);
        self.save(raw, db).await?;
        Ok(view)
    }

    // A long health check or a slow image pull can outlive a leadership term.
    // Recheck our view before issuing the next external mutation.
    async fn confirm(&self, expected: &Option<String>) -> Result<(), String> {
        if self.0.kv.get(KEY).await?.as_ref() != expected.as_ref() {
            return Err("stale service plan, reconciliation will retry".into());
        }
        Ok(())
    }
}
