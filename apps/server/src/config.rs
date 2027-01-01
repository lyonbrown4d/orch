//! Resolve startup options once, before creating any storage or opening sockets.
mod capacity;
mod cli;
mod sources;
#[cfg(test)]
mod tests;
mod validation;
pub(crate) use validation::check_url;

use anyhow::Result;
use clap::Parser;
use cli::Cli;
use serde::Deserialize;
use sources::resolve;
use std::{collections::BTreeMap, env, net::SocketAddr, path::PathBuf};

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    pub token: String,
    pub worker_token: Option<String>,
    pub admin_token: Option<String>,
    pub worker_only: bool,
    pub controller: Option<String>,
    pub local_worker: bool,
    pub node: String,
    pub cpu: u32,
    pub memory_mb: u64,
    pub concurrency: usize,
    pub toolchains: Vec<String>,
    pub dns: Option<SocketAddr>,
    pub dns_zone: String,
    pub ingress: Option<SocketAddr>,
    pub ingress_http: Vec<SocketAddr>,
    pub ingress_https: Vec<SocketAddr>,
    pub public_url: Option<String>,
    // Broadcasting the control API is explicit per invocation.
    #[serde(skip)]
    pub advertise: bool,
    pub gossip: Option<SocketAddr>,
    pub gossip_advertise: Option<SocketAddr>,
    pub gossip_secret: Option<String>,
    pub gossip_auto_join: bool,
    pub seeds: Vec<SocketAddr>,
    pub raft: Option<PathBuf>,
    pub storage: Option<PathBuf>,
    pub controllers: BTreeMap<u64, String>,
    pub service_peers: BTreeMap<String, String>,
    pub providers: BTreeMap<String, String>,
    pub allow_remote: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: ([127, 0, 0, 1], 17443).into(),
            data_dir: ".orch".into(),
            token: String::new(),
            worker_token: None,
            admin_token: None,
            worker_only: false,
            controller: None,
            local_worker: false,
            node: env::var("COMPUTERNAME")
                .or_else(|_| env::var("HOSTNAME"))
                .unwrap_or_else(|_| "local".into()),
            cpu: std::thread::available_parallelism().map_or(1, |v| v.get() as u32),
            memory_mb: 2048,
            concurrency: 1,
            toolchains: vec![],
            dns: None,
            dns_zone: "orch".into(),
            ingress: None,
            ingress_http: vec![],
            ingress_https: vec![],
            public_url: None,
            advertise: false,
            gossip: None,
            gossip_advertise: None,
            gossip_secret: None,
            gossip_auto_join: false,
            seeds: vec![],
            raft: None,
            storage: None,
            controllers: BTreeMap::new(),
            service_peers: BTreeMap::new(),
            providers: BTreeMap::new(),
            allow_remote: false,
        }
    }
}

pub fn load() -> Result<Config> {
    let vars = env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.to_str()?.to_ascii_uppercase();
            key.starts_with("ORCH_")
                .then_some((key, value.into_string().ok()?))
        })
        .collect();
    resolve(Cli::parse(), &vars)
}
