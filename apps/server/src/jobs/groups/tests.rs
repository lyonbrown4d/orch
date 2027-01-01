use super::*;
use crate::jobs::{
    Page, inputs,
    queue::QUEUED,
    retention, store,
    tests::{setup, worker},
    worker::poll,
};
use orch_model::{Snapshot, Status};
use orch_workspace::Transfer;
use serde_json::{Value, json};

fn body(snapshot: &Snapshot) -> Value {
    json!({
        "key":"check-1",
        "snapshot":Transfer::from(snapshot),
        "tasks":[
            {"name":"build","argv":["cargo","build"]},
            {"name":"unit","argv":["cargo","test"],"cpu":2,"artifacts":["report.xml"]}
        ]
    })
}

async fn post(kv: &Kv, req: Value) -> Result<Group> {
    submit(
        State(kv.clone()),
        Extension(Wakeup::default()),
        Extension(delta::cache()),
        Json(serde_json::from_value(req).unwrap()),
    )
    .await
    .map(|r| r.0)
}

async fn stop(kv: &Kv, id: &str) -> Group {
    cancel(
        State(kv.clone()),
        Extension(Wakeup::default()),
        Path(id.to_string()),
    )
    .await
    .unwrap()
    .0
}

#[tokio::test]
async fn bad_member_rejects_the_whole_submission() {
    let (_dir, kv, req) = setup().await;
    for (field, value) in [
        ("cpu", json!(0)),
        ("argv", json!([])),
        ("artifacts", json!(["../report"])),
        ("name", json!("build")),
        ("name", json!("test/foo")),
        ("timeout_secs", json!(86401)),
    ] {
        let mut request = body(&req.snapshot);
        request["tasks"][1][field] = value;
        assert!(post(&kv, request).await.is_err());
    }
    let mut request = body(&req.snapshot);
    request["workspace"] = json!({"name":"project","revision":req.snapshot.id});
    assert!(post(&kv, request).await.is_err());
    let mut request = body(&req.snapshot);
    request["tasks"] = json!([]);
    assert!(post(&kv, request).await.is_err());
    assert!(
        kv.scan_prefix("compute/", None, 1)
            .await
            .unwrap()
            .is_empty()
    );
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_admission_is_atomic_and_pins_one_shared_input() {
    let (_dir, kv, req) = setup().await;
    let mut request = body(&req.snapshot);
    let (a, b) = tokio::join!(post(&kv, request.clone()), post(&kv, request.clone()));
    let group = a.unwrap();
    assert_eq!(group.id, b.unwrap().id);
    assert_eq!(group.status, Outcome::Pending);
    assert_eq!(group.exit_code, None);
    assert_eq!(group.tasks[0].name, "build");
    assert_eq!(group.tasks[1].name, "unit");
    assert_eq!(kv.scan_prefix(QUEUED, None, 10).await.unwrap().len(), 2);
    assert_eq!(
        kv.scan_prefix("compute/snapshot/", None, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        kv.get(&format!("compute/refs/{}", req.snapshot.id))
            .await
            .unwrap()
            .as_deref(),
        Some("2")
    );
    request["tasks"][0]["cpu"] = json!(1);
    assert_eq!(post(&kv, request.clone()).await.unwrap().id, group.id);
    request["tasks"][0]["cpu"] = json!(3);
    assert!(post(&kv, request).await.is_err());

    let lease = poll(State(kv.clone()), Json(worker()))
        .await
        .unwrap()
        .0
        .unwrap();
    assert_eq!(lease.id, group.tasks[0].job.id);
    assert_eq!(lease.submit.snapshot.id, req.snapshot.id);
    assert_eq!(lease.submit.timeout_secs, 600);
    assert_eq!(lease.submit.memory_mb, 512);
    let current = get(State(kv.clone()), Path(group.id.clone()))
        .await
        .unwrap()
        .0;
    assert_eq!(current.status, Outcome::Running);
    let id = &group.id;
    for _ in 0..2 {
        let stopped = stop(&kv, id).await;
        assert_eq!(stopped.status, Outcome::Cancelled);
        assert_eq!(stopped.exit_code, Some(130));
    }
    assert!(inputs::load_snapshot(&kv, &req.snapshot.id).await.is_err());
    assert_eq!(post(&kv, body(&req.snapshot)).await.unwrap().id, *id);
    prune(&kv, u64::MAX).await.unwrap();
    assert!(get(State(kv.clone()), Path(id.clone())).await.is_err());
    assert_ne!(post(&kv, body(&req.snapshot)).await.unwrap().id, *id);
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_deletion_does_not_change_a_plan_or_its_replay() {
    let (_dir, kv, req) = setup().await;
    let s = State(kv.clone());
    let name = Path("checks".to_owned());
    let pin = json!({"name":name.0,"revision":req.snapshot.id});
    let save = json!({"base":null,"snapshot":Transfer::from(&req.snapshot)});
    let _ = workspaces::save(
        s.clone(),
        Path(name.0.clone()),
        Extension(delta::cache()),
        Json(serde_json::from_value(save).unwrap()),
    )
    .await
    .unwrap();
    let request = json!({"key":"w","workspace":pin,"tasks":[{"name":"test","argv":["check"]}]});
    let plan = post(&kv, request.clone()).await.unwrap();
    let _ = workspaces::delete(
        s.clone(),
        name,
        Query(serde_json::from_value(json!({"revision":req.snapshot.id})).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(post(&kv, request).await.unwrap().id, plan.id);
    let lease = poll(s, Json(worker())).await.unwrap().0.unwrap();
    assert_eq!(lease.submit.snapshot.id, req.snapshot.id);
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn prune_never_splits_a_group_and_exit_codes_follow_declaration_order() {
    let (_dir, kv, req) = setup().await;
    let group = post(&kv, body(&req.snapshot)).await.unwrap();
    let mut jobs: Vec<_> = group.tasks.iter().map(|t| t.job.clone()).collect();
    for code in [1, 0, 42] {
        jobs[0].status = Status::Failed;
        jobs[0].exit_code = Some(code);
        jobs[1].status = Status::TimedOut;
        assert_eq!(
            summary::outcome(&jobs),
            (Outcome::Failed, Some(code.max(1)))
        );
    }
    jobs[1].status = Status::Unknown;
    assert_eq!(summary::outcome(&jobs), (Outcome::Unknown, Some(125)));
    let _ = crate::jobs::cancel(State(kv.clone()), Path(jobs[0].id.clone()))
        .await
        .unwrap();
    retention::prune(&kv, u64::MAX).await.unwrap();
    prune(&kv, u64::MAX).await.unwrap();
    let first = store::read(&kv, &jobs[0].id).await.unwrap();
    assert_eq!(first.job.status, Status::Cancelled);
    let _ = stop(&kv, &group.id).await;
    prune(&kv, u64::MAX).await.unwrap();
    assert!(store::read(&kv, &jobs[0].id).await.is_err());
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn group_list_uses_exclusive_cursor_and_maximum_batch_is_complete() {
    let (_dir, kv, req) = setup().await;
    let mut request = body(&req.snapshot);
    let _ = post(&kv, request.clone()).await.unwrap();
    request["key"] = json!("large");
    let tasks: Vec<_> = (0..65)
        .map(|i| json!({"name":format!("step-{i}"),"argv":["true"]}))
        .collect();
    request["tasks"] = json!(tasks);
    assert!(post(&kv, request.clone()).await.is_err());
    request["tasks"].as_array_mut().unwrap().pop();
    let group = post(&kv, request).await.unwrap();
    assert_eq!(group.tasks.len(), 64);
    let page = |after| {
        list(
            State(kv.clone()),
            Query(Page {
                limit: Some(1),
                after,
            }),
        )
    };
    let first = page(None).await.unwrap().0;
    let second = page(Some(first[0].id.clone())).await.unwrap().0;
    assert_ne!(first[0].id, second[0].id);
    assert_eq!(first[0].tasks.len() + second[0].tasks.len(), 66);
    assert!(page(Some(second[0].id.clone())).await.unwrap().0.is_empty());
    kv.shutdown().await.unwrap();
}
