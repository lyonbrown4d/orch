use orch_consensus::{Admission, Config, Kv};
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn online_admission_survives_election_and_revocation_blocks_gossip() {
    let data = tempfile::tempdir().unwrap();
    let token = uuid::Uuid::new_v4().to_string();
    let mut nodes = Vec::new();
    let mut addresses = BTreeMap::new();
    for id in 1..=3 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        addresses.insert(id, address);
        drop(listener);
        // No controller starts with any other controller in its address book.
        let config = Config {
            dir: data.path().join(id.to_string()),
            id,
            peers: BTreeMap::from([(id, address)]),
            token: token.clone(),
            bootstrap: id == 1,
        };
        nodes.push(Kv::open_with_policy(config, false).await.unwrap());
    }
    assert_eq!(leader(&nodes).await, 0);
    let first = &nodes[0];
    let candidate = |id, address| Admission {
        id,
        address: Some(address),
        api_url: Some(format!("http://127.0.0.1:1744{id}")),
        authorize_only: true,
    };
    let routes = BTreeMap::from([(1, "http://127.0.0.1:17441".into())]);
    assert!(!first.promote_discovered(2, addresses[&2]).await.unwrap());
    assert!(
        first
            .admit(candidate(2, addresses[&1]), &routes)
            .await
            .is_err()
    );
    assert!(
        first
            .admit(candidate(2, "192.0.2.2:17452".parse().unwrap()), &routes)
            .await
            .is_err()
    );
    first
        .admit(candidate(2, addresses[&2]), &routes)
        .await
        .unwrap();
    assert!(!first.promote_discovered(2, addresses[&3]).await.unwrap());
    let pending = first.status(true).await.unwrap();
    assert_eq!(pending.members.len(), 1);
    assert_eq!(pending.details.unwrap()[1].role, "authorized");
    assert_eq!(first.approved_peers().await.unwrap()[&2], addresses[&2]);
    assert!(first.promote_discovered(2, addresses[&2]).await.unwrap());
    let mut third = candidate(3, addresses[&3]);
    third.authorize_only = false;
    first.admit(third, &routes).await.unwrap();
    assert!(
        first
            .replace("desired", None, "online".into())
            .await
            .unwrap()
    );
    let status = first.status(true).await.unwrap();
    assert_eq!(status.members.len(), 3);
    assert!(
        status
            .details
            .unwrap()
            .iter()
            .all(|node| node.role == "voter")
    );
    assert!(first.status(false).await.unwrap().details.is_none());
    first.shutdown().await.unwrap();

    let rest = &nodes[1..];
    let next = &rest[leader(rest).await];
    assert_eq!(
        next.get("desired").await.unwrap().as_deref(),
        Some("online")
    );
    assert_eq!(
        next.controller_url(2).await.unwrap().as_deref(),
        Some("http://127.0.0.1:17442")
    );
    next.remove_voter(1).await.unwrap();
    assert!(!next.approved_peers().await.unwrap().contains_key(&1));
    assert!(!next.promote_discovered(1, addresses[&1]).await.unwrap());
    assert_eq!(next.controller_url(1).await.unwrap(), None);
    assert!(
        next.replace("desired", Some("online".into()), "two".into())
            .await
            .unwrap()
    );
    for node in rest {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn interrupted_promotion_leaves_a_visible_removable_learner() {
    let data = tempfile::tempdir().unwrap();
    let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
    let candidate = reserved.local_addr().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let own = socket.local_addr().unwrap();
    drop(socket);
    let kv = Kv::open(Config {
        dir: data.path().to_path_buf(),
        id: 1,
        peers: BTreeMap::from([(1, own)]),
        token: uuid::Uuid::new_v4().to_string(),
        bootstrap: true,
    })
    .await
    .unwrap();
    leader(std::slice::from_ref(&kv)).await;
    let request = Admission {
        id: 2,
        address: Some(candidate),
        api_url: None,
        authorize_only: false,
    };
    {
        let routes = BTreeMap::new();
        let admission = kv.admit(request, &routes);
        tokio::pin!(admission);
        let observe = async {
            loop {
                let status = kv.status(true).await.unwrap();
                if status
                    .details
                    .unwrap()
                    .iter()
                    .any(|peer| peer.id == 2 && peer.role == "learner")
                {
                    sleep(Duration::from_millis(100)).await;
                    assert_eq!(kv.members().len(), 1);
                    break;
                }
                sleep(Duration::from_millis(25)).await;
            }
        };
        tokio::select! {
            result = &mut admission => panic!("uncaught learner unexpectedly finished: {result:?}"),
            result = timeout(Duration::from_secs(6), observe) => result.unwrap(),
        }
    }
    kv.remove_voter(2).await.unwrap();
    assert!(!kv.promote_discovered(2, candidate).await.unwrap());
    kv.shutdown().await.unwrap();
}
