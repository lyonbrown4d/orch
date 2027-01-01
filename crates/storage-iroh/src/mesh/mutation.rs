//! A remove is valid only until the next put or pull, even when the content
//! already exists. A new process also starts with a new generation.
use super::{MAX_BLOB, REPLICATION_TIMEOUT, State, validate_hash};
use anyhow::{Result, ensure};
use tokio::time::timeout;
use uuid::Uuid;

impl State {
    pub(super) async fn put(&self, hash: &str, bytes: Vec<u8>) -> Result<()> {
        let mut guard = self.generation.clone().lock_owned().await;
        *guard = Uuid::new_v4();
        let local = self.local.clone();
        let hash = hash.to_owned();
        // Once admitted, keep the lock through completion even if the caller
        // disconnects or its deadline expires while the store is committing.
        tokio::spawn(async move {
            let _guard = guard;
            local.put(&hash, bytes).await
        })
        .await?
    }

    pub(super) async fn remove(&self, hash: &str, expected: &str) -> Result<()> {
        let guard = self.generation.clone().lock_owned().await;
        ensure!(guard.to_string() == expected, "stale storage generation");
        let local = self.local.clone();
        let hash = hash.to_owned();
        tokio::spawn(async move {
            let _guard = guard;
            local.remove(&hash).await
        })
        .await?
    }

    pub(super) async fn pull(&self, hash: &str, size: u64, sources: Vec<String>) -> Result<()> {
        validate_hash(hash)?;
        ensure!(size <= MAX_BLOB as u64, "storage blob too large");
        let mut guard = self.generation.clone().lock_owned().await;
        *guard = Uuid::new_v4();
        if let Ok(bytes) = self.local.read(hash).await {
            ensure!(bytes.len() as u64 == size, "stored blob size mismatch");
            return Ok(());
        }
        let sources = sources
            .into_iter()
            .filter(|name| name != &self.node)
            .map(|name| self.peer(&name))
            .collect::<Result<Vec<_>>>()?;
        let local = self.local.clone();
        let endpoint = self.endpoint.clone();
        let hash = hash.to_owned();
        tokio::spawn(async move {
            let _guard = guard;
            timeout(
                REPLICATION_TIMEOUT,
                local.receive(&hash, size, &endpoint, sources),
            )
            .await?
        })
        .await?
    }
}
