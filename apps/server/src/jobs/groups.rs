//! Immutable validation plans over ordinary jobs. The group owns the
//! idempotency key, while each independent member owns its reservation.
mod admission;
mod history;
mod summary;
#[cfg(test)]
mod tests;

use super::{
    delta::{self, Blobs},
    queue::Entry,
    store::record,
    wakeup::Wakeup,
    workspaces,
};
use crate::api::{Error, Result};
use crate::compute::Kv;
use admission::{Batch, Request};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
};
pub(super) use history::{archive, prune};
use orch_model::Job;
use serde::{Deserialize, Serialize};
use summary::Outcome;

const GROUPS: &str = "compute/group/";
const MAX_MEMBERS: usize = 64;

#[derive(Serialize, Deserialize)]
struct Plan {
    id: String,
    created_ms: u64,
    snapshot_id: String,
    identity: String,
    digest: String,
    names: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct Group {
    id: String,
    created_ms: u64,
    snapshot_id: String,
    status: Outcome,
    exit_code: Option<i32>,
    tasks: Vec<Member>,
}

#[derive(Serialize)]
struct Member {
    name: String,
    job: Job,
}

fn group_key(id: &str) -> String {
    format!("{GROUPS}{id}")
}

fn valid_id(id: &str) -> bool {
    id.len() == 48 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Plan {
    // A shared random prefix places all member records in declaration order.
    // One linearizable range read returns a consistent snapshot of their states.
    fn member_prefix(&self) -> &str {
        &self.id[..46]
    }

    fn member_id(&self, index: usize) -> String {
        format!("{}{:02x}", self.member_prefix(), index)
    }

    fn summarize(&self, jobs: Vec<Job>) -> Group {
        let (status, exit_code) = summary::outcome(&jobs);
        Group {
            id: self.id.clone(),
            created_ms: self.created_ms,
            snapshot_id: self.snapshot_id.clone(),
            status,
            exit_code,
            tasks: self
                .names
                .iter()
                .cloned()
                .zip(jobs)
                .map(|(name, job)| Member { name, job })
                .collect(),
        }
    }

    async fn view(&self, kv: &Kv) -> Result<Group> {
        let records = kv
            .scan_prefix(&record(self.member_prefix()), None, MAX_MEMBERS)
            .await?;
        let mut jobs = Vec::with_capacity(self.names.len());
        for (index, (_, raw)) in records.into_iter().enumerate() {
            let e: Entry = serde_json::from_str(&raw)?;
            if e.group_id.as_ref() != Some(&self.id) || e.job.id != self.member_id(index) {
                return Err(Error::conflict("inconsistent group membership"));
            }
            jobs.push(e.job);
        }
        if jobs.len() != self.names.len() {
            return Err(Error::missing());
        }
        Ok(self.summarize(jobs))
    }
}

async fn find(kv: &Kv, id: &str) -> Result<Plan> {
    if !valid_id(id) {
        return Err(Error::bad("invalid group ID"));
    }
    let raw = kv
        .get(&group_key(&id.to_ascii_lowercase()))
        .await?
        .ok_or_else(Error::missing)?;
    Ok(serde_json::from_str(&raw)?)
}

pub(super) async fn submit(
    State(kv): State<Kv>,
    Extension(wake): Extension<Wakeup>,
    Extension(cache): Extension<Blobs>,
    Json(req): Json<Request>,
) -> Result<Json<Group>> {
    let plan = req.validate()?;
    let snapshot = match (&req.workspace, &req.snapshot) {
        (Some(w), None) => {
            // A previous submission pins the exact revision even if the
            // workspace head was subsequently moved or removed.
            if let Some(previous) = plan.existing(&kv).await? {
                return previous.view(&kv).await.map(Json);
            }
            workspaces::resolve(&kv, &w.name, &w.revision).await?
        }
        (None, Some(transfer)) => delta::resolve(&cache, transfer)?,
        _ => return Err(Error::bad("choose one workspace revision or snapshot")),
    };
    let batch = Batch::new(plan, req.tasks, snapshot)?;
    let group = batch.commit(&kv).await?;
    wake.notify();
    if let Some(transfer) = req.snapshot {
        delta::remember(&cache, transfer);
    }
    Ok(Json(group))
}

pub(super) async fn get(State(kv): State<Kv>, Path(id): Path<String>) -> Result<Json<Group>> {
    find(&kv, &id).await?.view(&kv).await.map(Json)
}

pub(super) async fn list(
    State(kv): State<Kv>,
    Query(page): Query<super::Page>,
) -> Result<Json<Vec<Group>>> {
    let limit = page.limit.unwrap_or(10);
    if !(1..=20).contains(&limit) || page.after.as_deref().is_some_and(|s| !valid_id(s)) {
        return Err(Error::bad("invalid group cursor or page size"));
    }
    let cursor = page.after.map(|s| group_key(&s.to_ascii_lowercase()));
    let mut result = Vec::new();
    for (_, raw) in kv.scan_prefix(GROUPS, cursor.as_deref(), limit).await? {
        let plan: Plan = serde_json::from_str(&raw)?;
        result.push(plan.view(&kv).await?);
    }
    Ok(Json(result))
}

pub(super) async fn cancel(
    State(kv): State<Kv>,
    Extension(wake): Extension<Wakeup>,
    Path(id): Path<String>,
) -> Result<Json<Group>> {
    let plan = find(&kv, &id).await?;
    let current = plan.view(&kv).await?;
    let mut changed = false;
    for member in current.tasks {
        if !member.job.status.terminal() && !member.job.cancel_requested {
            let _ = super::cancel(State(kv.clone()), Path(member.job.id)).await?;
            changed = true;
        }
    }
    // Broadcast once, after all queued members have been cancelled.
    if changed {
        wake.notify();
    }
    plan.view(&kv).await.map(Json)
}
