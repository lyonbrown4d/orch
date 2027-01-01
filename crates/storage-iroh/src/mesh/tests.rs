use super::*;
use iroh::endpoint::ConnectionError;
use std::net::UdpSocket;

const LOOPBACK: &str = "127.0.0.1:0";
const SECRET: &str = "loopback test key";

#[tokio::test]
async fn pull_and_read_over_loopback_reject_stale_gc_after_reuse() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let local_a = Local::open(&temp.path().join("a"), MAX_BLOB as u64).await?;
    let local_b = Local::open(&temp.path().join("b"), 256 * 1024).await?;
    let reserved = UdpSocket::bind(LOOPBACK)?;
    let addr_b = reserved.local_addr()?;
    let peers = BTreeMap::from([("b".into(), addr_b)]);
    let a = Mesh::start("a", LOOPBACK.parse()?, peers, SECRET, local_a).await?;
    let addr_a = a.state.endpoint.bound_sockets()[0];
    assert!(addr_a.ip().is_loopback());
    drop(reserved);
    let peers = BTreeMap::from([("a".into(), addr_a)]);
    let b = Mesh::start("b", addr_b, peers, SECRET, local_b).await?;

    let bytes = vec![0xa5; 256 * 1024];
    let size = bytes.len() as u64;
    let hash = blake3::hash(&bytes).to_hex().to_string();
    let old = a.generation("a").await?;
    a.put(&hash, bytes.clone()).await?;
    assert!(a.remove("a", &hash, &old).await.is_err());
    assert!(a.inventory("b").await?.is_empty());
    a.replicate("b", &hash, size, vec!["a".into()]).await?;
    assert_eq!(a.inventory("b").await?[&hash], size);
    assert_eq!(a.read("b", &hash).await?, bytes);

    let old = a.generation("b").await?;
    a.replicate("b", &hash, size, vec![]).await?;
    assert!(a.remove("b", &hash, &old).await.is_err());
    assert_eq!(b.read("b", &hash).await?, bytes);
    let current = a.generation("b").await?;
    a.remove("b", &hash, &current).await?;
    assert!(b.inventory("b").await?.is_empty());
    assert_eq!(a.generation("b").await?, current);
    assert!(a.put_remote("b", &hash, b"bad digest").await.is_err());
    assert!(b.inventory("b").await?.is_empty());
    let old = a.generation("b").await?;
    a.put_remote("b", &hash, &bytes).await?;
    assert!(a.remove("b", &hash, &old).await.is_err());
    assert_eq!(b.read("b", &hash).await?, bytes);
    let other = blake3::hash(b"x").to_hex().to_string();
    assert!(a.put_remote("b", &other, b"x").await.is_err());

    // Empty content is identified by its digest alone.
    let empty = blake3::hash(&[]).to_hex().to_string();
    a.replicate("b", &empty, 0, vec![]).await?;
    assert!(a.read("b", &empty).await?.is_empty());
    let old = b.generation("b").await?;
    b.replicate("b", &empty, 0, vec![]).await?;
    assert!(b.remove("b", &empty, &old).await.is_err());
    b.shutdown().await?;
    a.shutdown().await
}

#[tokio::test]
async fn unlisted_endpoint_cannot_use_either_protocol() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let local = Local::open(temp.path(), MAX_BLOB as u64).await?;
    let target = Mesh::start("a", LOOPBACK.parse()?, BTreeMap::new(), SECRET, local).await?;
    let endpoint = &target.state.endpoint;
    let addr = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
    let outsider = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .portmapper_config(PortmapperConfig::Disabled)
        .bind_addr(LOOPBACK.parse::<SocketAddr>()?)?
        .bind()
        .await?;
    for alpn in [CONTROL, iroh_blobs::ALPN] {
        let conn = timeout(Duration::from_secs(5), outsider.connect(addr.clone(), alpn)).await??;
        let closed = timeout(Duration::from_secs(5), conn.closed()).await?;
        assert!(matches!(closed, ConnectionError::ApplicationClosed(err)
            if err.reason.as_ref() == b"unauthorized storage node"));
    }
    outsider.close().await;
    target.shutdown().await
}
