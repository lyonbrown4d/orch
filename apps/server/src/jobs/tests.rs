use super::{finish, job, poll, read, submit, update};
use axum::{
    Json,
    extract::{Path, State},
};
use orch_consensus::Kv;
use orch_model::{Finish, Node, Status, Submit};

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
