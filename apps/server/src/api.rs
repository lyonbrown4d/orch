use crate::{config::Config, gateway, jobs, service_api};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{DefaultBodyLimit, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use orch_consensus::Kv;
use orch_discovery::Discovery;
mod raft;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use subtle::ConstantTimeEq;

pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
pub struct Error(StatusCode, String);
impl Error {
    pub fn bad(s: impl ToString) -> Self {
        Self(StatusCode::BAD_REQUEST, s.to_string())
    }
    pub fn missing() -> Self {
        Self(StatusCode::NOT_FOUND, "not found".into())
    }
    pub fn conflict(s: &str) -> Self {
        Self(StatusCode::CONFLICT, s.into())
    }
    pub fn cache_miss() -> Self {
        Self(
            StatusCode::PRECONDITION_FAILED,
            "snapshot blob evicted".into(),
        )
    }
}
impl From<String> for Error {
    fn from(v: String) -> Self {
        Self(StatusCode::SERVICE_UNAVAILABLE, v)
    }
}
impl From<serde_json::Error> for Error {
    fn from(v: serde_json::Error) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, v.to_string())
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
struct Control {
    cfg: Config,
    kv: Kv,
    discovery: Option<Discovery>,
    client: reqwest::Client,
}
type Shared = Arc<Control>;
const LIMIT: usize = 48 * 1024 * 1024;
fn admin(c: &Config) -> &str {
    c.admin_token.as_deref().unwrap_or(&c.token)
}
fn valid(present: &str, expected: &str) -> bool {
    !expected.is_empty() && bool::from(present.as_bytes().ct_eq(expected.as_bytes()))
}

async fn authorize(State(s): State<Shared>, req: Request, next: Next) -> Result<Response> {
    let path = req.uri().path();
    if matches!(
        path,
        "/api/ready"
            | "/api/health"
            | "/api/v1/health"
            | "/api/v1/ready"
            | "/health"
            | "/openapi.json"
            | "/swagger-ui"
    ) || path.starts_with("/swagger-ui/")
    {
        return Ok(next.run(req).await);
    }
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let worker = matches!(
        path,
        "/api/v1/worker/poll"
            | "/api/v1/worker/poll-delta"
            | "/api/v1/worker/heartbeat"
            | "/api/v1/worker/finish"
    );
    let compute = matches!(
        path,
        "/api/v1/jobs"
            | "/api/v1/nodes"
            | "/api/v1/diagnostics"
            | "/api/v1/runtimes"
            | "/api/v1/workspaces"
            | "/api/v1/groups"
            | "/api/v1/pool"
    ) || ["/api/v1/jobs/", "/api/v1/workspaces/", "/api/v1/groups/"]
        .iter()
        .any(|prefix| path.starts_with(prefix));
    let access = if worker {
        s.cfg
            .worker_token
            .as_deref()
            .is_some_and(|v| valid(token, v))
    } else {
        valid(token, admin(&s.cfg)) || (compute && valid(token, &s.cfg.token))
    };
    if !access {
        return Err(Error(
            StatusCode::UNAUTHORIZED,
            "missing or invalid credential".into(),
        ));
    }
    let local = matches!(
        path,
        "/api/v1/hostinfo"
            | "/api/v1/worker/service"
            | "/api/v1/orch-vpn/bootstrap"
            | "/api/v1/raft/status"
            | "/api/v1/raft/members"
            | "/api/v1/diagnostics"
            | "/api/v1/runtimes"
            | "/api/v1/gossip/members"
            | "/metrics"
    );
    if !local
        && let Some(id) = s.kv.leader()
        && id != s.kv.id()
    {
        let base = raft::route(&s, id).await?;
        if req.headers().contains_key("x-orch-forwarded") {
            return Err(Error::from(
                "leadership changed during forwarding".to_string(),
            ));
        }
        let uri = format!(
            "{}{}",
            base.trim_end_matches('/'),
            req.uri().path_and_query().ok_or_else(Error::missing)?
        );
        let out = s
            .client
            .request(req.method().clone(), uri)
            .bearer_auth(token)
            .header("x-orch-forwarded", "1")
            .header(header::CONTENT_TYPE, "application/json");
        let body = to_bytes(req.into_body(), LIMIT)
            .await
            .map_err(|_| Error::bad("oversize request"))?;
        let response = out
            .body(body)
            .send()
            .await
            .map_err(|e| Error::from(e.to_string()))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| Error::from(e.to_string()))?;
        return Ok((
            status,
            [(header::CONTENT_TYPE, "application/json")],
            Body::from(bytes),
        )
            .into_response());
    }
    Ok(next.run(req).await)
}
async fn ready(State(s): State<Shared>, headers: axum::http::HeaderMap) -> Result<Json<Value>> {
    let id =
        s.kv.leader()
            .ok_or_else(|| Error::from("no leader".to_owned()))?;
    if id == s.kv.id() {
        // A cached election result alone does not prove that a quorum remains.
        tokio::time::timeout(Duration::from_secs(2), s.kv.get("readiness"))
            .await
            .map_err(|_| Error::from("quorum check timed out".to_string()))??;
    } else {
        if headers.contains_key("x-orch-forwarded") {
            return Err(Error::from("leadership changed".to_owned()));
        }
        let url = raft::route(&s, id).await?;
        let response = s
            .client
            .get(format!("{}/api/ready", url.trim_end_matches('/')))
            .header("x-orch-forwarded", "1")
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .map_err(|_| Error::from("leader not reachable".to_owned()))?;
        if !response.status().is_success() {
            return Err(Error::from("leader not ready".to_owned()));
        }
    }
    Ok(Json(json!({"ready":true,"leader":id})))
}
async fn gossip(State(s): State<Shared>) -> Json<Value> {
    match &s.discovery {
        Some(d) => Json(json!(d.members().await)),
        None => Json(json!([])),
    }
}
async fn runtimes() -> Json<Value> {
    let mut list = orch_drivers::policy::runtimes();
    let r = tokio::task::spawn_blocking(orch_executor::available)
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    list.push(json!({"runtime":"mxc","available":r.is_ok(),"reason":r.err(),"kind":"compute"}));
    Json(json!(list))
}
async fn diagnostics(State(s): State<Shared>) -> Result<Json<Value>> {
    Ok(Json(json!({
        "version":option_env!("ORCH_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
        "commit":option_env!("ORCH_BUILD_COMMIT").unwrap_or("unknown"),
        "date":option_env!("ORCH_BUILD_DATE").unwrap_or("unknown"),
        "node":s.cfg.node, "raft":s.kv.status(false).await?,
        "runtimes":runtimes().await.0,"gossip":gossip(State(s)).await.0
    })))
}
pub async fn build(
    cfg: Config,
    kv: Kv,
    discovery: Option<Discovery>,
    compute: crate::compute::Kv,
) -> anyhow::Result<Router> {
    let mut http = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    if let Some(path) = std::env::var_os("ORCH_CA_FILE") {
        let roots = reqwest::Certificate::from_pem_bundle(&std::fs::read(path)?)?;
        anyhow::ensure!(!roots.is_empty(), "no certificates in ORCH_CA_FILE");
        for ca in roots {
            http = http.add_root_certificate(ca);
        }
    }
    let services = service_api::router(
        service_api::Config {
            dir: cfg.data_dir.join("services"),
            node_id: cfg.node.clone(),
            peers: cfg.service_peers.clone().into_iter().collect(),
            token: admin(&cfg).to_owned(),
            compute_budget: cfg.local_worker.then_some((cfg.cpu, cfg.memory_mb)),
            dns: cfg.dns,
            dns_zone: cfg.dns_zone.clone(),
            ingress: cfg.ingress,
            ingress_http: cfg.ingress_http.clone(),
            ingress_https: cfg.ingress_https.clone(),
        },
        kv.clone(),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let s = Arc::new(Control {
        cfg,
        kv: kv.clone(),
        discovery,
        client: http.build()?,
    });
    let router = Router::new()
        .route("/api/ready", get(ready))
        .route("/api/v1/ready", get(ready))
        .route("/api/health", get(|| async { Json(json!({"ok":true})) }))
        .route("/health", get(|| async { "ok" }))
        .route("/api/v1/raft/status", get(raft::status))
        .route("/api/v1/raft/members", get(raft::status))
        .route("/api/v1/raft/add-voter", post(raft::add))
        .route("/api/v1/raft/remove-voter", post(raft::remove))
        .route("/api/v1/gossip/members", get(gossip))
        .route("/api/v1/diagnostics", get(diagnostics))
        .route("/api/v1/runtimes", get(runtimes))
        .with_state(s.clone())
        .merge(services)
        .merge(crate::compute::routes(compute.clone()))
        .merge(jobs::router(compute))
        .merge(gateway::docs());
    Ok(orch_observability::instrument(router)
        .layer(DefaultBodyLimit::max(LIMIT))
        .layer(middleware::from_fn_with_state(s, authorize)))
}
