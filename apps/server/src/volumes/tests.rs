use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use orch_consensus::Config;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn call(app: &Router, method: Method, path: &str, body: Value, status: u16) -> Value {
    let req = Request::builder()
        .method(method)
        .uri(format!("/api/v1/storage/volumes{path}"))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let actual = res.status().as_u16();
    let data = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    assert_eq!(actual, status, "{}", String::from_utf8_lossy(&data));
    serde_json::from_slice(&data).unwrap()
}

fn snapshot(text: &str) -> Snapshot {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("file"), text).unwrap();
    orch_workspace::capture(work.path()).unwrap()
}

#[test]
fn bounded_names_and_explicit_preconditions() {
    for name in ["", ".", "..", "-bad", "a/b", "a b", "a\\b", "a%20b"] {
        assert!(key(name).is_err());
    }
    assert!(key("A.1-dev_test").is_ok());
    assert!(key(&"a".repeat(128)).is_ok());
    assert!(key(&"a".repeat(129)).is_err());
    let mut body = json!({"snapshot":snapshot("first")});
    assert!(serde_json::from_value::<Publish>(body.clone()).is_err());
    body["expected_version"] = json!(0);
    assert_eq!(serde_json::from_value::<Publish>(body).unwrap().retain, 5);
}

#[tokio::test]
async fn retention_and_deletion_commit_with_the_head() {
    let dir = tempfile::tempdir().unwrap();
    let plain = Kv::open(Config::single(dir.path().join("raft")))
        .await
        .unwrap();
    let first = snapshot("first");
    let create = json!({"expected_version":0, "snapshot":first});
    let disabled = routes().with_state(plain.clone());
    call(&disabled, Method::POST, "/A", create.clone(), 503).await;
    let kv = plain.with_local_storage(dir.path()).await;
    let app = routes().with_state(kv.clone());
    for retain in [0, 65] {
        let mut invalid = create.clone();
        invalid["retain"] = json!(retain);
        call(&app, Method::POST, "/A", invalid, 400).await;
    }
    let mut invalid = create.clone();
    invalid["snapshot"]["id"] = json!("0".repeat(64));
    call(&app, Method::POST, "/A", invalid, 400).await;
    let head = call(&app, Method::POST, "/A", create.clone(), 200).await;
    assert_eq!(head, json!({"name":"A","version":1,"versions":[1]}));
    call(&app, Method::POST, "/A", create.clone(), 409).await;
    let raw = kv.get(&payload("A", 1)).await.unwrap().unwrap();
    let reference: orch_storage::Reference = serde_json::from_str(&raw).unwrap();
    assert_eq!(reference.id, first.id);
    let second = snapshot("second");
    let update = json!({"expected_version":1, "snapshot":second});
    call(&app, Method::POST, "/A", update.clone(), 200).await;
    let old = call(&app, Method::GET, "/A?version=1", Value::Null, 200).await;
    assert_eq!(old, json!({"version":1,"snapshot":first}));
    let latest = call(&app, Method::GET, "/A", Value::Null, 200).await;
    assert_eq!(latest, json!({"version":2,"snapshot":second}));
    let keep = json!({"expected_version":2,"snapshot":first,"retain":2});
    let head = call(&app, Method::POST, "/A", keep, 200).await;
    assert_eq!(head, json!({"name":"A","version":3,"versions":[2,3]}));
    assert!(kv.get(&payload("A", 1)).await.unwrap().is_none());
    call(&app, Method::GET, "/A?version=1", Value::Null, 404).await;
    let delete = |path, status| call(&app, Method::DELETE, path, Value::Null, status);
    delete("/A?expected_version=2", 409).await;
    let list = call(&app, Method::GET, "", Value::Null, 200).await;
    assert_eq!(list, json!([head]));
    assert_eq!(delete("/A?expected_version=3", 200).await, head);
    assert!(
        kv.scan_prefix("storage/volume/A/", None, 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        call(&app, Method::GET, "", Value::Null, 200).await,
        json!([])
    );
    call(&app, Method::GET, "/A", Value::Null, 404).await;
    delete("/A?expected_version=3", 404).await;
    let recreated = call(&app, Method::POST, "/A", create, 200).await;
    assert_eq!(recreated, json!({"name":"A","version":4,"versions":[4]}));
    call(&app, Method::POST, "/A", update, 409).await;
    delete("/A?expected_version=1", 409).await;
    kv.storage().unwrap().shutdown().await.unwrap();
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_one_concurrent_writer_can_publish_a_version() {
    let dir = tempfile::tempdir().unwrap();
    let kv = Kv::open(Config::single(dir.path().join("raft")))
        .await
        .unwrap()
        .with_local_storage(dir.path())
        .await;
    let save = |snapshot| {
        publish(
            State(kv.clone()),
            Path("A".into()),
            Json(Publish {
                expected_version: 0,
                snapshot,
                retain: 64,
            }),
        )
    };
    let left = snapshot("left");
    let right = snapshot("right");
    let (a, b) = tokio::join!(save(left.clone()), save(right.clone()));
    assert_ne!(a.is_ok(), b.is_ok());
    let winner = if a.is_ok() { left } else { right };
    let raw = kv.get(&payload("A", 1)).await.unwrap().unwrap();
    assert_eq!(content::decode(&kv, &raw).await.unwrap().id, winner.id);
    kv.storage().unwrap().shutdown().await.unwrap();
    kv.shutdown().await.unwrap();
}
