//! Resolve startup options once, before creating any storage or opening sockets.
use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};
use url::{Host, Url};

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
    pub ingress: Option<SocketAddr>,
    pub public_url: Option<String>,
    pub gossip: Option<SocketAddr>,
    pub gossip_advertise: Option<SocketAddr>,
    pub gossip_secret: Option<String>,
    pub gossip_auto_join: bool,
    pub seeds: Vec<SocketAddr>,
    pub raft: Option<PathBuf>,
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
            ingress: None,
            public_url: None,
            gossip: None,
            gossip_advertise: None,
            gossip_secret: None,
            gossip_auto_join: false,
            seeds: vec![],
            raft: None,
            controllers: BTreeMap::new(),
            service_peers: BTreeMap::new(),
            providers: BTreeMap::new(),
            allow_remote: false,
        }
    }
}

#[derive(Parser, Serialize)]
#[command(
    name = "orch-server",
    version,
    about = "Run the orch control plane or an isolated compute worker"
)]
struct Cli {
    /// YAML, JSON or TOML configuration file.
    #[arg(long, visible_alias = "conf")]
    #[serde(skip)]
    config: Option<PathBuf>,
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

fn parse_document(path: &Path, raw: &str) -> Result<Map<String, Value>> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let v: Value = match ext.as_str() {
        "yaml" | "yml" => serde_yaml::from_str(raw).map_err(|_| anyhow::anyhow!("invalid YAML"))?,
        "json" => serde_json::from_str(raw)?,
        "toml" => toml::from_str(raw).map_err(|_| anyhow::anyhow!("invalid TOML"))?,
        _ => bail!("use a .yaml, .yml, .json or .toml configuration file"),
    };
    let Value::Object(obj) = v else {
        bail!("server config must be an object")
    };
    Ok(obj)
}

fn parse_pairs(entries: &[Value]) -> Result<Value> {
    let mut out = Map::new();
    for entry in entries {
        let (id, value) = entry
            .as_str()
            .and_then(|s| s.split_once('='))
            .context("expected key=value")?;
        ensure!(
            !id.trim().is_empty() && out.insert(id.trim().into(), value.trim().into()).is_none(),
            "missing or duplicate configuration key"
        );
    }
    Ok(Value::Object(out))
}

fn from_env(key: &str, value: &str) -> Result<Value> {
    Ok(match key {
        "worker_only" | "local_worker" | "gossip_auto_join" | "allow_remote" => {
            Value::Bool(match value.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => bail!("expected boolean"),
            })
        }
        "cpu" | "memory_mb" | "concurrency" => Value::from(value.trim().parse::<u64>()?),
        "toolchains" | "seeds" | "service_peers" | "controllers" | "providers" => {
            let entries = value
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Value::from)
                .collect();
            Value::Array(entries)
        }
        _ => Value::String(value.into()),
    })
}

fn resolve(cli: Cli, env_vars: &BTreeMap<String, String>) -> Result<Config> {
    let path = cli
        .config
        .as_deref()
        .or_else(|| env_vars.get("ORCH_CONFIG").map(Path::new));
    let mut settings = match path {
        Some(path) => parse_document(
            path,
            &fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?,
        )
        .with_context(|| format!("parse {}", path.display()))?,
        None => Map::new(),
    };
    let Value::Object(options) = serde_json::to_value(&cli)? else {
        unreachable!()
    };
    for (key, flag) in options {
        let upper = key.to_ascii_uppercase();
        let nested = match key.as_str() {
            "bind" => "HTTP__BIND".to_owned(),
            "providers" => "RUNTIME__PROVIDERS".to_owned(),
            "token" | "admin_token" | "worker_token" => format!("AUTH__{upper}"),
            "cpu" | "memory_mb" | "concurrency" | "toolchains" | "controller" => {
                format!("WORKER__{upper}")
            }
            "gossip" => "GOSSIP__BIND".to_owned(),
            "seeds" => "GOSSIP__SEEDS".to_owned(),
            "gossip_advertise" | "gossip_secret" | "gossip_auto_join" => {
                upper.replacen('_', "__", 1)
            }
            _ => upper.clone(),
        };
        let field = if !flag.is_null() {
            flag
        } else if let Some(value) = [
            format!("ORCH__{nested}"),
            format!("ORCH__{upper}"),
            format!("ORCH_{upper}"),
        ]
        .iter()
        .find_map(|name| env_vars.get(name))
        {
            from_env(&key, value).with_context(|| format!("invalid ORCH_{upper}"))?
        } else {
            continue;
        };
        let field = match (key.as_str(), &field) {
            ("controllers" | "service_peers" | "providers", Value::Array(values)) => {
                parse_pairs(values)?
            }
            _ => field,
        };
        settings.insert(key, field);
    }
    let cfg: Config =
        serde_json::from_value(Value::Object(settings)).context("decode server configuration")?;
    cfg.validate()?;
    Ok(cfg)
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

fn check_url(value: &str) -> Result<()> {
    let url = Url::parse(value)?;
    let local = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain("localhost")) => true,
        _ => false,
    };
    ensure!(
        url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/"
            && (url.scheme() == "https" || (url.scheme() == "http" && local)),
        "expected a base HTTPS URL (HTTP is limited to loopback)"
    );
    Ok(())
}

impl Config {
    fn validate(&self) -> Result<()> {
        let valid_name = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        ensure!(valid_name(&self.node), "invalid node name");
        ensure!(!self.data_dir.as_os_str().is_empty(), "data_dir is empty");
        ensure!(
            self.cpu > 0 && self.memory_mb > 0 && self.concurrency > 0,
            "worker capacity must be positive"
        );
        ensure!(
            self.toolchains.iter().all(|s| !s.trim().is_empty()),
            "empty toolchain"
        );
        if self.worker_only {
            ensure!(
                self.controller.is_some() && self.worker_token.is_some(),
                "worker-only requires controller and ORCH_WORKER_TOKEN"
            );
            ensure!(
                !self.local_worker
                    && self.raft.is_none()
                    && self.gossip.is_none()
                    && self.dns.is_none()
                    && self.ingress.is_none()
                    && self.service_peers.is_empty(),
                "worker-only cannot serve control plane features"
            );
        } else {
            ensure!(!self.token.is_empty(), "set ORCH_TOKEN for the API");
            ensure!(
                self.bind.ip().is_loopback() || self.admin_token.is_some(),
                "a non-loopback API listener requires ORCH_ADMIN_TOKEN"
            );
        }
        let mut credentials = Vec::new();
        for key in [
            (!self.token.is_empty()).then_some(&self.token),
            self.admin_token.as_ref(),
            self.worker_token.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            ensure!(
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()),
                "tokens must contain visible ASCII without whitespace"
            );
            ensure!(
                !credentials.contains(&key),
                "worker, admin and client credentials must be distinct"
            );
            credentials.push(key);
        }
        if !self.service_peers.is_empty() {
            ensure!(
                self.admin_token.is_some(),
                "service_peers require ORCH_ADMIN_TOKEN"
            );
            ensure!(
                self.service_peers
                    .keys()
                    .all(|v| valid_name(v) && v != &self.node),
                "invalid service peer name or self-reference"
            );
        }
        for url in self
            .controller
            .iter()
            .chain(self.public_url.iter())
            .chain(self.controllers.values())
            .chain(self.service_peers.values())
        {
            check_url(url)?;
        }
        for addr in [Some(self.bind), self.dns, self.ingress, self.gossip]
            .into_iter()
            .flatten()
        {
            ensure!(
                self.allow_remote || addr.ip().is_loopback(),
                "listener {addr} requires explicit allow_remote"
            );
        }
        if self.gossip.is_some() {
            ensure!(
                self.gossip_secret.as_ref().is_some_and(|s| s.len() == 32),
                "ORCH_GOSSIP_SECRET must be exactly 32 bytes"
            );
        } else {
            ensure!(
                !self.gossip_auto_join && self.gossip_advertise.is_none() && self.seeds.is_empty(),
                "gossip options require a gossip listener"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], vars: &[(&str, &str)]) -> Result<Config> {
        let cli = Cli::try_parse_from(std::iter::once("orch-server").chain(args.iter().copied()))?;
        let mut vars: BTreeMap<_, _> = vars
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        vars.entry("ORCH_NODE".into())
            .or_insert_with(|| "test-node".into());
        resolve(cli, &vars)
    }

    #[test]
    fn cli_overrides_the_provider_map() {
        let cfg = parse(
            &["--provider", "process=disabled,docker=required"],
            &[
                ("ORCH_TOKEN", "test"),
                ("ORCH__RUNTIME__PROVIDERS", "process=auto,systemd=disabled"),
            ],
        )
        .unwrap();
        assert_eq!(cfg.providers.len(), 2);
        assert_eq!(cfg.providers["process"], "disabled");
        assert_eq!(cfg.providers["docker"], "required");
    }

    #[test]
    fn file_env_and_cli_have_deterministic_precedence() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/server.yaml");
        let cfg = parse(
            &[
                "--config",
                path.to_str().unwrap(),
                "--concurrency",
                "5",
                "--allow-remote=false",
            ],
            &[
                ("ORCH_TOKEN", "client"),
                ("ORCH_CONCURRENCY", "2"),
                ("ORCH__WORKER__CONCURRENCY", "3"),
                ("ORCH_MEMORY_MB", "1"),
                ("ORCH__WORKER__MEMORY_MB", "1024"),
                ("ORCH_ALLOW_REMOTE", "true"),
            ],
        )
        .unwrap();
        assert_eq!(cfg.memory_mb, 1024);
        assert_eq!(cfg.concurrency, 5);
        assert!(!cfg.allow_remote);
        assert_eq!(cfg.bind, "127.0.0.1:17443".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn reject_unsafe_defaults_and_mistyped_settings() {
        assert!(parse(&[], &[]).is_err());
        let auth = [("ORCH_TOKEN", "client")];
        assert!(parse(&["--bind", "0.0.0.0:17443"], &auth).is_err());
        assert!(parse(&["--bind", "0.0.0.0:17443", "--allow-remote"], &auth).is_err());
        assert!(
            parse(
                &[
                    "--bind",
                    "0.0.0.0:17443",
                    "--allow-remote",
                    "--admin-token",
                    "admin"
                ],
                &auth
            )
            .is_ok()
        );
        assert!(parse(&["--worker-token", "client"], &auth).is_err());
        assert!(parse(&["--concurrency", "0"], &auth).is_err());
        assert!(parse(&["--gossip", "127.0.0.1:17946"], &auth).is_err());
        assert!(parse(&["--node", ".."], &auth).is_err());
        assert!(parse(&["--public-url", "http://example.org"], &auth).is_err());
        assert!(parse(&["--public-url", "https://user:pass@example.org"], &auth).is_err());
    }

    #[test]
    fn json_and_toml_accept_mapping_keys() {
        for (name, content) in [
            (
                "server.json",
                r#"{"controllers":{"7":"https://control.example.org"}}"#,
            ),
            (
                "server.toml",
                "[controllers]\n7 = 'https://control.example.org'",
            ),
        ] {
            let obj = parse_document(Path::new(name), content).unwrap();
            let cfg: Config = serde_json::from_value(Value::Object(obj)).unwrap();
            assert_eq!(&cfg.controllers[&7], "https://control.example.org");
        }
    }

    #[test]
    fn worker_can_start_without_control_plane_credentials() {
        let worker = [
            ("ORCH__AUTH__WORKER_TOKEN", "worker"),
            ("ORCH_TOOLCHAINS", "go,rust"),
        ];
        let cfg = parse(
            &["--controller", "http://[::1]:17443", "--worker-only"],
            &worker,
        )
        .unwrap();
        assert!(cfg.token.is_empty());
        assert_eq!(cfg.toolchains, ["go", "rust"]);
        assert!(parse(&["--worker-only"], &worker).is_err());
    }

    #[test]
    fn peer_id_must_be_unique() {
        let auth = [("ORCH_TOKEN", "client"), ("ORCH_ADMIN_TOKEN", "admin")];
        let args = [
            "--service-peer",
            "peer=https://node.example.org",
            "--service-peer",
            "peer=https://alt.example.org",
        ];
        assert!(parse(&args, &auth).is_err());
        let cfg = parse(
            &[
                "--raft-controller",
                "1=https://server.example.org,2=https://server2.example.org",
            ],
            &auth,
        )
        .unwrap();
        assert_eq!(cfg.controllers.len(), 2);
        assert_eq!(cfg.controllers[&1], "https://server.example.org");
    }
}
