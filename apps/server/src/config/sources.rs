//! Resolve file, environment, then CLI overrides with a single final typed decode.
use super::{Config, cli::Cli};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, fs, path::Path};

pub(super) fn parse_document(path: &Path, raw: &str) -> Result<Map<String, Value>> {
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
        "toolchains" | "seeds" | "service_peers" | "controllers" | "providers" | "ingress_http"
        | "ingress_https" => {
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

pub(super) fn resolve(cli: Cli, env_vars: &BTreeMap<String, String>) -> Result<Config> {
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
    if settings.get("local_worker").and_then(Value::as_bool) == Some(true) {
        super::capacity::local_defaults(&mut settings)?;
    }
    let mut cfg: Config =
        serde_json::from_value(Value::Object(settings)).context("decode server configuration")?;
    cfg.advertise = cli.advertise;
    cfg.dns_zone = orch_network::normalize_zone(&cfg.dns_zone).map_err(anyhow::Error::msg)?;
    cfg.validate()?;
    Ok(cfg)
}
