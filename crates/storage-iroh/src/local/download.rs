use super::{Local, MAX_BLOB, validate_hash, verified};
use anyhow::{Result, ensure};
use iroh::{Endpoint, EndpointAddr};
use iroh_blobs::{
    Hash,
    api::blobs::BlobStatus,
    protocol::{ChunkRanges, ChunkRangesExt, GetRequest},
    store::mem::MemStore,
};

// Keep at most one unfinished transfer. Retrying it lets the downloader reuse
// validated ranges without making partial data visible through the provider.
pub(super) struct Staging {
    hash: Hash,
    store: MemStore,
}

impl Local {
    /// The endpoint must already know the configured providers via MemoryLookup.
    pub(crate) async fn receive(
        &self,
        hash: &str,
        size: u64,
        endpoint: &Endpoint,
        sources: Vec<EndpointAddr>,
    ) -> Result<()> {
        let digest = Hash::from(validate_hash(hash)?);
        ensure!(size <= MAX_BLOB as u64, "storage blob too large");
        ensure!(
            (size == 0) == (digest == Hash::EMPTY),
            "storage size mismatch"
        );
        if size == 0 {
            return self.put(hash, Vec::new()).await;
        }
        let mut staging = self.staging.lock().await;
        {
            let mut index = self.index.write().await;
            if self
                .present_or_check_capacity(&mut index, digest, size)
                .await?
            {
                return Ok(());
            }
        }
        ensure!(!sources.is_empty(), "no storage providers");
        if staging.as_ref().is_some_and(|s| s.hash != digest) {
            *staging = None;
        }
        let stage = staging.get_or_insert_with(|| Staging {
            hash: digest,
            store: MemStore::new(),
        });
        let providers = sources.into_iter().map(|addr| addr.id).collect::<Vec<_>>();
        let request = GetRequest::blob_ranges(digest, ChunkRanges::bytes(0..size));
        stage
            .store
            .downloader(endpoint)
            .download(request, providers)
            .await?;
        ensure!(
            stage.store.status(digest).await? == BlobStatus::Complete { size },
            "downloaded storage size mismatch"
        );
        let bytes = verified(&stage.store, digest, size).await?;
        *staging = None;
        // Other local writes can run while downloading. Recheck the quota at commit.
        self.put(hash, bytes).await
    }
}
