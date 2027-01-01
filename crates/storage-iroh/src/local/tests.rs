use super::*;
use iroh_blobs::store::fs::options::PathOptions;

#[tokio::test]
async fn durable_tags_and_logical_deletion() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let bytes = b"orch".to_vec();
    let hash = Hash::new(&bytes).to_hex();
    let empty = Hash::EMPTY.to_hex();
    let store = Local::open(dir.path(), 4).await?;
    assert!(store.read(&empty).await.is_err());
    store.put(&empty, Vec::new()).await?;
    store.put(&hash, bytes.clone()).await?;
    store.put(&hash, bytes.clone()).await?;
    store.shutdown().await?;
    let store = Local::open(dir.path(), 4).await?;
    assert_eq!(store.read(&hash).await?, bytes);
    assert!(store.read(&empty).await?.is_empty());
    assert_eq!(
        store.inventory().await?,
        BTreeMap::from([(hash.clone(), 4), (empty.clone(), 0)])
    );
    store.remove(&hash).await?;
    store.remove(&hash).await?;
    store.remove(&empty).await?;
    assert!(store.read(&hash).await.is_err());
    assert!(store.read(&empty).await.is_err());
    store.shutdown().await?;
    let store = Local::open(dir.path(), 4).await?;
    assert!(store.inventory().await?.is_empty());
    store.shutdown().await
}

#[tokio::test]
async fn cloned_writers_share_capacity_and_reject_bad_hashes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let local = Local::open(dir.path(), 4).await?;
    let second = local.clone();
    let a = Hash::new(b"abcd").to_hex();
    let b = Hash::new(b"efgh").to_hex();
    assert!(local.put(&a, b"efgh".to_vec()).await.is_err());
    assert!(
        local
            .put(&a.to_uppercase(), b"abcd".to_vec())
            .await
            .is_err()
    );
    assert!(local.remove("../").await.is_err());
    let (first, other) = tokio::join!(
        local.put(&a, b"abcd".to_vec()),
        second.put(&b, b"efgh".to_vec())
    );
    assert_ne!(first.is_ok(), other.is_ok());
    assert_eq!(local.inventory().await?.len(), 1);
    local.remove(if first.is_ok() { &a } else { &b }).await?;
    local.put(&a, b"abcd".to_vec()).await?;
    local.shutdown().await
}

#[tokio::test]
async fn repairs_bad_data_at_capacity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let bytes = vec![9; 65536];
    let digest = Hash::new(&bytes);
    let hash = digest.to_hex();
    let local = Local::open(dir.path(), bytes.len() as u64).await?;
    local.put(&hash, bytes.clone()).await?;
    local.shutdown().await?;
    std::fs::write(
        PathOptions::new(dir.path()).data_path(&digest),
        vec![0; bytes.len()],
    )?;
    let local = Local::open(dir.path(), bytes.len() as u64).await?;
    assert!(local.read(&hash).await.is_err());
    assert!(local.inventory().await?.is_empty());
    assert_eq!(local.catalog().await?[&hash], None);
    local.put(&hash, bytes.clone()).await?;
    assert_eq!(local.read(&hash).await?, bytes);
    local.shutdown().await?;
    let reopened = Local::open(dir.path(), bytes.len() as u64).await?;
    assert_eq!(reopened.read(&hash).await?, bytes);
    reopened.shutdown().await
}

#[tokio::test]
async fn collector_reclaims_only_unpinned_data() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Local::open_with_gc(dir.path(), 131072, Duration::from_millis(50)).await?;
    let obsolete = vec![1; 65536];
    let keep = vec![2; 65536];
    let hash = Hash::new(&obsolete);
    let retained = Hash::new(&keep).to_hex();
    let path = PathOptions::new(dir.path()).data_path(&hash);
    store.put(&hash.to_hex(), obsolete).await?;
    store.put(&retained, keep.clone()).await?;
    assert!(path.try_exists()?);
    store.remove(&hash.to_hex()).await?;
    assert!(store.read(&hash.to_hex()).await.is_err());
    tokio::time::timeout(Duration::from_secs(10), async {
        while path.try_exists()? || store.store().status(hash).await? != BlobStatus::NotFound {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(store.read(&retained).await?, keep);
    store.shutdown().await
}
