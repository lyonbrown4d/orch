use super::{Config, FENCE, Reference, Storage, fence_publication};
use anyhow::Result;
use orch_consensus::{Config as RaftConfig, Kv};
use std::{net::UdpSocket, time::Duration};

async fn setup(root: &std::path::Path) -> Result<(Storage, Kv)> {
    let bind = UdpSocket::bind("127.0.0.1:0")?.local_addr()?;
    let storage = Storage::open(
        Config {
            bind,
            node: "n".to_owned(),
            peers: [("n".to_owned(), bind)].into(),
            secret: uuid::Uuid::new_v4().to_string(),
            replicas: 1,
            capacity: 100,
            dir: root.join("blobs"),
            interval_secs: 30,
            gc_grace_secs: 60,
        },
        false,
    )
    .await?;
    Ok((
        storage,
        Kv::open(RaftConfig::single(root.join("control")))
            .await
            .unwrap(),
    ))
}

// Age candidates explicitly instead of sleeping through the grace period.
async fn expire(storage: &Storage) {
    for observed in storage.0.candidates.lock().await.values_mut() {
        *observed -= Duration::from_secs(65);
    }
}

#[tokio::test]
async fn only_orphans_are_collected_across_all_namespaces() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (store, kv) = setup(dir.path()).await?;
    let file = store.put(vec![1; 25]).await?;
    let manifest = store.put(vec![2; 10]).await?;
    let orphan = store.put(vec![3; 30]).await?;
    let raw = serde_json::to_string(&Reference {
        id: "a".repeat(64),
        manifest: manifest.clone(),
        blobs: [(file.clone(), 25), (manifest.clone(), 10)].into(),
        fence: None,
    })?;
    let keys = [
        "compute/snapshot/c",
        "storage/volume/n/1",
        "compute/artifacts/j",
    ];
    for key in keys {
        assert!(kv.replace(key, None, raw.clone()).await.unwrap());
    }
    let first = store.reconcile(&kv).await?;
    assert_eq!((first.tracked, first.removed), (2, 0));
    assert!(store.read(&orphan).await.is_ok());
    expire(&store).await;
    assert_eq!(store.reconcile(&kv).await?.removed, 1);
    assert!(store.read(&orphan).await.is_err());
    assert!(kv.get(FENCE).await.unwrap().is_some());
    for key in keys {
        assert_eq!(store.reconcile(&kv).await?.tracked, 2);
        assert_eq!(store.read(&file).await?, vec![1; 25]);
        assert!(kv.delete(key, raw.clone()).await.unwrap());
    }
    assert_eq!(store.reconcile(&kv).await?.removed, 0);
    expire(&store).await;
    assert_eq!(store.reconcile(&kv).await?.removed, 2);
    assert!(store.read(&manifest).await.is_err());
    assert!(store.read(&file).await.is_err());
    assert!(store.put(vec![4; 100]).await.is_ok());
    store.shutdown().await?;
    kv.shutdown().await.unwrap();
    Ok(())
}

#[tokio::test]
async fn malformed_roots_abort_gc_and_old_preparations_cannot_commit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (store, kv) = setup(dir.path()).await?;
    let hash = store.put(vec![7; 4]).await?;
    let raw = serde_json::to_string(&Reference {
        id: "b".repeat(64),
        manifest: hash.clone(),
        blobs: [(hash.clone(), 4)].into(),
        fence: None,
    })?;
    let key = "storage/volume/n/1";
    let staged = vec![(key.to_owned(), Some(raw))];
    let mut checks = vec![];
    assert!(fence_publication(&mut checks, &staged)?);
    store.reconcile(&kv).await?;
    expire(&store).await;
    assert!(kv.replace(key, None, "{}".to_owned()).await.unwrap());
    assert!(store.reconcile(&kv).await.is_err());
    assert_eq!(store.read(&hash).await?, vec![7; 4]);
    assert!(kv.delete(key, "{}".to_owned()).await.unwrap());
    assert!(!kv.compare_and_swap(checks, staged).await.unwrap());
    assert_eq!(store.reconcile(&kv).await?.removed, 1);
    store.shutdown().await?;
    kv.shutdown().await.unwrap();
    Ok(())
}
#[tokio::test]
async fn reclaim_space_before_retrying_a_replica_that_cannot_fit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let kv = Kv::open(RaftConfig::single(dir.path().join("raft")))
        .await
        .unwrap();
    let first = UdpSocket::bind("127.0.0.1:0")?;
    let second = UdpSocket::bind("127.0.0.1:0")?;
    let a = first.local_addr()?;
    let b = second.local_addr()?;
    let config = Config {
        bind: a,
        node: "a".into(),
        peers: [("a".into(), a), ("b".into(), b)].into(),
        secret: uuid::Uuid::new_v4().to_string(),
        capacity: 32,
        replicas: 2,
        dir: dir.path().join("a"),
        interval_secs: 30,
        gc_grace_secs: 60,
    };
    drop(first);
    let full = Storage::open(config.clone(), false).await?;
    drop(second);
    let healthy = Storage::open(
        Config {
            bind: b,
            node: "b".into(),
            dir: dir.path().join("b"),
            ..config
        },
        false,
    )
    .await?;
    let orphan = vec![0; 32];
    let bytes = vec![1; 32];
    let hash = blake3::hash(&bytes).to_hex().to_string();
    full.0
        .mesh
        .put(&blake3::hash(&orphan).to_hex(), orphan)
        .await?;
    healthy.0.mesh.put(&hash, bytes.clone()).await?;
    let raw = serde_json::to_string(&Reference {
        id: "b".repeat(64),
        manifest: hash.clone(),
        blobs: [(hash.clone(), 32)].into(),
        fence: None,
    })?;
    assert!(kv.replace("compute/snapshot/n", None, raw).await.unwrap());
    let first = healthy.reconcile(&kv).await?;
    assert_eq!((first.degraded, first.removed), (1, 0));
    expire(&healthy).await;
    let next = healthy.reconcile(&kv).await?;
    assert_eq!((next.degraded, next.removed, next.repaired), (0, 1, 1));
    assert_eq!(full.0.mesh.read("a", &hash).await?, bytes);
    healthy.shutdown().await?;
    full.shutdown().await?;
    kv.shutdown().await.unwrap();
    Ok(())
}
