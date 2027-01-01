//! Only validated, committed submissions populate this controller-local cache.
//! Eviction or leader changes can force a retry, but never change task input.
use super::{
    enqueue,
    wakeup::{Wait, Wakeup},
    worker,
};
use crate::api::{Error, Result};
use crate::compute::Kv;
use axum::{
    Extension, Json,
    extract::{Query, State},
};
use moka::sync::Cache;
use orch_model::{DeltaPoll, Job, Lease, MAX_ADVERTISED_BLOBS, Submit};
use orch_workspace::{Transfer, TransferError, valid_blob_id};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc, time::Duration};

pub(super) type Blobs = Cache<String, Arc<str>>;

pub(super) fn cache() -> Blobs {
    Cache::builder()
        .max_capacity(128 * 1024 * 1024)
        .weigher(|_: &String, data: &Arc<str>| (data.len() + 256) as u32)
        .time_to_live(Duration::from_secs(15 * 60))
        .build()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct QueryBlobs {
    digests: Vec<String>,
}
#[derive(Serialize)]
pub(super) struct Missing {
    missing: Vec<String>,
}

fn check_ids(digests: &[String], limit: usize) -> Result<()> {
    if digests.len() > limit || !digests.iter().all(|s| valid_blob_id(s)) {
        return Err(Error::bad("invalid blob list"));
    }
    Ok(())
}

pub(super) async fn missing(
    Extension(cache): Extension<Blobs>,
    Json(req): Json<QueryBlobs>,
) -> Result<Json<Missing>> {
    check_ids(&req.digests, 16_384)?;
    let missing = req
        .digests
        .into_iter()
        .filter(|s| !cache.contains_key(s))
        .collect();
    Ok(Json(Missing { missing }))
}

pub(super) async fn submit(
    State(kv): State<Kv>,
    Extension(wake): Extension<Wakeup>,
    Extension(cache): Extension<Blobs>,
    Json(req): Json<Submit<Transfer>>,
) -> Result<Json<Job>> {
    let snapshot = resolve(&cache, &req.snapshot)?;
    let job = enqueue(&kv, &req.with_snapshot(snapshot)).await?;
    wake.notify();
    remember(&cache, req.snapshot);
    Ok(job)
}

pub(super) fn resolve(cache: &Blobs, transfer: &Transfer) -> Result<orch_model::Snapshot> {
    transfer.resolve(|id| cache.get(id)).map_err(|e| match e {
        TransferError::Missing => Error::cache_miss(),
        TransferError::Invalid(reason) => Error::bad(reason),
    })
}

pub(super) fn remember(cache: &Blobs, transfer: Transfer) {
    for (id, data) in transfer.blobs {
        cache.insert(id, data.into());
    }
}

pub(super) async fn poll(
    State(kv): State<Kv>,
    Extension(wake): Extension<Wakeup>,
    Query(wait): Query<Wait>,
    Json(req): Json<DeltaPoll>,
) -> Result<Json<Option<Lease<Transfer>>>> {
    check_ids(&req.cached, MAX_ADVERTISED_BLOBS)?;
    let cached: HashSet<_> = req.cached.into_iter().collect();
    let lease = super::pool::observe(req.load, worker::acquire(kv, wake, wait, req.poll)).await?;
    Ok(Json(lease.map(|lease| {
        let transfer = Transfer::select(&lease.submit.snapshot, |id| !cached.contains(id));
        Lease {
            id: lease.id,
            attempt: lease.attempt,
            submit: lease.submit.with_snapshot(transfer),
        }
    })))
}

#[cfg(test)]
mod tests;
