//! A task, its indexes, input reference and node budget change in one Raft CAS.
//! Only live jobs participate in scheduling. A finished job stays queryable by
//! the same ID until its retention deadline.
use super::{
    inputs,
    nodes::Ledger,
    queue::{Entry, HISTORY, now},
};
use crate::api::{Error, Result};
use crate::compute::Kv;
use orch_model::{Job, Snapshot, Status, Submit};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

pub(super) const RECORDS: &str = "compute/job/";
pub(super) const RETRIES: usize = 32;

pub(super) fn record(id: &str) -> String {
    format!("{RECORDS}{id}")
}

pub(super) fn identity(key: &str) -> String {
    format!("compute/key/{:x}", Sha256::digest(key.as_bytes()))
}

#[derive(Default)]
pub(super) struct Transaction {
    pub(super) checks: Vec<(String, Option<String>)>,
    pub(super) writes: Vec<(String, Option<String>)>,
    pub(super) logs: Vec<String>,
}

impl Transaction {
    pub async fn get<T: DeserializeOwned>(&mut self, kv: &Kv, key: String) -> Result<Option<T>> {
        let raw = kv.get(&key).await?;
        let value = raw.as_deref().map(serde_json::from_str).transpose()?;
        self.checks.push((key, raw));
        Ok(value)
    }

    pub fn put(&mut self, key: String, value: &impl Serialize) -> Result<()> {
        self.writes.push((key, Some(serde_json::to_string(value)?)));
        Ok(())
    }

    pub fn delete(&mut self, key: String) {
        self.writes.push((key, None));
    }

    pub async fn commit(self, kv: &Kv) -> Result<bool> {
        Ok(kv.compare_and_swap(self.checks, self.writes).await?)
    }
}

pub(super) async fn read(kv: &Kv, id: &str) -> Result<Entry> {
    let raw = kv.get(&record(id)).await?.ok_or_else(Error::missing)?;
    Ok(serde_json::from_str(&raw)?)
}

pub(super) async fn enqueue(kv: &Kv, req: &Submit, digest: String) -> Result<Job> {
    let entry = Entry::queued(req, digest);
    for _ in 0..RETRIES {
        let mut tx = Transaction::default();
        let key = identity(&entry.key);
        if let Some(id) = tx.get::<String>(kv, key.clone()).await? {
            let Some(existing) = kv.get(&record(&id)).await? else {
                // The retention sweep deleted the mapping between these reads.
                continue;
            };
            let existing: Entry = serde_json::from_str(&existing)?;
            if existing.digest != entry.digest {
                return Err(Error::conflict(
                    "idempotency key already used with different input",
                ));
            }
            return Ok(existing.job);
        }
        tx.checks.push((record(&entry.job.id), None));
        tx.put(key, &entry.job.id)?;
        tx.put(record(&entry.job.id), &entry)?;
        tx.put(entry.pending_key(), &entry.constraints)?;
        inputs::prepare(kv, req, &entry.digest, &mut tx).await?;
        if tx.commit(kv).await? {
            return Ok(entry.job);
        }
    }
    Err(Error::conflict("concurrent submissions; retry"))
}

// The closure may run again. It can only stage writes to this transaction.
pub(super) async fn update<T>(
    kv: &Kv,
    id: &str,
    change: impl Fn(&mut Entry, &mut Transaction) -> Result<T>,
) -> Result<T> {
    update_with_artifacts(kv, id, None, change).await
}

pub(super) async fn update_with_artifacts<T>(
    kv: &Kv,
    id: &str,
    artifacts: Option<&Snapshot>,
    change: impl Fn(&mut Entry, &mut Transaction) -> Result<T>,
) -> Result<T> {
    for _ in 0..RETRIES {
        let mut tx = Transaction::default();
        let mut e: Entry = tx.get(kv, record(id)).await?.ok_or_else(Error::missing)?;
        if e.job.finished_ms.is_some() {
            // Duplicate finish and heartbeat acknowledgements are read-only.
            return change(&mut e, &mut tx);
        }
        let old_lease = e.lease_key();
        let previous_status = e.job.status;
        let queued = previous_status == Status::Queued;
        let node = e.job.node.clone();
        let generation = e.generation;
        let ledger = if let Some(name) = &node {
            Some(Ledger::read(kv, &mut tx, name).await?)
        } else {
            None
        };
        let time = now();
        e.expire(time);
        if let Some(l) = &ledger
            && generation != l.generation
        {
            // A replacement session must never revive the previous attempt.
            e.expire(u64::MAX);
        }
        let outcome = change(&mut e, &mut tx)?;
        if !tx.logs.is_empty() {
            super::worker::append_logs(kv, id, &mut tx).await?;
        }
        if let Some(mut l) = ledger {
            l.transition(previous_status, e.job.status);
            if e.job.finished_ms.is_some() || e.job.node.is_none() {
                if !l.release(&e.job) {
                    // Another transaction may already have returned the budget.
                    continue;
                }
                l.save(&mut tx)?;
            } else if previous_status != e.job.status
                || (e.job.status == Status::Running && e.last > l.last + 5000)
            {
                if e.job.status == Status::Running {
                    l.last = l.last.max(e.last);
                }
                l.save(&mut tx)?;
            }
        }
        if queued && e.job.status != Status::Queued {
            tx.delete(e.pending_key());
        } else if !queued && e.job.status == Status::Queued {
            tx.put(e.pending_key(), &e.constraints)?;
        }
        let lease = e.lease_key();
        if lease != old_lease {
            if let Some(previous) = old_lease {
                tx.delete(previous);
            }
            if let Some(next) = lease {
                tx.put(next, &e.job.id)?;
            }
        }
        if let Some(finished) = e.job.finished_ms {
            if let Some(group) = &e.group_id {
                super::groups::archive(&mut tx, group, id, finished)?;
            } else {
                tx.put(format!("{HISTORY}{finished:016x}/{id}"), &e.job.id)?;
            }
            inputs::release(kv, &e.digest, &mut tx).await?;
            // Publish only after verifying the attempt and ledger. A GC fence
            // change invalidates the prepared reference, so retry the upload.
            if let Some(snapshot) = artifacts {
                let raw = crate::content::encode(kv, snapshot).await?;
                tx.writes
                    .push((format!("compute/artifacts/{id}"), Some(raw)));
                e.artifact = true;
            }
        }
        tx.put(record(id), &e)?;
        if tx.commit(kv).await? {
            return Ok(outcome);
        }
    }
    Err(Error::conflict("concurrent job updates; retry"))
}
