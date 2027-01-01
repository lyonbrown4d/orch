use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use tower::ServiceExt;

async fn request(router: &Router, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().uri(format!("/api/v1/{path}"));
    let payload = if let Some(json) = body {
        req = req
            .method(Method::POST)
            .header("content-type", "application/json");
        Body::from(json.to_string())
    } else {
        Body::empty()
    };
    let response = router
        .clone()
        .oneshot(req.body(payload).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn temporary_control_plane_checks_all_service_routes_without_starting_workloads() {
    let temp = tempfile::tempdir().unwrap();
    let kv = Kv::open(orch_consensus::Config::single(temp.path().join("raft")))
        .await
        .unwrap();
    let routes = router(
        Config {
            compute_budget: Some((1, 128)),
            dir: temp.path().to_owned(),
            node_id: "local".into(),
            peers: Vec::new(),
            token: "unused".into(),
            dns: None,
            ingress: None,
            dns_zone: "Lab.Example.".into(),
            ingress_http: vec![],
            ingress_https: vec![],
        },
        kv.clone(),
    )
    .await
    .unwrap();
    for path in [
        "apps",
        "assignments",
        "volumes",
        "workloads",
        "routes",
        "events",
        "events?node=local&limit=1",
        "events?namespace=qa&node=local&limit=1",
        "apps?namespace=dev",
        "routes?namespace=default",
    ] {
        let (code, body) = request(&routes, path, None).await;
        assert_eq!(code, StatusCode::OK, "GET {path}");
        assert_eq!(body, json!([]));
    }
    let (code, body) = request(&routes, "orch-vpn/bootstrap", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["backend"], "wireguard");
    assert_eq!(body["dns_zone"], "lab.example");
    assert_eq!(body["container_routes"], json!([]));
    assert_eq!(body["domains"], json!({}));
    let (code, body) = request(&routes, "health", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["healthy"], true);
    assert_eq!(body["checked_apps"], 0);
    assert_eq!(body["dns_zone"], "lab.example");
    assert_eq!(body["ingress_http"], json!([]));
    assert_eq!(body["ingress_https"], json!([]));
    let (code, body) = request(&routes, "service-nodes", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["reachable"], true);
    assert_eq!(body[0]["node"], "local");
    assert_eq!(body[0]["compute_cpu_millis"], 1000);
    assert_eq!(body[0]["compute_memory_bytes"], 128 * 1024 * 1024);
    assert_eq!(body[0]["reserved_cpu_millis"], 0);
    assert!(
        body[0]["free_cpu_millis"].as_u64().unwrap()
            <= body[0]["available_cpu_millis"].as_u64().unwrap()
    );
    let (code, body) = request(&routes, "hostinfo", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["host"]["os"], std::env::consts::OS);
    assert!(body["memory"]["total_bytes"].is_u64());
    assert!(body["disks"].is_array());
    for path in ["apps/not-here", "workloads/no/such/status"] {
        let (code, body) = request(&routes, path, None).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert!(body["error"].is_string());
    }
    for (path, body, expected) in [
        (
            "apps",
            json!({"name":"bad","workloads":[]}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "deploy/source",
            json!({"filename":"bad.json","source":"{"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("apps/missing/rollback", json!({}), StatusCode::CONFLICT),
        (
            "apps/missing/migrate?namespace=dev",
            json!({"target":"remote","workloads":["api","db"]}),
            StatusCode::CONFLICT,
        ),
        (
            "apps/missing/stop",
            json!({"workloads":[]}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "apps/missing/stop",
            json!({"workloads":null}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "apps/missing/delete",
            json!({"workloads":["api"]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "workloads/missing/api/start",
            json!({"workloads":["db"]}),
            StatusCode::BAD_REQUEST,
        ),
        ("apps/missing/unsupported", json!({}), StatusCode::NOT_FOUND),
        (
            "workloads/missing/api/delete",
            json!({}),
            StatusCode::NOT_FOUND,
        ),
        (
            "workloads/missing/api/rollback",
            json!({}),
            StatusCode::NOT_FOUND,
        ),
        (
            "workloads/missing/api/stop",
            json!({"extra":true}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (code, reply) = request(&routes, path, Some(body)).await;
        assert_eq!(code, expected, "POST {path}");
        assert!(reply["error"].is_string());
    }
    for op in [
        "start",
        "stop",
        "restart",
        "migrate",
        "failover",
        "rebalance",
    ] {
        let body = if op == "migrate" {
            json!({"target":"node-b"})
        } else {
            json!({})
        };
        let path = format!("workloads/missing/api/{op}");
        let (code, reply) = request(&routes, &path, Some(body)).await;
        assert_eq!(code, StatusCode::CONFLICT, "POST {path}");
        assert!(reply["error"].is_string());
    }
    let (code, reply) = request(&routes, "apps/abc/logs?workload=api&tail=20000", None).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(reply["error"].is_string());
    let (code, body) = request(
        &routes,
        "worker/service",
        Some(json!({
            "node":"local","op":"capacity","app":"","workload":{},"tail":0
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(body["cpu"].as_u64().is_some_and(|v| v > 0));
    drop(routes);
    kv.shutdown().await.unwrap();
}
