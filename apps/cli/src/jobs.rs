pub(crate) mod submit;

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{thread, time::Duration};
pub use submit::{Run, run};

use anyhow::{Context, Result};
use orch_model::{Job, Snapshot, Status};
use reqwest::Method;

use crate::{
    api::{Api, send},
    print_json,
};

#[derive(clap::Args, serde::Serialize)]
pub struct Page {
    /// Continue after the last job ID on the previous page.
    #[arg(long)]
    after: Option<String>,
    /// Number of jobs, newest first.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=500))]
    limit: u16,
}

pub fn list(api: &Api, json: bool, page: Page) -> Result<()> {
    let jobs: Vec<Job> = send(api.request(Method::GET, &["jobs"])?.query(&page))?;
    if json {
        return print_json(&jobs);
    }
    println!("ID\tSTATUS\tNODE\tEXIT\tSNAPSHOT");
    for job in jobs {
        println!(
            "{}\t{:?}\t{}\t{}\t{}",
            job.id,
            job.status,
            job.node.as_deref().unwrap_or("-"),
            job.exit_code
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            job.snapshot_id
        );
    }
    Ok(())
}

fn exit_code(status: Status, code: Option<i32>) -> i32 {
    match status {
        Status::Succeeded => 0,
        Status::Failed => code.filter(|value| *value != 0).unwrap_or(1),
        Status::Cancelled => 130,
        Status::TimedOut => 124,
        _ => 125,
    }
}

pub(crate) fn workspace_warning(
    snapshot_id: &str,
    current: Result<String, String>,
) -> Option<String> {
    match current {
        Ok(id) if id == snapshot_id => None,
        Ok(_) => Some(format!(
            "workspace changed during execution. Result applies to snapshot {snapshot_id}"
        )),
        Err(e) => Some(format!(
            "cannot confirm the current workspace matches the result: {e}"
        )),
    }
}

pub fn wait(api: &Api, job: Job, workspace: Option<&Path>, json: bool) -> Result<i32> {
    observe(api, job, workspace, json, workspace.is_some())
}

pub(crate) fn wait_remote(api: &Api, job: Job, json: bool) -> Result<i32> {
    observe(api, job, None, json, true)
}

fn observe(
    api: &Api,
    mut job: Job,
    workspace: Option<&Path>,
    json: bool,
    owns_job: bool,
) -> Result<i32> {
    let interrupt = Arc::new(AtomicBool::new(false));
    let interrupted = interrupt.clone();
    ctrlc::set_handler(move || interrupted.store(true, Ordering::SeqCst))?;
    let mut offset = 0;
    loop {
        if interrupt.swap(false, Ordering::SeqCst) && !job.status.terminal() {
            if !owns_job {
                // Ctrl+C on 'wait' detaches the observer; 'run' owns cancellation.
                return Ok(130);
            }
            job = cancel(api, &job.id)?;
            eprintln!("job {} · cancellation requested", job.id);
        }
        if !json {
            offset = logs(api, &job.id, offset, false)?;
        }
        if job.status.terminal() {
            break;
        }
        thread::sleep(Duration::from_millis(500));
        job = api.get(&["jobs", &job.id]).with_context(|| {
            format!(
                "cannot poll job {}, resume with 'orch wait {}'",
                job.id, job.id
            )
        })?;
    }
    if let Some(root) = workspace
        && let Some(message) = workspace_warning(
            &job.snapshot_id,
            orch_workspace::capture(root).map(|s| s.id),
        )
    {
        eprintln!("warning: {message}");
    }
    if json {
        print_json(&job)?;
    } else {
        eprintln!("job {} · {:?}", job.id, job.status);
        if let Some(error) = &job.error {
            eprintln!("{error}");
        }
    }
    Ok(exit_code(job.status, job.exit_code))
}

pub fn cancel(api: &Api, id: &str) -> Result<Job> {
    send(api.request(Method::POST, &["jobs", id, "cancel"])?)
}

pub fn logs(api: &Api, id: &str, offset: usize, json: bool) -> Result<usize> {
    let lines: Vec<String> = send(
        api.request(Method::GET, &["jobs", id, "logs"])?
            .query(&[("offset", offset)]),
    )?;
    if json {
        print_json(&lines)?;
    } else {
        for line in &lines {
            if let Some(error) = line.strip_prefix("[stderr] ") {
                eprintln!("{error}");
            } else {
                println!("{}", line.strip_prefix("[stdout] ").unwrap_or(line));
            }
        }
        io::stdout().flush()?;
    }
    Ok(offset.saturating_add(lines.len()))
}

pub fn artifacts(api: &Api, id: &str, output: PathBuf, json: bool) -> Result<()> {
    let snapshot: Snapshot = api.get(&["jobs", id, "artifacts"])?;
    orch_workspace::validate(&snapshot).map_err(anyhow::Error::msg)?;
    let parent = output.parent().context("invalid output path")?;
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir(&output).context("choose an unused output directory")?;
    orch_workspace::materialize(&snapshot, &output).map_err(anyhow::Error::msg)?;
    if json {
        print_json(&serde_json::json!({"job":id, "snapshot":snapshot.id, "output":output}))?;
    } else {
        println!("{}", output.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warn_only_for_stale_or_unverifiable_results() {
        assert!(workspace_warning("old", Ok("old".into())).is_none());
        assert!(
            workspace_warning("old", Ok("new".into()))
                .unwrap()
                .contains("snapshot old")
        );
        assert!(
            workspace_warning("old", Err("cannot read".into()))
                .unwrap()
                .contains("cannot read")
        );
    }

    #[test]
    fn job_exit_status_does_not_mask_failures() {
        assert_eq!(exit_code(Status::Failed, Some(42)), 42);
        assert_eq!(exit_code(Status::Failed, None), 1);
        assert_eq!(exit_code(Status::Failed, Some(0)), 1);
        assert_eq!(exit_code(Status::TimedOut, Some(0)), 124);
        assert_eq!(exit_code(Status::Unknown, None), 125);
        assert_eq!(exit_code(Status::Cancelled, None), 130);
    }
}
