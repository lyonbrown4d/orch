//! Named snapshots are optimistic references. Every destructive operation and
//! every run names the exact revision the caller observed.
mod checkout;
pub(crate) use checkout::restore;
#[cfg(test)]
mod tests;

use crate::{
    api::{Api, send},
    jobs::{
        self,
        submit::{
            RunOptions,
            transfer::{self, Metrics},
        },
    },
    print_json,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use orch_model::{Job, Submit};
use orch_workspace::{Transfer, valid_blob_id};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub(crate) enum Workspace {
    /// Create a workspace or update its current revision with --base.
    Push {
        #[arg(value_parser = name_arg)]
        name: String,
        /// Directory to capture.
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        /// Require this exact current revision. Omit to create a new name.
        #[arg(long,value_name="ID",value_parser = revision_arg)]
        base: Option<String>,
    },
    /// List metadata in ascending name order.
    List {
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u16).range(1..=500))]
        limit: u16,
        /// Resume after this name (exclusive).
        #[arg(long,value_parser = name_arg)]
        after: Option<String>,
    },
    /// Inspect the current revision.
    Get {
        #[arg(value_parser = name_arg)]
        name: String,
    },
    /// Download and verify a revision into a new directory.
    Checkout {
        #[command(flatten)]
        pin: Pin,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Remove a workspace if its revision still matches.
    Delete(Pin),
    /// Submit a job against an existing revision without a local capture.
    Run {
        #[command(flatten)]
        pin: Pin,
        #[command(flatten)]
        options: RunOptions,
    },
}

#[derive(Args)]
pub(crate) struct Pin {
    #[arg(value_parser = name_arg)]
    name: String,
    /// Require the current revision returned by push or get.
    #[arg(long,value_name="ID",value_parser = revision_arg)]
    revision: String,
}

pub(crate) fn name_arg(s: &str) -> Result<String, String> {
    if s.len() <= 128
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        Ok(s.into())
    } else {
        Err("expected a name of 1–128 ASCII letters, digits, dots, underscores or hyphens starting with a letter or digit".into())
    }
}

fn revision_arg(s: &str) -> Result<String, String> {
    if valid_blob_id(s) {
        Ok(s.into())
    } else {
        Err("expected a revision ID of 64 lowercase hexadecimal characters".into())
    }
}

#[derive(Deserialize, Serialize)]
struct Metadata {
    name: String,
    revision: String,
    files: usize,
    bytes: usize,
    updated_ms: u64,
}

impl Metadata {
    fn check(&self, name: &str, revision: Option<&str>) -> Result<()> {
        ensure!(
            self.name == name && name_arg(&self.name).is_ok(),
            "unexpected workspace name"
        );
        ensure!(
            valid_blob_id(&self.revision) && revision.is_none_or(|id| id == self.revision),
            "unexpected workspace revision"
        );
        Ok(())
    }
}

pub(crate) fn execute(api: &Api, cmd: Workspace, json: bool) -> Result<i32> {
    match cmd {
        Workspace::Push {
            name,
            workspace,
            base,
        } => push(api, &name, &workspace, base.as_deref())?,
        Workspace::Get { name } => {
            let meta: Metadata = api.get(&["workspaces", &name])?;
            meta.check(&name, None)?;
            print_json(&meta)?;
        }
        Workspace::List { limit, after } => {
            #[derive(Serialize)]
            struct Page {
                limit: u16,
                after: Option<String>,
            }
            let page = Page { limit, after };
            let rows: Vec<Metadata> =
                send(api.request(Method::GET, &["workspaces"])?.query(&page))?;
            check_page(&rows, limit, page.after.as_deref())?;
            print_json(&rows)?;
        }
        Workspace::Delete(pin) => {
            let deleted: Metadata = send(
                api.request(Method::DELETE, &["workspaces", &pin.name])?
                    .query(&[("revision", &pin.revision)]),
            )?;
            deleted.check(&pin.name, Some(&pin.revision))?;
            print_json(&deleted)?;
        }
        Workspace::Checkout { pin, output } => checkout::download(api, &pin, &output)?,
        Workspace::Run { pin, options } => return run(api, pin, options, json),
    }
    Ok(0)
}

fn check_page<'a>(rows: &'a [Metadata], limit: u16, mut previous: Option<&'a str>) -> Result<()> {
    ensure!(
        rows.len() <= usize::from(limit),
        "workspace page exceeds requested limit"
    );
    for row in rows {
        row.check(&row.name, None)?;
        ensure!(
            previous.is_none_or(|p| p < row.name.as_str()),
            "unexpected workspace order"
        );
        previous = Some(&row.name);
    }
    Ok(())
}

#[derive(Serialize)]
struct Save<'a> {
    snapshot: Transfer,
    base: Option<&'a str>,
}

#[derive(Serialize)]
struct Pushed {
    #[serde(flatten)]
    metadata: Metadata,
    #[serde(flatten)]
    metrics: Metrics,
}

fn push(api: &Api, name: &str, workspace: &Path, base: Option<&str>) -> Result<()> {
    let snapshot = orch_workspace::capture(workspace)
        .map_err(anyhow::Error::msg)
        .context("could not capture workspace")?;
    let (metadata, metrics) = transfer::upload::<Metadata>(
        api,
        Method::PUT,
        &["workspaces", name],
        &snapshot,
        |snapshot| Ok(serde_json::to_vec(&Save { snapshot, base })?),
    )?;
    metadata.check(name, Some(&snapshot.id))?;
    ensure!(
        metadata.files == snapshot.file_count() && metadata.bytes == snapshot.byte_count(),
        "workspace size differs from the local snapshot"
    );
    print_json(&Pushed { metadata, metrics })
}

fn check_job(job: &Job, request: &Submit<String>) -> Result<()> {
    ensure!(
        !job.id.is_empty()
            && !job.id.contains(['/', '\\'])
            && !matches!(job.id.as_str(), "." | ".."),
        "invalid job ID"
    );
    ensure!(
        job.snapshot_id == request.snapshot,
        "server returned a different workspace revision"
    );
    ensure!(
        job.argv == request.argv && job.cpu == request.cpu && job.memory_mb == request.memory_mb,
        "returned job does not match the requested command or resource limits"
    );
    Ok(())
}

fn run(api: &Api, pin: Pin, options: RunOptions, json: bool) -> Result<i32> {
    let detach = options.detach;
    let request = options.request(pin.revision)?;
    let job: Job = send(
        api.request(Method::POST, &["workspaces", &pin.name, "run"])?
            .json(&request),
    )
    .with_context(|| format!("workspace submission failed (retry key {})", request.key))?;
    check_job(&job, &request)?;
    if detach {
        if json {
            print_json(&job)?;
        } else {
            println!("{}", job.id);
        }
        return Ok(0);
    }
    eprintln!("job {} · snapshot {}", job.id, job.snapshot_id);
    jobs::wait_remote(api, job, json)
}
