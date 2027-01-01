//! Static membership for a storage node. Validate before touching the store or network.
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, ensure};
use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, Visitor},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fmt, fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub node: String,
    pub bind: SocketAddr,
    #[serde(deserialize_with = "unique_peers")]
    pub peers: BTreeMap<String, SocketAddr>,
    #[serde(default = "environment_secret")]
    pub secret: String,
    pub capacity: u64,
    pub replicas: usize,
    #[serde(default)]
    pub dir: PathBuf,
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
    #[serde(default = "default_gc_grace")]
    pub gc_grace_secs: u64,
}

fn environment_secret() -> String {
    env::var("ORCH_STORAGE_SECRET").unwrap_or_default()
}

fn default_interval() -> u64 {
    30
}

fn default_gc_grace() -> u64 {
    3600
}

// Deserializing a map directly can silently replace an earlier peer with the same name.
fn unique_peers<'de, D: Deserializer<'de>>(
    de: D,
) -> Result<BTreeMap<String, SocketAddr>, D::Error> {
    struct Peers;

    impl<'de> Visitor<'de> for Peers {
        type Value = BTreeMap<String, SocketAddr>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map of storage nodes to addresses")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut peers = BTreeMap::new();
            while let Some((node, addr)) = map.next_entry()? {
                if peers.insert(node, addr).is_some() {
                    return Err(A::Error::custom("duplicate storage node"));
                }
            }
            Ok(peers)
        }
    }

    de.deserialize_map(Peers)
}

impl Config {
    pub fn load(path: &Path, data_dir: &Path, allow_remote: bool) -> Result<Self> {
        let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        // Parser diagnostics may quote the document, including the shared secret.
        let mut config: Self = match ext.as_str() {
            "json" => serde_json::from_str(&raw).ok(),
            "toml" => toml::from_str(&raw).ok(),
            "yaml" | "yml" => serde_yaml::from_str(&raw).ok(),
            _ => bail!("use a .yaml, .yml, .json or .toml storage configuration file"),
        }
        .with_context(|| format!("invalid storage configuration in {}", path.display()))?;
        if config.dir.as_os_str().is_empty() {
            config.dir = data_dir.join("storage");
        }
        config.validate(allow_remote)?;
        Ok(config)
    }

    pub fn validate(&self, allow_remote: bool) -> Result<()> {
        ensure!(
            self.secret.len() >= 32 && self.secret.bytes().all(|b| b.is_ascii_graphic()),
            "storage secret or ORCH_STORAGE_SECRET must contain at least 32 visible ASCII bytes"
        );
        ensure!(!self.dir.as_os_str().is_empty(), "storage dir is empty");
        ensure!(self.capacity > 0, "storage capacity must be positive");
        ensure!(
            (1..=self.peers.len()).contains(&self.replicas),
            "storage replicas must be between 1 and the number of peers"
        );
        ensure!(
            self.interval_secs >= 5,
            "storage interval_secs must be at least 5"
        );
        ensure!(
            self.gc_grace_secs >= 30,
            "storage gc_grace_secs must be at least 30"
        );
        ensure!(
            self.peers.get(&self.node) == Some(&self.bind),
            "storage peers must include the local node at its bind address"
        );
        let mut endpoints = BTreeSet::new();
        for (name, addr) in &self.peers {
            ensure!(
                !matches!(name.as_str(), "" | "." | "..")
                    && name.len() <= 128
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
                "invalid storage node name"
            );
            let ip = addr.ip().to_canonical();
            let unicast = match ip {
                IpAddr::V4(v4) => (1..224).contains(&v4.octets()[0]),
                IpAddr::V6(v6) => !v6.is_unspecified() && !v6.is_multicast(),
            };
            ensure!(
                unicast && addr.port() != 0,
                "invalid storage address for {name}"
            );
            ensure!(
                allow_remote || ip.is_loopback(),
                "storage address {addr} requires explicit allow_remote"
            );
            ensure!(
                endpoints.insert((ip, addr.port())),
                "duplicate storage address {addr}"
            );
        }
        Ok(())
    }
}
