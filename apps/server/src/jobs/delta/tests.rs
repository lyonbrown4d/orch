use super::*;
use crate::jobs::{
    router,
    tests::{setup, worker},
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn post(app: &Router, route: &str, body: Value, expected: StatusCode) -> Value {
    let req = Request::post(format!("/api/v1/{route}"))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let data = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    assert_eq!(status, expected, "{}", String::from_utf8_lossy(&data));
    serde_json::from_slice(&data).unwrap()
}

#[tokio::test]
async fn eviction_is_retryable_and_does_not_enqueue_or_mutate_the_idempotency_key() {
    let (_dir, kv, req) = setup().await;
    let app = router(kv.clone());
    let full = Transfer::from(&req.snapshot);
    let id = full.blobs.keys().next().unwrap();
    let q = json!({"digests":[id]});
    let omitted = req.with_snapshot(Transfer::select(&req.snapshot, |_| false));
    let miss = post(&app, "jobs/missing", q.clone(), StatusCode::OK).await;
    assert_eq!(miss["missing"], json!([id]));
    post(
        &app,
        "jobs/delta",
        json!(omitted),
        StatusCode::PRECONDITION_FAILED,
    )
    .await;
    assert!(
        kv.scan_prefix(crate::jobs::store::RECORDS, None, 1)
            .await
            .unwrap()
            .is_empty()
    );
    let job = post(
        &app,
        "jobs/delta",
        json!(req.with_snapshot(&full)),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        post(&app, "jobs/missing", q, StatusCode::OK).await["missing"],
        json!([])
    );
    assert_eq!(
        post(&app, "jobs/delta", json!(omitted), StatusCode::OK).await,
        job
    );
    assert_eq!(post(&app, "jobs", json!(req), StatusCode::OK).await, job);
    // Changing leaders can lose a cache, never the committed input.
    let fresh = router(kv.clone());
    post(
        &fresh,
        "jobs/delta",
        json!(omitted),
        StatusCode::PRECONDITION_FAILED,
    )
    .await;
    let invalid = json!({"poll":worker(),"cached":["bad"]});
    post(
        &fresh,
        "worker/poll-delta",
        invalid,
        StatusCode::BAD_REQUEST,
    )
    .await;
    let poll = json!({"poll":worker(),"cached":[id]});
    let lease = post(&fresh, "worker/poll-delta?wait_ms=20", poll, StatusCode::OK).await;
    assert_eq!(lease["id"], job["id"]);
    let delta: Transfer = serde_json::from_value(lease["submit"]["snapshot"].clone()).unwrap();
    assert!(delta.blobs.is_empty());
    assert_eq!(
        delta
            .resolve(|key| full.blobs.get(key).map(|v| Arc::from(v.as_str())))
            .unwrap()
            .id,
        req.snapshot.id
    );
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_requests_do_not_populate_the_cache() {
    let (_dir, kv, req) = setup().await;
    let app = router(kv.clone());
    let full = Transfer::from(&req.snapshot);
    let id = full.blobs.keys().next().unwrap();
    let mut input = json!(req.with_snapshot(&full));
    input["cpu"] = 0.into();
    post(&app, "jobs/delta", input, StatusCode::BAD_REQUEST).await;
    let mut input = json!(req.with_snapshot(&full));
    input["snapshot"]["blobs"][id] = json!("dGFtcGVyZWQ=");
    post(&app, "jobs/delta", input, StatusCode::BAD_REQUEST).await;
    let lookup = post(
        &app,
        "jobs/missing",
        json!({"digests":[id]}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(lookup["missing"], json!([id]));
    kv.shutdown().await.unwrap();
}
