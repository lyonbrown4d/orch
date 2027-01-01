use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{thread, time::Duration};

use anyhow::{Context, Result, ensure};
use clap::Args;
use orch_model::{Job, Snapshot, Status, Submit};
use reqwest::Method;
use uuid::Uuid;

use crate::{
    api::{Api, send},
    print_json,
};

#[derive(Args)]
pub struct Run {
    /// Local directory whose current contents should be verified.
    #[arg(long, default_value = ".")]
    workspace: PathBuf,

    /// Linux, windows or darwin (macos).
    #[arg(long, value_parser = os)]
    os: Option<String>,

    /// amd64 (x64, x86_64) or arm64 (aarch64).
    #[arg(long, value_parser = architecture)]
    arch: Option<String>,

    /// Require a worker with this toolchain label. Repeat to require all labels.
    #[arg(long = "toolchain", value_name = "LABEL")]
    toolchains: Vec<String>,

    /// Requested CPU cores.
    #[arg(long, default_value_t = 1)]
    cpu: u32,

    /// Requested memory in MiB, e.g. 512, 512Mi or 4Gi.
    #[arg(long = "memory", alias = "memory-mb", default_value = "512", value_parser = memory)]
    memory_mb: u64,

    /// Maximum running time in seconds, excluding queue time.
    #[arg(long = "timeout", default_value_t = 600)]
    timeout_secs: u64,

    /// Relative path to return from the worker. Repeat for multiple outputs.
    #[arg(long = "artifact")]
    artifacts: Vec<String>,

    /// Deduplicate a repeated submission of this exact request.
    #[arg(long)]
    key: Option<String>,

    /// Return the job ID immediately.
    #[arg(short, long)]
    detach: bool,

    /// Executable and arguments, passed separately without a local shell.
    #[arg(last = true, required = true, num_args = 1..)]
    argv: Vec<String>,
}

fn os(s: &str) -> Result<String, String> {
    match s.to_ascii_lowercase().as_str() {
        "macos" | "darwin" => Ok("darwin".to_owned()),
        "linux" => Ok("linux".to_owned()),
        "windows" => Ok("windows".to_owned()),
        _ => Err("expected linux, windows or darwin".into()),
    }
}

fn architecture(s: &str) -> Result<String, String> {
    match s.to_ascii_lowercase().as_str() {
        "aarch64" | "arm64" => Ok("arm64".to_owned()),
        "x86_64" | "x64" | "amd64" => Ok("amd64".to_owned()),
        _ => Err("expected amd64 or arm64".into()),
    }
}

fn memory(s: &str) -> Result<u64, String> {
    let s = s.to_ascii_lowercase();
    let (digits, multiplier) = match s.strip_suffix("gib").or_else(|| s.strip_suffix("gi")) {
        Some(digits) => (digits, 1024),
        None => (
            s.strip_suffix("mib")
                .or_else(|| s.strip_suffix("mi"))
                .unwrap_or(&s),
            1,
        ),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(multiplier))
        .filter(|&v| v != 0)
        .ok_or_else(|| "expected positive MiB or GiB (for example 512 or 4Gi)".to_owned())
}

pub fn run(api: &Api, args: Run, json: bool) -> Result<i32> {
    ensure!(
        args.cpu > 0 && (1..=86400).contains(&args.timeout_secs),
        "cpu must be positive and timeout between 1 and 86400 seconds"
    );
    let snapshot = orch_workspace::capture(&args.workspace)
        .map_err(anyhow::Error::msg)
        .context("could not capture workspace")?;
    let request = Submit {
        snapshot,
        argv: args.argv,
        os: args.os,
        arch: args.arch,
        toolchains: args.toolchains,
        cpu: args.cpu,
        memory_mb: args.memory_mb,
        timeout_secs: args.timeout_secs,
        artifacts: args.artifacts,
        key: args.key.unwrap_or_else(|| Uuid::new_v4().to_string()),
    };
    let job: Job = send(api.request(Method::POST, &["jobs"])?.json(&request))
        .with_context(|| format!("submission failed (retry key {})", request.key))?;
    ensure!(
        job.snapshot_id == request.snapshot.id,
        "server returned a different workspace snapshot"
    );
    if args.detach {
        if json {
            print_json(&job)?;
        } else {
            println!("{}", job.id);
        }
        return Ok(0);
    }
    eprintln!("job {} · snapshot {}", job.id, job.snapshot_id);
    wait(api, job, Some(&args.workspace), json)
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

fn workspace_warning(snapshot_id: &str, current: Result<String, String>) -> Option<String> {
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

pub fn wait(api: &Api, mut job: Job, workspace: Option<&Path>, json: bool) -> Result<i32> {
    let interrupt = Arc::new(AtomicBool::new(false));
    let interrupted = interrupt.clone();
    ctrlc::set_handler(move || interrupted.store(true, Ordering::SeqCst))?;
    let mut offset = 0;
    loop {
        if interrupt.swap(false, Ordering::SeqCst) && !job.status.terminal() {
            if workspace.is_none() {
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
    use clap::Parser;

    #[test]
    fn repeated_toolchain_labels_are_distinct_from_argv() {
        let cli = crate::Cli::try_parse_from([
            "orch",
            "run",
            "--toolchain",
            "rust",
            "--toolchain",
            "go",
            "--",
            "go",
            "test",
        ])
        .unwrap();
        let crate::Command::Run(args) = cli.command else {
            panic!("expected run")
        };
        assert_eq!(args.toolchains, ["rust", "go"]);
        assert_eq!(args.argv, ["go", "test"]);
    }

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
    fn normalize_target_before_scheduling() {
        assert_eq!(os("macOS").unwrap(), "darwin");
        assert_eq!(architecture("x86_64").unwrap(), "amd64");
        assert_eq!(architecture("aarch64").unwrap(), "arm64");
        assert!(architecture("i686").is_err());
    }

    #[test]
    fn memory_is_mib() {
        assert_eq!(memory("2GiB").unwrap(), 2048);
        assert_eq!(memory("512").unwrap(), 512);
        assert_eq!(memory("8Gi").unwrap(), 8192);
        for invalid in ["", "0", "1.5Gi", "2KB", "18446744073709551615Gi"] {
            assert!(memory(invalid).is_err());
        }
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
