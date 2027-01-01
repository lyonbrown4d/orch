//! Drive Foca actions on UDP, then publish membership snapshots.
use super::{Health, Member, epoch_millis, packets::Packets};
use foca::{AccumulatingRuntime, Foca, PostcardCodec, State, Timer};
use rand::rngs::StdRng;
use std::{
    cmp::Reverse, collections::BinaryHeap, net::SocketAddr, num::NonZeroU32, time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::watch,
    time::{self, Instant},
};

pub(super) async fn serve(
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
    use super::{Health, Member, Packets, serve};
    use std::time::Duration;
    use tokio::{net::UdpSocket, sync::watch, time};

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
