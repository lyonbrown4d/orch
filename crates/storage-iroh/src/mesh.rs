//! Private transport for storage nodes. Only configured endpoint identities
//! can use either the control protocol or the iroh-blobs provider.
mod catalog;
mod mutation;
mod rpc;
#[cfg(test)]
mod tests;

use crate::{
    Local,
    local::{MAX_BLOB, validate_hash},
};
use anyhow::{Context, Result, ensure};
use iroh::{
    Endpoint, EndpointAddr, SecretKey,
    address_lookup::memory::MemoryLookup,
    endpoint::{PortmapperConfig, presets},
    protocol::Router,
};
use rpc::Request;
use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::timeout};
use uuid::Uuid;

const CONTROL: &[u8] = b"orch/storage/1";
const REPLICATION_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Mesh {
    state: Arc<State>,
    router: Router,
}

struct State {
    local: Local,
    generation: Arc<Mutex<Uuid>>,
    endpoint: Endpoint,
    node: String,
    peers: BTreeMap<String, EndpointAddr>,
}

fn identity(secret: &str, node: &str) -> Result<SecretKey> {
    ensure!(
        !matches!(node, "" | "." | "..")
            && node.len() <= 128
            && node
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "invalid storage node name"
    );
    let key = blake3::derive_key("orch storage endpoint v1", secret.as_bytes());
    Ok(SecretKey::from_bytes(
        blake3::keyed_hash(&key, node.as_bytes()).as_bytes(),
    ))
}

impl Mesh {
    pub async fn start(
        node: &str,
        bind: SocketAddr,
        peers: BTreeMap<String, SocketAddr>,
        secret: &str,
        local: Local,
    ) -> Result<Self> {
        ensure!(!secret.trim().is_empty(), "missing storage secret");
        let key = identity(secret, node)?;
        let mut addresses = BTreeMap::new();
        for (name, addr) in peers {
            if name == node {
                continue;
            }
            ensure!(
                !addr.ip().is_unspecified() && !addr.ip().is_multicast() && addr.port() != 0,
                "invalid storage peer address for {name}"
            );
            let id = identity(secret, &name)?.public();
            addresses.insert(name, EndpointAddr::new(id).with_ip_addr(addr));
        }
        // The blobs downloader resolves providers by EndpointId.
        let lookup = MemoryLookup::from_endpoint_info(addresses.values().cloned());
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .clear_ip_transports()
            .clear_relay_transports()
            .clear_address_lookup()
            .address_lookup(lookup)
            .portmapper_config(PortmapperConfig::Disabled)
            .bind_addr(bind)?
            .bind()
            .await?;
        let state = Arc::new(State {
            local,
            generation: Arc::new(Mutex::new(Uuid::new_v4())),
            endpoint: endpoint.clone(),
            node: node.into(),
            peers: addresses,
        });
        let router = Router::builder(endpoint)
            .accept(iroh_blobs::ALPN, state.clone())
            .accept(CONTROL, state.clone())
            .spawn();
        Ok(Self { state, router })
    }

    pub fn local(&self) -> &Local {
        &self.state.local
    }

    pub async fn put(&self, hash: &str, bytes: Vec<u8>) -> Result<()> {
        self.state.put(hash, bytes).await
    }

    /// Seed a replica directly when this node cannot stage a local copy.
    pub async fn put_remote(&self, node: &str, hash: &str, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() <= MAX_BLOB, "storage blob too large");
        validate_hash(hash)?;
        if node == self.state.node {
            return self.put(hash, bytes.to_vec()).await;
        }
        let request = Request::Put {
            hash: hash.into(),
            size: bytes.len(),
        };
        self.state.call_with_body(node, request, bytes).await?;
        Ok(())
    }

    pub async fn generation(&self, node: &str) -> Result<String> {
        if node == self.state.node {
            return Ok(self.state.generation.lock().await.to_string());
        }
        let bytes = self.state.call(node, Request::Generation).await?;
        Ok(Uuid::from_slice(&bytes)?.to_string())
    }

    /// Keep damaged tags visible to GC without counting them as replicas.
    pub async fn catalog(&self, node: &str) -> Result<BTreeMap<String, Option<u64>>> {
        if node == self.state.node {
            return timeout(catalog::DEADLINE, self.local().catalog()).await?;
        }
        self.state.fetch_catalog(node).await
    }

    pub async fn inventory(&self, node: &str) -> Result<BTreeMap<String, u64>> {
        Ok(self
            .catalog(node)
            .await?
            .into_iter()
            .filter_map(|(hash, size)| size.map(|n| (hash, n)))
            .collect())
    }

    pub async fn read(&self, node: &str, hash: &str) -> Result<Vec<u8>> {
        if node == self.state.node {
            return self.local().read(hash).await;
        }
        let digest = validate_hash(hash)?;
        let bytes = self.state.call(node, Request::Read(hash.into())).await?;
        ensure!(
            blake3::hash(&bytes) == digest,
            "remote storage digest mismatch"
        );
        Ok(bytes)
    }

    pub async fn replicate(
        &self,
        node: &str,
        hash: &str,
        size: u64,
        sources: Vec<String>,
    ) -> Result<()> {
        if node == self.state.node {
            return timeout(REPLICATION_TIMEOUT, self.state.pull(hash, size, sources)).await?;
        }
        let request = Request::Replicate {
            hash: hash.into(),
            size,
            sources,
        };
        self.state.call(node, request).await?;
        Ok(())
    }

    pub async fn remove(&self, node: &str, hash: &str, expected: &str) -> Result<()> {
        if node == self.state.node {
            return self.state.remove(hash, expected).await;
        }
        let request = Request::Remove {
            hash: hash.into(),
            expected: expected.into(),
        };
        self.state.call(node, request).await?;
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<()> {
        let router = self.router.shutdown().await;
        let _guard = self.state.generation.lock().await;
        self.local().shutdown().await?;
        router?;
        Ok(())
    }
}

impl State {
    fn peer(&self, name: &str) -> Result<EndpointAddr> {
        self.peers
            .get(name)
            .cloned()
            .context("unknown storage peer")
    }
}
