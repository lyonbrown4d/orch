//! Only these operations submit jobs. The bridge never waits on a worker,
//! downloads a workspace or writes artifacts on the host.
use super::{
    input::{self, Group, Member, Run, SavedRun},
    output,
};
use crate::{
    api::{Api, send},
    jobs::submit::transfer,
};
use anyhow::{Context, Result, ensure};
use orch_model::{Job, Snapshot};
use reqwest::Method;
use serde::Serialize;
use serde_json::Value;
use std::path::Path;

fn capture(root: &Path) -> Result<Snapshot> {
    ensure!(
        root.canonicalize()? == root,
        "configured workspace root has changed"
    );
    orch_workspace::capture(root)
        .map_err(anyhow::Error::msg)
        .context("cannot capture MCP workspace")
}

pub(super) fn local(api: &Api, root: &Path, input: Run) -> Result<Value> {
    input.task.validate()?;
    let key = input::key(input.key)?;
    let request = input.task.request(key, capture(root)?);
    let receipt = transfer::submit(api, &request, false)
        .with_context(|| format!("submission failed (retry key {})", request.key))?;
    ensure!(
        receipt.job.snapshot_id == request.snapshot.id,
        "unexpected job snapshot"
    );
    let mut result = output::job(serde_json::to_value(receipt)?)?;
    result["key"] = request.key.into();
    Ok(result)
}

pub(super) fn saved(api: &Api, input: SavedRun) -> Result<Value> {
    input::name(&input.name)?;
    ensure!(
        orch_workspace::valid_blob_id(&input.revision),
        "expected a 64-character lowercase snapshot revision"
    );
    input.task.validate()?;
    let request = input.task.request(input::key(input.key)?, input.revision);
    let result: Job = send(
        api.request(Method::POST, &["workspaces", &input.name, "run"])?
            .json(&request),
    )
    .with_context(|| format!("saved job submission failed (retry key {})", request.key))?;
    ensure!(
        result.snapshot_id == request.snapshot,
        "unexpected workspace revision"
    );
    let mut response = output::job(serde_json::to_value(result)?)?;
    response["key"] = request.key.into();
    Ok(response)
}

#[derive(Serialize)]
struct Batch<'a> {
    key: &'a str,
    tasks: &'a [Member],
    snapshot: orch_workspace::Transfer,
}

pub(super) fn group(api: &Api, root: &Path, input: Group) -> Result<Value> {
    input.validate()?;
    let key = input::key(input.key)?;
    let snapshot = capture(root)?;
    let (group, metrics) =
        transfer::upload::<Value>(api, Method::POST, &["groups"], &snapshot, |snapshot| {
            Ok(serde_json::to_vec(&Batch {
                key: &key,
                tasks: &input.tasks,
                snapshot,
            })?)
        })
        .with_context(|| format!("group submission failed (retry key {key})"))?;
    ensure!(
        group["snapshot_id"] == snapshot.id,
        "unexpected group snapshot"
    );
    let mut result = output::group(group)?;
    let tasks = result["tasks"]
        .as_array()
        .context("missing group members")?;
    ensure!(
        tasks.len() == input.tasks.len()
            && tasks
                .iter()
                .zip(&input.tasks)
                .all(|(returned, requested)| returned["name"] == requested.name
                    && returned["job"]["snapshot_id"] == snapshot.id),
        "unexpected group membership"
    );
    result["key"] = key.into();
    result["transfer"] = serde_json::to_value(metrics)?;
    Ok(result)
}
