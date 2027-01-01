//! Advisory SWIM membership. Only the Raft leader can promote an authorized peer.
//! Discovery never bootstraps Raft, dispatches work or evicts a voter.
mod packets;
mod swim;

use foca::Identity;
use orch_consensus::Kv;
use packets::Packets;
use serde::{Deserialize, Serialize};
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use swim::serve;
use tokio::{net::UdpSocket, sync::watch, time};

pub struct Config {
    pub node: String,
    pub bind: SocketAddr,
    pub advertise: Option<SocketAddr>,
    pub seeds: Vec<String>,
    pub api_url: String,
    pub raft_addr: String,
    pub secret_key: String,
    pub auto_join_raft: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: u64,
    pub node: String,
    pub gossip_addr: SocketAddr,
    pub api_url: String,
    pub raft_addr: String,
    pub version: String,
    pub generation: u64,
    pub health: Health,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Health {
    Alive,
    Suspect,
    Down,
}

impl Identity for Member {
    type Addr = SocketAddr;

    fn renew(&self) -> Option<Self> {
        Some(Self {
            generation: self.generation.checked_add(1)?,
            ..self.clone()
        })
    }

    fn addr(&self) -> Self::Addr {
        self.gossip_addr
    }

    fn win_addr_conflict(&self, other: &Self) -> bool {
        (self.generation, self.id) > (other.generation, other.id)
    }
}

#[derive(Clone)]
pub struct Discovery {
    members: watch::Receiver<Vec<Member>>,
    // Dropping the last sender tells the network loop to announce departure.
    _lifetime: Arc<watch::Sender<()>>,
}

impl Discovery {
    pub async fn start(config: Config, kv: Kv) -> Result<Self, String> {
        let cipher = Packets::new(config.secret_key.as_bytes())?;
        let socket = UdpSocket::bind(config.bind)
            .await
            .map_err(|e| format!("gossip bind: {e}"))?;
        let gossip_addr = config
            .advertise
            .unwrap_or(socket.local_addr().map_err(|e| e.to_string())?);
        if gossip_addr.ip().is_unspecified()
            || gossip_addr.port() == 0
            || gossip_addr.ip().is_multicast()
        {
            return Err("gossip requires a concrete advertised address and port".into());
        }
        if config.api_url.len() > 180 || config.raft_addr.len() > 80 {
            return Err("gossip endpoint metadata too long".into());
        }
        if config.node.trim().is_empty() || config.node.len() > 80 {
            return Err("gossip requires a node name of 1 to 80 bytes".into());
        }
        let mut seeds = Vec::new();
        for entry in &config.seeds {
            let seed = entry
                .parse::<SocketAddr>()
                .map_err(|e| format!("invalid gossip seed {entry}: {e}"))?;
            if seed.ip().is_unspecified() || seed.ip().is_multicast() || seed.port() == 0 {
                return Err(format!("invalid gossip seed {seed}"));
            }
            if seed != gossip_addr && !seeds.contains(&seed) {
                seeds.push(seed);
            }
        }
        let local = Member {
            id: kv.id(),
            node: config.node,
            gossip_addr,
            api_url: config.api_url,
            raft_addr: config.raft_addr,
            version: env!("CARGO_PKG_VERSION").into(),
            generation: epoch_millis(),
            health: Health::Alive,
        };
        let (tx, members) = watch::channel(vec![local.clone()]);
        let (lifetime, stop) = watch::channel(());
        if config.auto_join_raft {
            tokio::spawn(promote(kv, members.clone(), stop.clone()));
        }
        tokio::spawn(serve(socket, cipher, local, seeds, tx, stop));
        Ok(Self {
            members,
            _lifetime: Arc::new(lifetime),
        })
    }

    pub async fn members(&self) -> Vec<Member> {
        self.members.borrow().clone()
    }
}

async fn promote(kv: Kv, members: watch::Receiver<Vec<Member>>, mut stop: watch::Receiver<()>) {
    let mut tick = time::interval(Duration::from_secs(5));
    let mut last_attempt = 0;
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tick.tick() => {}
        }
        if kv.leader() != Some(kv.id()) {
            continue;
        }
        let approved = match kv.approved_peers().await {
            Ok(peers) => peers,
            Err(error) => {
                tracing::warn!(%error, "cannot check Raft admissions");
                continue;
            }
        };
        let voters = kv.members();
        // A stalled learner should not starve every later candidate.
        let mut nodes = members.borrow().clone();
        nodes.sort_by_key(|m| (m.id <= last_attempt, m.id));
        for member in nodes {
            if member.id == kv.id() || voters.contains(&member.id) || member.health != Health::Alive
            {
                continue;
            }
            let Ok(address) = member.raft_addr.parse::<SocketAddr>() else {
                continue;
            };
            if approved.get(&member.id) != Some(&address) {
                continue;
            }
            last_attempt = member.id;
            match kv.promote_discovered(member.id, address).await {
                Ok(false) => continue,
                Ok(true) => {}
                Err(error) => {
                    tracing::warn!(node = member.id, %error, "gossip voter promotion failed")
                }
            }
            // One membership change at a time. Never automatically remove any member.
            break;
        }
    }
}

fn epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
