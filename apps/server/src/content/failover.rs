//! A Raft election and loss of the same machine's disk must not strand a
//! published snapshot. Exercise real loopback Raft and Iroh listeners.
use super::{Kv, decode, encode};
use crate::api::Result;
use orch_storage::{Config, Storage};
use std::{
    collections::BTreeMap,
    net::{TcpListener, UdpSocket},
    path::Path,
    time::Duration,
};
use tokio::time::{sleep, timeout};

async fn cluster(root: &Path) -> Vec<Kv> {
    let sockets: Vec<_> = (1..=3)
        .map(|id| {
            (
                id,
                TcpListener::bind("127.0.0.1:0").unwrap(),
                UdpSocket::bind("127.0.0.1:0").unwrap(),
            )
        })
        .collect();
    let raft: BTreeMap<_, _> = sockets
        .iter()
        .map(|(id, t, _)| (*id, t.local_addr().unwrap()))
        .collect();
    let peers: BTreeMap<_, _> = sockets
        .iter()
        .map(|(id, _, u)| (format!("s{id}"), u.local_addr().unwrap()))
        .collect();
    let token = uuid::Uuid::new_v4().to_string();
    let secret = uuid::Uuid::new_v4().to_string();
    let mut nodes = Vec::new();
    for (id, t, u) in sockets.into_iter().rev() {
        let name = format!("s{id}");
        drop(u);
        let storage = Storage::open(
            Config {
                node: name.clone(),
                bind: peers[&name],
                peers: peers.clone(),
                secret: secret.clone(),
                dir: root.join(name),
                capacity: 1024 * 1024,
                replicas: 3,
                interval_secs: 30,
                gc_grace_secs: 60,
            },
            false,
        )
        .await
        .unwrap();
        drop(t);
        let control = orch_consensus::Kv::open_with_policy(
            orch_consensus::Config {
                dir: root.join(format!("voter-{id}")),
                id,
                peers: raft.clone(),
                token: token.clone(),
                bootstrap: id == 1,
            },
            false,
        )
        .await
        .unwrap();
        nodes.push(Kv::new(control, Some(storage)));
    }
    nodes
}

async fn leader(nodes: &[Kv]) -> usize {
    timeout(Duration::from_secs(25), async {
        loop {
            for (i, node) in nodes.iter().enumerate() {
                if node.leader() == Some(node.id()) && node.get("election").await.is_ok() {
                    return i;
                }
            }
            sleep(Duration::from_millis(80)).await;
        }
    })
    .await
    .unwrap()
}

async fn shutdown(kv: Kv) {
    kv.shutdown().await.unwrap();
    kv.storage().unwrap().shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn committed_snapshot_survives_loss_of_leader_and_disk() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("src");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("hello.txt"), vec![55; 65_536]).unwrap();
    let snapshot = orch_workspace::capture(&source).unwrap();
    let mut nodes = cluster(dir.path()).await;
    let index = leader(&nodes).await;
    let first = nodes.remove(index);
    let key = format!("compute/snapshot/{}", snapshot.id);
    let raw = encode(&first, &snapshot).await?;
    assert!(
        first
            .compare_and_swap(
                vec![(key.clone(), None)],
                vec![(key.clone(), Some(raw.clone()))]
            )
            .await?
    );
    shutdown(first).await;
    let second = &nodes[leader(&nodes).await];
    let published = second.get(&key).await?.unwrap();
    assert_eq!(published, raw);
    let restored = decode(second, &published).await?;
    assert_eq!(restored.id, snapshot.id);
    assert_eq!(restored.byte_count(), 65_536);
    // Two surviving voters can elect and read, but cannot invent a third
    // durable copy. A degraded write must not replace the published root.
    assert!(
        second
            .storage()
            .unwrap()
            .put(b"new".to_vec())
            .await
            .is_err()
    );
    assert_eq!(second.get(&key).await?.as_deref(), Some(raw.as_str()));
    for kv in nodes {
        shutdown(kv).await;
    }
    Ok(())
}
