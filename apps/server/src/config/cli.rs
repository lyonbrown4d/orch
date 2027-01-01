//! Clap overrides remain optional so omitted arguments leave earlier layers intact.
use clap::Parser;
use serde::Serialize;
use std::{net::SocketAddr, path::PathBuf};

#[derive(Parser, Serialize)]
#[command(
    name = "orch-server",
    version,
    about = "Run the orch control plane or an isolated compute worker"
)]
pub(super) struct Cli {
    /// YAML, JSON or TOML configuration file.
    #[arg(long, visible_alias = "conf")]
    #[serde(skip)]
    pub(super) config: Option<PathBuf>,
    /// HTTP API listen address. Defaults to 127.0.0.1:17443.
    #[arg(long)]
    bind: Option<SocketAddr>,
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Client bearer token. Prefer ORCH_TOKEN.
    #[arg(long)]
    token: Option<String>,
    /// Worker credential. Prefer ORCH_WORKER_TOKEN.
    #[arg(long)]
    worker_token: Option<String>,
    /// Privileged credential. Prefer ORCH_ADMIN_TOKEN.
    #[arg(long)]
    admin_token: Option<String>,
    /// Pull compute jobs without serving the API.
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    worker_only: Option<bool>,
    /// Controller base URL for workers.
    #[arg(long)]
    controller: Option<String>,
    /// Run a compute worker alongside the control plane.
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    local_worker: Option<bool>,
    #[arg(long)]
    node: Option<String>,
    #[arg(long)]
    cpu: Option<u32>,
    #[arg(long)]
    memory_mb: Option<u64>,
    #[arg(long)]
    concurrency: Option<usize>,
    #[arg(
        long = "toolchain",
        visible_alias = "toolchains",
        value_delimiter = ','
    )]
    toolchains: Option<Vec<String>>,
    #[arg(long)]
    dns: Option<SocketAddr>,
    #[arg(long)]
    ingress: Option<SocketAddr>,
    #[arg(long)]
    public_url: Option<String>,
    #[arg(long)]
    gossip: Option<SocketAddr>,
    #[arg(long)]
    gossip_advertise: Option<SocketAddr>,
    #[arg(long)]
    gossip_secret: Option<String>,
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    gossip_auto_join: Option<bool>,
    #[arg(long = "seed", visible_alias = "seeds", value_delimiter = ',')]
    seeds: Option<Vec<SocketAddr>>,
    /// JSON Raft configuration path.
    #[arg(long)]
    raft: Option<PathBuf>,
    #[arg(long = "raft-controller", value_name = "ID=URL", value_delimiter = ',')]
    controllers: Option<Vec<String>>,
    #[arg(long = "service-peer", value_name = "NODE=URL", value_delimiter = ',')]
    service_peers: Option<Vec<String>>,
    /// Service driver policies. Repeat to configure multiple runtimes.
    #[arg(
        long = "provider",
        value_name = "RUNTIME=auto|required|disabled",
        value_delimiter = ','
    )]
    providers: Option<Vec<String>>,
    /// Permit binding listeners outside loopback.
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    allow_remote: Option<bool>,
}
