//! Incremental snapshot transport. A cache miss changes only the wire payload,
//! never the captured snapshot, job metadata or idempotency key.
use crate::api::Api;
use anyhow::{Context, Result, bail, ensure};
use orch_model::{Job, Submit};
use orch_workspace::Transfer;
use reqwest::{Method, StatusCode, header::CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, io::Read};

#[derive(Debug, Serialize)]
pub(super) struct Receipt {
    #[serde(flatten)]
    pub job: Job,
    snapshot_cache_hits: usize,
    snapshot_cache_misses: usize,
    uploaded_bytes: usize,
    submit_body_bytes: usize,
}

#[derive(Deserialize)]
struct Missing {
    missing: Vec<String>,
}

pub(super) fn submit(api: &Api, request: &Submit, no_cache: bool) -> Result<Receipt> {
    upload(request, no_cache, |route, bytes| {
        let response = api
            .request(Method::POST, route)?
            .header(CONTENT_TYPE, "application/json")
            .body(bytes)
            .send()
            .context("control plane request failed")?;
        let status = response.status();
        // The largest expected response is 16,384 SHA-256 digests.
        const LIMIT: u64 = 4 * 1024 * 1024;
        let mut body = Vec::new();
        response.take(LIMIT + 1).read_to_end(&mut body)?;
        ensure!(body.len() as u64 <= LIMIT, "oversized submission response");
        Ok((status, body))
    })
}

type Response = (StatusCode, Vec<u8>);

fn successful((status, bytes): Response) -> Result<Vec<u8>> {
    if !status.is_success() {
        let message = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "request rejected".to_owned());
        bail!("{status}: {message}");
    }
    Ok(bytes)
}

fn prune(delta: &mut Transfer, response: Response) -> Result<()> {
    let reply: Missing = serde_json::from_slice(&successful(response)?)
        .context("malformed cache lookup response")?;
    let mut keep = BTreeSet::new();
    for digest in reply.missing {
        ensure!(
            delta.blobs.contains_key(&digest),
            "cache requested an unknown digest"
        );
        ensure!(keep.insert(digest), "duplicate digest in cache response");
    }
    delta.blobs.retain(|digest, _| keep.contains(digest));
    Ok(())
}

fn upload(
    request: &Submit,
    no_cache: bool,
    mut post: impl FnMut(&[&str], Vec<u8>) -> Result<Response>,
) -> Result<Receipt> {
    let mut submit_body_bytes = 0;
    let mut send = |route: &[&str], bytes: Vec<u8>| {
        submit_body_bytes += bytes.len();
        post(route, bytes)
    };

    let mut delta = Transfer::from(&request.snapshot);
    let total = delta.blobs.len();
    let (response, misses, uploaded_bytes) = if no_cache {
        drop(delta);
        let response = send(&["jobs"], serde_json::to_vec(request)?)?;
        (response, total, request.snapshot.byte_count())
    } else {
        let digests = delta.blobs.keys().collect::<Vec<_>>();
        let query = serde_json::to_vec(&json!({"digests":digests}))?;
        prune(&mut delta, send(&["jobs", "missing"], query)?)?;
        let misses = delta.blobs.len();
        let mut uploaded = delta.uploaded_bytes();
        let mut submit_delta = |snapshot| {
            let body = serde_json::to_vec(&request.with_snapshot(snapshot))?;
            send(&["jobs", "delta"], body)
        };
        let mut response = submit_delta(delta)?;
        if response.0 == StatusCode::PRECONDITION_FAILED {
            // An intervening eviction can invalidate the lookup. Retry once
            // from the original snapshot without walking the workspace again.
            let full = Transfer::from(&request.snapshot);
            uploaded += full.uploaded_bytes();
            response = submit_delta(full)?;
        }
        (response, misses, uploaded)
    };
    let job = serde_json::from_slice(&successful(response)?).context("malformed job response")?;
    Ok(Receipt {
        job,
        snapshot_cache_hits: total - misses,
        snapshot_cache_misses: misses,
        uploaded_bytes,
        submit_body_bytes,
    })
}

#[cfg(test)]
mod tests {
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
        let receipt = upload(&request(), false, |path, body| {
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
            let result = upload(&request(), false, |path, body| {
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
                assert_eq!(receipt.uploaded_bytes, 3);
                assert_eq!(receipt.submit_body_bytes, bytes);
                assert_eq!(receipt.snapshot_cache_hits, 1);
                assert_eq!(receipt.snapshot_cache_misses, 1);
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
            let result = upload(&req, false, |path, _| {
                assert_eq!(path, ["jobs", "missing"]);
                Ok((StatusCode::OK, serde_json::to_vec(&bad)?))
            });
            assert!(result.is_err());
        }
    }

    #[test]
    fn other_http_errors_do_not_trigger_a_full_upload() {
        let mut calls = 0;
        let error = upload(&request(), false, |path, _| {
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
        let receipt = upload(&req, true, |path, body| {
            assert_eq!(path, ["jobs"]);
            assert_eq!(body, expected);
            Ok(accepted())
        })
        .unwrap();
        assert_eq!(receipt.uploaded_bytes, 3);
        assert_eq!(receipt.submit_body_bytes, expected.len());
        assert_eq!(receipt.snapshot_cache_hits, 0);
        assert_eq!(receipt.snapshot_cache_misses, 2);
    }
}
