use super::*;

fn request() -> Submit {
    serde_json::from_value(json!({
        "snapshot":{"id":"snapshot","files":[
            {"path":"a","data":"YQ==","executable":false},
            {"path":"b","data":"YQ==","executable":false},
            {"path":"c","data":"Yg==","executable":true}
        ]},
        "argv":["test"], "cpu":1,"memory_mb":128,"timeout_secs":60,"key":"same"
    }))
    .unwrap()
}

fn accepted() -> Response {
    (
        StatusCode::OK,
        json!({
            "id":"id", "snapshot_id":"snapshot","status":"queued","argv":["test"],
            "cpu":1,"memory_mb":128,"created_ms":0,"cancel_requested":false,"snapshot_bytes":3
        })
        .to_string()
        .into_bytes(),
    )
}

#[test]
fn warm_cache_transmits_only_references() {
    let mut bytes = 0;
    let receipt = submit_with(&request(), false, |_, path, body| {
        bytes += body.len();
        let value: Value = serde_json::from_slice(&body)?;
        if path == ["jobs", "missing"] {
            assert_eq!(value["digests"].as_array().unwrap().len(), 2);
            return Ok((StatusCode::OK, br#"{"missing":[]}"#.to_vec()));
        }
        assert_eq!(path, ["jobs", "delta"]);
        assert_eq!(value["snapshot"]["blobs"], json!({}));
        assert_eq!(value["snapshot"]["files"].as_array().unwrap().len(), 3);
        Ok(accepted())
    })
    .unwrap();
    let output = serde_json::to_value(receipt).unwrap();
    assert_eq!(output["id"], "id");
    assert_eq!(output["snapshot_cache_hits"], 2);
    assert_eq!(output["snapshot_cache_misses"], 0);
    assert_eq!(output["uploaded_bytes"], 0);
    assert_eq!(output["submit_body_bytes"], bytes);
}

#[test]
fn eviction_retries_once_with_all_unique_blobs_and_the_original_key() {
    for evict_again in [false, true] {
        let mut bytes = 0;
        let mut calls = 0;
        let result = submit_with(&request(), false, |_, path, body| {
            calls += 1;
            bytes += body.len();
            let value: Value = serde_json::from_slice(&body)?;
            if calls == 1 {
                assert_eq!(path, ["jobs", "missing"]);
                let missing = json!({"missing":[value["digests"][0]]});
                return Ok((StatusCode::OK, serde_json::to_vec(&missing)?));
            }
            assert_eq!(path, ["jobs", "delta"]);
            assert_eq!(value["key"], "same");
            assert_eq!(
                value["snapshot"]["blobs"].as_object().unwrap().len(),
                calls - 1
            );
            if calls == 2 || evict_again {
                return Ok((StatusCode::PRECONDITION_FAILED, vec![]));
            }
            Ok(accepted())
        });
        assert_eq!(calls, 3);
        if evict_again {
            assert!(result.is_err());
        } else {
            let receipt = result.unwrap();
            assert_eq!(receipt.metrics.uploaded_bytes, 3);
            assert_eq!(receipt.metrics.submit_body_bytes, bytes);
            assert_eq!(receipt.metrics.snapshot_cache_hits, 1);
            assert_eq!(receipt.metrics.snapshot_cache_misses, 1);
        }
    }
}

#[test]
fn invalid_lookup_never_submits_a_job() {
    let req = request();
    let digest = Transfer::from(&req.snapshot)
        .blobs
        .into_keys()
        .next()
        .unwrap();
    for bad in [
        json!({}),
        json!({"missing":null}),
        json!({"missing":["unknown"]}),
        json!({"missing":[digest,digest]}),
    ] {
        let result = submit_with(&req, false, |_, path, _| {
            assert_eq!(path, ["jobs", "missing"]);
            Ok((StatusCode::OK, serde_json::to_vec(&bad)?))
        });
        assert!(result.is_err());
    }
}

#[test]
fn other_http_errors_do_not_trigger_a_full_upload() {
    let mut calls = 0;
    let error = submit_with(&request(), false, |_, path, _| {
        calls += 1;
        if path == ["jobs", "missing"] {
            return Ok((StatusCode::OK, br#"{"missing":[]}"#.to_vec()));
        }
        Ok((
            StatusCode::CONFLICT,
            br#"{"error":"key conflict"}"#.to_vec(),
        ))
    })
    .expect_err("conflicting request must fail");
    assert_eq!(calls, 2);
    assert!(error.to_string().contains("key conflict"));
}

#[test]
fn no_cache_transmits_repeated_files_and_skips_lookup() {
    let req = request();
    let expected = serde_json::to_vec(&req).unwrap();
    let receipt = submit_with(&req, true, |_, path, body| {
        assert_eq!(path, ["jobs"]);
        assert_eq!(body, expected);
        Ok(accepted())
    })
    .unwrap();
    assert_eq!(receipt.metrics.uploaded_bytes, 3);
    assert_eq!(receipt.metrics.submit_body_bytes, expected.len());
    assert_eq!(receipt.metrics.snapshot_cache_hits, 0);
    assert_eq!(receipt.metrics.snapshot_cache_misses, 2);
}

#[test]
fn workspace_upload_keeps_put_and_base_across_cache_eviction() {
    let req = request();
    let mut calls = 0;
    let (response, metrics) = incremental::<Value>(
        Method::PUT,
        &["workspaces", "sample"],
        &req.snapshot,
        |snapshot| {
            Ok(serde_json::to_vec(
                &json!({"snapshot":snapshot,"base":"abc"}),
            )?)
        },
        |method, path, bytes| {
            calls += 1;
            if calls == 1 {
                assert_eq!(method, Method::POST);
                assert_eq!(path, ["jobs", "missing"]);
                return Ok((StatusCode::OK, br#"{"missing":[]}"#.to_vec()));
            }
            assert_eq!(method, Method::PUT);
            assert_eq!(path, ["workspaces", "sample"]);
            let body: Value = serde_json::from_slice(&bytes)?;
            assert_eq!(body["base"], "abc");
            if calls == 2 {
                assert_eq!(body["snapshot"]["blobs"], json!({}));
                return Ok((StatusCode::PRECONDITION_FAILED, vec![]));
            }
            assert_eq!(body["snapshot"]["blobs"].as_object().unwrap().len(), 2);
            Ok((StatusCode::OK, br#"{"revision":"new"}"#.to_vec()))
        },
    )
    .unwrap();
    assert_eq!(calls, 3);
    assert_eq!(response["revision"], "new");
    assert_eq!(metrics.uploaded_bytes, 2);
}
