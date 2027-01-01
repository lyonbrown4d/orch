use super::*;
use crate::jobs::{delta, groups, inputs, wakeup::Wakeup, workspaces};
use axum::Extension;
use orch_model::Snapshot;
use orch_workspace::Transfer;
use serde_json::json;

async fn assert_reference(kv: &Kv, key: &str, snapshot: &Snapshot) {
    let raw = kv.get(key).await.unwrap().unwrap();
    let encoded = json!(snapshot);
    let payload = encoded["files"][0]["data"].as_str().unwrap();
    assert!(!payload.is_empty() && !raw.contains(payload));
    assert_eq!(
        json!(crate::content::decode(kv, &raw).await.unwrap()),
        encoded
    );
}

#[tokio::test]
async fn input_and_authorized_artifact_keep_only_references_in_raft() {
    let (temp, plain, req) = setup().await;
    let kv = plain.clone().with_local_storage(temp.path()).await;
    let state = State(kv.clone());
    let id = submit(state.clone(), Json(req.clone())).await.unwrap().0.id;
    let input = format!("compute/snapshot/{}", req.snapshot.id);
    assert_reference(&kv, &input, &req.snapshot).await;
    assert!(
        inputs::load_snapshot(&plain, &req.snapshot.id)
            .await
            .is_err()
    );
    let lease = poll(state.clone(), Json(worker()))
        .await
        .unwrap()
        .0
        .unwrap();
    assert_eq!(json!(lease.submit.snapshot), json!(req.snapshot));

    let work = temp.path().join("work");
    std::fs::write(work.join("main.rs"), "output from build").unwrap();
    let output = orch_workspace::capture(&work).unwrap();
    let mut result = success(&lease);
    result.artifacts = Some(output.clone());
    let artifact = format!("compute/artifacts/{id}");
    let mut reserved = result.clone();
    reserved.exit_code = None;
    reserved.error = Some("never started".into());
    assert!(finish(state.clone(), Json(reserved)).await.is_err());
    let _ = heartbeat(state.clone(), Json(renewal(&lease)))
        .await
        .unwrap();
    let mut stale = result.clone();
    stale.attempt.push('x');
    assert!(finish(state.clone(), Json(stale)).await.is_err());
    assert!(kv.get(&artifact).await.unwrap().is_none());
    let _ = finish(state.clone(), Json(result.clone())).await.unwrap();
    assert!(kv.get(&input).await.unwrap().is_none());
    assert_reference(&kv, &artifact, &output).await;
    result.artifacts = Some(req.snapshot);
    let _ = finish(state.clone(), Json(result)).await.unwrap();
    let retained = artifacts(state, Path(id)).await.unwrap().0;
    assert_eq!(json!(retained), json!(output));
    retention::prune(&kv, u64::MAX).await.unwrap();
    assert!(kv.get(&artifact).await.unwrap().is_none());
    kv.storage().unwrap().shutdown().await.unwrap();
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn group_retains_distributed_workspace_until_its_last_member_finishes() {
    let (temp, plain, req) = setup().await;
    let kv = plain.with_local_storage(temp.path()).await;
    let state = State(kv.clone());
    let snapshot = &req.snapshot;
    let save = json!({"base": null, "snapshot": Transfer::from(snapshot)});
    let name = Path(String::from("project"));
    let _ = workspaces::save(
        state.clone(),
        Path(name.0.clone()),
        Extension(delta::cache()),
        Json(serde_json::from_value(save).unwrap()),
    )
    .await
    .unwrap();
    let key = format!("compute/snapshot/{}", snapshot.id);
    assert_reference(&kv, &key, snapshot).await;
    let request = json!({
        "key": "group",
        "workspace": {"name": name.0, "revision": snapshot.id},
        "tasks": [{"name":"a", "argv":["test"]}, {"name":"b", "argv":["check"]}]
    });
    let _ = groups::submit(
        state.clone(),
        Extension(Wakeup::default()),
        Extension(delta::cache()),
        Json(serde_json::from_value(request).unwrap()),
    )
    .await
    .unwrap();
    let revision = json!({"revision": snapshot.id});
    let _ = workspaces::delete(
        state.clone(),
        name,
        Query(serde_json::from_value(revision).unwrap()),
    )
    .await
    .unwrap();
    for remaining in [1, 0] {
        let lease = poll(state.clone(), Json(worker()))
            .await
            .unwrap()
            .0
            .unwrap();
        assert_eq!(json!(lease.submit.snapshot), json!(snapshot));
        let _ = heartbeat(state.clone(), Json(renewal(&lease)))
            .await
            .unwrap();
        let _ = finish(state.clone(), Json(success(&lease))).await.unwrap();
        assert_eq!(kv.get(&key).await.unwrap().is_some(), remaining > 0);
    }
    kv.storage().unwrap().shutdown().await.unwrap();
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn collector_fences_an_uncommitted_input_and_fresh_publication_succeeds() {
    let (temp, plain, req) = setup().await;
    let kv = plain.with_local_storage(temp.path()).await;
    let mut staged = Transaction::default();
    inputs::retain_snapshot(&kv, &req.snapshot, &mut staged)
        .await
        .unwrap();
    assert!(
        kv.replace(orch_storage::FENCE, None, "sweep".into())
            .await
            .unwrap()
    );
    assert!(!staged.commit(&kv).await.unwrap());
    let id = &req.snapshot.id;
    assert!(
        kv.get(&format!("compute/refs/{id}"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        kv.get(&format!("compute/snapshot/{id}"))
            .await
            .unwrap()
            .is_none()
    );
    let _ = submit(State(kv.clone()), Json(req.clone())).await.unwrap();
    assert_reference(&kv, &format!("compute/snapshot/{id}"), &req.snapshot).await;
    kv.storage().unwrap().shutdown().await.unwrap();
    kv.shutdown().await.unwrap();
}
