//! Persisted service intent and the externally visible state derived from it.
mod transition;
use crate::{App, Instance, Route, View, Workload, state::Retry, worker::Peer};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
};

#[derive(Clone, Serialize, Deserialize, Default)]
pub(super) struct Record {
    pub(super) app: App,
    pub(super) revision: u64,
    pub(super) history: Vec<(u64, App)>,
    pub(super) enabled: bool,
    #[serde(default)]
    pub(super) suspended: BTreeSet<String>,
    #[serde(default)]
    pub(super) completed: BTreeSet<String>,
    pub(super) deleting: bool,
    pub(super) nodes: BTreeMap<String, String>,
    pub(super) addresses: BTreeMap<String, String>,
    pub(super) errors: Vec<String>,
    pub(super) retiring: Vec<(String, Workload)>,
    #[serde(default)]
    pub(super) stop_errors: BTreeMap<String, String>,
    /// Sources still serving traffic until their replacement gets its turn.
    #[serde(default)]
    pub(super) replacements: BTreeMap<String, (String, Workload)>,
    /// Probe these instances without spending their restart budget.
    #[serde(default)]
    pub(super) not_ready: BTreeSet<String>,
    // A manual failover may proceed without a reachable source. Keep its
    // identity reserved until a later reconciliation confirms shutdown.
    #[serde(default)]
    pub(super) detached: Vec<(String, Workload)>,
    pub(super) retries: BTreeMap<String, Retry>,
    pub(super) pending_update: bool,
}

impl Record {
    pub(super) fn active(&self, name: &str) -> bool {
        self.enabled && !self.suspended.contains(name) && !self.completed.contains(name)
    }
    pub(super) fn failed(&self, name: &str) -> bool {
        self.active(name)
            && !self.replacements.contains_key(name)
            && !self.not_ready.contains(name)
            && !self.addresses.contains_key(name)
            && self.retries.get(name).is_some_and(|r| r.pending)
    }
    pub(super) fn serving<'a>(&'a self, next: &'a Workload) -> (&'a str, &'a Workload) {
        match self.replacements.get(&next.name) {
            Some((node, old)) => (node, old),
            None => (&self.nodes[&next.name], next),
        }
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
        } else if self.not_ready.contains(name) {
            "not_ready"
        } else if self.retries.get(name).is_some_and(|r| r.pending) {
            "failed"
        } else {
            "starting"
        }
    }
    pub(super) fn state(&self) -> &'static str {
        if !self.errors.is_empty() {
            "degraded"
        } else if self.deleting {
            "deleting"
        } else if !self.retiring.is_empty() {
            "stopping"
        } else if !self.replacements.is_empty() {
            "updating"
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
    pub(super) fn view(&self) -> View {
        View {
            name: self.app.name.clone(),
            revision: self.revision,
            state: self.state().into(),
            errors: self.errors.clone(),
            workloads: self
                .app
                .workloads
                .iter()
                .map(|next| {
                    let (node, w) = self.serving(next);
                    Instance {
                        name: w.name.clone(),
                        state: self.instance_state(&w.name).into(),
                        runtime: w.spec.runtime.clone(),
                        node: node.into(),
                        healthy: self.addresses.contains_key(&w.name),
                        address: self.addresses.get(&w.name).cloned().unwrap_or_default(),
                        restarts: self.retries.get(&w.name).map_or(0, |r| r.count),
                    }
                })
                .collect(),
        }
    }
    fn endpoint(
        &self,
        w: &Workload,
        local: &str,
        peers: &BTreeMap<String, Peer>,
    ) -> Option<SocketAddr> {
        let ip = self
            .addresses
            .get(&w.name)?
            .parse::<std::net::IpAddr>()
            .ok()?;
        let (node, _) = self.serving(w);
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
    pub(super) fn routes(
        &self,
        local: &str,
        peers: &BTreeMap<String, Peer>,
        zone: &str,
    ) -> Vec<Route> {
        let mut routes = Vec::new();
        for next in &self.app.workloads {
            let (_, w) = self.serving(next);
            let socket = self.endpoint(w, local, peers);
            if let Some(socket) = socket {
                routes.push((
                    format!("{}.{}.{zone}", w.name, self.app.name),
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
