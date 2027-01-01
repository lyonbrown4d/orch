//! Advisory SWIM membership. Only the Raft leader can promote a preconfigured peer.
//! Discovery never bootstraps Raft, dispatches work or evicts a voter.
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashSet, VecDeque},
    net::SocketAddr,
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, AeadCore, KeyInit, OsRng, Payload},
};
use foca::{AccumulatingRuntime, Foca, Identity, PostcardCodec, State, Timer};
use orch_consensus::Kv;
use rand::rngs::StdRng;
use serde::{Deserialize, Serialize};
use tokio::{
    net::UdpSocket,
    sync::watch,
    time::{self, Instant},
};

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
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tick.tick() => {}
        }
        if kv.leader() != Some(kv.id()) {
            continue;
        }
        let voters = kv.members();
        let nodes = members.borrow().clone();
        for member in nodes {
            if member.id == kv.id() || voters.contains(&member.id) || member.health != Health::Alive
            {
                continue;
            }
            let Some(expected) = kv.peer_addr(member.id) else {
                continue;
            };
            if member.raft_addr.parse::<SocketAddr>().ok() != Some(expected) {
                continue;
            }
            if let Err(error) = kv.add_voter(member.id).await {
                tracing::warn!(node = member.id, %error, "gossip voter promotion failed");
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

// Every peer in a discovery group must use the same dedicated random key.
// Never use a worker or HTTP authentication token here.
const DOMAIN: &[u8] = b"orch/gossip/1";
const WINDOW_MS: u64 = 30_000;
const MAX_RECENT: usize = 32_768;

struct Packets {
    cipher: XChaCha20Poly1305,
    recent: HashSet<[u8; 24]>,
    expires: VecDeque<(Instant, [u8; 24])>,
}

impl Packets {
    fn new(key: &[u8]) -> Result<Self, String> {
        let cipher = XChaCha20Poly1305::new_from_slice(key)
            .map_err(|_| "gossip secret must be exactly 32 bytes")?;
        Ok(Self {
            cipher,
            recent: HashSet::new(),
            expires: VecDeque::new(),
        })
    }

    fn seal(&self, data: &[u8], now: u64) -> Option<Vec<u8>> {
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let payload = [now.to_be_bytes().as_slice(), data].concat();
        let body = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &payload,
                    aad: DOMAIN,
                },
            )
            .ok()?;
        Some([&nonce[..], &body[..]].concat())
    }

    fn open(&mut self, packet: &[u8], now: u64) -> Option<Vec<u8>> {
        let nonce: [u8; 24] = packet.get(..24)?.try_into().ok()?;
        let at = Instant::now();
        while self
            .expires
            .front()
            .is_some_and(|(deadline, _)| *deadline <= at)
        {
            if let Some((_, expired)) = self.expires.pop_front() {
                self.recent.remove(&expired);
            }
        }
        if self.recent.len() >= MAX_RECENT || self.recent.contains(&nonce) {
            return None;
        }
        let data = self
            .cipher
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &packet[24..],
                    aad: DOMAIN,
                },
            )
            .ok()?;
        let timestamp = u64::from_be_bytes(data.get(..8)?.try_into().ok()?);
        if now.abs_diff(timestamp) > WINDOW_MS {
            return None;
        }
        self.recent.insert(nonce);
        self.expires
            .push_back((at + Duration::from_millis(2 * WINDOW_MS + 1), nonce));
        Some(data[8..].to_vec())
    }
}

async fn serve(
    socket: UdpSocket,
    mut packets: Packets,
    local: Member,
    seeds: Vec<SocketAddr>,
    tx: watch::Sender<Vec<Member>>,
    mut stop: watch::Receiver<()>,
) {
    let config = foca::Config::new_lan(NonZeroU32::new(32).unwrap());
    let mut buf = vec![0; config.max_packet_size.get() + 48];
    let rng: StdRng = rand::make_rng();
    let mut engine = Foca::new(local, config, rng, PostcardCodec);
    let mut rt = AccumulatingRuntime::new();
    let mut timers: BinaryHeap<Reverse<(Instant, Timer<Member>)>> = BinaryHeap::new();
    let mut tick = time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        let mut leaving = false;
        let timer = timers.peek().map(|Reverse((when, _))| *when);
        tokio::select! {
            _ = stop.changed() => {
                leaving = true;
                let _ = engine.leave_cluster(&mut rt);
            }
            _ = tick.tick() => {
                for seed in &seeds {
                    let remote = Member {
                        gossip_addr: *seed, id: 0, generation: 0,
                        node: String::new(),
                        api_url: String::new(), raft_addr: String::new(),
                        version: String::new(), health: Health::Alive,
                    };
                    if let Err(error) = engine.announce(remote, &mut rt) {
                        tracing::debug!(?error, "failed to announce to seed");
                    }
                }
            }
            _ = time::sleep_until(timer.unwrap_or_else(Instant::now)), if timer.is_some() => {
                if let Some(Reverse((_, event))) = timers.pop()
                    && let Err(error) = engine.handle_timer(event, &mut rt) {
                    tracing::debug!(?error, "SWIM timer failed");
                }
            }
            packet = socket.recv_from(&mut buf) => {
                match packet {
                    Ok((n,_)) => {
                        if let Some(data) = packets.open(&buf[..n], epoch_millis())
                            && let Err(error) = engine.handle_data(&data, &mut rt) {
                            tracing::debug!(?error, "invalid gossip data");
                        }
                    }
                    Err(error) => {
                        tracing::debug!(%error, "gossip receive failed");
                        time::sleep(Duration::from_millis(25)).await;
                    }
                }
            }
        }
        while let Some((dst, bytes)) = rt.to_send() {
            if let Some(packet) = packets.seal(&bytes, epoch_millis())
                && let Err(error) = socket.send_to(&packet, dst.gossip_addr).await
            {
                tracing::debug!(%error, "gossip send failed");
            }
        }
        if leaving {
            break;
        }
        while let Some((delay, event)) = rt.to_schedule() {
            timers.push(Reverse((Instant::now() + delay, event)));
        }
        while rt.to_notify().is_some() {}
        let mut view = vec![engine.identity().clone()];
        for peer in engine.iter_membership_state() {
            let mut member = peer.id().clone();
            member.health = match peer.state() {
                State::Alive => Health::Alive,
                State::Suspect => Health::Suspect,
                State::Down => Health::Down,
            };
            view.push(member);
        }
        // A standalone control plane can share its numeric Raft ID with another.
        // Foca resolves restarts using the advertised address, not the Raft ID.
        view.sort_by_key(|n| (n.id, n.gossip_addr));
        tx.send_if_modified(|current| {
            if *current == view {
                false
            } else {
                *current = view;
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_packets_expire_and_are_consumed_once() {
        assert!(Packets::new(b"short").is_err());
        let mut receiver = Packets::new(&[1; 32]).unwrap();
        let sender = Packets::new(&[1; 32]).unwrap();
        let packet = sender.seal(b"join", 44_000).unwrap();
        let mut wrong_group = Packets::new(&[2; 32]).unwrap();
        assert!(wrong_group.open(&packet, 44_001).is_none());
        assert!(receiver.open(&packet, 75_000).is_none());
        assert!(receiver.open(&packet[..12], 44_001).is_none());
        assert_eq!(receiver.open(&packet, 44_001).unwrap(), b"join");
        assert!(receiver.open(&packet, 44_001).is_none());
    }

    #[tokio::test]
    async fn two_peers_discover_each_other() {
        let mut views = Vec::new();
        let mut seeds = Vec::new();
        for id in 1..=2 {
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let gossip_addr = socket.local_addr().unwrap();
            let local = Member {
                id,
                node: format!("node-{id}"),
                gossip_addr,
                version: "1".into(),
                api_url: format!("http://127.0.0.1:{}", 8000 + id),
                raft_addr: String::new(),
                generation: 1,
                health: Health::Alive,
            };
            let (tx, rx) = watch::channel(vec![local.clone()]);
            let (keep, stop) = watch::channel(());
            let handle = tokio::spawn(serve(
                socket,
                Packets::new(&[5; 32]).unwrap(),
                local,
                seeds.clone(),
                tx,
                stop,
            ));
            views.push((rx, keep, handle));
            seeds.push(gossip_addr);
        }
        for (rx, _, _) in &mut views {
            time::timeout(Duration::from_secs(8), rx.wait_for(|v| v.len() == 2))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(rx.borrow()[1].id, 2);
        }
        for (_, keep, handle) in views {
            drop(keep);
            handle.await.unwrap();
        }
    }
}
