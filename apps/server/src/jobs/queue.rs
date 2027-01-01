//! Queue transitions run on a private copy and are committed by store::update.
use crate::api::{Error, Result};
use orch_model::{Job, Node, Status, Submit};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const LEASE_MS: u64 = 30_000;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Queue {
    pub(super) jobs: Vec<Entry>,
    nodes: BTreeMap<String, Seen>,
}
#[derive(Serialize, Deserialize)]
struct Seen {
    node: Node,
    last: u64,
}
#[derive(Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) job: Job,
    key: String,
    digest: String,
    os: Option<String>,
    arch: Option<String>,
    #[serde(default)]
    toolchains: Vec<String>,
    attempt: Option<String>,
    pub(super) last: u64,
    pub(super) artifact: Option<String>,
}
impl Entry {
    pub(super) fn end(&mut self, status: Status, err: Option<String>) {
        self.job.error = err;
        self.job.status = status;
        self.job.finished_ms = Some(now());
    }
    pub(super) fn verify(&self, attempt: &str) -> Result<()> {
        if self.attempt.as_deref() != Some(attempt) || attempt.is_empty() {
            return Err(Error::conflict("invalid attempt"));
        }
        Ok(())
    }
}
fn fits(e: &Entry, node: &Node, cpu: u32, mem: u64) -> bool {
    e.job.status == Status::Queued
        && node.sandbox
        && e.toolchains
            .iter()
            .all(|label| node.toolchains.contains(label))
        && e.os.as_ref().is_none_or(|v| v == &node.os)
        && e.arch.as_ref().is_none_or(|v| v == &node.arch)
        && e.job.cpu <= cpu
        && e.job.memory_mb <= mem
}
impl Queue {
    pub(super) fn entry(&self, id: &str) -> Result<&Entry> {
        self.jobs
            .iter()
            .find(|e| e.job.id == id)
            .ok_or_else(Error::missing)
    }
    pub(super) fn entry_mut(&mut self, id: &str) -> Result<&mut Entry> {
        self.jobs
            .iter_mut()
            .find(|e| e.job.id == id)
            .ok_or_else(Error::missing)
    }
    pub(super) fn expire(&mut self) -> bool {
        let mut change = false;
        let t = now();
        for e in &mut self.jobs {
            if e.job.status == Status::Running && t.saturating_sub(e.last) > LEASE_MS {
                e.end(
                    Status::Unknown,
                    Some("lease expired; waiting for worker confirmation, not retrying".into()),
                );
                change = true;
            }
        }
        change
    }

    pub(super) fn existing(&self, key: &str, digest: &str) -> Result<Option<Job>> {
        let Some(e) = self.jobs.iter().find(|e| e.key == key) else {
            return Ok(None);
        };
        if e.digest != digest {
            return Err(Error::conflict(
                "idempotency key already used with different input",
            ));
        }
        Ok(Some(e.job.clone()))
    }

    pub(super) fn enqueue(&mut self, req: &Submit, id: &str, digest: &str) -> Result<Job> {
        if let Some(job) = self.existing(&req.key, digest)? {
            return Ok(job);
        }
        let job = Job {
            id: id.to_owned(),
            snapshot_id: req.snapshot.id.clone(),
            argv: req.argv.clone(),
            status: Status::Queued,
            node: None,
            exit_code: None,
            error: None,
            created_ms: now(),
            finished_ms: None,
            cancel_requested: false,
            cpu: req.cpu,
            memory_mb: req.memory_mb,
        };
        self.jobs.push(Entry {
            job: job.clone(),
            digest: digest.to_owned(),
            key: req.key.clone(),
            os: req.os.clone(),
            arch: req.arch.clone(),
            toolchains: req.toolchains.clone(),
            attempt: None,
            last: 0,
            artifact: None,
        });
        Ok(job)
    }

    pub(super) fn live_nodes(self) -> Vec<Node> {
        self.nodes
            .into_values()
            .filter(|s| now().saturating_sub(s.last) < LEASE_MS)
            .map(|s| s.node)
            .collect()
    }

    pub(super) fn renew(&mut self, id: &str, attempt: &str) -> Result<bool> {
        let e = self.entry_mut(id)?;
        e.verify(attempt)?;
        if e.job.status != Status::Running {
            return Ok(true);
        }
        e.last = now();
        let cancel = e.job.cancel_requested;
        let node = e.job.node.clone();
        if let Some(seen) = node.and_then(|id| self.nodes.get_mut(&id)) {
            seen.last = now();
        }
        Ok(cancel)
    }

    pub(super) fn claim(&mut self, node: &Node) -> Option<(String, String, String)> {
        if self
            .nodes
            .get(&node.id)
            .is_none_or(|s| now().saturating_sub(s.last) > 5000)
        {
            self.nodes.insert(
                node.id.clone(),
                Seen {
                    node: node.clone(),
                    last: now(),
                },
            );
        }
        let mut cpu = node.cpu;
        let mut mem = node.memory_mb;
        for e in &self.jobs {
            // A disconnected worker cancels after 20s. Keep the reservation through
            // the 30s lease. Expiration never requeues a possibly executed command.
            if e.job.status == Status::Running && e.job.node.as_ref() == Some(&node.id) {
                cpu = cpu.saturating_sub(e.job.cpu);
                mem = mem.saturating_sub(e.job.memory_mb);
            }
        }
        let e = self.jobs.iter_mut().find(|e| fits(e, node, cpu, mem))?;
        let attempt = Uuid::new_v4().simple().to_string();
        e.attempt = Some(attempt.clone());
        e.job.node = Some(node.id.clone());
        e.job.status = Status::Running;
        e.last = now();
        Some((e.job.id.clone(), attempt, e.digest.clone()))
    }
}
