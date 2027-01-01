//! Compute jobs use the same durable CAS as service assignments. No command is
//! started until its lease is committed. Lost leases require explicit recovery.
use crate::api::{Error, Result};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use orch_consensus::Kv;
use orch_model::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const INDEX: &str = "compute/jobs/v1";
const LEASE_MS: u64 = 30_000;
const MAX_LOG: usize = 2 * 1024 * 1024;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn random_id() -> String {
    Uuid::new_v4().simple().to_string()
}

#[derive(Default, Serialize, Deserialize)]
struct Queue {
    jobs: Vec<Entry>,
    nodes: BTreeMap<String, Seen>,
}
#[derive(Serialize, Deserialize)]
struct Seen {
    node: Node,
    last: u64,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    job: Job,
    key: String,
    digest: String,
    os: Option<String>,
    arch: Option<String>,
    #[serde(default)]
    toolchains: Vec<String>,
    attempt: Option<String>,
    last: u64,
    artifact: Option<String>,
}
impl Entry {
    fn end(&mut self, status: Status, err: Option<String>) {
        self.job.error = err;
        self.job.status = status;
        self.job.finished_ms = Some(now());
    }
    fn verify(&self, attempt: &str) -> Result<()> {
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
    fn entry(&self, id: &str) -> Result<&Entry> {
        self.jobs
            .iter()
            .find(|e| e.job.id == id)
            .ok_or_else(Error::missing)
    }
    fn entry_mut(&mut self, id: &str) -> Result<&mut Entry> {
        self.jobs
            .iter_mut()
            .find(|e| e.job.id == id)
            .ok_or_else(Error::missing)
    }
    fn expire(&mut self) -> bool {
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
    fn claim(&mut self, node: &Node) -> Option<(String, String, String)> {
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
        let attempt = random_id();
        e.attempt = Some(attempt.clone());
        e.job.node = Some(node.id.clone());
        e.job.status = Status::Running;
        e.last = now();
        Some((e.job.id.clone(), attempt, e.digest.clone()))
    }
}

async fn read(kv: &Kv) -> Result<(Option<String>, Queue)> {
    let prev = kv.get(INDEX).await?;
    let q = prev
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    Ok((prev, q))
}
async fn update<T>(kv: &Kv, change: impl Fn(&mut Queue) -> Result<T>) -> Result<T> {
    for _ in 0..32 {
        let (prev, mut q) = read(kv).await?;
        q.expire();
        let result = change(&mut q)?;
        let next = serde_json::to_string(&q)?;
        if prev.as_ref() == Some(&next) || kv.replace(INDEX, prev, next).await? {
            return Ok(result);
        }
    }
    Err(Error::conflict("concurrent updates; retry"))
}
pub async fn reap(kv: Kv) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    loop {
        tick.tick().await;
        if kv.leader() == Some(kv.id())
            && let Err(e) = update(&kv, |_| Ok(())).await
        {
            tracing::warn!(?e, "job lease sweep");
        }
    }
}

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
    let id = random_id();
    let k = format!("compute/input/{digest}");
    if let Some(e) = read(&kv).await?.1.jobs.iter().find(|e| e.key == req.key) {
        return existing(e, &digest);
    }
    kv.replace(&k, None, body).await?;
    update(&kv, |q| {
        if let Some(e) = q.jobs.iter().find(|e| e.key == req.key) {
            return existing(e, &digest);
        }
        let job = Job {
            id: id.clone(),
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
        q.jobs.push(Entry {
            job: job.clone(),
            digest: digest.clone(),
            key: req.key.clone(),
            os: req.os.clone(),
            arch: req.arch.clone(),
            toolchains: req.toolchains.clone(),
            attempt: None,
            last: 0,
            artifact: None,
        });
        Ok(Json(job))
    })
    .await
}
fn existing(e: &Entry, digest: &str) -> Result<Json<Job>> {
    if e.digest != digest {
        return Err(Error::conflict(
            "idempotency key already used with different input",
        ));
    }
    Ok(Json(e.job.clone()))
}
async fn poll(State(kv): State<Kv>, Json(node): Json<Node>) -> Result<Json<Option<Lease>>> {
    if node.id.trim().is_empty()
        || node.id.len() > 128
        || node.cpu == 0
        || node.memory_mb == 0
        || serde_json::to_vec(&node)?.len() > 16384
    {
        return Err(Error::bad("invalid worker capacity"));
    }
    let choice = update(&kv, |q| {
        if q.nodes
            .get(&node.id)
            .is_none_or(|s| now().saturating_sub(s.last) > 5000)
        {
            q.nodes.insert(
                node.id.clone(),
                Seen {
                    node: node.clone(),
                    last: now(),
                },
            );
        }
        Ok(q.claim(&node))
    })
    .await?;
    let Some((id, attempt, digest)) = choice else {
        return Ok(Json(None));
    };
    let input = kv
        .get(&format!("compute/input/{digest}"))
        .await?
        .ok_or_else(Error::missing)?;
    Ok(Json(Some(Lease {
        id,
        attempt,
        submit: serde_json::from_str(&input)?,
    })))
}

#[derive(Default, Serialize, Deserialize)]
struct Output {
    offset: usize,
    lines: Vec<String>,
    bytes: usize,
}
async fn output(kv: &Kv, id: &str) -> Result<(Option<String>, Output)> {
    let prev = kv.get(&format!("compute/log/{id}")).await?;
    let log = prev
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    Ok((prev, log))
}
async fn heartbeat(State(kv): State<Kv>, Json(h): Json<Heartbeat>) -> Result<Json<Ack>> {
    if h.logs.len() > 65536 || h.logs.iter().map(String::len).sum::<usize>() > 256 * 1024 {
        return Err(Error::bad("log batch too large"));
    }
    let cancel = update(&kv, |q| {
        let e = q.entry_mut(&h.id)?;
        e.verify(&h.attempt)?;
        if e.job.status != Status::Running {
            return Ok(true);
        }
        e.last = now();
        let cancel = e.job.cancel_requested;
        let node = e.job.node.clone();
        if let Some(seen) = node.and_then(|id| q.nodes.get_mut(&id)) {
            seen.last = now();
        }
        Ok(cancel)
    })
    .await?;
    let (prev, mut out) = output(&kv, &h.id).await?;
    if h.offset <= out.offset && h.offset.saturating_add(h.logs.len()) > out.offset {
        for line in h.logs.into_iter().skip(out.offset - h.offset) {
            out.offset += 1;
            if out.bytes < MAX_LOG {
                out.bytes += line.len() + 1;
                if out.bytes >= MAX_LOG {
                    out.lines.push("[output truncated]".into())
                } else {
                    out.lines.push(line)
                }
            }
        }
        if !kv
            .replace(
                &format!("compute/log/{}", h.id),
                prev,
                serde_json::to_string(&out)?,
            )
            .await?
        {
            return Err(Error::conflict("log offset changed"));
        }
    }
    Ok(Json(Ack {
        offset: out.offset,
        cancel,
    }))
}
async fn finish(State(kv): State<Kv>, Json(f): Json<Finish>) -> Result<Json<Ack>> {
    if f.error.as_ref().is_some_and(|s| s.len() > 65536) {
        return Err(Error::bad("error message too long"));
    }
    read(&kv).await?.1.entry(&f.id)?.verify(&f.attempt)?;
    let output_id = if let Some(s) = f.artifacts {
        orch_workspace::validate(&s).map_err(Error::bad)?;
        kv.replace(
            &format!("compute/artifacts/{}", s.id),
            None,
            serde_json::to_string(&s)?,
        )
        .await?;
        Some(s.id)
    } else {
        None
    };
    update(&kv, |q| {
        let e = q.entry_mut(&f.id)?;
        e.verify(&f.attempt)?;
        if matches!(e.job.status, Status::Running | Status::Unknown) {
            e.job.exit_code = f.exit_code;
            e.artifact = output_id.clone();
            let status = if e.job.cancel_requested {
                Status::Cancelled
            } else if f.timed_out {
                Status::TimedOut
            } else if f.exit_code == Some(0) && f.error.is_none() {
                Status::Succeeded
            } else {
                Status::Failed
            };
            e.end(status, f.error.clone());
        }
        Ok(())
    })
    .await?;
    Ok(Json(Ack {
        offset: output(&kv, &f.id).await?.1.offset,
        cancel: false,
    }))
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
    Ok(Json(
        read(&kv)
            .await?
            .1
            .nodes
            .into_values()
            .filter(|s| now().saturating_sub(s.last) < LEASE_MS)
            .map(|s| s.node)
            .collect(),
    ))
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
        output(&kv, &id)
            .await?
            .1
            .lines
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
mod tests {
    use super::*;

    fn worker() -> Node {
        Node {
            id: "worker".into(),
            os: "linux".into(),
            arch: "amd64".into(),
            cpu: 2,
            memory_mb: 768,
            sandbox: true,
            reason: None,
            toolchains: vec![],
        }
    }

    #[tokio::test]
    async fn duplicate_submission_and_parallel_claims_commit_once() {
        let temp = tempfile::tempdir().unwrap();
        let kv = Kv::open(orch_consensus::Config::single(temp.path().join("raft")))
            .await
            .unwrap();
        let work = temp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join("main.rs"), "fn main() {}").unwrap();
        let mut req = Submit {
            key: "first".into(),
            snapshot: orch_workspace::capture(&work).unwrap(),
            argv: vec!["cargo".into(), "test".into()],
            os: Some("linux".into()),
            arch: None,
            cpu: 2,
            memory_mb: 512,
            timeout_secs: 30,
            artifacts: vec![],
            toolchains: vec![],
        };
        let (a, b) = tokio::join!(
            submit(State(kv.clone()), Json(req.clone())),
            submit(State(kv.clone()), Json(req.clone()))
        );
        let id = a.unwrap().0.id;
        assert_eq!(id, b.unwrap().0.id);
        req.argv.push("--offline".into());
        assert!(submit(State(kv.clone()), Json(req.clone())).await.is_err());
        let (a, b) = tokio::join!(
            poll(State(kv.clone()), Json(worker())),
            poll(State(kv.clone()), Json(worker()))
        );
        let claimed: Vec<_> = [a.unwrap().0, b.unwrap().0].into_iter().flatten().collect();
        assert_eq!(claimed.len(), 1);
        let lease = &claimed[0];
        assert_eq!(lease.id, id);
        let mut result = Finish {
            id: id.clone(),
            attempt: "wrong".into(),
            exit_code: Some(0),
            error: None,
            timed_out: false,
            artifacts: None,
        };
        assert!(
            finish(State(kv.clone()), Json(result.clone()))
                .await
                .is_err()
        );
        update(&kv, |q| {
            q.entry_mut(&id)?.last = 0;
            Ok(())
        })
        .await
        .unwrap();
        assert!(
            poll(State(kv.clone()), Json(worker()))
                .await
                .unwrap()
                .0
                .is_none()
        );
        assert_eq!(
            read(&kv).await.unwrap().1.entry(&id).unwrap().job.status,
            Status::Unknown
        );
        req.key = "second".into();
        req.toolchains.push("rust".into());
        let next = submit(State(kv.clone()), Json(req)).await.unwrap().0;
        assert!(
            poll(State(kv.clone()), Json(worker()))
                .await
                .unwrap()
                .0
                .is_none()
        );
        let mut matched = worker();
        matched.toolchains.push("rust".into());
        assert_eq!(
            poll(State(kv.clone()), Json(matched))
                .await
                .unwrap()
                .0
                .unwrap()
                .id,
            next.id
        );
        result.attempt = lease.attempt.clone();
        let _ = finish(State(kv.clone()), Json(result.clone()))
            .await
            .unwrap();
        result.exit_code = Some(99);
        let _ = finish(State(kv.clone()), Json(result)).await.unwrap();
        assert_eq!(
            job(State(kv.clone()), Path(id)).await.unwrap().0.exit_code,
            Some(0)
        );
        kv.shutdown().await.unwrap();
    }
}
