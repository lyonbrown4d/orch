use super::{GroupRecord, Receipt};
use crate::{
    api::{Api, send},
    jobs::submit::transfer,
};
use anyhow::{Context, Result, ensure};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(super) enum Source {
    Local(PathBuf),
    Saved { name: String, revision: String },
}

impl Source {
    pub(super) fn new(
        workspace: Option<PathBuf>,
        saved: Option<String>,
        revision: Option<String>,
    ) -> Result<Self> {
        match (workspace, saved, revision) {
            (root, None, None) => Ok(Self::Local(root.unwrap_or_else(|| PathBuf::from(".")))),
            (None, Some(name), Some(revision))
                if !name.trim().is_empty() && !revision.trim().is_empty() =>
            {
                Ok(Self::Saved { name, revision })
            }
            _ => anyhow::bail!("use --workspace PATH or --saved NAME --revision ID"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    tasks: Vec<Task>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    name: String,
    argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    toolchains: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    artifacts: Vec<String>,
}

impl Plan {
    fn parse(data: &[u8]) -> Result<Self> {
        let plan: Self =
            serde_json::from_slice(data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data))?;
        ensure!(
            (1..=64).contains(&plan.tasks.len()),
            "expected 1 to 64 tasks"
        );
        let mut names = BTreeSet::new();
        for task in &plan.tasks {
            let name = &task.name;
            ensure!(
                name.len() <= 128
                    && name
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
                "invalid group task name"
            );
            ensure!(names.insert(name), "duplicate task {name}");
            ensure!(
                task.argv.first().is_some_and(|s| !s.trim().is_empty()),
                "missing command for {name}"
            );
            ensure!(
                task.cpu != Some(0)
                    && task.memory_mb != Some(0)
                    && task.timeout_secs.is_none_or(|v| (1..=86400).contains(&v)),
                "invalid resource or timeout for {name}"
            );
        }
        Ok(plan)
    }

    fn read(path: &Path) -> Result<Self> {
        // Bound local input before deserialization, including for streams.
        const LIMIT: u64 = 2 * 1024 * 1024;
        let mut raw = Vec::new();
        File::open(path)?.take(LIMIT + 1).read_to_end(&mut raw)?;
        ensure!(raw.len() as u64 <= LIMIT, "plan file exceeds 2 MiB");
        Self::parse(&raw)
    }
}

#[derive(Serialize)]
struct LocalRequest<'a> {
    key: &'a str,
    snapshot: orch_workspace::Transfer,
    tasks: &'a [Task],
}

#[derive(Serialize)]
struct SavedRequest<'a> {
    key: &'a str,
    workspace: Reference<'a>,
    tasks: &'a [Task],
}
#[derive(Serialize)]
struct Reference<'a> {
    name: &'a str,
    revision: &'a str,
}

pub(super) fn run(api: &Api, file: &Path, source: &Source, key: Option<String>) -> Result<Receipt> {
    let key = key.unwrap_or_else(|| Uuid::new_v4().to_string());
    ensure!(
        !key.trim().is_empty() && key.len() <= 160,
        "group key must be 1 to 160 bytes"
    );
    let plan =
        Plan::read(file).with_context(|| format!("invalid group file {}", file.display()))?;
    let retry = || format!("group submission failed (retry key {key})");
    let (group, metrics, expected) = match source {
        Source::Local(path) => {
            let snapshot = orch_workspace::capture(path).map_err(anyhow::Error::msg)?;
            let (group, metrics): (GroupRecord, _) =
                transfer::upload(api, Method::POST, &["groups"], &snapshot, |snapshot| {
                    Ok(serde_json::to_vec(&LocalRequest {
                        key: &key,
                        snapshot,
                        tasks: &plan.tasks,
                    })?)
                })
                .with_context(retry)?;
            (group, Some(metrics), snapshot.id)
        }
        Source::Saved { name, revision } => {
            let body = SavedRequest {
                key: &key,
                workspace: Reference { name, revision },
                tasks: &plan.tasks,
            };
            let group =
                send(api.request(Method::POST, &["groups"])?.json(&body)).with_context(retry)?;
            (group, None, revision.clone())
        }
    };
    group.verify(&group.id)?;
    ensure!(
        group.snapshot_id == expected,
        "server returned a different workspace snapshot"
    );
    let names: BTreeSet<_> = group.tasks.iter().map(|t| &t.name).collect();
    ensure!(
        group.tasks.len() == plan.tasks.len()
            && plan.tasks.iter().all(|task| names.contains(&task.name)),
        "server returned different group tasks"
    );
    Ok(Receipt { group, metrics })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_in_plan_is_valid() {
        let plan = Plan::parse(include_bytes!("../../../../examples/agent-group.json")).unwrap();
        assert_eq!(plan.tasks.len(), 2);
        let request = SavedRequest {
            key: "retry",
            workspace: Reference {
                name: "demo",
                revision: "rev",
            },
            tasks: &plan.tasks,
        };
        let body = serde_json::to_value(&request).unwrap();
        assert_eq!(body["workspace"]["revision"], "rev");
        assert!(body.get("snapshot").is_none());
        assert!(body.get("key").is_some());
    }

    #[test]
    fn invalid_tasks_do_not_trigger_an_upload() {
        for bad in [
            r#"{"tasks":[]}"#,
            r#"{"tasks":[{"name":"a","argv":[]}]}"#,
            r#"{"tasks":[{"name":"a","argv":["test"],"timeout_secs":0}]}"#,
            r#"{"tasks":[{"name":"a","argv":["test"]},{"name":"a","argv":["test"]}]}"#,
            r#"{"tasks":[{"name":"../a","argv":["test"]}]}"#,
            r#"{"tasks":[{"name":"a","argv":["test"],"typo":1}]}"#,
            r#"{"tasks":[],"key":"not-allowed"}"#,
        ] {
            assert!(Plan::parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
