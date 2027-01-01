//! All published roots share the same GC fence. Capture node generations
//! before advancing it. An older writer must retry publication, and any
//! newer write changes its target generation before that node can be swept.
use anyhow::{Result, ensure};
use orch_consensus::Kv;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const FENCE: &str = "storage/sweep";
const ROOTS: [&str; 3] = ["compute/snapshot/", "compute/artifacts/", "storage/volume/"];
type Change = (String, Option<String>);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    pub id: String,
    pub manifest: String,
    pub blobs: BTreeMap<String, u64>,
    pub fence: Option<String>,
}

pub(crate) fn check_hash(hash: &str) -> Result<()> {
    ensure!(
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid storage digest"
    );
    Ok(())
}

fn parse(raw: &str) -> Result<Option<Reference>> {
    let value: serde_json::Value = serde_json::from_str(raw)?;
    // Existing inline snapshots never refer to the storage pool.
    if value.get("files").is_some_and(serde_json::Value::is_array)
        && value.get("manifest").is_none()
        && value.get("blobs").is_none()
    {
        return Ok(None);
    }
    let reference: Reference = serde_json::from_value(value)?;
    check_hash(&reference.id)?;
    ensure!(
        reference.blobs.contains_key(&reference.manifest),
        "manifest missing from storage root"
    );
    for (hash, size) in &reference.blobs {
        check_hash(hash)?;
        ensure!(*size <= super::MAX_BLOB as u64, "invalid stored blob size");
    }
    Ok(Some(reference))
}

pub fn fence_publication(checks: &mut Vec<Change>, writes: &[Change]) -> Result<bool> {
    let mut fence = None;
    for (key, value) in writes {
        if ROOTS.iter().any(|prefix| key.starts_with(prefix))
            && let Some(raw) = value
            && let Some(reference) = parse(raw)?
        {
            if fence.as_ref().is_some_and(|f| f != &reference.fence) {
                return Ok(false);
            }
            fence = Some(reference.fence);
        }
    }
    if let Some(expected) = fence {
        checks.push((FENCE.into(), expected));
    }
    Ok(true)
}

pub(crate) async fn scan(kv: &Kv) -> Result<BTreeMap<String, u64>> {
    let mut live = BTreeMap::new();
    for prefix in ROOTS {
        let mut cursor = None;
        loop {
            let page = kv
                .scan_prefix(prefix, cursor.as_deref(), 16)
                .await
                .map_err(anyhow::Error::msg)?;
            if page.is_empty() {
                break;
            }
            for (key, raw) in page {
                cursor = Some(key);
                if let Some(reference) = parse(&raw)? {
                    for (hash, size) in reference.blobs {
                        if let Some(old) = live.insert(hash, size) {
                            ensure!(size == old, "inconsistent storage reference sizes");
                        }
                    }
                }
            }
        }
    }
    Ok(live)
}

pub(crate) async fn advance(kv: &Kv) -> Result<()> {
    let old = kv.get(FENCE).await.map_err(anyhow::Error::msg)?;
    let changed = kv
        .replace(FENCE, old, uuid::Uuid::new_v4().to_string())
        .await
        .map_err(anyhow::Error::msg)?;
    ensure!(changed, "storage sweep superseded");
    Ok(())
}
