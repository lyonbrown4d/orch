//! Outbound-only worker bootstrap. No client or administrator credential is needed.
mod launch;
#[cfg(test)]
mod tests;

use anyhow::{Result, bail, ensure};
use clap::{Args, Subcommand};
use orch_rendezvous::{Controller, Trusted, discover, explicit_controller};
use std::{path::PathBuf, time::Duration};

#[derive(Subcommand)]
pub(crate) enum Worker {
    /// List untrusted HTTPS controller hints on the LAN. Never sends credentials.
    Discover {
        /// Seconds spent browsing the local network.
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=30))]
        timeout: u64,
    },
    /// Run the adjacent orch-server in the foreground, with ORCH_WORKER_TOKEN.
    #[command(
        after_help = "Choose --server https://pool.example.org or --trust pool.example.org:443. Verify the controller independently before authorizing a host."
    )]
    Join(Join),
}

#[derive(Args)]
pub(crate) struct Join {
    /// Join only a discovered HTTPS controller matching this independently approved host and port.
    #[arg(long, value_name = "HOST:PORT")]
    trust: Option<String>,
    /// Discovery window in seconds (used with --trust).
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=30))]
    timeout: u64,
    /// Unique Worker ID. Defaults to this machine's hostname.
    #[arg(long)]
    node: Option<String>,
    /// Dedicated persistent worker directory, outside source checkouts.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Scheduling capacity in CPU cores.
    #[arg(long)]
    cpu: Option<u32>,
    /// Scheduling capacity in MiB.
    #[arg(long)]
    memory_mb: Option<u64>,
    /// Maximum simultaneous executions.
    #[arg(long)]
    concurrency: Option<usize>,
    /// Toolchain to probe or administrator routing label. Repeat or separate with commas.
    #[arg(long = "toolchain", visible_alias = "label", value_delimiter = ',')]
    toolchains: Vec<String>,
}

fn select(
    server: Option<&str>,
    trust: Option<&str>,
    browse: impl FnOnce() -> Result<Vec<Controller>>,
) -> Result<String> {
    match (server, trust) {
        (Some(origin), None) => explicit_controller(origin),
        (None, Some(authority)) => Trusted::parse(authority)?.select(&browse()?),
        (None, None) => {
            bail!("specify --server URL or --trust HOST:PORT, or first run orch worker discover")
        }
        (Some(_), Some(_)) => {
            bail!("choose either --server (including ORCH_SERVER) or --trust, not both")
        }
    }
}

pub(crate) fn run(cmd: Worker, server: Option<&str>, allow_http: bool, json: bool) -> Result<i32> {
    ensure!(
        !allow_http,
        "--allow-http is not supported for Worker commands"
    );
    match cmd {
        Worker::Discover { timeout } => {
            let found = discover(Duration::from_secs(timeout))?;
            if json {
                crate::print_json(&found)?;
            } else {
                eprintln!(
                    "Unverified LAN advertisements. Confirm the host and port independently."
                );
                for candidate in &found {
                    println!("{}\t{}", candidate.origin(), candidate.authority());
                }
                if found.is_empty() {
                    eprintln!("No controllers found. Use --server for a known controller.");
                }
            }
            Ok(0)
        }
        Worker::Join(args) => {
            launch::check_token()?;
            let controller = select(server, args.trust.as_deref(), || {
                discover(Duration::from_secs(args.timeout))
            })?;
            launch::run(args, &controller)
        }
    }
}
