//! Compute jobs use the same durable CAS as service assignments. No command is
//! started until its lease is committed. Lost leases require explicit recovery.

mod queue;
mod store;
mod worker;

pub use store::reap;
use store::{read, update};
use worker::{finish, heartbeat, poll};

use crate::api::{Error, Result};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use orch_consensus::Kv;
use orch_model::{Job, Node, Snapshot, Status, Submit};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub fn router(kv: Kv) -> Router {
    Router::new()
        .route("/api/v1/jobs", get(list).post(submit))
        .route("/api/v1/jobs/{id}", get(job))
        .route("/api/v1/jobs/{id}/logs", get(logs))
        .route("/api/v1/jobs/{id}/cancel", post(cancel))
        .route("/api/v1/jobs/{id}/artifacts", get(artifacts))
        .route("/api/v1/nodes", get(nodes))
        .route("/api/v1/worker/poll", post(poll))
        .route("/api/v1/worker/heartbeat", post(heartbeat))
        .route("/api/v1/worker/finish", post(finish))
        .with_state(kv)
}

async fn submit(State(kv): State<Kv>, Json(req): Json<Submit>) -> Result<Json<Job>> {
    if req.toolchains.len() > 64
        || req
            .toolchains
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > 128)
    {
        return Err(Error::bad("invalid toolchain constraints"));
    }
    if [req.os.as_deref(), req.arch.as_deref()]
        .into_iter()
        .flatten()
        .any(|v| {
            v.is_empty()
                || v.len() > 64
                || !v
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
    {
        return Err(Error::bad("invalid platform"));
    }
    if req.key.trim().is_empty()
        || req.key.len() > 160
        || req.cpu == 0
        || req.memory_mb == 0
        || !(1..=86400).contains(&req.timeout_secs)
        || req.argv.first().is_none_or(|v| v.trim().is_empty())
        || req.argv.len() > 1024
        || req.argv.iter().map(String::len).sum::<usize>() > 65536
        || req.argv.iter().any(|s| s.contains('\0'))
        || req.artifacts.len() > 64
        || req.artifacts.iter().any(|s| {
            s.len() > 1024
                || s.is_empty()
                || s.contains(['\\', ':'])
                || s.split('/').any(|p| matches!(p, "" | ".." | "."))
        })
    {
        return Err(Error::bad(
            "invalid command, key, limits or relative artifact paths",
        ));
    }
    orch_workspace::validate(&req.snapshot).map_err(Error::bad)?;
    let body = serde_json::to_string(&req)?;
    let digest = format!("{:x}", Sha256::digest(body.as_bytes()));
    let id = Uuid::new_v4().simple().to_string();
    let k = format!("compute/input/{digest}");
    if let Some(job) = read(&kv).await?.1.existing(&req.key, &digest)? {
        return Ok(Json(job));
    }
    kv.replace(&k, None, body).await?;
    update(&kv, |q| q.enqueue(&req, &id, &digest).map(Json)).await
}

async fn list(State(kv): State<Kv>) -> Result<Json<Vec<Job>>> {
    Ok(Json(
        read(&kv)
            .await?
            .1
            .jobs
            .into_iter()
            .rev()
            .map(|e| e.job)
            .collect(),
    ))
}
async fn job(State(kv): State<Kv>, Path(id): Path<String>) -> Result<Json<Job>> {
    Ok(Json(read(&kv).await?.1.entry(&id)?.job.clone()))
}

async fn nodes(State(kv): State<Kv>) -> Result<Json<Vec<Node>>> {
    Ok(Json(read(&kv).await?.1.live_nodes()))
}

#[derive(Deserialize)]
struct Cursor {
    #[serde(default)]
    offset: usize,
}
async fn logs(
    State(kv): State<Kv>,
    Path(id): Path<String>,
    Query(c): Query<Cursor>,
) -> Result<Json<Vec<String>>> {
    read(&kv).await?.1.entry(&id)?;
    Ok(Json(
        worker::log_lines(&kv, &id)
            .await?
            .into_iter()
            .skip(c.offset)
            .collect(),
    ))
}

async fn artifacts(State(kv): State<Kv>, Path(id): Path<String>) -> Result<Json<Snapshot>> {
    let k = read(&kv)
        .await?
        .1
        .entry(&id)?
        .artifact
        .clone()
        .ok_or_else(Error::missing)?;
    let s = kv
        .get(&format!("compute/artifacts/{k}"))
        .await?
        .ok_or_else(Error::missing)?;
    Ok(Json(serde_json::from_str(&s)?))
}

async fn cancel(State(kv): State<Kv>, Path(id): Path<String>) -> Result<Json<Job>> {
    update(&kv, |q| {
        let e = q.entry_mut(&id)?;
        if !e.job.status.terminal() {
            e.job.cancel_requested = true;
            if e.job.status == Status::Queued {
                e.end(Status::Cancelled, None)
            }
        }
        Ok(Json(e.job.clone()))
    })
    .await
}

#[cfg(test)]
mod tests;
