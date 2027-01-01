//! All snapshot-bearing endpoints use the same blob negotiation and retry policy.
#[cfg(test)]
mod tests;

use crate::api::Api;
use anyhow::{Context, Result, bail, ensure};
use orch_model::{Job, Snapshot, Submit};
use orch_workspace::Transfer;
use reqwest::{Method, StatusCode, header::CONTENT_TYPE};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::BTreeSet, io::Read};

#[derive(Debug, Serialize)]
pub(crate) struct Metrics {
    pub snapshot_cache_hits: usize,
    pub snapshot_cache_misses: usize,
    pub uploaded_bytes: usize,
    pub submit_body_bytes: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct Receipt {
    #[serde(flatten)]
    pub job: Job,
    #[serde(flatten)]
    pub metrics: Metrics,
}

#[derive(Deserialize)]
struct Missing {
    missing: Vec<String>,
}

type Response = (StatusCode, Vec<u8>);

fn http(api: &Api, method: Method, route: &[&str], bytes: Vec<u8>) -> Result<Response> {
    let response = api
        .request(method, route)?
        .header(CONTENT_TYPE, "application/json")
        .body(bytes)
        .send()
        .context("control plane request failed")?;
    let status = response.status();
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut body = Vec::new();
    response.take(LIMIT + 1).read_to_end(&mut body)?;
    ensure!(body.len() as u64 <= LIMIT, "oversized submission response");
    Ok((status, body))
}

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

pub(crate) fn submit(api: &Api, request: &Submit, no_cache: bool) -> Result<Receipt> {
    submit_with(request, no_cache, |m, p, b| http(api, m, p, b))
}

fn submit_with(
    request: &Submit,
    no_cache: bool,
    mut send: impl FnMut(Method, &[&str], Vec<u8>) -> Result<Response>,
) -> Result<Receipt> {
    if no_cache {
        let body = serde_json::to_vec(request)?;
        let metrics = Metrics {
            snapshot_cache_hits: 0,
            snapshot_cache_misses: Transfer::from(&request.snapshot).blobs.len(),
            uploaded_bytes: request.snapshot.byte_count(),
            submit_body_bytes: body.len(),
        };
        let bytes = successful(send(Method::POST, &["jobs"], body)?)?;
        let job = serde_json::from_slice(&bytes).context("malformed job response")?;
        return Ok(Receipt { job, metrics });
    }
    let (job, metrics) = incremental(
        Method::POST,
        &["jobs", "delta"],
        &request.snapshot,
        |delta| Ok(serde_json::to_vec(&request.with_snapshot(delta))?),
        send,
    )?;
    Ok(Receipt { job, metrics })
}

/// Encode metadata identically for both attempts, using only the supplied
/// transfer for the snapshot payload. An eviction may trigger one full retry.
pub(crate) fn upload<T: DeserializeOwned>(
    api: &Api,
    method: Method,
    route: &[&str],
    snapshot: &Snapshot,
    body: impl Fn(Transfer) -> Result<Vec<u8>>,
) -> Result<(T, Metrics)> {
    incremental(method, route, snapshot, body, |m, p, b| http(api, m, p, b))
}

fn incremental<T: DeserializeOwned>(
    method: Method,
    route: &[&str],
    snapshot: &Snapshot,
    body: impl Fn(Transfer) -> Result<Vec<u8>>,
    mut send: impl FnMut(Method, &[&str], Vec<u8>) -> Result<Response>,
) -> Result<(T, Metrics)> {
    let mut delta = Transfer::from(snapshot);
    let total = delta.blobs.len();
    let digests = delta.blobs.keys().collect::<Vec<_>>();
    let query = serde_json::to_vec(&json!({"digests":digests}))?;
    let mut submit_body_bytes = query.len();
    prune(&mut delta, send(Method::POST, &["jobs", "missing"], query)?)?;
    let misses = delta.blobs.len();
    let mut uploaded_bytes = 0;
    let mut transmit = |delta: Transfer| {
        uploaded_bytes += delta.uploaded_bytes();
        let payload = body(delta)?;
        submit_body_bytes += payload.len();
        send(method.clone(), route, payload)
    };
    let mut response = transmit(delta)?;
    if response.0 == StatusCode::PRECONDITION_FAILED {
        // Reuse the original capture even if local files changed after lookup.
        response = transmit(Transfer::from(snapshot))?;
    }
    let reply =
        serde_json::from_slice(&successful(response)?).context("malformed upload response")?;
    let metrics = Metrics {
        snapshot_cache_hits: total - misses,
        snapshot_cache_misses: misses,
        uploaded_bytes,
        submit_body_bytes,
    };
    Ok((reply, metrics))
}
