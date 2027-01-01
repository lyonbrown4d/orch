use super::{query_names, request, schema, spec};
use orch_model::{DeltaPoll, Lease};
use orch_workspace::{Transfer, TransferError};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn response(operation: &Value) -> &Value {
    &operation["responses"]["200"]["content"]["application/json"]["schema"]
}

#[test]
fn compute_can_probe_cache_and_retry_when_a_blob_is_evicted() {
    let doc = spec();
    let missing = &doc["paths"]["/api/v1/jobs/missing"]["post"];
    let delta = &doc["paths"]["/api/v1/jobs/delta"]["post"];
    for op in [missing, delta] {
        assert_eq!(op["security"], json!([{"Compute":[]}]));
        assert_eq!(op["requestBody"]["required"], true);
        assert!(query_names(op).is_empty());
    }
    assert_eq!(request(missing), &schema("BlobQuery"));
    assert_eq!(response(missing), &schema("MissingBlobs"));
    assert_eq!(request(delta), &schema("DeltaSubmit"));
    assert_eq!(response(delta), &schema("Job"));
    let retry = &delta["responses"]["412"];
    assert!(
        retry["description"]
            .as_str()
            .unwrap()
            .contains("idempotency key")
    );
    assert!(retry["content"]["application/json"]["example"]["error"].is_string());

    let types = &doc["components"]["schemas"];
    let digests = &types["BlobQuery"]["properties"]["digests"];
    assert_eq!(digests, &types["MissingBlobs"]["properties"]["missing"]);
    assert_eq!(digests["maxItems"], 16384);
    assert_eq!(digests["items"], schema("BlobDigest"));
    let mut expected = types["Submit"].clone();
    assert_eq!(expected["properties"]["snapshot"], schema("Snapshot"));
    expected["properties"]["snapshot"] = schema("Transfer");
    assert_eq!(types["DeltaSubmit"], expected);
}

#[test]
fn transfer_example_resolves_with_or_without_cached_data() {
    let doc = spec();
    let types = &doc["components"]["schemas"];
    let transfer = &types["Transfer"];
    assert_eq!(transfer["properties"]["files"]["maxItems"], 16384);
    let blobs = &transfer["properties"]["blobs"];
    assert_eq!(blobs["propertyNames"], schema("BlobDigest"));
    assert_eq!(blobs["additionalProperties"]["contentEncoding"], "base64");
    assert_eq!(types["BlobDigest"]["pattern"], "^[0-9a-f]{64}$");
    let lease: Lease<Transfer> = serde_json::from_value(json!({
        "id":"job", "attempt":"token",
        "submit":{
            "key":"one", "argv":["cat","hello.txt"], "cpu":1, "memory_mb":256,
            "timeout_secs":10, "snapshot":transfer["examples"][0]
        }
    }))
    .unwrap();
    let mut snapshot = lease.submit.snapshot;
    let complete = snapshot.resolve(|_| None).unwrap();
    assert_eq!(complete.byte_count(), 6);
    let (id, data) = snapshot.blobs.pop_first().unwrap();
    assert_eq!(types["BlobDigest"]["examples"][0], id);
    assert_eq!(
        snapshot.resolve(|_| None).unwrap_err(),
        TransferError::Missing
    );
    let hydrated = snapshot
        .resolve(|digest| (digest == id).then(|| data.as_str().into()))
        .unwrap();
    assert_eq!(hydrated.id, complete.id);
}

#[test]
fn worker_poll_variants_offer_the_same_bounded_long_poll() {
    let doc = spec();
    let types = &doc["components"]["schemas"];
    for (path, input, output, submit) in [
        ("/api/v1/worker/poll", "Poll", "Lease", "Submit"),
        (
            "/api/v1/worker/poll-delta",
            "DeltaPoll",
            "DeltaLease",
            "DeltaSubmit",
        ),
    ] {
        let op = &doc["paths"][path]["post"];
        assert_eq!(op["security"], json!([{"Worker":[]}]));
        assert_eq!(query_names(op), BTreeSet::from(["wait_ms"]));
        let wait = &op["parameters"][0];
        assert_ne!(wait["required"], true);
        assert_eq!(
            wait["schema"],
            json!({"type":"integer","minimum":0,"maximum":10000,"default":0})
        );
        assert!(op["responses"]["400"].is_object());
        assert_eq!(request(op), &schema(input));
        assert_eq!(
            response(op),
            &json!({"anyOf":[schema(output),{"type":"null"}]})
        );
        assert_eq!(types[output]["properties"]["submit"], schema(submit));
    }
    let properties = &types["DeltaPoll"]["properties"];
    assert_eq!(properties["poll"], schema("Poll"));
    assert_eq!(properties["cached"]["maxItems"], 512);
    assert_eq!(properties["cached"]["items"], schema("BlobDigest"));
    let input = json!({
        "poll":{"id":"node","os":"linux","arch":"amd64","cpu":1,"memory_mb":256,
            "sandbox":true,"toolchains":[],"session":uuid::Uuid::new_v4().to_string()},
        "cached":types["BlobDigest"]["examples"]
    });
    let parsed: DeltaPoll = serde_json::from_value(input).unwrap();
    assert_eq!(parsed.cached.len(), 1);
}
