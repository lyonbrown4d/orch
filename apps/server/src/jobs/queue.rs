//! The task record outlives its scheduling indexes. A reservation is safe to
//! requeue only until the worker's first heartbeat authorizes execution.
use crate::api::{Error, Result};
use orch_model::{Job, Node, Status, Submit};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub(super) const LEASE_MS: u64 = 30_000;
pub(super) const QUEUED: &str = "compute/queued/";
pub(super) const ACTIVE: &str = "compute/leases/";
pub(super) const HISTORY: &str = "compute/history/";

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Serialize, Deserialize)]
pub(super) struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub job: Job,
    pub key: String,
    pub digest: String,
    pub constraints: Constraints,
    pub attempt: Option<String>,
    pub generation: u64,
    pub last: u64,
    pub artifact: bool,
    pub log_offset: usize,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Constraints {
    pub id: String,
    cpu: u32,
    memory_mb: u64,
    os: Option<String>,
    arch: Option<String>,
    toolchains: Vec<String>,
}

impl Constraints {
    pub fn fits(&self, node: &Node, cpu: u32, mem: u64) -> bool {
        node.sandbox
            && self
                .toolchains
                .iter()
                .all(|label| node.toolchains.contains(label))
            && self.os.as_ref().is_none_or(|v| v == &node.os)
            && self.arch.as_ref().is_none_or(|v| v == &node.arch)
            && self.cpu <= cpu
            && self.memory_mb <= mem
    }
}

impl Entry {
    pub fn queued(req: &Submit, digest: String) -> Self {
        let created_ms = now();
        // Inverse milliseconds put the newest records first in a prefix scan.
        // The random suffix breaks ties and makes the last ID a stable cursor.
        let id = format!("{:016x}{}", !created_ms, Uuid::new_v4().simple());
        let job = Job {
            id: id.clone(),
            snapshot_id: req.snapshot.id.clone(),
            snapshot_bytes: req.snapshot.byte_count(),
            argv: req.argv.clone(),
            status: Status::Queued,
            node: None,
            exit_code: None,
            error: None,
            created_ms,
            started_ms: None,
            finished_ms: None,
            cancel_requested: false,
            cpu: req.cpu,
            memory_mb: req.memory_mb,
        };
        Self {
            job,
            group_id: None,
            digest,
            key: req.key.clone(),
            constraints: Constraints {
                id,
                cpu: req.cpu,
                memory_mb: req.memory_mb,
                os: req.os.clone(),
                arch: req.arch.clone(),
                toolchains: req.toolchains.clone(),
            },
            attempt: None,
            generation: 0,
            last: 0,
            artifact: false,
            log_offset: 0,
        }
    }

    pub fn pending_key(&self) -> String {
        format!("{QUEUED}{:016x}/{}", self.job.created_ms, self.job.id)
    }

    pub fn lease_key(&self) -> Option<String> {
        matches!(self.job.status, Status::Reserved | Status::Running)
            .then(|| format!("{ACTIVE}{:016x}/{}", self.last, self.job.id))
    }

    pub fn reserve(&mut self, node: &Node, generation: u64) -> String {
        let attempt = format!("{generation}-{}", Uuid::new_v4().simple());
        self.attempt = Some(attempt.clone());
        self.generation = generation;
        self.job.node = Some(node.id.clone());
        self.job.status = Status::Reserved;
        self.last = now();
        attempt
    }

    pub fn end(&mut self, status: Status, err: Option<String>) {
        self.job.error = err;
        self.job.status = status;
        self.job.finished_ms = Some(now());
    }

    pub fn verify(&self, attempt: &str) -> Result<()> {
        if self.attempt.as_deref() != Some(attempt) || attempt.is_empty() {
            return Err(Error::conflict("invalid attempt"));
        }
        Ok(())
    }

    pub fn expire(&mut self, time: u64) {
        if time.saturating_sub(self.last) <= LEASE_MS {
            return;
        }
        match self.job.status {
            Status::Reserved => {
                // No positive heartbeat response could have authorized execution.
                self.job.status = Status::Queued;
                self.job.node = None;
                self.attempt = None;
                self.generation = 0;
            }
            Status::Running => {
                self.job.status = Status::Unknown;
                self.job.error =
                    Some("lease expired; resources held until worker confirms termination".into());
            }
            _ => {}
        }
    }
}
