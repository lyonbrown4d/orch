use super::*;
use crate::jobs::{cancel, router, store, tests::setup};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request},
};
use orch_consensus::Config;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn call(app: &Router, method: Method, path: &str, body: Value, expected: u16) -> Value {
    let request = Request::builder()
        .method(method)
        .uri(format!("/api/v1/workspaces{path}"))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let data = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    assert_eq!(
        status.as_u16(),
        expected,
        "{}",
        String::from_utf8_lossy(&data)
    );
    serde_json::from_slice(&data).unwrap()
}

#[test]
fn names_are_single_components_and_create_requires_explicit_null() {
    assert!(key("A.1-dev_test").is_ok());
    assert!(key(&"a".repeat(128)).is_ok());
    assert!(key(&"a".repeat(129)).is_err());
    for name in ["", ".", "../job", "-first", "a/b", "a b", "a%20b", "a\\b"] {
        assert!(key(name).is_err());
    }
    let snapshot = json!({"id":"a".repeat(64), "files":[], "blobs":{}});
    assert!(serde_json::from_value::<Save>(json!({"snapshot":snapshot})).is_err());
    assert!(serde_json::from_value::<Save>(json!({"snapshot":snapshot,"base":null})).is_ok());
}

#[tokio::test]
async fn cache_miss_and_pagination_do_not_affect_durable_shared_heads() {
    let (temp, kv, req) = setup().await;
    let app = router(kv.clone());
    let id = &req.snapshot.id;
    let omitted = Transfer::select(&req.snapshot, |_| false);
    let delta = json!({"base":null, "snapshot":omitted});
    call(&app, Method::PUT, "/A", delta.clone(), 412).await;
    call(&app, Method::GET, "/A", Value::Null, 404).await;
    let full = json!({"base":null, "snapshot":Transfer::from(&req.snapshot)});
    let head = call(&app, Method::PUT, "/A", full, 200).await;
    assert_eq!(head["revision"], *id);
    assert_eq!(head["files"], 1);
    assert_eq!(head["bytes"], req.snapshot.byte_count());
    call(&app, Method::PUT, "/A", delta.clone(), 409).await;
    let same = json!({"base":id, "snapshot":omitted});
    assert_eq!(call(&app, Method::PUT, "/A", same, 200).await, head);
    let second = call(&app, Method::PUT, "/B", delta, 200).await;
    let page = call(&app, Method::GET, "?limit=1", Value::Null, 200).await;
    assert_eq!(page, json!([head]));
    for query in ["?after=..", "?limit=0", "?limit=501"] {
        call(&app, Method::GET, query, Value::Null, 400).await;
    }
    let path = format!("/A?revision={id}");
    assert_eq!(
        call(&app, Method::DELETE, &path, Value::Null, 200).await,
        head
    );
    let next = call(&app, Method::GET, "?after=A&limit=1", Value::Null, 200).await;
    assert_eq!(next, json!([second]));
    drop(app);
    kv.shutdown().await.unwrap();
    drop(kv);

    let kv = Kv::open(Config::single(temp.path().join("raft")))
        .await
        .unwrap();
    let app = router(kv.clone());
    assert_eq!(
        call(&app, Method::GET, "/B", Value::Null, 200).await,
        second
    );
    let path = format!("/B/snapshot?revision={id}");
    let checkout = call(&app, Method::GET, &path, Value::Null, 200).await;
    assert_eq!(checkout, json!(req.snapshot));
    let path = format!("/B?revision={id}");
    call(&app, Method::DELETE, &path, Value::Null, 200).await;
    assert!(inputs::load_snapshot(&kv, id).await.is_err());
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn queued_job_keeps_its_pin_after_update_and_delete() {
    let (temp, kv, req) = setup().await;
    let app = router(kv.clone());
    let id = &req.snapshot.id;
    change(&kv, "dev", None, Some(&req.snapshot)).await.unwrap();
    let command = json!(req.with_snapshot(id));
    let job = call(&app, Method::POST, "/dev/run", command.clone(), 200).await;
    assert_eq!(job["snapshot_id"], *id);
    assert_eq!(
        call(&app, Method::POST, "/dev/run", command, 200).await,
        job
    );
    let work = temp.path().join("work");
    std::fs::write(work.join("main.rs"), "updated").unwrap();
    let next = orch_workspace::capture(&work).unwrap();
    let update = json!({"base":id,"snapshot":Transfer::from(&next)});
    call(&app, Method::PUT, "/dev", update.clone(), 200).await;
    call(&app, Method::PUT, "/dev", update, 409).await;
    let mut stale = json!(req.with_snapshot(id));
    stale["key"] = json!("different");
    call(&app, Method::POST, "/dev/run", stale, 409).await;
    let path = format!("/dev/snapshot?revision={id}");
    call(&app, Method::GET, &path, Value::Null, 409).await;
    let path = format!("/dev?revision={id}");
    call(&app, Method::DELETE, &path, Value::Null, 409).await;
    change(&kv, "dev", Some(&next.id), None).await.unwrap();
    assert!(inputs::load_snapshot(&kv, &next.id).await.is_err());

    let job_id = job["id"].as_str().unwrap();
    let record = store::read(&kv, job_id).await.unwrap();
    let pending = inputs::load(&kv, &record.digest).await.unwrap();
    assert_eq!(pending.snapshot.id, *id);
    let _ = cancel(State(kv.clone()), Path(job_id.to_owned()))
        .await
        .unwrap();
    assert!(inputs::load_snapshot(&kv, id).await.is_err());
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_one_writer_can_advance_the_same_base() {
    let (temp, kv, req) = setup().await;
    change(&kv, "dev", None, Some(&req.snapshot)).await.unwrap();
    let work = temp.path().join("work");
    let edit = |text| {
        std::fs::write(work.join("main.rs"), text).unwrap();
        orch_workspace::capture(&work).unwrap()
    };
    let first = edit("one");
    let second = edit("two");
    let base = Some(req.snapshot.id.as_str());
    let (a, b) = tokio::join!(
        change(&kv, "dev", base, Some(&first)),
        change(&kv, "dev", base, Some(&second))
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let (winner, loser) = if a.is_ok() {
        (first, second)
    } else {
        (second, first)
    };
    assert!(inputs::load_snapshot(&kv, &loser.id).await.is_err());
    assert!(inputs::load_snapshot(&kv, &req.snapshot.id).await.is_err());
    assert_eq!(resolve(&kv, "dev", &winner.id).await.unwrap().id, winner.id);

    // Even with a valid-looking head, checkout and run must verify the bytes.
    let payload = format!("compute/snapshot/{}", winner.id);
    let expected = kv.get(&payload).await.unwrap();
    let mut corrupt = json!(loser);
    corrupt["id"] = json!(winner.id);
    assert!(
        kv.replace(&payload, expected, corrupt.to_string())
            .await
            .unwrap()
    );
    assert!(resolve(&kv, "dev", &winner.id).await.is_err());
    kv.shutdown().await.unwrap();
}
