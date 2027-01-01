//! Compute jobs use the same durable CAS as service assignments. No command is
//! started until its lease is committed. Lost leases require explicit recovery.

mod delta;
mod groups;
mod inputs;
mod nodes;
mod pool;
mod queue;
mod retention;
mod store;
mod wakeup;
mod worker;
mod workspaces;

pub use retention::reap;
use store::{RECORDS, read, record, update};
use worker::heartbeat;
#[cfg(test)]
use worker::{finish, poll};

use crate::api::{Error, Result};
use crate::compute::Kv;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use orch_model::{Job, Node, Snapshot, Status, Submit};
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub fn router(kv: Kv) -> Router {
    Router::new()
        .route("/api/v1/pool", get(pool::get))
        .route("/api/v1/workspaces", get(workspaces::list))
        .route(
            "/api/v1/workspaces/{name}",
            get(workspaces::get)
                .put(workspaces::save)
                .delete(workspaces::delete),
        )
        .route(
            "/api/v1/workspaces/{name}/snapshot",
            get(workspaces::checkout),
        )
        .route("/api/v1/workspaces/{name}/run", post(workspaces::run))
        .route("/api/v1/groups", get(groups::list).post(groups::submit))
        .route("/api/v1/groups/{id}", get(groups::get))
        .route("/api/v1/groups/{id}/cancel", post(groups::cancel))
        .route("/api/v1/jobs", get(list).post(submit_http))
        .route("/api/v1/jobs/missing", post(delta::missing))
        .route("/api/v1/jobs/delta", post(delta::submit))
        .route("/api/v1/jobs/{id}", get(job))
        .route("/api/v1/jobs/{id}/logs", get(logs))
        .route("/api/v1/jobs/{id}/cancel", post(cancel))
        .route("/api/v1/jobs/{id}/artifacts", get(artifacts))
        .route(
            "/api/v1/maintenance/jobs/{id}/confirm-stopped",
            post(confirm_stopped),
        )
        .route("/api/v1/nodes", get(nodes))
        .route("/api/v1/worker/poll", post(worker::poll_http))
        .route("/api/v1/worker/poll-delta", post(delta::poll))
        .route("/api/v1/worker/heartbeat", post(heartbeat))
        .route("/api/v1/worker/finish", post(worker::finish_http))
        .layer(axum::Extension(wakeup::Wakeup::default()))
        .layer(axum::Extension(delta::cache()))
        .with_state(kv)
}

async fn submit_http(
    state: State<Kv>,
    axum::Extension(wake): axum::Extension<wakeup::Wakeup>,
    req: Json<Submit>,
) -> Result<Json<Job>> {
    let job = submit(state, req).await?;
    wake.notify();
    Ok(job)
}

async fn submit(State(kv): State<Kv>, Json(req): Json<Submit>) -> Result<Json<Job>> {
    orch_workspace::validate(&req.snapshot).map_err(Error::bad)?;
    enqueue(&kv, &req).await
}

fn validate_command<S>(req: &Submit<S>) -> Result<()> {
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
    Ok(())
}

async fn enqueue(kv: &Kv, req: &Submit) -> Result<Json<Job>> {
    validate_command(req)?;
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, req)?;
    let digest = format!("{:x}", hash.finalize());
    store::enqueue(kv, req, digest).await.map(Json)
}

#[derive(Deserialize, Default)]
struct Page {
    after: Option<String>,
    limit: Option<usize>,
}

async fn list(State(kv): State<Kv>, Query(page): Query<Page>) -> Result<Json<Vec<Job>>> {
    let limit = page.limit.unwrap_or(100);
    if !(1..=500).contains(&limit)
        || page
            .after
            .as_ref()
            .is_some_and(|id| id.len() != 48 || !id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(Error::bad("invalid job cursor or page size"));
    }
    let after = page.after.map(|id| record(&id.to_ascii_lowercase()));
    let entries = kv.scan_prefix(RECORDS, after.as_deref(), limit).await?;
    let mut jobs = Vec::with_capacity(entries.len());
    for (_, raw) in entries {
        jobs.push(serde_json::from_str::<queue::Entry>(&raw)?.job);
    }
    Ok(Json(jobs))
}
async fn job(State(kv): State<Kv>, Path(id): Path<String>) -> Result<Json<Job>> {
    Ok(Json(read(&kv, &id).await?.job))
}

async fn nodes(State(kv): State<Kv>) -> Result<Json<Vec<Node>>> {
    nodes::live(&kv).await.map(Json)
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
    read(&kv, &id).await?;
    Ok(Json(
        worker::log_lines(&kv, &id)
            .await?
            .into_iter()
            .skip(c.offset)
            .collect(),
    ))
}

async fn artifacts(State(kv): State<Kv>, Path(id): Path<String>) -> Result<Json<Snapshot>> {
    if !read(&kv, &id).await?.artifact {
        return Err(Error::missing());
    }
    let s = kv
        .get(&format!("compute/artifacts/{id}"))
        .await?
        .ok_or_else(Error::missing)?;
    Ok(Json(crate::content::decode(&kv, &s).await?))
}

async fn cancel(State(kv): State<Kv>, Path(id): Path<String>) -> Result<Json<Job>> {
    update(&kv, &id, |e, _| {
        if !e.job.status.terminal() {
            e.job.cancel_requested = true;
            if matches!(e.job.status, Status::Queued | Status::Reserved) {
                e.end(Status::Cancelled, None)
            }
        }
        Ok(Json(e.job.clone()))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    node: String,
    reason: String,
    confirmed: bool,
}

// This route deliberately lives outside the compute-token namespace. The
// operator attests that the process is gone, not that its command succeeded.
async fn confirm_stopped(
    State(kv): State<Kv>,
    Path(id): Path<String>,
    Json(body): Json<Confirmation>,
) -> Result<Json<Job>> {
    let reason = body.reason.trim();
    if !body.confirmed
        || reason.is_empty()
        || body.reason.len() > 1024
        || reason.chars().any(char::is_control)
    {
        return Err(Error::bad(
            "explicit termination confirmation and a one-line reason are required",
        ));
    }
    let message = format!("administrator confirmed termination; outcome unknown: {reason}");
    let job = update(&kv, &id, |e, _| {
        if e.job.status != Status::Unknown || e.job.node.as_ref() != Some(&body.node) {
            return Err(Error::conflict(
                "expected an unknown job on the specified node",
            ));
        }
        if e.job.finished_ms.is_none() {
            e.end(Status::Unknown, Some(message.clone()));
        } else if e.job.error.as_ref() != Some(&message) {
            return Err(Error::conflict("termination already confirmed"));
        }
        Ok(e.job.clone())
    })
    .await?;
    tracing::warn!(job = %id, node = %body.node, "administrator confirmed job termination");
    Ok(Json(job))
}

#[cfg(test)]
mod tests;
