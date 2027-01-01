//! Production services API. The parent router authenticates these endpoints
//! with the administrator credential, including the internal driver endpoint.

mod diagnostics;
mod namespace;
mod operations;
mod queries;
mod vpn;

use axum::{
    Json, Router,
    http::StatusCode,
    routing::{get, post},
};
use diagnostics::{health, hostinfo, service_nodes};
use operations::{action, apply, driver, remove, source, workload_action};
use orch_consensus::Kv;
use orch_network::{Listeners, Network};
use orch_services::Engine;
use queries::{
    describe, events, instances, list, logs, revisions, routes_snapshot, status, volumes,
    workload_logs,
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub struct Config {
    pub compute_budget: Option<(u32, u64)>,
    pub dir: PathBuf,
    pub node_id: String,
    pub peers: Vec<(String, String)>,
    pub token: String,
    pub dns: Option<SocketAddr>,
    pub ingress: Option<SocketAddr>,
    pub dns_zone: String,
    pub ingress_http: Vec<SocketAddr>,
    pub ingress_https: Vec<SocketAddr>,
}

struct Services {
    engine: Engine,
    network: Network,
    kv: Kv,
    host_snapshot: Mutex<Option<(Instant, Value)>>,
}
type Shared = Arc<Services>;
type Failure = (StatusCode, Json<Value>);
type Reply<T> = Result<Json<T>, Failure>;

fn error(code: StatusCode, why: impl ToString) -> Failure {
    (code, Json(json!({"error":why.to_string()})))
}

fn unavailable(msg: String) -> Failure {
    error(StatusCode::SERVICE_UNAVAILABLE, msg)
}

fn conflict(msg: String) -> Failure {
    error(StatusCode::CONFLICT, msg)
}

fn missing() -> Failure {
    error(StatusCode::NOT_FOUND, "service or workload not found")
}

pub async fn router(config: Config, kv: Kv) -> Result<Router, String> {
    let dns_zone = orch_network::normalize_zone(&config.dns_zone)?;
    let engine = Engine::open_with_dns_zone(
        &config.dir,
        &config.node_id,
        kv.clone(),
        config.compute_budget,
        &dns_zone,
    )?;
    for (id, url) in config.peers {
        if id != config.node_id {
            engine.add_peer(&id, &url, &config.token)?;
        }
    }
    let network = Listeners {
        dns: config.dns,
        dns_zone,
        ingress: config.ingress,
        ingress_http: config.ingress_http,
        ingress_https: config.ingress_https,
    }
    .bind()
    .await
    .map_err(|e| format!("bind service network listeners: {e}"))?;
    tracing::info!(dns=?network.dns_addr, zone=%network.dns_zone, http=?network.ingress_http, https=?network.ingress_https, "service listeners ready");
    let state = Arc::new(Services {
        engine,
        network,
        kv,
        host_snapshot: Mutex::new(None),
    });

    start_background_sync(&state);

    Ok(Router::new()
        .route("/api/v1/apps", get(list).post(apply))
        .route("/api/v1/apps/{name}", get(describe).delete(remove))
        .route("/api/v1/apps/{name}/logs", get(logs))
        .route("/api/v1/apps/{name}/revisions", get(revisions))
        .route("/api/v1/apps/{name}/{action}", post(action))
        .route("/api/v1/deploy", post(apply))
        .route("/api/v1/deploy/source", post(source))
        .route("/api/v1/workloads", get(instances))
        .route("/api/v1/assignments", get(instances))
        .route("/api/v1/events", get(events))
        .route("/api/v1/service-nodes", get(service_nodes))
        .route("/api/v1/hostinfo", get(hostinfo))
        .route("/api/v1/health", get(health))
        .route("/api/v1/volumes", get(volumes))
        .route("/api/v1/routes", get(routes_snapshot))
        .route("/api/v1/orch-vpn/bootstrap", get(vpn::bootstrap))
        .route(
            "/api/v1/workloads/{app}/{workload}/{action}",
            post(workload_action),
        )
        .route("/api/v1/workloads/{app}/{workload}/status", get(status))
        .route(
            "/api/v1/workloads/{app}/{workload}/logs",
            get(workload_logs),
        )
        .route("/api/v1/worker/service", post(driver))
        .with_state(state))
}

fn start_background_sync(state: &Shared) {
    // A gateway on a follower serves the latest committed routes from the
    // local state machine. Only the leader may touch runtime instances.
    let routes = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(s) = routes.upgrade() else { break };
            match s.engine.refresh_routes().await {
                Ok(()) => s.network.update(s.engine.routes()),
                Err(e) => tracing::warn!(error=%e, "cannot refresh replicated routes"),
            }
        }
    });
    let reconcile = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(s) = reconcile.upgrade() else { break };
            if s.kv.leader() == Some(s.kv.id()) {
                if let Err(e) = s.engine.reconcile().await {
                    tracing::warn!(error=%e, "service reconciliation failed");
                }
                s.network.update(s.engine.routes());
            }
        }
    });
}

#[cfg(test)]
mod tests;
