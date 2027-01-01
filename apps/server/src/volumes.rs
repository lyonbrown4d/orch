//! Administrator-managed immutable snapshots. These names have no effect on
//! service mounts or placement. Authorization is applied by the parent router.
use crate::{
    api::{Error, Result},
    compute::Kv,
    content,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
use orch_model::Snapshot;
use serde::{Deserialize, Serialize};

const HEADS: &str = "storage/head/";
const CHANGED: &str = "volume version changed";

pub(crate) fn routes() -> Router<Kv> {
    Router::new()
        .route("/api/v1/storage/volumes", get(list))
        .route(
            "/api/v1/storage/volumes/{name}",
            get(checkout).post(publish).delete(remove),
        )
}

#[derive(Deserialize, Serialize)]
struct Head {
    name: String,
    version: u64,
    // Empty only on deletion. Keep the high-water mark across recreation so
    // no old version can ever address a new snapshot under the same name.
    versions: Vec<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publish {
    expected_version: u64,
    snapshot: Snapshot,
    #[serde(default = "default_retain")]
    retain: usize,
}

fn default_retain() -> usize {
    5
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Select {
    version: Option<u64>,
}

#[derive(Serialize)]
struct Checkout {
    version: u64,
    snapshot: Snapshot,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    expected_version: u64,
}

fn enabled(kv: &Kv) -> Result<()> {
    if kv.storage().is_none() {
        return Err(Error::from("storage is disabled".to_owned()));
    }
    Ok(())
}

fn key(name: &str) -> Result<String> {
    if name.len() > 128
        || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(Error::bad("invalid volume name"));
    }
    Ok(format!("{HEADS}{name}"))
}

fn payload(name: &str, version: u64) -> String {
    format!("storage/volume/{name}/{version}")
}

async fn list(State(kv): State<Kv>) -> Result<Json<Vec<Head>>> {
    enabled(&kv)?;
    let mut heads = Vec::new();
    let mut after = None;
    loop {
        let rows = kv.scan_prefix(HEADS, after.as_deref(), 256).await?;
        let last_page = rows.len() < 256;
        for (key, raw) in rows {
            let head: Head = serde_json::from_str(&raw)?;
            if !head.versions.is_empty() {
                heads.push(head);
            }
            after = Some(key);
        }
        if last_page {
            return Ok(Json(heads));
        }
    }
}

async fn checkout(
    State(kv): State<Kv>,
    Path(name): Path<String>,
    Query(select): Query<Select>,
) -> Result<Json<Checkout>> {
    enabled(&kv)?;
    let raw = kv.get(&key(&name)?).await?.ok_or_else(Error::missing)?;
    let head: Head = serde_json::from_str(&raw)?;
    let version = select.version.unwrap_or(head.version);
    if !head.versions.contains(&version) {
        return Err(Error::missing());
    }
    let raw = kv.get(&payload(&name, version)).await?.ok_or_else(|| {
        if select.version.is_some() {
            Error::missing()
        } else {
            Error::conflict(CHANGED)
        }
    })?;
    let snapshot = content::decode(&kv, &raw).await?;
    Ok(Json(Checkout { version, snapshot }))
}

async fn publish(
    State(kv): State<Kv>,
    Path(name): Path<String>,
    Json(req): Json<Publish>,
) -> Result<Json<Head>> {
    enabled(&kv)?;
    let path = key(&name)?;
    if !(1..=64).contains(&req.retain) {
        return Err(Error::bad("retain must be between 1 and 64"));
    }
    let raw = kv.get(&path).await?;
    let mut head = match &raw {
        Some(value) => serde_json::from_str(value)?,
        None => Head {
            name: name.clone(),
            version: 0,
            versions: Vec::new(),
        },
    };
    if head.versions.last().copied().unwrap_or(0) != req.expected_version {
        return Err(Error::conflict(CHANGED));
    }
    head.version = head
        .version
        .checked_add(1)
        .ok_or_else(|| Error::conflict("volume version exhausted"))?;
    head.versions.push(head.version);
    let next = payload(&name, head.version);
    let encoded = content::encode(&kv, &req.snapshot).await?;
    // The current head guards the whole retained set. Never overwrite an
    // existing version, even if the head and version records disagree.
    let checks = vec![(path.clone(), raw), (next.clone(), None)];
    let mut writes = vec![(next, Some(encoded))];
    let excess = head.versions.len().saturating_sub(req.retain);
    for version in head.versions.drain(..excess) {
        writes.push((payload(&name, version), None));
    }
    writes.push((path, Some(serde_json::to_string(&head)?)));
    if !kv.compare_and_swap(checks, writes).await? {
        return Err(Error::conflict(CHANGED));
    }
    Ok(Json(head))
}

async fn remove(
    State(kv): State<Kv>,
    Path(name): Path<String>,
    Query(req): Query<Remove>,
) -> Result<Json<Head>> {
    enabled(&kv)?;
    let path = key(&name)?;
    let raw = kv.get(&path).await?.ok_or_else(Error::missing)?;
    let head: Head = serde_json::from_str(&raw)?;
    if head.versions.is_empty() {
        return Err(Error::missing());
    }
    if req.expected_version != head.version {
        return Err(Error::conflict(CHANGED));
    }
    let tombstone = Head {
        name: name.clone(),
        version: head.version,
        versions: Vec::new(),
    };
    let checks = vec![(path.clone(), Some(raw))];
    let mut writes = vec![(path, Some(serde_json::to_string(&tombstone)?))];
    for &version in &head.versions {
        writes.push((payload(&name, version), None));
    }
    if !kv.compare_and_swap(checks, writes).await? {
        return Err(Error::conflict(CHANGED));
    }
    Ok(Json(head))
}

#[cfg(test)]
mod tests;
