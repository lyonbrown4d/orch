use anyhow::Result;
use orch_consensus::{Config as RaftConfig, Kv};
use orch_storage::{Config, Reference, Storage};
use std::{collections::BTreeMap, net::UdpSocket, path::Path};
use uuid::Uuid;

struct Reserved {
    socket: UdpSocket,
    config: Config,
}

impl Reserved {
    async fn open(self) -> Result<Storage> {
        // Keep the other addresses reserved until their endpoints start too.
        drop(self.socket);
        Storage::open(self.config, false).await
    }
}

fn reserve<const N: usize>(root: &Path, names: [&str; N], replicas: usize) -> [Reserved; N] {
    let sockets = names.map(|name| (name, UdpSocket::bind("127.0.0.1:0").unwrap()));
    let peers: BTreeMap<_, _> = sockets
        .iter()
        .map(|(name, socket)| (name.to_string(), socket.local_addr().unwrap()))
        .collect();
    let secret = Uuid::new_v4().to_string();
    sockets.map(|(name, socket)| Reserved {
        socket,
        config: Config {
            node: name.to_owned(),
            bind: peers[name],
            peers: peers.clone(),
            secret: secret.clone(),
            capacity: 1024 * 1024,
            replicas,
            dir: root.join(name),
            interval_secs: 30,
            gc_grace_secs: 3600,
        },
    })
}

async fn metadata(root: &Path) -> Kv {
    Kv::open_with_policy(RaftConfig::single(root.join("raft")), false)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replica_loss_is_detected_and_repaired_on_the_spare() -> Result<()> {
    let root = tempfile::tempdir()?;
    let kv = metadata(root.path()).await;
    let [a, b, c] = reserve(root.path(), ["a", "b", "c"], 2);
    let writer = a.open().await?;
    let b = b.open().await?;
    let c = c.open().await?;
    let bytes = vec![0x65; 256 * 1024];
    let size = bytes.len() as u64;
    let hash = writer.put(bytes.clone()).await?;
    assert_eq!(hash, blake3::hash(&bytes).to_hex().as_str());
    let reference = Reference {
        id: "a".repeat(64),
        manifest: hash.clone(),
        blobs: BTreeMap::from([(hash.clone(), size)]),
        fence: None,
    };
    let raw = serde_json::to_string(&reference)?;
    assert!(
        kv.replace("compute/snapshot/demo", None, raw)
            .await
            .unwrap()
    );

    let initial = writer.status(&kv).await?;
    assert_eq!((initial.tracked, initial.degraded), (1, 0));
    assert_eq!(initial.peers.len(), 3);
    assert!(initial.peers.iter().all(|p| p.online));
    assert_eq!(
        initial
            .peers
            .iter()
            .filter(|p| p.blobs == 1 && p.bytes == size)
            .count(),
        2
    );
    let unused = initial.peers.iter().find(|p| p.blobs == 0).unwrap();
    let (spare, survivor, failed) = match unused.node.as_str() {
        "a" => (writer, c, b),
        "b" => (b, c, writer),
        "c" => (c, b, writer),
        _ => unreachable!(),
    };
    assert_eq!(spare.read(&hash).await?, bytes);
    failed.shutdown().await?;
    drop(failed);
    let degraded = spare.status(&kv).await?;
    assert_eq!(degraded.degraded, 1);
    assert!(degraded.peers.iter().any(|p| !p.online));
    let repaired = spare.reconcile(&kv).await?;
    assert_eq!(
        (repaired.repaired, repaired.degraded, repaired.removed),
        (1, 0, 0)
    );

    // No peer can satisfy this read. The spare must hold its own verified copy.
    survivor.shutdown().await?;
    drop(survivor);
    assert_eq!(spare.read(&hash).await?, bytes);
    spare.shutdown().await?;
    kv.shutdown().await.unwrap();
    Ok(())
}

#[tokio::test]
async fn cold_restart_preserves_content_and_capacity_accounting() -> Result<()> {
    let root = tempfile::tempdir()?;
    let [mut local] = reserve(root.path(), ["a"], 1);
    let bytes = b"durable content".to_vec();
    local.config.capacity = bytes.len() as u64;
    let config = local.config.clone();
    let first = local.open().await?;
    let hash = first.put(bytes.clone()).await?;
    first.shutdown().await?;
    drop(first);

    let second = Storage::open(config, false).await?;
    assert_eq!(second.read(&hash).await?, bytes);
    assert_eq!(second.put(bytes).await?, hash);
    assert!(second.put(vec![1]).await.is_err());
    second.shutdown().await
}

#[tokio::test]
async fn a_full_peer_cannot_confirm_another_replica() -> Result<()> {
    let root = tempfile::tempdir()?;
    let [a, mut b] = reserve(root.path(), ["a", "b"], 2);
    b.config.capacity = 4;
    let a = a.open().await?;
    let b = b.open().await?;
    let hash = a.put(b"full".to_vec()).await?;
    assert!(a.put(b"x".to_vec()).await.is_err());
    assert_eq!(a.put(b"full".to_vec()).await?, hash);
    a.shutdown().await?;
    assert_eq!(b.read(&hash).await?, b"full");
    b.shutdown().await
}

#[tokio::test]
async fn a_listed_peer_with_a_different_secret_is_not_trusted() -> Result<()> {
    let root = tempfile::tempdir()?;
    let kv = metadata(root.path()).await;
    let [a, mut b] = reserve(root.path(), ["a", "b"], 2);
    b.config.secret = Uuid::new_v4().to_string();
    let a = a.open().await?;
    let b = b.open().await?;
    let bytes = b"private";
    assert!(a.put(bytes.to_vec()).await.is_err());
    let report = a.status(&kv).await?;
    assert!(report.peers.iter().any(|p| p.node == "b" && !p.online));
    assert!(b.read(blake3::hash(bytes).to_hex().as_str()).await.is_err());
    b.shutdown().await?;
    a.shutdown().await?;
    kv.shutdown().await.unwrap();
    Ok(())
}

#[tokio::test]
async fn controller_quota_does_not_limit_the_rest_of_the_pool() -> Result<()> {
    let root = tempfile::tempdir()?;
    let [mut a, b, c] = reserve(root.path(), ["a", "b", "c"], 2);
    a.config.capacity = 1;
    let a = a.open().await?;
    let b = b.open().await?;
    let c = c.open().await?;
    let content = vec![22; 2048];
    let hash = a.put(content.clone()).await?;
    assert_eq!(a.read(&hash).await?, content);
    a.shutdown().await?;
    assert_eq!(b.read(&hash).await?, content);
    b.shutdown().await?;
    assert_eq!(c.read(&hash).await?, content);
    c.shutdown().await
}
