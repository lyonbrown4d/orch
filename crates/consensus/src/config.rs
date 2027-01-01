use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::PathBuf,
};
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub dir: PathBuf,
    pub id: u64,
    #[serde(default)]
    pub peers: BTreeMap<u64, SocketAddr>,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub bootstrap: bool,
}

impl Config {
    pub fn single(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            id: 1,
            peers: BTreeMap::new(),
            token: String::new(),
            bootstrap: true,
        }
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        if self.id == 0 || self.peers.contains_key(&0) {
            return Err("Raft peer IDs must be positive".into());
        }
        if self.peers.is_empty() {
            return Ok(());
        }
        if !self.peers.contains_key(&self.id)
            || self.peers.values().collect::<BTreeSet<_>>().len() != self.peers.len()
            || self
                .peers
                .values()
                .any(|a| a.port() == 0 || a.ip().is_unspecified())
        {
            return Err(
                "Raft requires distinct reachable peer addresses including this node".into(),
            );
        }
        if self.token.len() < 32 || !self.token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(
                "configure a dedicated Raft token of at least 32 printable non-space ASCII bytes"
                    .into(),
            );
        }
        if self.bootstrap && self.peers.keys().next() != Some(&self.id) {
            return Err("only the lowest peer ID can bootstrap a new cluster".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Config;
    #[test]
    fn cluster_requires_dedicated_credentials_and_single_bootstrapper() {
        let mut cfg = Config::single("test");
        cfg.peers.insert(1, "127.0.0.1:7801".parse().unwrap());
        cfg.peers.insert(2, "127.0.0.1:7802".parse().unwrap());
        assert!(cfg.validate().is_err());
        cfg.token = "x".repeat(32);
        assert!(cfg.validate().is_ok());
        cfg.id = 2;
        assert!(cfg.validate().is_err());
        cfg.bootstrap = false;
        assert!(cfg.validate().is_ok());
    }
}
