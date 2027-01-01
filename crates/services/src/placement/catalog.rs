//! Overlay committed reservations on a concurrent snapshot of all workers.
use super::capacity::Capacity;
use crate::{Engine, Record, Store, Workload};
use std::collections::{BTreeMap, BTreeSet};
use tokio::task::JoinSet;

type Catalog = BTreeMap<String, Capacity>;

impl Engine {
    async fn sample_hosts(&self) -> Result<Catalog, String> {
        // Sampling needs two CPU readings. Contact peers in parallel so that
        // the oldest snapshot does not grow stale while polling other hosts.
        let mut requests = JoinSet::new();
        for (node, _) in self.service_hosts()? {
            let engine = self.clone();
            requests.spawn(async move {
                let sample = engine
                    .dispatch(&node, "capacity", "", &Workload::default(), 0)
                    .await;
                (node, sample)
            });
        }
        let mut caps = Catalog::new();
        while let Some(task) = requests.join_next().await {
            let (node, response) = task.map_err(|e| e.to_string())?;
            if let Ok(info) = response {
                caps.insert(node, Capacity::new(info));
            }
        }
        Ok(caps)
    }

    pub async fn capacities(&self) -> Result<Vec<serde_json::Value>, String> {
        let mut caps = self.sample_hosts().await?;
        let (_, db) = self.read().await?;
        let mut rows = Vec::new();
        let nodes = self.service_hosts()?;
        let online: BTreeSet<_> = caps.keys().cloned().collect();
        for (node, _) in &nodes {
            caps.entry(node.clone()).or_default();
        }
        account(&mut caps, &db, "", |_, _| false);
        for (node, address) in nodes {
            let reachable = online.contains(&node);
            rows.push(caps[&node].describe(node, address, reachable));
        }
        Ok(rows)
    }

    pub(super) async fn available_capacity(
        &self,
        db: &Store,
        app: &str,
        only: Option<&BTreeSet<String>>,
        action: &str,
    ) -> Result<Catalog, String> {
        let mut caps = self.sample_hosts().await?;
        account(&mut caps, db, app, |r, w| {
            selected(r, &w.name, action, only)
        });
        Ok(caps)
    }
}

pub(super) fn selected(
    r: &Record,
    name: &str,
    action: &str,
    only: Option<&BTreeSet<String>>,
) -> bool {
    only.is_none_or(|set| set.contains(name)) && (action != "failover" || r.failed(name))
}

pub(super) fn account(
    caps: &mut Catalog,
    db: &Store,
    app: &str,
    replacing: impl Fn(&Record, &Workload) -> bool,
) {
    for (name, r) in db.iter() {
        for (node, w) in &r.detached {
            if let Some(c) = caps.get_mut(node) {
                c.account(w);
                if name == app {
                    c.retired_names.insert(w.name.to_ascii_lowercase());
                }
            }
        }
        for w in &r.app.workloads {
            if !r.active(&w.name) {
                continue;
            }
            if let Some(c) = r.nodes.get(&w.name).and_then(|id| caps.get_mut(id)) {
                if name == app && replacing(r, w) {
                    if r.addresses.contains_key(&w.name) && !r.replacements.contains_key(&w.name) {
                        c.retain_running(w);
                    }
                } else {
                    c.account(w);
                }
            }
        }
        for (node, w) in r.replacements.values() {
            if let Some(c) = caps.get_mut(node) {
                // A superseding rollout can keep the old instance. It must
                // be able to reclaim its own port during rollback.
                if name == app && replacing(r, w) {
                    c.retain_running(w);
                } else {
                    c.account(w);
                }
            }
        }
        for (node, w) in &r.retiring {
            if let Some(c) = caps.get_mut(node) {
                c.account(w);
            }
        }
    }
}
