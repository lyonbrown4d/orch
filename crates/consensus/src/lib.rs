//! Durable leader-only control-plane store. Raft traffic uses its own authenticated
//! listener. Put non-local peer addresses on an encrypted, isolated network.
mod rpc;
mod store;

use openraft::{BasicNode, Raft, storage::Adaptor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Cursor,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Mutex, time::timeout};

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

    fn validate(&self) -> Result<(), String> {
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

#[derive(Clone, Serialize, Deserialize)]
struct CompareExchange {
    key: String,
    expected: Option<[u8; 32]>,
    value: String,
}

impl std::fmt::Debug for CompareExchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompareExchange")
            .field("value_bytes", &self.value.len())
            .finish_non_exhaustive()
    }
}

fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

openraft::declare_raft_types!(Types: D = CompareExchange, R = bool, SnapshotData = Cursor<Vec<u8>>);
type Engine = Raft<Types>;

#[derive(Clone)]
pub struct Kv(Arc<Inner>);

struct Inner {
    id: u64,
    raft: Engine,
    store: store::Store,
    peers: BTreeMap<u64, SocketAddr>,
    server: Option<tokio::task::JoinHandle<()>>,
    membership: Mutex<()>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(task) = self.server.take() {
            task.abort();
        }
    }
}

async fn bounded<T, E: std::fmt::Display>(
    op: impl Future<Output = Result<T, E>>,
) -> Result<T, String> {
    timeout(Duration::from_secs(10), op)
        .await
        .map_err(|_| "Raft deadline exceeded, check leader and quorum before retrying".to_owned())?
        .map_err(|err| err.to_string())
}

impl Kv {
    pub async fn open(config: Config) -> Result<Self, String> {
        config.validate()?;
        let id = config.id;
        let addr = config.peers.get(&id);
        let listener = match addr {
            Some(addr) => Some(
                tokio::net::TcpListener::bind(addr)
                    .await
                    .map_err(|e| format!("Raft bind {addr}: {e}"))?,
            ),
            None => None,
        };
        let dir = config.dir;
        let standalone = listener.is_none();
        let store = tokio::task::spawn_blocking(move || store::Store::open(dir, id, standalone))
            .await
            .map_err(|err| err.to_string())??;
        let (logs, state) = Adaptor::<Types, _>::new(store.clone());
        let raft_config = openraft::Config {
            cluster_name: "orch".to_owned(),
            heartbeat_interval: 300,
            election_timeout_min: 1200,
            election_timeout_max: 2400,
            max_payload_entries: 1,
            snapshot_policy: openraft::SnapshotPolicy::LogsSinceLast(256),
            max_in_snapshot_log_to_keep: 32,
            purge_batch_size: 16,
            ..Default::default()
        }
        .validate()
        .map_err(|e| e.to_string())?;
        let network = rpc::Network::new(config.peers.clone(), config.token.clone())?;
        let raft = Engine::new(id, Arc::new(raft_config), network, logs, state)
            .await
            .map_err(|e| e.to_string())?;
        let server = listener.map(|l| rpc::listen(l, raft.clone(), config.token, id));
        let this = Self(Arc::new(Inner {
            id,
            raft,
            store,
            peers: config.peers,
            server,
            membership: Mutex::new(()),
        }));
        if (standalone || config.bootstrap) && !bounded(this.0.raft.is_initialized()).await? {
            let members = if standalone {
                BTreeMap::from([(id, BasicNode::new("local"))])
            } else {
                this.0
                    .peers
                    .iter()
                    .map(|(&peer, addr)| (peer, BasicNode::new(addr.to_string())))
                    .collect()
            };
            bounded(this.0.raft.initialize(members)).await?;
        }
        if standalone {
            bounded(
                this.0
                    .raft
                    .wait(Some(Duration::from_secs(8)))
                    .current_leader(id, "startup"),
            )
            .await?;
        }
        Ok(this)
    }

    pub fn id(&self) -> u64 {
        self.0.id
    }
    pub fn peer_addr(&self, id: u64) -> Option<SocketAddr> {
        self.0.peers.get(&id).copied()
    }
    pub fn leader(&self) -> Option<u64> {
        self.0.raft.metrics().borrow().current_leader
    }
    pub fn members(&self) -> BTreeSet<u64> {
        self.0
            .raft
            .metrics()
            .borrow()
            .membership_config
            .voter_ids()
            .collect()
    }
    pub async fn get(&self, key: &str) -> Result<Option<String>, String> {
        bounded(self.0.raft.ensure_linearizable()).await?;
        self.get_local(key).await
    }
    /// Stale read for local routing only. Never authorize writes from this view.
    pub async fn get_local(&self, key: &str) -> Result<Option<String>, String> {
        self.0.store.value(key.to_owned()).await
    }
    /// A timeout is indeterminate. Re-read the key before issuing another mutation.
    pub async fn replace(
        &self,
        key: &str,
        expected: Option<String>,
        value: String,
    ) -> Result<bool, String> {
        if key.len() > 4096 || value.len() > 48 * 1024 * 1024 {
            return Err("Raft key or value exceeds storage limit".into());
        }
        let cmd = CompareExchange {
            key: key.to_owned(),
            expected: expected.as_deref().map(digest),
            value,
        };
        Ok(bounded(self.0.raft.client_write(cmd)).await?.data)
    }
    pub async fn add_voter(&self, id: u64) -> Result<(), String> {
        let _guard = self.0.membership.lock().await;
        let address = self
            .0
            .peers
            .get(&id)
            .ok_or("peer is not in the configured address book")?;
        bounded(self.0.raft.ensure_linearizable()).await?;
        let mut members = self.members();
        if members.insert(id) {
            bounded(
                self.0
                    .raft
                    .add_learner(id, BasicNode::new(address.to_string()), true),
            )
            .await?;
            bounded(self.0.raft.change_membership(members, false)).await?;
        }
        Ok(())
    }
    pub async fn remove_voter(&self, id: u64) -> Result<(), String> {
        let _guard = self.0.membership.lock().await;
        bounded(self.0.raft.ensure_linearizable()).await?;
        let mut members = self.members();
        if !members.remove(&id) {
            return Err("not a current voter".into());
        }
        if members.is_empty() {
            return Err("cannot remove last voter".into());
        }
        bounded(self.0.raft.change_membership(members, false)).await?;
        Ok(())
    }
    pub async fn shutdown(&self) -> Result<(), String> {
        if let Some(server) = &self.0.server {
            server.abort();
        }
        self.0.raft.shutdown().await.map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openraft::{RaftSnapshotBuilder, RaftStorage};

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

    #[tokio::test]
    async fn committed_cas_survives_restart_and_snapshot_install() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::single(dir.path());
        let kv = Kv::open(cfg.clone()).await.unwrap();
        assert_eq!(kv.leader(), Some(1));
        assert_eq!(kv.get("app").await.unwrap(), None);
        assert!(kv.replace("app", None, "v1".into()).await.unwrap());
        let (a, b) = tokio::join!(
            kv.replace("app", Some("v1".into()), "v2".into()),
            kv.replace("app", Some("v1".into()), "v3".into())
        );
        let won = a.unwrap();
        assert_ne!(won, b.unwrap());
        let expected = Some(String::from(if won { "v2" } else { "v3" }));
        assert_eq!(kv.get("app").await.unwrap(), expected);
        assert!(kv.remove_voter(1).await.is_err());
        let snap = kv.0.store.clone().build_snapshot().await.unwrap();
        let copy = tempfile::tempdir().unwrap();
        let mut follower = store::Store::open(copy.path().into(), 2, false).unwrap();
        follower
            .install_snapshot(&snap.meta, snap.snapshot)
            .await
            .unwrap();
        assert_eq!(follower.value("app".into()).await.unwrap(), expected);
        assert_eq!(
            follower.last_applied_state().await.unwrap().0,
            snap.meta.last_log_id
        );
        kv.shutdown().await.unwrap();
        drop(kv);
        let restarted = Kv::open(cfg).await.unwrap();
        assert_eq!(restarted.get("app").await.unwrap(), expected);
        restarted.shutdown().await.unwrap();
    }
}
