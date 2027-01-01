//! Each connection carries one length-prefixed JSON header and optional raw
//! blob bytes. Replies contain a status byte followed by a bounded payload.
use super::{
    CONTROL, MAX_BLOB, REPLICATION_TIMEOUT, State,
    catalog::{self, Catalog},
};
use anyhow::{Context, Result, ensure};
use iroh::{
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use iroh_blobs::BlobsProtocol;
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};
use tokio::time::{Instant, timeout, timeout_at};

const CONNECT: Duration = Duration::from_secs(5);
const MAX_REQUEST: usize = 64 * 1024;

enum Reply {
    Catalog(Catalog),
    Data(Vec<u8>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) enum Request {
    Catalog,
    Generation,
    Read(String),
    Put {
        hash: String,
        size: usize,
    },
    Replicate {
        hash: String,
        size: u64,
        sources: Vec<String>,
    },
    Remove {
        hash: String,
        expected: String,
    },
}

impl Request {
    fn limit(&self) -> usize {
        match self {
            Self::Catalog => 0, // Framed separately.
            Self::Generation => 16,
            Self::Read(_) => MAX_BLOB,
            Self::Put { .. } | Self::Replicate { .. } | Self::Remove { .. } => 0,
        }
    }

    fn deadline(&self) -> Duration {
        match self {
            Self::Catalog => catalog::DEADLINE,
            Self::Replicate { .. } => REPLICATION_TIMEOUT,
            _ => Duration::from_secs(30),
        }
    }
}

impl State {
    pub(super) async fn call(&self, node: &str, request: Request) -> Result<Vec<u8>> {
        self.call_with_body(node, request, &[]).await
    }

    pub(super) async fn call_with_body(
        &self,
        node: &str,
        request: Request,
        body: &[u8],
    ) -> Result<Vec<u8>> {
        let Reply::Data(bytes) = self.exchange(node, request, body).await? else {
            anyhow::bail!("expected a binary storage response")
        };
        Ok(bytes)
    }

    pub(super) async fn fetch_catalog(&self, node: &str) -> Result<Catalog> {
        let Reply::Catalog(items) = self.exchange(node, Request::Catalog, &[]).await? else {
            anyhow::bail!("expected a storage catalog")
        };
        Ok(items)
    }

    async fn exchange(&self, node: &str, request: Request, body: &[u8]) -> Result<Reply> {
        let peer = self.peer(node)?;
        let bytes = serde_json::to_vec(&request)?;
        ensure!(bytes.len() <= MAX_REQUEST, "storage request too large");
        let conn = timeout(CONNECT, self.endpoint.connect(peer, CONTROL))
            .await
            .context("storage connection timed out")??;
        timeout(request.deadline() + CONNECT, async {
            let (mut tx, mut rx) = conn.open_bi().await?;
            tx.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
            tx.write_all(&bytes).await?;
            tx.write_all(body).await?;
            tx.finish()?;
            let mut status = [0];
            rx.read_exact(&mut status).await?;
            ensure!(status == [0], "storage operation failed on {node}");
            if matches!(request, Request::Catalog) {
                Ok(Reply::Catalog(catalog::read(&mut rx).await?))
            } else {
                Ok(Reply::Data(rx.read_to_end(request.limit()).await?))
            }
        })
        .await?
    }

    async fn serve(&self, conn: Connection) -> Result<()> {
        let started = Instant::now();
        let (mut tx, mut rx) = timeout(CONNECT, conn.accept_bi()).await??;
        let mut length = [0; 4];
        timeout(CONNECT, rx.read_exact(&mut length)).await??;
        let length = u32::from_be_bytes(length) as usize;
        ensure!(length <= MAX_REQUEST, "storage request too large");
        let mut header = vec![0; length];
        timeout(CONNECT, rx.read_exact(&mut header)).await??;
        let request: Request = serde_json::from_slice(&header)?;
        let size = match &request {
            Request::Put { hash, size } => {
                super::validate_hash(hash)?;
                ensure!(*size <= MAX_BLOB, "storage blob too large");
                *size
            }
            _ => 0,
        };
        let body = timeout(
            if size == 0 {
                CONNECT
            } else {
                request.deadline()
            },
            rx.read_to_end(size),
        )
        .await??;
        ensure!(body.len() == size, "storage payload size mismatch");
        // The larger scan budget applies only to catalog requests. Keep
        // the existing total cap on other RPCs, including slow readers.
        let budget = match request {
            Request::Catalog => catalog::DEADLINE + CONNECT * 4,
            _ => REPLICATION_TIMEOUT + CONNECT * 3,
        };
        timeout_at(started + budget, async {
            let limit = request.limit();
            let result = timeout(request.deadline(), self.execute(request, body)).await;
            match result {
                Ok(Ok(Reply::Catalog(items))) => {
                    tx.write_all(&[0]).await?;
                    catalog::write(&mut tx, items).await?;
                }
                Ok(Ok(Reply::Data(body))) if body.len() <= limit => {
                    tx.write_all(&[0]).await?;
                    tx.write_all(&body).await?;
                }
                _ => tx.write_all(&[1]).await?,
            }
            tx.finish()?;
            // Dropping the last QUIC connection handle too soon can lose the FIN.
            tx.stopped().await?;
            Ok(())
        })
        .await?
    }

    async fn execute(&self, request: Request, body: Vec<u8>) -> Result<Reply> {
        let data = match request {
            Request::Catalog => return Ok(Reply::Catalog(self.local.catalog().await?)),
            Request::Generation => self.generation.lock().await.as_bytes().to_vec(),
            Request::Read(hash) => self.local.read(&hash).await?,
            Request::Put { hash, .. } => {
                self.put(&hash, body).await?;
                Vec::new()
            }
            Request::Replicate {
                hash,
                size,
                sources,
            } => {
                self.pull(&hash, size, sources).await?;
                Vec::new()
            }
            Request::Remove { hash, expected } => {
                self.remove(&hash, &expected).await?;
                Vec::new()
            }
        };
        Ok(Reply::Data(data))
    }
}

impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Storage")
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

impl ProtocolHandler for State {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        if !self.peers.values().any(|peer| peer.id == conn.remote_id()) {
            conn.close(1u8.into(), b"unauthorized storage node");
            return Ok(());
        }
        // Mesh::shutdown owns store shutdown after both protocols have drained.
        if conn.alpn() == iroh_blobs::ALPN {
            return BlobsProtocol::new(self.local.store(), None)
                .accept(conn)
                .await;
        }
        self.serve(conn)
            .await
            .map_err(|err| AcceptError::from_boxed(err.into()))
    }
}
