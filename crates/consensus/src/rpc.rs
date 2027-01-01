use super::{Engine, Types, directory, store::Store};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use openraft::{
    BasicNode, RaftNetwork, RaftNetworkFactory,
    error::{InstallSnapshotError, RPCError, RaftError, Unreachable},
    network::RPCOption,
    raft::{
        AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest,
        InstallSnapshotResponse, VoteRequest, VoteResponse,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, task::JoinHandle};

async fn guard(
    State(expected): State<Arc<str>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let actual = req
        .headers()
        .get(AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !bool::from(actual.as_bytes().ct_eq(expected.as_bytes())) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(req).await)
}

async fn append(
    State(raft): State<Engine>,
    Json(req): Json<AppendEntriesRequest<Types>>,
) -> Result<Json<AppendEntriesResponse<u64>>, StatusCode> {
    raft.append_entries(req)
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
async fn vote(
    State(raft): State<Engine>,
    Json(req): Json<VoteRequest<u64>>,
) -> Result<Json<VoteResponse<u64>>, StatusCode> {
    raft.vote(req)
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
async fn install(
    State(raft): State<Engine>,
    Json(req): Json<InstallSnapshotRequest<Types>>,
) -> Result<Json<InstallSnapshotResponse<u64>>, StatusCode> {
    raft.install_snapshot(req)
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

pub(super) fn listen(
    listener: TcpListener,
    raft: Engine,
    token: String,
    id: u64,
) -> JoinHandle<()> {
    let expected: Arc<str> = format!("Bearer {token}").into();
    let app = Router::new()
        .route(&format!("/raft/{id}/append"), post(append))
        .route(&format!("/raft/{id}/vote"), post(vote))
        .route(&format!("/raft/{id}/snapshot"), post(install))
        .layer(DefaultBodyLimit::max(128 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(expected, guard))
        .with_state(raft);
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            eprintln!("Raft listener stopped: {err}");
        }
    })
}

pub(super) struct Network {
    client: reqwest::Client,
    store: Store,
    allow_remote: bool,
    peers: BTreeMap<u64, SocketAddr>,
    token: Arc<str>,
}

impl Network {
    pub fn new(
        peers: BTreeMap<u64, SocketAddr>,
        token: String,
        store: Store,
        allow_remote: bool,
    ) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            store,
            allow_remote,
            peers,
            token: token.into(),
        })
    }
}

pub(super) struct Peer {
    client: reqwest::Client,
    base: Option<String>,
    token: Arc<str>,
}

impl RaftNetworkFactory<Types> for Network {
    type Network = Peer;

    async fn new_client(&mut self, target: u64, _node: &BasicNode) -> Peer {
        // Ignore the address carried in RPC metadata. Only local configuration
        // and applied, administrator-approved directory entries are trusted.
        let address = match self.peers.get(&target) {
            Some(address) => Some(*address),
            None => directory::load(&self.store)
                .await
                .ok()
                .and_then(|book| book.get(&target).map(|entry| entry.address))
                .filter(|a| self.allow_remote || a.ip().is_loopback()),
        };
        Peer {
            client: self.client.clone(),
            base: address.map(|addr| format!("http://{addr}/raft/{target}")),
            token: self.token.clone(),
        }
    }
}

impl Peer {
    async fn call<T: Serialize + Sync, R: DeserializeOwned>(
        &self,
        path: &str,
        body: &T,
    ) -> Result<R, Unreachable> {
        let base = self.base.as_ref().ok_or_else(|| {
            Unreachable::new(&std::io::Error::other("Raft peer is not configured"))
        })?;
        let response = self
            .client
            .post(format!("{base}/{path}"))
            .bearer_auth(self.token.as_ref())
            .json(body)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|err| Unreachable::new(&err))?;
        response.json().await.map_err(|err| Unreachable::new(&err))
    }
}

type Rpc<T, E = RaftError<u64>> = Result<T, RPCError<u64, BasicNode, E>>;

impl RaftNetwork<Types> for Peer {
    async fn append_entries(
        &mut self,
        req: AppendEntriesRequest<Types>,
        _: RPCOption,
    ) -> Rpc<AppendEntriesResponse<u64>> {
        Ok(self.call("append", &req).await?)
    }
    async fn vote(&mut self, req: VoteRequest<u64>, _: RPCOption) -> Rpc<VoteResponse<u64>> {
        Ok(self.call("vote", &req).await?)
    }
    async fn install_snapshot(
        &mut self,
        req: InstallSnapshotRequest<Types>,
        _: RPCOption,
    ) -> Rpc<InstallSnapshotResponse<u64>, RaftError<u64, InstallSnapshotError>> {
        Ok(self.call("snapshot", &req).await?)
    }
}
