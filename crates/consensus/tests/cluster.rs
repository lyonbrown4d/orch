use orch_consensus::{Config, Kv};
use std::{collections::BTreeMap, net::TcpListener, time::Duration};
use tokio::time::{sleep, timeout};

// A successful leader hint alone is insufficient. Check majority authority too.
async fn leader(nodes: &[Kv]) -> usize {
    timeout(Duration::from_secs(25), async {
        loop {
            for (index, kv) in nodes.iter().enumerate() {
                if kv.leader() == Some(kv.id()) && kv.get("desired").await.is_ok() {
                    return index;
                }
            }
            sleep(Duration::from_millis(80)).await;
        }
    })
    .await
    .expect("failed to elect a leader with quorum")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_state_survives_leader_loss() {
    let data = tempfile::tempdir().unwrap();
    let sockets: Vec<_> = (0..3)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let peers: BTreeMap<_, _> = sockets
        .iter()
        .enumerate()
        .map(|(index, socket)| (index as u64 + 1, socket.local_addr().unwrap()))
        .collect();
    let token = uuid::Uuid::new_v4().to_string();
    let mut nodes = Vec::new();
    for (index, socket) in sockets.into_iter().enumerate().rev() {
        let id = index as u64 + 1;
        drop(socket);
        nodes.push(
            Kv::open(Config {
                dir: data.path().join(id.to_string()),
                id,
                peers: peers.clone(),
                token: token.clone(),
                bootstrap: id == 1,
            })
            .await
            .unwrap(),
        );
    }
    let first = leader(&nodes).await;
    let stopped = nodes.remove(first);
    assert!(stopped.replace("desired", None, "r1".into()).await.unwrap());
    stopped.shutdown().await.unwrap();
    let second = &nodes[leader(&nodes).await];
    assert_eq!(second.get("desired").await.unwrap().as_deref(), Some("r1"));
    assert!(
        !second
            .replace("desired", None, "duplicate".into())
            .await
            .unwrap()
    );
    assert!(
        second
            .replace("desired", Some("r1".into()), "r2".into())
            .await
            .unwrap()
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}
