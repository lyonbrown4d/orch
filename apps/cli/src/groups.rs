//! One immutable snapshot, multiple independently scheduled jobs.
mod submit;
#[cfg(test)]
mod tests;
mod wait;

use crate::{
    api::{Api, send},
    jobs::submit::transfer::Metrics,
    monitor::duration,
    print_json,
};
use anyhow::{Result, ensure};
use orch_model::Job;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

#[derive(clap::Subcommand)]
pub(crate) enum Group {
    /// Submit a JSON verification plan. Ctrl+C requests cancellation while attached.
    Run {
        /// JSON object containing a tasks array.
        #[arg(short, long)]
        file: PathBuf,
        /// Local workspace, defaults to the current directory.
        #[arg(long, conflicts_with_all = ["saved", "revision"])]
        workspace: Option<PathBuf>,
        /// Name of a saved workspace. Requires the exact revision.
        #[arg(long, requires = "revision")]
        saved: Option<String>,
        #[arg(long, requires = "saved")]
        revision: Option<String>,
        /// Reuse a key only to retry an identical submission.
        #[arg(long)]
        key: Option<String>,
        /// Print the group ID and return immediately.
        #[arg(short, long)]
        detach: bool,
        /// Maximum time to wait after submission. Expiry leaves jobs running.
        #[arg(long, default_value="30m", value_parser=duration, conflicts_with="detach")]
        timeout: Duration,
    },
    /// List groups from newest to oldest.
    List {
        /// Last group ID on the previous page.
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 10, value_parser=clap::value_parser!(u16).range(1..=20))]
        limit: u16,
    },
    /// Show a group and its individual job IDs.
    Get { id: String },
    /// Observe a group. Ctrl+C detaches without cancelling any job.
    Wait {
        id: String,
        /// Observer deadline in seconds or whole minutes.
        #[arg(long, default_value="30m",value_parser=duration)]
        timeout: Duration,
    },
    /// Request cancellation of unfinished jobs.
    Cancel { id: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum State {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

impl State {
    fn result(self, code: Option<i32>) -> Option<i32> {
        Some(match self {
            Self::Pending | Self::Running => return None,
            Self::Succeeded => 0,
            Self::Failed => code.filter(|n| *n != 0).unwrap_or(1),
            Self::Unknown => 125,
            Self::Cancelled => 130,
        })
    }
}

#[derive(Deserialize, Serialize)]
struct GroupRecord {
    id: String,
    status: State,
    exit_code: Option<i32>,
    snapshot_id: String,
    created_ms: u64,
    tasks: Vec<Member>,
}

#[derive(Deserialize, Serialize)]
struct Member {
    name: String,
    job: Job,
}

#[derive(Serialize)]
struct Receipt {
    #[serde(flatten)]
    group: GroupRecord,
    #[serde(flatten)]
    metrics: Option<Metrics>,
}

impl GroupRecord {
    fn verify(&self, id: &str) -> Result<()> {
        ensure!(
            self.id.eq_ignore_ascii_case(id) && !id.is_empty(),
            "unexpected group ID"
        );
        ensure!(
            !self.tasks.is_empty()
                && self
                    .tasks
                    .iter()
                    .all(|m| m.job.snapshot_id == self.snapshot_id),
            "group {id} has missing jobs or inconsistent snapshots"
        );
        Ok(())
    }
}

impl Receipt {
    fn show(&self, json: bool) -> Result<()> {
        if json {
            return print_json(self);
        }
        let group = &self.group;
        println!(
            "group {} · {:?} · snapshot {}",
            group.id, group.status, group.snapshot_id
        );
        println!("TASK\tJOB\tSTATUS\tNODE\tEXIT");
        for task in &group.tasks {
            let job = &task.job;
            println!(
                "{}\t{}\t{:?}\t{}\t{}",
                task.name,
                job.id,
                job.status,
                job.node.as_deref().unwrap_or("-"),
                job.exit_code.map_or("-".into(), |code| code.to_string())
            );
            if let Some(error) = &job.error {
                eprintln!("{}: {error}", task.name);
            }
        }
        Ok(())
    }
}

fn fetch(api: &Api, id: &str, cancel: bool, timeout: Duration) -> Result<GroupRecord> {
    let request = if cancel {
        api.request(Method::POST, &["groups", id, "cancel"])?
    } else {
        api.request(Method::GET, &["groups", id])?
    };
    let group: GroupRecord = send(request.timeout(timeout))?;
    group.verify(id)?;
    Ok(group)
}

pub(crate) fn execute(api: &Api, cmd: Group, json: bool) -> Result<i32> {
    match cmd {
        Group::Run {
            file,
            workspace,
            saved,
            revision,
            key,
            detach,
            timeout,
        } => {
            let source = submit::Source::new(workspace, saved, revision)?;
            let interrupt = (!detach).then(wait::interrupt).transpose()?;
            let receipt = submit::run(api, &file, &source, key)?;
            if let Some(interrupt) = interrupt {
                eprintln!(
                    "group {} · snapshot {}",
                    receipt.group.id, receipt.group.snapshot_id
                );
                return wait::observe(api, receipt, Some(&source), interrupt, timeout, json);
            }
            if json {
                print_json(&receipt)?;
            } else {
                println!("{}", receipt.group.id);
            }
        }
        Group::List { after, limit } => {
            let mut request = api
                .request(Method::GET, &["groups"])?
                .query(&[("limit", limit)]);
            if let Some(cursor) = after {
                request = request.query(&[("after", cursor)]);
            }
            let page: Vec<GroupRecord> = send(request)?;
            if json {
                print_json(&page)?;
            } else {
                println!("ID\tSTATUS\tTASKS\tSNAPSHOT");
                for entry in page {
                    println!(
                        "{}\t{:?}\t{}\t{}",
                        entry.id,
                        entry.status,
                        entry.tasks.len(),
                        entry.snapshot_id
                    );
                }
            }
        }
        Group::Wait { id, timeout } => return wait::existing(api, &id, timeout, json),
        Group::Get { ref id } | Group::Cancel { ref id } => {
            let group = fetch(
                api,
                id,
                matches!(cmd, Group::Cancel { .. }),
                wait::REQUEST_TIMEOUT,
            )?;
            Receipt {
                group,
                metrics: None,
            }
            .show(json)?;
        }
    }
    Ok(0)
}
