//! Verify actual content before repairing. A spare is only reclaimed when
//! the entire preferred replica set is healthy. Offline peers never count.
use crate::{Storage, roots};
use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use orch_consensus::Kv;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

#[derive(Debug, Serialize)]
pub struct Peer {
    pub node: String,
    pub online: bool,
    pub blobs: usize,
    pub bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub node: String,
    pub replicas: usize,
    pub peers: Vec<Peer>,
    pub tracked: usize,
    pub degraded: usize,
    pub repaired: usize,
    pub removed: usize,
}

type Inventory = BTreeMap<String, BTreeMap<String, Option<u64>>>;
type Candidates = BTreeSet<(String, String)>;

struct Audit {
    inventory: Inventory,
    report: Report,
}

impl Storage {
    async fn audit(&self) -> Audit {
        let mut inventory = Inventory::new();
        let mut peers = Vec::new();
        let mut results = stream::iter(self.0.peers.clone())
            .map(|node| async move {
                let data = self.0.mesh.catalog(&node).await;
                (node, data)
            })
            .buffer_unordered(8);
        while let Some((node, result)) = results.next().await {
            let online = result.is_ok();
            if let Err(err) = &result {
                tracing::warn!(%node,%err, "cannot verify storage inventory");
            }
            let data = result.unwrap_or_default();
            peers.push(Peer {
                node: node.clone(),
                online,
                blobs: data.values().flatten().count(),
                bytes: data.values().flatten().sum(),
            });
            if online {
                inventory.insert(node, data);
            }
        }
        peers.sort_by(|a, b| a.node.cmp(&b.node));
        Audit {
            inventory,
            report: Report {
                node: self.0.node.clone(),
                replicas: self.0.replicas,
                peers,
                tracked: 0,
                degraded: 0,
                repaired: 0,
                removed: 0,
            },
        }
    }

    pub async fn status(&self, kv: &Kv) -> Result<Report> {
        let live = roots::scan(kv).await?;
        let mut audit = self.audit().await;
        audit.report.tracked = live.len();
        for (hash, size) in live {
            let count = audit
                .inventory
                .values()
                .filter(|i| i.get(&hash) == Some(&Some(size)))
                .count();
            if count < self.0.replicas {
                audit.report.degraded += 1;
            }
        }
        Ok(audit.report)
    }

    pub async fn reconcile(&self, kv: &Kv) -> Result<Report> {
        let mut pending = self
            .0
            .candidates
            .try_lock()
            .map_err(|_| anyhow::anyhow!("storage reconciliation already running"))?;
        let mut audit = self.audit().await;
        let mut generations = BTreeMap::new();
        for (node, _) in pending
            .iter()
            .filter(|(_, t)| t.elapsed() >= self.0.grace)
            .map(|(pair, _)| pair)
        {
            if !generations.contains_key(node)
                && audit.inventory.contains_key(node)
                && let Ok(token) = self.0.mesh.generation(node).await
            {
                generations.insert(node.clone(), token);
            }
        }
        if !generations.is_empty() {
            roots::advance(kv).await?;
        }
        let live = roots::scan(kv).await?;
        audit.report.tracked = live.len();
        let mut candidates = Candidates::new();
        for (node, entries) in &audit.inventory {
            for hash in entries.keys().filter(|hash| !live.contains_key(*hash)) {
                candidates.insert((node.clone(), hash.clone()));
            }
        }
        // Work from the verified inventory, never an optimistic repair result.
        // Sweep before any repair: even a failed out-of-space pull advances
        // the target's generation and could otherwise starve cleanup forever.
        for (hash, size) in &live {
            let order = self.ranked(hash);
            let (required, spare) = order.split_at(self.0.replicas);
            if required
                .iter()
                .all(|n| audit.inventory.get(n).and_then(|i| i.get(hash)) == Some(&Some(*size)))
            {
                for node in spare {
                    if audit
                        .inventory
                        .get(node)
                        .is_some_and(|i| i.contains_key(hash))
                    {
                        candidates.insert((node.clone(), hash.clone()));
                    }
                }
            }
        }
        pending.retain(|key, _| candidates.contains(key));
        for (node, hash) in candidates {
            let key = (node.clone(), hash.clone());
            if pending
                .entry(key.clone())
                .or_insert_with(Instant::now)
                .elapsed()
                < self.0.grace
            {
                continue;
            }
            let Some(expected) = generations.get(&node) else {
                continue;
            };
            // A linearizable read stops a stale controller. A node generation
            // also rejects delayed deletes racing a new transfer or restart.
            kv.get(roots::FENCE).await.map_err(anyhow::Error::msg)?;
            if self.0.mesh.remove(&node, &hash, expected).await.is_ok() {
                pending.remove(&key);
                if let Some(data) = audit.inventory.get_mut(&node) {
                    data.remove(&hash);
                }
                audit.report.removed += 1;
            }
        }
        for (hash, size) in live {
            self.heal(kv, &mut audit, &hash, size).await?;
        }
        Ok(audit.report)
    }

    async fn heal(&self, kv: &Kv, audit: &mut Audit, hash: &str, size: u64) -> Result<()> {
        let order = self.ranked(hash);
        let desired = &order[..self.0.replicas];
        let mut good: Vec<_> = order
            .iter()
            .filter(|n| audit.inventory.get(*n).and_then(|i| i.get(hash)) == Some(&Some(size)))
            .cloned()
            .collect();
        if good.is_empty() {
            audit.report.degraded += 1;
            return Ok(());
        }
        for node in &order {
            if good.contains(node) || !audit.inventory.contains_key(node) {
                continue;
            }
            if good.len() >= self.0.replicas && !desired.contains(node) {
                break;
            }
            ensure!(kv.leader() == Some(kv.id()), "storage leadership changed");
            match self.0.mesh.replicate(node, hash, size, good.clone()).await {
                Ok(()) => {
                    good.push(node.clone());
                    audit.report.repaired += 1;
                }
                Err(err) => tracing::warn!(%node,%hash,%err,"storage repair deferred"),
            }
        }
        if good.len() < self.0.replicas {
            audit.report.degraded += 1;
        }
        Ok(())
    }
}
