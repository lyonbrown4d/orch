use super::{
    Page, artifacts, cancel, finish, heartbeat, job, list, nodes::Ledger, poll, read, retention,
    store::Transaction, submit, update, worker::log_lines,
};
use crate::compute::Kv;
use axum::{
    Json,
    extract::{Path, Query, State},
};
use orch_model::{Finish, Heartbeat, Lease, Node, Poll, Status, Submit};
use tempfile::TempDir;
use uuid::Uuid;

pub(super) fn worker() -> Poll {
    Poll {
        session: Uuid::nil().to_string(),
        concurrency: Some(2),
        node: Node {
            id: "worker".into(),
            os: "linux".into(),
            arch: "amd64".into(),
            cpu: 2,
            memory_mb: 768,
            sandbox: true,
            reason: None,
            toolchains: vec![],
        },
    }
}

pub(super) async fn setup() -> (TempDir, Kv, Submit) {
    let temp = tempfile::tempdir().unwrap();
    let kv = Kv::open(orch_consensus::Config::single(temp.path().join("raft")))
        .await
        .unwrap();
    let work = temp.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("main.rs"), "fn main() {}").unwrap();
    let req = Submit {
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
    (temp, kv, req)
}

fn renewal(lease: &Lease) -> Heartbeat {
    Heartbeat {
        id: lease.id.clone(),
        attempt: lease.attempt.clone(),
        offset: 0,
        logs: vec!["line".into()],
    }
}

fn success(lease: &Lease) -> Finish {
    Finish {
        id: lease.id.clone(),
        attempt: lease.attempt.clone(),
        exit_code: Some(0),
        error: None,
        timed_out: false,
        artifacts: None,
    }
}

async fn lose_lease(kv: &Kv, id: &str) {
    update(kv, id, |e, _| {
        e.last = 0;
        Ok(())
    })
    .await
    .unwrap();
    retention::expire(kv, super::queue::now()).await.unwrap();
}

#[tokio::test]
async fn duplicate_submission_and_parallel_claims_commit_once() {
    let (_temp, kv, mut req) = setup().await;
    let state = State(kv.clone());
    let (a, b) = tokio::join!(
        submit(state.clone(), Json(req.clone())),
        submit(state.clone(), Json(req.clone()))
    );
    let id = a.unwrap().0.id;
    assert_eq!(id, b.unwrap().0.id);
    req.argv.push("--offline".into());
    assert!(submit(state.clone(), Json(req)).await.is_err());
    let (a, b) = tokio::join!(
        poll(state.clone(), Json(worker())),
        poll(state.clone(), Json(worker()))
    );
    let claimed: Vec<_> = [a.unwrap().0, b.unwrap().0].into_iter().flatten().collect();
    assert_eq!(claimed.len(), 1);
    let lease = &claimed[0];
    assert_eq!(lease.id, id);
    assert_eq!(read(&kv, &id).await.unwrap().job.status, Status::Reserved);
    assert!(finish(state.clone(), Json(success(lease))).await.is_err());
    lose_lease(&kv, &id).await;
    assert_eq!(read(&kv, &id).await.unwrap().job.status, Status::Queued);
    let retry = poll(state.clone(), Json(worker()))
        .await
        .unwrap()
        .0
        .unwrap();
    assert_ne!(retry.attempt, lease.attempt);
    assert!(
        heartbeat(state.clone(), Json(renewal(lease)))
            .await
            .is_err()
    );
    let cancelled = cancel(state.clone(), Path(id)).await.unwrap().0;
    assert_eq!(cancelled.status, Status::Cancelled);
    assert!(
        heartbeat(state, Json(renewal(&retry)))
            .await
            .unwrap()
            .0
            .cancel
    );
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn unknown_holds_budget_across_worker_replacement_until_late_finish() {
    let (_temp, kv, mut req) = setup().await;
    let s = State(kv.clone());
    let id = submit(s.clone(), Json(req.clone())).await.unwrap().0.id;
    let lease = poll(s.clone(), Json(worker())).await.unwrap().0.unwrap();
    for _ in 0..2 {
        let ack = heartbeat(s.clone(), Json(renewal(&lease))).await.unwrap().0;
        assert_eq!(ack.offset, 1);
        assert!(!ack.cancel);
    }
    assert_eq!(log_lines(&kv, &id).await.unwrap(), ["line"]);
    let mut replacement = worker();
    replacement.session = Uuid::new_v4().to_string();
    assert!(poll(s.clone(), Json(replacement.clone())).await.is_err());
    lose_lease(&kv, &id).await;
    let unknown = read(&kv, &id).await.unwrap().job;
    assert_eq!(unknown.status, Status::Unknown);
    assert!(unknown.started_ms.is_some() && unknown.finished_ms.is_none());
    let mut tx = Transaction::default();
    let mut ledger = Ledger::read(&kv, &mut tx, "worker").await.unwrap();
    ledger.last = 0;
    ledger.save(&mut tx).unwrap();
    assert!(tx.commit(&kv).await.unwrap());
    req.key = "second".into();
    req.toolchains.push("rust".into());
    let next = submit(s.clone(), Json(req)).await.unwrap().0;
    replacement.node.toolchains.push("rust".into());
    assert!(
        poll(s.clone(), Json(replacement.clone()))
            .await
            .unwrap()
            .0
            .is_none()
    );
    assert!(
        heartbeat(s.clone(), Json(renewal(&lease)))
            .await
            .unwrap()
            .0
            .cancel
    );
    let mut result = success(&lease);
    let _ = finish(s.clone(), Json(result.clone())).await.unwrap();
    result.exit_code = Some(99);
    let _ = finish(s.clone(), Json(result)).await.unwrap();
    assert_eq!(job(s.clone(), Path(id)).await.unwrap().0.exit_code, Some(0));
    let claim = poll(s, Json(replacement)).await.unwrap().0.unwrap();
    assert_eq!(claim.id, next.id);
    assert!(claim.attempt.starts_with("2-"));
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn retained_jobs_page_by_cursor_and_prune_only_finished_data() {
    let (_temp, kv, mut req) = setup().await;
    let s = State(kv.clone());
    let id = submit(s.clone(), Json(req.clone())).await.unwrap().0.id;
    let lease = poll(s.clone(), Json(worker())).await.unwrap().0.unwrap();
    let _ = heartbeat(s.clone(), Json(renewal(&lease))).await.unwrap();
    let mut result = success(&lease);
    result.artifacts = Some(req.snapshot.clone());
    let _ = finish(s.clone(), Json(result)).await.unwrap();
    assert_eq!(submit(s.clone(), Json(req.clone())).await.unwrap().0.id, id);
    assert!(artifacts(s.clone(), Path(id.clone())).await.is_ok());
    req.key = "second".into();
    let active = submit(s.clone(), Json(req.clone())).await.unwrap().0;
    let page = |after| {
        Query(Page {
            after,
            limit: Some(1),
        })
    };
    let first = list(s.clone(), page(None)).await.unwrap().0;
    let second = list(s.clone(), page(Some(first[0].id.clone())))
        .await
        .unwrap()
        .0;
    assert_ne!(first[0].id, second[0].id);
    assert!(
        list(s.clone(), page(Some(second[0].id.clone())))
            .await
            .unwrap()
            .0
            .is_empty()
    );
    retention::prune(&kv, u64::MAX).await.unwrap();
    assert!(read(&kv, &id).await.is_err());
    for prefix in ["artifacts", "log"] {
        assert!(
            kv.get(&format!("compute/{prefix}/{id}"))
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        submit(s.clone(), Json(req.clone())).await.unwrap().0.id,
        active.id
    );
    req.key = "first".into();
    assert_ne!(submit(s, Json(req)).await.unwrap().0.id, id);
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_confirmation_releases_slot_but_never_invents_a_result() {
    let (_temp, kv, mut req) = setup().await;
    req.cpu = 1;
    req.memory_mb = 128;
    let s = State(kv.clone());
    let mut one = worker();
    one.concurrency = Some(1);
    let id = submit(s.clone(), Json(req.clone())).await.unwrap().0.id;
    let lease = poll(s.clone(), Json(one.clone())).await.unwrap().0.unwrap();
    let _ = heartbeat(s.clone(), Json(renewal(&lease))).await.unwrap();
    let confirm = |node: &str, confirmed| {
        super::confirm_stopped(
            s.clone(),
            Path(id.clone()),
            Json(super::Confirmation {
                node: node.to_owned(),
                confirmed,
                reason: "isolated and powered off".into(),
            }),
        )
    };
    assert!(confirm("worker", true).await.is_err());
    lose_lease(&kv, &id).await;
    req.key = "other".into();
    let second = submit(s.clone(), Json(req)).await.unwrap().0;
    assert!(confirm("wrong node", true).await.is_err());
    assert!(confirm("worker", false).await.is_err());
    assert!(
        poll(s.clone(), Json(one.clone()))
            .await
            .unwrap()
            .0
            .is_none()
    );
    let closed = confirm("worker", true).await.unwrap().0;
    assert_eq!(closed.status, Status::Unknown);
    assert!(closed.finished_ms.is_some());
    assert!(closed.error.unwrap().contains("powered off"));
    let _ = confirm("worker", true).await.unwrap();
    let _ = finish(s.clone(), Json(success(&lease))).await.unwrap();
    assert!(read(&kv, &id).await.unwrap().job.exit_code.is_none());
    let claim = poll(s, Json(one)).await.unwrap().0.unwrap();
    assert_eq!(claim.id, second.id);
    kv.shutdown().await.unwrap();
}

mod storage;
