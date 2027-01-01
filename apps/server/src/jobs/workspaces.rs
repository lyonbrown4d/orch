//! A workspace is a durable name pointing to one immutable input. Changing
//! the name and transferring its reference must commit in the same Raft CAS.
use super::{
    Page,
    delta::{self, Blobs},
    enqueue, inputs,
    queue::now,
    store::{RETRIES, Transaction},
    wakeup::Wakeup,
};
use crate::api::{Error, Result};
use crate::compute::Kv;
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
};
use orch_model::{Job, Snapshot, Submit};
use orch_workspace::{Transfer, valid_blob_id};
use serde::{Deserialize, Serialize};

const PREFIX: &str = "compute/workspace/";

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Metadata {
    name: String,
    revision: String,
    files: usize,
    bytes: usize,
    updated_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Save {
    // Require the field even on create. Only an explicit null means absent.
    #[serde(deserialize_with = "Option::deserialize")]
    base: Option<String>,
    snapshot: Transfer,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Revision {
    revision: String,
}

fn key(name: &str) -> Result<String> {
    if name.len() > 128
        || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(Error::bad("invalid workspace name"));
    }
    Ok(format!("{PREFIX}{name}"))
}

fn check_revision(revision: &str) -> Result<()> {
    if !valid_blob_id(revision) {
        return Err(Error::bad("invalid workspace revision"));
    }
    Ok(())
}

pub(super) async fn list(
    State(kv): State<Kv>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Metadata>>> {
    let limit = page.limit.unwrap_or(100);
    if !(1..=500).contains(&limit) {
        return Err(Error::bad("invalid workspace page size"));
    }
    let after = page.after.as_deref().map(key).transpose()?;
    let rows = kv.scan_prefix(PREFIX, after.as_deref(), limit).await?;
    let mut entries = Vec::with_capacity(rows.len());
    for (_, raw) in rows {
        entries.push(serde_json::from_str(&raw)?);
    }
    Ok(Json(entries))
}

async fn read(kv: &Kv, name: &str) -> Result<Metadata> {
    let raw = kv.get(&key(name)?).await?.ok_or_else(Error::missing)?;
    Ok(serde_json::from_str(&raw)?)
}

pub(super) async fn get(State(kv): State<Kv>, Path(name): Path<String>) -> Result<Json<Metadata>> {
    read(&kv, &name).await.map(Json)
}

// A missing base is create-only. Resolve the expected revision again on each
// retry, including after contention on a shared input's reference counter.
async fn change(
    kv: &Kv,
    name: &str,
    base: Option<&str>,
    next: Option<&Snapshot>,
) -> Result<Metadata> {
    let path = key(name)?;
    for _ in 0..RETRIES {
        let mut tx = Transaction::default();
        let current: Option<Metadata> = tx.get(kv, path.clone()).await?;
        match (&current, base) {
            (None, Some(_)) => return Err(Error::missing()),
            (Some(old), expected) if Some(old.revision.as_str()) != expected => {
                return Err(Error::conflict(
                    "workspace already exists or revision changed",
                ));
            }
            _ => {}
        }
        if next.is_some_and(|snapshot| Some(snapshot.id.as_str()) == base) {
            // Same content is a no-op. Never stage a release and retain on
            // the same counter, even when this workspace is its only owner.
            return current.ok_or_else(Error::missing);
        }
        if let Some(old) = &current {
            inputs::release_snapshot(kv, &old.revision, &mut tx).await?;
        }
        let result = if let Some(snapshot) = next {
            inputs::retain_snapshot(kv, snapshot, &mut tx).await?;
            let meta = Metadata {
                name: name.to_owned(),
                revision: snapshot.id.clone(),
                files: snapshot.file_count(),
                bytes: snapshot.byte_count(),
                updated_ms: now(),
            };
            tx.put(path.clone(), &meta)?;
            meta
        } else {
            tx.delete(path.clone());
            current.ok_or_else(Error::missing)?
        };
        if tx.commit(kv).await? {
            return Ok(result);
        }
    }
    Err(Error::conflict("concurrent workspace updates; retry"))
}

pub(super) async fn save(
    State(kv): State<Kv>,
    Path(name): Path<String>,
    Extension(cache): Extension<Blobs>,
    Json(req): Json<Save>,
) -> Result<Json<Metadata>> {
    key(&name)?;
    if let Some(base) = &req.base {
        check_revision(base)?;
    }
    let snapshot = delta::resolve(&cache, &req.snapshot)?;
    let meta = change(&kv, &name, req.base.as_deref(), Some(&snapshot)).await?;
    delta::remember(&cache, req.snapshot);
    Ok(Json(meta))
}

pub(super) async fn delete(
    State(kv): State<Kv>,
    Path(name): Path<String>,
    Query(expected): Query<Revision>,
) -> Result<Json<Metadata>> {
    check_revision(&expected.revision)?;
    change(&kv, &name, Some(&expected.revision), None)
        .await
        .map(Json)
}

pub(super) async fn resolve(kv: &Kv, name: &str, revision: &str) -> Result<Snapshot> {
    check_revision(revision)?;
    let meta = read(kv, name).await?;
    if meta.revision != revision {
        return Err(Error::conflict("workspace revision changed"));
    }
    // The payload can be released during the read. Recheck the pin before
    // returning, and never substitute the new head for the requested input.
    let loaded = inputs::load_snapshot(kv, revision).await;
    if read(kv, name).await?.revision != revision {
        return Err(Error::conflict("workspace revision changed"));
    }
    let snapshot = loaded?;
    if meta.name != name
        || meta.files != snapshot.file_count()
        || meta.bytes != snapshot.byte_count()
    {
        return Err(Error::conflict("stored workspace metadata mismatch"));
    }
    Ok(snapshot)
}

pub(super) async fn checkout(
    State(kv): State<Kv>,
    Path(name): Path<String>,
    Query(expected): Query<Revision>,
) -> Result<Json<Snapshot>> {
    resolve(&kv, &name, &expected.revision).await.map(Json)
}

pub(super) async fn run(
    State(kv): State<Kv>,
    Path(name): Path<String>,
    Extension(wake): Extension<Wakeup>,
    Json(req): Json<Submit<String>>,
) -> Result<Json<Job>> {
    let pin = resolve(&kv, &name, &req.snapshot).await?;
    let job = enqueue(&kv, &req.with_snapshot(pin)).await?;
    wake.notify();
    Ok(job)
}

#[cfg(test)]
mod tests;
