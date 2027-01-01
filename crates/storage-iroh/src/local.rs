//! Durable, content-addressed storage. Only named orch tags count as replicas.
//! Unpinned imports and removed replicas are swept by iroh's own collector.
mod download;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
use futures_util::TryStreamExt;
use iroh_blobs::{
    Hash,
    api::{Store, blobs::BlobStatus},
    protocol::ChunkRanges,
    store::{
        GcConfig,
        fs::{
            FsStore,
            options::{CrashConsistency, Options},
        },
    },
};
use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};
use tokio::sync::{Mutex, RwLock};

pub(crate) const MAX_BLOB: usize = 32 * 1024 * 1024;
const PREFIX: &str = "orch/";
type Inventory = BTreeMap<String, u64>;

struct Quota {
    sizes: Inventory,
    used: u64,
}
impl Quota {
    fn replace(&mut self, hash: String, size: u64) {
        let old = self.sizes.insert(hash, size).unwrap_or(0);
        self.used = self.used - old + size;
    }
}

pub(crate) fn validate_hash(hash: &str) -> Result<blake3::Hash> {
    let digest = blake3::Hash::from_hex(hash)?;
    ensure!(digest.to_hex().as_str() == hash, "noncanonical blob hash");
    Ok(digest)
}

#[derive(Clone)]
pub struct Local {
    store: Store,
    capacity: u64,
    // All tag mutations go through this lock. None forces a rescan if the
    // previous writer was cancelled between submitting and syncing an RPC.
    index: Arc<RwLock<Option<Quota>>>,
    staging: Arc<Mutex<Option<download::Staging>>>,
}

impl Local {
    pub async fn open(root: &Path, capacity: u64) -> Result<Self> {
        Self::open_with_gc(root, capacity, Duration::from_secs(10)).await
    }

    async fn open_with_gc(root: &Path, capacity: u64, interval: Duration) -> Result<Self> {
        let mut options = Options::new(root);
        options.crash_consistency = CrashConsistency::PowerLoss;
        options.gc = Some(GcConfig {
            interval,
            add_protected: None,
        });
        let store = FsStore::load_with_opts(root.join("blobs.db"), options).await?;
        Ok(Self {
            store: store.into(),
            capacity,
            index: Arc::default(),
            staging: Arc::default(),
        })
    }

    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    pub async fn put(&self, hash: &str, bytes: Vec<u8>) -> Result<()> {
        let digest = Hash::from(validate_hash(hash)?);
        let size = bytes.len() as u64;
        ensure!(bytes.len() <= MAX_BLOB, "storage blob too large");
        ensure!(Hash::new(&bytes) == digest, "storage digest mismatch");
        let mut index = self.index.write().await;
        if self
            .present_or_check_capacity(&mut index, digest, size)
            .await?
        {
            return Ok(());
        }
        let pin = self.store.add_bytes(bytes).temp_tag().await?;
        ensure!(pin.hash() == digest, "unexpected imported hash");
        verified(&self.store, digest, size).await?;

        let mut next = index.take().context("missing storage index")?;
        self.store
            .tags()
            .set(format!("{PREFIX}{hash}"), digest)
            .await?;
        self.store.sync_db().await?;
        next.replace(hash.to_owned(), size);
        *index = Some(next);
        drop(pin);
        Ok(())
    }

    async fn present_or_check_capacity(
        &self,
        index: &mut Option<Quota>,
        digest: Hash,
        size: u64,
    ) -> Result<bool> {
        if index.is_none() {
            self.store.sync_db().await?;
            let sizes: Inventory = self
                .tagged()
                .await?
                .into_iter()
                .filter_map(|(hash, size)| size.map(|n| (hash, n)))
                .collect();
            *index = Some(Quota {
                used: sizes.values().sum(),
                sizes,
            });
        }
        let items = index.as_ref().context("missing storage index")?;
        let hash = digest.to_hex();
        if let Some(&old) = items.sizes.get(&hash)
            && verified(&self.store, digest, old).await.is_ok()
        {
            ensure!(size == old, "storage size mismatch");
            return Ok(true);
        }
        let other = items.used - items.sizes.get(&hash).copied().unwrap_or(0);
        let free = self.capacity.saturating_sub(other);
        ensure!(size <= free, "storage capacity exceeded");
        Ok(false)
    }

    pub async fn read(&self, hash: &str) -> Result<Vec<u8>> {
        let digest = Hash::from(validate_hash(hash)?);
        let _guard = self.index.read().await;
        let tag = self
            .store
            .tags()
            .get(format!("{PREFIX}{hash}"))
            .await?
            .context("storage blob not found")?;
        ensure!(
            tag.hash == digest && tag.format.is_raw(),
            "invalid storage tag"
        );
        let BlobStatus::Complete { size } = self.store.status(digest).await? else {
            anyhow::bail!("incomplete storage blob");
        };
        verified(&self.store, digest, size).await
    }

    pub async fn remove(&self, hash: &str) -> Result<()> {
        validate_hash(hash)?;
        let mut index = self.index.write().await;
        let mut next = index.take();
        self.store.tags().delete(format!("{PREFIX}{hash}")).await?;
        self.store.sync_db().await?;
        if let Some(items) = &mut next {
            items.used -= items.sizes.remove(hash).unwrap_or(0);
        }
        *index = next;
        Ok(())
    }

    async fn tagged(&self) -> Result<BTreeMap<String, Option<u64>>> {
        let mut tags = self.store.tags().list_prefix(PREFIX).await?;
        let mut items = BTreeMap::new();
        while let Some(tag) = tags.try_next().await? {
            let hash = tag.hash.to_hex();
            ensure!(
                tag.format.is_raw() && tag.name.as_ref() == format!("{PREFIX}{hash}").as_bytes(),
                "invalid storage tag"
            );
            let size = match self.store.status(tag.hash).await? {
                BlobStatus::Complete { size } => Some(size),
                _ => None,
            };
            items.insert(hash, size);
        }
        Ok(items)
    }

    // None retains a damaged tag for eventual collection without letting a
    // failed integrity check count towards the replication factor.
    pub(crate) async fn catalog(&self) -> Result<BTreeMap<String, Option<u64>>> {
        let _guard = self.index.read().await;
        let mut items = self.tagged().await?;
        for (hash, size) in &mut items {
            let digest = Hash::from(validate_hash(hash)?);
            if let Some(bytes) = *size
                && verified(&self.store, digest, bytes).await.is_err()
            {
                *size = None;
            }
        }
        Ok(items)
    }

    pub async fn inventory(&self) -> Result<Inventory> {
        Ok(self
            .catalog()
            .await?
            .into_iter()
            .filter_map(|(hash, size)| size.map(|n| (hash, n)))
            .collect())
    }

    pub async fn shutdown(&self) -> Result<()> {
        let mut staging = self.staging.lock().await;
        staging.take();
        let _guard = self.index.write().await;
        self.store.sync_db().await?;
        self.store.shutdown().await?;
        Ok(())
    }
}

async fn verified(store: &Store, hash: Hash, size: u64) -> Result<Vec<u8>> {
    ensure!(size <= MAX_BLOB as u64, "storage blob too large");
    let bytes = store
        .export_bao(hash, ChunkRanges::all())
        .data_to_vec()
        .await?;
    ensure!(bytes.len() as u64 == size, "storage size mismatch");
    ensure!(Hash::new(&bytes) == hash, "storage digest mismatch");
    Ok(bytes)
}
