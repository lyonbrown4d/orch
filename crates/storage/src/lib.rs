//! Replicated immutable blobs. The control plane publishes roots only after
//! every required node has verified and persisted the content.
mod config;
mod reconcile;
mod roots;
#[cfg(test)]
mod tests;

pub use config::Config;
pub use reconcile::{Peer, Report};
pub use roots::{FENCE, Reference, fence_publication};

use anyhow::{Result, bail, ensure};
use futures_util::{StreamExt, stream};
use orch_storage_iroh::{Local, Mesh};
use std::{collections::BTreeMap, sync::Arc, time::Instant};
use tokio::sync::Mutex;

const MAX_BLOB: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct Storage(Arc<Inner>);

struct Inner {
    mesh: Mesh,
    node: String,
    replicas: usize,
    peers: Vec<String>,
    grace: std::time::Duration,
    // Forgetting a candidate on restart delays deletion. It never speeds it up.
    candidates: Mutex<BTreeMap<(String, String), Instant>>,
}

impl Storage {
    pub async fn open(config: Config, allow_remote: bool) -> Result<Self> {
        config.validate(allow_remote)?;
        let local = Local::open(&config.dir, config.capacity).await?;
        let peers = config.peers.keys().cloned().collect();
        let mesh = Mesh::start(
            &config.node,
            config.bind,
            config.peers,
            &config.secret,
            local,
        )
        .await?;
        Ok(Self(Arc::new(Inner {
            mesh,
            node: config.node,
            replicas: config.replicas,
            peers,
            grace: std::time::Duration::from_secs(config.gc_grace_secs),
            candidates: Mutex::new(BTreeMap::new()),
        })))
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.0.mesh.shutdown().await
    }

    // Rendezvous hashing makes candidate order stable across leaders. A
    // node's own admission check remains authoritative for its capacity.
    fn ranked(&self, hash: &str) -> Vec<String> {
        let mut nodes = self.0.peers.clone();
        nodes.sort_by_cached_key(|node| {
            *blake3::hash(format!("{hash}/{node}").as_bytes()).as_bytes()
        });
        nodes
    }

    pub async fn put(&self, bytes: Vec<u8>) -> Result<String> {
        ensure!(bytes.len() <= MAX_BLOB, "storage blob exceeds size limit");
        let hash = blake3::hash(&bytes).to_hex().to_string();
        let size = bytes.len() as u64;
        // The leader need not host every blob. Seed one of the preferred
        // nodes, then let the others pull from the confirmed providers.
        let mut order = self.ranked(&hash);
        order[..self.0.replicas].sort_by_key(|n| n != &self.0.node);
        let mut sources = Vec::new();
        for node in order {
            if sources.len() >= self.0.replicas {
                break;
            }
            let result = if sources.is_empty() {
                self.0.mesh.put_remote(&node, &hash, &bytes).await
            } else {
                self.0
                    .mesh
                    .replicate(&node, &hash, size, sources.clone())
                    .await
            };
            match result {
                Ok(()) => sources.push(node),
                Err(err) => tracing::warn!(%node, %err, "replica rejected"),
            }
        }
        ensure!(
            sources.len() == self.0.replicas,
            "storage unavailable: {} of {} replicas confirmed",
            sources.len(),
            self.0.replicas
        );
        Ok(hash)
    }

    pub async fn read(&self, hash: &str) -> Result<Vec<u8>> {
        roots::check_hash(hash)?;
        if let Ok(data) = self.0.mesh.read(&self.0.node, hash).await {
            return Ok(data);
        }
        // Race remote copies so a dead preferred node cannot consume the
        // worker reservation timeout once per file. Mesh verifies each read.
        let mut reads = stream::iter(self.ranked(hash).into_iter().filter(|n| n != &self.0.node))
            .map(|node| async move { self.0.mesh.read(&node, hash).await })
            .buffer_unordered(3);
        while let Some(result) = reads.next().await {
            if let Ok(data) = result {
                return Ok(data);
            }
        }
        bail!("no verified replica for {hash}")
    }
}
