//! Keep snapshot identity independent of the storage backend. In the persisted
//! Transfer, each SHA-256 wire blob ID maps to the BLAKE3 address of raw bytes.
//! Only the reference and its complete object inventory are committed to Raft.
use crate::{
    api::{Error, Result},
    compute::Kv,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, TryStreamExt, stream};
use orch_model::Snapshot;
use orch_storage::{Reference, Storage};
use orch_workspace::{MAX_BYTES, MAX_FILES, Transfer, valid_blob_id, validate};
use std::collections::{BTreeMap, BTreeSet};

const IN_FLIGHT: usize = 4;
// 2 MiB of paths, plus the file records and a pair of digests per unique file.
const MAX_MANIFEST: u64 = 7 * 1024 * 1024;

fn corrupt() -> Error {
    Error::conflict("stored snapshot content mismatch")
}

fn unavailable(error: anyhow::Error) -> Error {
    tracing::warn!(%error, "snapshot storage operation failed");
    Error::from("snapshot storage unavailable".to_owned())
}

pub(crate) async fn encode(kv: &Kv, snapshot: &Snapshot) -> Result<String> {
    validate(snapshot).map_err(Error::bad)?;
    let Some(storage) = kv.storage() else {
        return Ok(serde_json::to_string(snapshot)?);
    };
    // A collector racing any object write must invalidate the publishing CAS.
    let fence = kv.get(orch_storage::FENCE).await?;
    let mut manifest = Transfer::from(snapshot);
    let mut blobs = BTreeMap::new();
    let mut uploads = stream::iter(std::mem::take(&mut manifest.blobs))
        .map(|(id, encoded)| async move {
            let bytes = STANDARD.decode(encoded).map_err(Error::bad)?;
            let size = bytes.len() as u64;
            let hash = storage.put(bytes).await.map_err(unavailable)?;
            Ok::<_, Error>((id, hash, size))
        })
        .buffer_unordered(IN_FLIGHT);
    while let Some((id, hash, size)) = uploads.try_next().await? {
        blobs.insert(hash.clone(), size);
        manifest.blobs.insert(id, hash);
    }
    let bytes = serde_json::to_vec(&manifest)?;
    let size = bytes.len() as u64;
    let hash = storage.put(bytes).await.map_err(unavailable)?;
    blobs.insert(hash.clone(), size);
    Ok(serde_json::to_string(&Reference {
        id: snapshot.id.clone(),
        manifest: hash,
        blobs,
        fence,
    })?)
}

async fn read(storage: &Storage, hash: &str, size: u64) -> Result<Vec<u8>> {
    let bytes = storage.read(hash).await.map_err(unavailable)?;
    if bytes.len() as u64 != size {
        return Err(corrupt());
    }
    Ok(bytes)
}

// Check both directions of the inventory and bound the expanded bytes before
// reading any file. Repeated file references count toward the budget each time.
fn check_manifest(reference: &Reference, manifest: &Transfer) -> Result<()> {
    if reference.id != manifest.id || manifest.blobs.len() > MAX_FILES {
        return Err(corrupt());
    }
    let mut used = BTreeSet::new();
    let mut remaining = MAX_BYTES as u64;
    for (index, id) in manifest.references().enumerate() {
        if index >= MAX_FILES || !valid_blob_id(id) {
            return Err(corrupt());
        }
        let hash = manifest.blobs.get(id).ok_or_else(corrupt)?;
        if hash == &reference.manifest || !valid_blob_id(hash) {
            return Err(corrupt());
        }
        let size = reference.blobs.get(hash).ok_or_else(corrupt)?;
        remaining = remaining.checked_sub(*size).ok_or_else(corrupt)?;
        used.insert(hash);
    }
    if used.len() != manifest.blobs.len() || used.len() + 1 != reference.blobs.len() {
        return Err(corrupt());
    }
    Ok(())
}

pub(crate) async fn decode(kv: &Kv, raw: &str) -> Result<Snapshot> {
    // Existing inline values remain readable after enabling object storage.
    if raw.len() > 48 * 1024 * 1024 {
        return Err(corrupt());
    }
    if let Ok(snapshot) = serde_json::from_str::<Snapshot>(raw) {
        validate(&snapshot).map_err(|_| corrupt())?;
        return Ok(snapshot);
    }
    // A reference has at most MAX_FILES + 1 addresses with integer sizes.
    if raw.len() > 2 * 1024 * 1024 {
        return Err(corrupt());
    }
    let reference: Reference = serde_json::from_str(raw).map_err(|_| corrupt())?;
    let storage = kv
        .storage()
        .ok_or_else(|| Error::from("snapshot storage disabled".to_owned()))?;
    let size = *reference
        .blobs
        .get(&reference.manifest)
        .ok_or_else(corrupt)?;
    if !valid_blob_id(&reference.id)
        || !valid_blob_id(&reference.manifest)
        || reference.blobs.len() > MAX_FILES + 1
        || size > MAX_MANIFEST
    {
        return Err(corrupt());
    }
    let mut manifest: Transfer = {
        let bytes = read(storage, &reference.manifest, size).await?;
        serde_json::from_slice(&bytes).map_err(|_| corrupt())?
    };
    check_manifest(&reference, &manifest)?;
    manifest.blobs = stream::iter(std::mem::take(&mut manifest.blobs))
        .map(|(id, hash)| {
            let size = reference.blobs[&hash];
            async move {
                let bytes = read(storage, &hash, size).await?;
                Ok::<_, Error>((id, STANDARD.encode(bytes)))
            }
        })
        .buffer_unordered(IN_FLIGHT)
        .try_collect()
        .await?;
    // Resolve rechecks every wire digest, path, mode and the full snapshot ID.
    manifest.resolve(|_| None).map_err(|_| corrupt())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod failover;
