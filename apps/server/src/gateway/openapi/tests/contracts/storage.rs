use super::{query_names, request, response, schema, spec};
use orch_storage::{Peer, Report};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[test]
fn storage_management_uses_admin_credentials_and_matches_the_report() {
    let doc = spec();
    let paths = &doc["paths"];
    for path in [
        "/api/v1/storage",
        "/api/v1/storage/reconcile",
        "/api/v1/storage/volumes",
        "/api/v1/storage/volumes/{name}",
    ] {
        for op in paths[path].as_object().unwrap().values() {
            assert_eq!(op["security"], json!([{"Admin":[]}]));
            assert!(!query_names(op).contains("namespace"));
            assert!(op["responses"]["503"].is_object());
        }
    }
    for op in [
        &paths["/api/v1/storage"]["get"],
        &paths["/api/v1/storage/reconcile"]["post"],
    ] {
        assert_eq!(response(op), &schema("StorageStatus"));
        assert!(op.get("requestBody").is_none());
    }
    let report = json!(Report {
        node: "a".into(),
        replicas: 1,
        peers: vec![Peer {
            node: "a".into(),
            online: true,
            blobs: 2,
            bytes: 100,
        }],
        tracked: 2,
        degraded: 0,
        repaired: 0,
        removed: 0,
    });
    let types = &doc["components"]["schemas"];
    let keys = |v: &Value| {
        v.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(keys(&types["StorageStatus"]["properties"]), keys(&report));
    assert_eq!(
        keys(&types["StoragePeer"]["properties"]),
        keys(&report["peers"][0])
    );
    assert_eq!(
        types["StorageStatus"]["properties"]["peers"],
        schema("[]StoragePeer")
    );
}

#[test]
fn volume_operations_distinguish_checkout_from_conditional_writes() {
    let doc = spec();
    let paths = &doc["paths"];
    let types = &doc["components"]["schemas"];
    let item = &paths["/api/v1/storage/volumes/{name}"];
    assert_eq!(
        response(&paths["/api/v1/storage/volumes"]["get"]),
        &schema("[]VolumeHead")
    );
    for method in ["get", "post", "delete"] {
        let op = &item[method];
        assert_eq!(op["parameters"][0]["schema"], schema("VolumeName"));
        assert!(op["responses"]["409"].is_object());
    }
    for (method, name, required) in [
        ("get", "version", false),
        ("delete", "expected_version", true),
    ] {
        let op = &item[method];
        assert_eq!(query_names(op), BTreeSet::from([name]));
        assert_eq!(op["parameters"][1]["required"], required);
        assert_eq!(op["parameters"][1]["schema"], schema("VolumeVersion"));
        assert!(op["responses"]["404"].is_object());
    }
    assert_eq!(response(&item["get"]), &schema("VolumeSnapshot"));
    assert_eq!(response(&item["delete"]), &schema("VolumeHead"));
    assert_eq!(response(&item["post"]), &schema("VolumeHead"));
    assert_eq!(request(&item["post"]), &schema("VolumePush"));
    assert!(query_names(&item["post"]).is_empty());
    let push = &types["VolumePush"];
    assert_eq!(push["required"], json!(["expected_version", "snapshot"]));
    assert_eq!(push["properties"]["snapshot"], schema("Snapshot"));
    assert_eq!(push["properties"]["expected_version"]["minimum"], 0);
    let retain = &push["properties"]["retain"];
    assert_eq!(retain["minimum"], 1);
    assert_eq!(retain["maximum"], 64);
    assert_eq!(retain["default"], 5);
}
