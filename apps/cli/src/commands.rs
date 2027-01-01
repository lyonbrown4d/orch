use crate::{jobs, monitor};
use anyhow::{Result, ensure};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "orch",
    version = option_env!("ORCH_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
    about = "Run distributed jobs and manage services",
    after_help = "Set ORCH_TOKEN for compute and ORCH_ADMIN_TOKEN for administration. ORCH_CA_FILE accepts a PEM bundle for a private CA. Use 'orch run -- PROGRAM [ARGS]...' to verify the current workspace."
)]
pub(crate) struct Cli {
    /// Control plane origin or full API base URL. Defaults to http://127.0.0.1:17443 for API commands.
    #[arg(long, env = "ORCH_SERVER", global = true)]
    pub(crate) server: Option<String>,

    /// Select a service namespace. Lists include all namespaces if omitted.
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
    /// Discover a controller or start a native compute worker.
    #[command(subcommand)]
    Worker(crate::worker::Worker),
    /// Save, retrieve and execute pinned workspace snapshots.
    #[command(subcommand)]
    Workspace(crate::workspaces::Workspace),
    /// Submit and monitor parallel checks against one snapshot.
    #[command(subcommand)]
    Group(crate::groups::Group),
    /// Inspect available compute slots, node load and queue pressure.
    Pool(crate::pool::Options),
    /// Serve compute tools over MCP stdio for a fixed project directory.
    Mcp(crate::mcp::Options),
    /// Submit an immutable snapshot, and stream logs unless detached.
    #[command(after_help = "Example: orch run --os linux --memory 2Gi -- go test ./...")]
    Run(jobs::Run),
    /// List compute jobs.
    Jobs(jobs::Page),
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
    /// Release an Unknown job's reservation after verifying the process has stopped (admin).
    ConfirmStopped {
        id: String,
        #[arg(long)]
        node: String,
        #[arg(long)]
        reason: String,
        /// Confirm that this attempt cannot still be executing.
        #[arg(long, required = true)]
        confirmed: bool,
    },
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
    /// Inspect or repair distributed storage (cluster admin).
    #[command(subcommand)]
    Storage(crate::storage::Storage),
    /// Manage cluster-wide versioned snapshot volumes (cluster admin).
    #[command(subcommand)]
    Volume(crate::storage::Volume),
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
    /// Inspect the local term, leader, applied index and quorum acknowledgement.
    Status,
    /// List voters, learners and approved candidates with their addresses.
    Members,
    /// Approve a controller and promote it once its log catches up.
    AddVoter {
        id: u64,
        /// Trusted Raft IP:port. Required when adding an unknown controller.
        #[arg(long)]
        address: Option<std::net::SocketAddr>,
        /// Trusted API origin used by followers after a leadership change.
        #[arg(long)]
        api_url: Option<String>,
        /// Record approval and wait for gossip or a later manual promotion.
        #[arg(long)]
        authorize_only: bool,
    },
    /// Revoke automatic admission and remove the voter, learner or candidate.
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
    Jobs(jobs::Page),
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
    /// Limit the operation to these workloads. Repeat for a single batch.
    #[arg(long)]
    pub(crate) workload: Vec<String>,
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
