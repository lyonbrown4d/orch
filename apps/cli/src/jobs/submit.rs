pub(crate) mod transfer;

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::Args;
use orch_model::Submit;
use uuid::Uuid;

use crate::{api::Api, print_json};

#[derive(Args)]
pub struct Run {
    /// Local directory whose current contents should be verified.
    #[arg(long, default_value = ".")]
    workspace: PathBuf,

    /// Upload the entire snapshot without checking the controller blob cache.
    #[arg(long)]
    no_cache: bool,

    #[command(flatten)]
    options: RunOptions,
}

#[derive(Args)]
pub(crate) struct RunOptions {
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
    pub(crate) detach: bool,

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

impl RunOptions {
    pub(crate) fn request<S>(self, snapshot: S) -> Result<Submit<S>> {
        ensure!(
            self.cpu > 0 && (1..=86400).contains(&self.timeout_secs),
            "cpu must be positive and timeout between 1 and 86400 seconds"
        );
        Ok(Submit {
            snapshot,
            argv: self.argv,
            os: self.os,
            arch: self.arch,
            toolchains: self.toolchains,
            cpu: self.cpu,
            memory_mb: self.memory_mb,
            timeout_secs: self.timeout_secs,
            artifacts: self.artifacts,
            key: self.key.unwrap_or_else(|| Uuid::new_v4().to_string()),
        })
    }
}

pub fn run(api: &Api, args: Run, json: bool) -> Result<i32> {
    let snapshot = orch_workspace::capture(&args.workspace)
        .map_err(anyhow::Error::msg)
        .context("could not capture workspace")?;
    let detach = args.options.detach;
    let request = args.options.request(snapshot)?;
    let receipt = transfer::submit(api, &request, args.no_cache)
        .with_context(|| format!("submission failed (retry key {})", request.key))?;
    ensure!(
        receipt.job.snapshot_id == request.snapshot.id,
        "server returned a different workspace snapshot"
    );
    if detach {
        if json {
            print_json(&receipt)?;
        } else {
            println!("{}", receipt.job.id);
        }
        return Ok(0);
    }
    let job = receipt.job;
    eprintln!("job {} · snapshot {}", job.id, job.snapshot_id);
    super::wait(api, job, Some(&args.workspace), json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn cache_is_default_and_remote_flags_are_preserved() {
        for (switch, disabled) in [("", false), ("--no-cache", true)] {
            let input = format!("orch run {switch} -- cargo --no-cache");
            let cli = crate::commands::Cli::try_parse_from(input.split_whitespace()).unwrap();
            let crate::commands::Command::Run(args) = cli.command else {
                panic!("expected run")
            };
            assert_eq!(args.no_cache, disabled);
            assert_eq!(args.options.argv, ["cargo", "--no-cache"]);
        }
    }

    #[test]
    fn repeated_toolchain_labels_are_distinct_from_argv() {
        let cli = crate::commands::Cli::try_parse_from([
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
        let crate::commands::Command::Run(args) = cli.command else {
            panic!("expected run")
        };
        assert_eq!(args.options.toolchains, ["rust", "go"]);
        assert_eq!(args.options.argv, ["go", "test"]);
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
}
