use crate::{jobs, monitor};
use anyhow::{Result, ensure};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "orch",
    version,
    about = "Run distributed jobs and manage services",
    after_help = "Set ORCH_TOKEN for compute and ORCH_ADMIN_TOKEN for administration. ORCH_CA_FILE accepts a PEM bundle for a private CA. Use 'orch run -- PROGRAM [ARGS]...' to verify the current workspace."
)]
pub(crate) struct Cli {
    /// Control plane origin or full API base URL.
    #[arg(
        long,
        env = "ORCH_SERVER",
        default_value = "http://127.0.0.1:17443",
        global = true
    )]
    pub(crate) server: String,

    /// Group services as APP.NAMESPACE and named volumes as NAMESPACE.VOLUME.
    #[arg(short = 'n', long, env = "ORCH_NAMESPACE", global = true)]
    pub(crate) namespace: Option<String>,

    /// Allow cleartext credentials on a trusted non-local test network.
    #[arg(long, global = true)]
    pub(crate) allow_http: bool,

    /// Emit one JSON response on stdout. Suppresses live logs during run and wait.
    #[arg(long, global = true)]
    pub(crate) json: bool,

    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Submit an immutable snapshot, and stream logs unless detached.
    #[command(after_help = "Example: orch run --os linux --memory 2Gi -- go test ./...")]
    Run(jobs::Run),
    /// List compute jobs.
    Jobs,
    /// List execution nodes and capabilities.
    Nodes,
    /// Wait for a job and return its exit code. Ctrl+C detaches.
    Wait { id: String },
    /// Wait for a service state, reporting degraded workloads.
    WaitApp(monitor::WaitApp),
    /// Inspect an app, an active compute node or a workload.
    #[command(subcommand)]
    Describe(monitor::Describe),
    /// List recent events.
    Events,
    /// Poll resources and print one JSON snapshot per line.
    Watch(monitor::Watch),
    /// Check cluster health and report degraded services.
    Health,
    /// Inspect the control plane host.
    Hostinfo,
    /// Import a supported Compose file to the orch data model.
    #[command(subcommand)]
    Compose(Compose),
    /// Request cancellation.
    Cancel { id: String },
    /// Read job output or the last lines of an app workload.
    Logs {
        /// Job ID, or app name with --workload.
        id: String,
        #[arg(long, conflicts_with = "offset")]
        workload: Option<String>,
        #[arg(long, default_value_t = 100)]
        tail: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Verify and extract job outputs into a new directory.
    Artifacts {
        id: String,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Inspect server runtime and scheduling diagnostics.
    Diagnostics,
    /// Check whether the control plane is ready.
    Ready(monitor::Ready),
    /// Show the available service runtimes.
    Runtimes,
    /// Inspect or change the cluster membership.
    #[command(subcommand)]
    Raft(Raft),
    /// Inspect discovered peers.
    #[command(subcommand)]
    Gossip(Gossip),
    /// Inspect a resource or list.
    #[command(subcommand)]
    Get(Resource),
    /// Manage DNS settings on this machine.
    HostDns(orch_hostdns::HostDns),
    /// Print the normalized manifest locally, including configured environment values.
    #[command(alias = "render")]
    Parse(FileInput),
    /// Validate a manifest locally without contacting the control plane.
    Validate(FileInput),
    /// Deploy a YAML, JSON, .orch or Compose manifest.
    Apply(FileInput),
    /// Manage a service stack.
    #[command(subcommand)]
    Stack(Stack),
    #[command(flatten)]
    App(Action),
}

#[derive(Subcommand)]
pub(crate) enum Compose {
    Import(FileInput),
}

#[derive(Subcommand)]
pub(crate) enum Raft {
    Status,
    Members,
    AddVoter { id: u64 },
    RemoveVoter { id: u64 },
}

#[derive(Subcommand)]
pub(crate) enum Gossip {
    Members,
}

#[derive(Subcommand)]
pub(crate) enum Stack {
    #[command(alias = "update")]
    Apply(FileInput),
    List,
    History {
        name: String,
    },
    #[command(flatten)]
    Action(Action),
}

#[derive(Args)]
pub(crate) struct FileInput {
    #[arg(short, long)]
    file: PathBuf,
    /// Supply a non-secret manifest variable. Repeat for multiple variables.
    #[arg(long = "var", value_name = "NAME=VALUE")]
    variables: Vec<String>,
}

impl FileInput {
    pub(crate) fn load(self) -> Result<orch_manifest::App> {
        let mut vars = std::collections::BTreeMap::new();
        for item in self.variables {
            let (key, value) = item
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("--var requires NAME=VALUE"))?;
            ensure!(
                key.as_bytes()
                    .first()
                    .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
                    && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
                "invalid --var name"
            );
            ensure!(
                vars.insert(key.to_owned(), value.to_owned()).is_none(),
                "duplicate --var name {key}"
            );
        }
        orch_manifest::load_with(&self.file, &vars).map_err(anyhow::Error::msg)
    }
}

#[derive(Subcommand)]
pub(crate) enum Resource {
    ServiceNodes,
    Jobs,
    Job { id: String },
    Nodes,
    Apps,
    App { name: String },
    Workloads,
    Volumes,
    Assignments,
    Runtimes,
    Revisions { name: String },
    Workload { app: String, workload: String },
    Routes,
}

#[derive(Args)]
pub(crate) struct Scope {
    pub(crate) name: String,
    /// Limit the operation to one workload in this app.
    #[arg(long)]
    pub(crate) workload: Option<String>,
}

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Show the state of an app.
    Status {
        name: String,
    },
    Start(Scope),
    Stop(Scope),
    Restart(Scope),
    Delete {
        name: String,
    },
    Rollback {
        name: String,
    },
    Migrate {
        #[command(flatten)]
        scope: Scope,
        #[arg(long)]
        to: String,
    },
    Failover {
        #[command(flatten)]
        scope: Scope,
        #[arg(long)]
        to: Option<String>,
    },
    Rebalance(Scope),
}

#[cfg(test)]
mod tests;
