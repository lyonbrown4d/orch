//! Stage every command and exactly one snapshot reference-count increment.
//! No member is visible until all the records and indexes have committed.
use super::{Group, MAX_MEMBERS, Plan, find, group_key};
use crate::compute::Kv;
use crate::{
    api::{Error, Result},
    jobs::{
        inputs,
        queue::{Entry, now},
        store::{RETRIES, Transaction, record},
        validate_command,
    },
};
use orch_model::{Snapshot, Submit};
use orch_workspace::Transfer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::jobs) struct Request {
    key: String,
    pub(super) workspace: Option<Workspace>,
    pub(super) snapshot: Option<Transfer>,
    pub(super) tasks: Vec<Task>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Workspace {
    pub name: String,
    pub revision: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Task {
    name: String,
    argv: Vec<String>,
    os: Option<String>,
    arch: Option<String>,
    #[serde(default)]
    toolchains: Vec<String>,
    #[serde(default = "cpu")]
    cpu: u32,
    #[serde(default = "memory")]
    memory_mb: u64,
    #[serde(default = "timeout")]
    timeout_secs: u64,
    #[serde(default)]
    artifacts: Vec<String>,
}

fn cpu() -> u32 {
    1
}
fn memory() -> u64 {
    512
}
fn timeout() -> u64 {
    600
}

fn valid_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

impl Request {
    pub(super) fn validate(&self) -> Result<Plan> {
        let snapshot_id = match (&self.workspace, &self.snapshot) {
            (Some(w), None) => &w.revision,
            (None, Some(t)) => &t.id,
            _ => return Err(Error::bad("choose one workspace revision or snapshot")),
        };
        if self.key.trim().is_empty() || self.key.len() > 160 {
            return Err(Error::bad("invalid group idempotency key"));
        }
        if !(1..=MAX_MEMBERS).contains(&self.tasks.len()) {
            return Err(Error::bad("a group requires 1 to 64 tasks"));
        }
        let mut names = HashSet::new();
        if self
            .tasks
            .iter()
            .any(|t| !valid_name(&t.name) || !names.insert(&t.name))
        {
            return Err(Error::bad(
                "expected unique task names matching [A-Za-z0-9][A-Za-z0-9_.-]{0,127}",
            ));
        }
        // Bound repeated command data independently of the shared snapshot.
        let commands = serde_json::to_vec(&self.tasks)?;
        if commands.len() > 1024 * 1024 {
            return Err(Error::bad("group task definitions exceed 1 MiB"));
        }
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &(&self.workspace, snapshot_id))?;
        hash.update(commands);
        let created_ms = now();
        let uuid = Uuid::new_v4().simple().to_string();
        Ok(Plan {
            id: format!("{:016x}{}ff", !created_ms, &uuid[..30]),
            created_ms,
            snapshot_id: snapshot_id.clone(),
            names: self.tasks.iter().map(|t| t.name.clone()).collect(),
            identity: format!(
                "compute/group-key/{:x}",
                Sha256::digest(self.key.as_bytes())
            ),
            digest: format!("{:x}", hash.finalize()),
        })
    }
}

impl Plan {
    pub(super) async fn existing(&self, kv: &Kv) -> Result<Option<Self>> {
        let Some(raw) = kv.get(&self.identity).await? else {
            return Ok(None);
        };
        let id: String = serde_json::from_str(&raw)?;
        let plan = find(kv, &id).await?;
        if self.digest != plan.digest {
            return Err(Error::conflict(
                "group key already used with different input",
            ));
        }
        Ok(Some(plan))
    }
}

pub(super) struct Batch {
    plan: Plan,
    snapshot: Snapshot,
    entries: Vec<(Entry, String)>,
}

impl Batch {
    pub(super) fn new(plan: Plan, tasks: Vec<Task>, mut snapshot: Snapshot) -> Result<Self> {
        if plan.snapshot_id != snapshot.id {
            return Err(Error::conflict(
                "resolved group snapshot differs from requested revision",
            ));
        }
        let mut entries = Vec::with_capacity(tasks.len());
        for (index, task) in tasks.into_iter().enumerate() {
            let id = plan.member_id(index);
            let command = Submit {
                snapshot,
                key: format!("group:{id}"),
                argv: task.argv,
                os: task.os,
                arch: task.arch,
                toolchains: task.toolchains,
                cpu: task.cpu,
                memory_mb: task.memory_mb,
                timeout_secs: task.timeout_secs,
                artifacts: task.artifacts,
            };
            validate_command(&command)?;
            let raw = serde_json::to_string(&command.with_snapshot(&command.snapshot.id))?;
            let digest = format!("group-{:x}", Sha256::digest(raw.as_bytes()));
            let mut entry = Entry::queued(&command, digest);
            entry.group_id = Some(plan.id.clone());
            entry.job.id = id.clone();
            entry.constraints.id = id;
            entry.job.created_ms = plan.created_ms;
            entries.push((entry, raw));
            snapshot = command.snapshot;
        }
        Ok(Self {
            plan,
            snapshot,
            entries,
        })
    }

    fn stage(&self) -> Result<Transaction> {
        let mut tx = Transaction::default();
        let key = group_key(&self.plan.id);
        tx.checks.push((self.plan.identity.clone(), None));
        tx.checks.push((key.clone(), None));
        tx.put(self.plan.identity.clone(), &self.plan.id)?;
        tx.put(key, &self.plan)?;
        for (entry, raw) in &self.entries {
            let key = record(&entry.job.id);
            tx.checks.push((key.clone(), None));
            tx.put(key, entry)?;
            tx.put(entry.pending_key(), &entry.constraints)?;
            tx.writes
                .push((inputs::metadata(&entry.digest), Some(raw.clone())));
        }
        Ok(tx)
    }

    pub(super) async fn commit(self, kv: &Kv) -> Result<Group> {
        for _ in 0..RETRIES {
            if let Some(previous) = self.plan.existing(kv).await? {
                return previous.view(kv).await;
            }
            let mut tx = self.stage()?;
            inputs::retain_snapshots(kv, &self.snapshot, self.entries.len() as u64, &mut tx)
                .await?;
            let bytes: usize = tx
                .writes
                .iter()
                .filter_map(|(_, v)| v.as_ref())
                .map(String::len)
                .sum();
            if bytes > 48 * 1024 * 1024 {
                return Err(Error::bad("group exceeds 48 MiB Raft transaction limit"));
            }
            if tx.commit(kv).await? {
                let jobs = self.entries.into_iter().map(|(e, _)| e.job).collect();
                return Ok(self.plan.summarize(jobs));
            }
        }
        Err(Error::conflict("concurrent group submissions; retry"))
    }
}
