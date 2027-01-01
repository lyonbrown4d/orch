//! Production services API. The parent router authenticates these endpoints
//! with the administrator credential, including the internal driver endpoint.
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post},
};
use orch_consensus::Kv;
use orch_network::{Network, Route};
use orch_services::{App, DriverRequest, DriverResponse, Engine, View};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

pub struct Config {
    pub dir: PathBuf,
    pub node_id: String,
    pub peers: Vec<(String, String)>,
    pub token: String,
    pub dns: Option<SocketAddr>,
    pub ingress: Option<SocketAddr>,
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
fn parse<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Failure> {
    body.map(|b| b.0)
        .map_err(|e| error(e.status(), e.body_text()))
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
    let engine = Engine::open(&config.dir, &config.node_id, kv.clone())?;
    for (id, url) in config.peers {
        if id != config.node_id {
            engine.add_peer(&id, &url, &config.token)?;
        }
    }
    let network = Network::bind(config.dns, config.ingress)
        .await
        .map_err(|e| format!("bind service network listeners: {e}"))?;
    tracing::info!(dns=?network.dns_addr, ingress=?network.ingress_addr, "service listeners ready");
    let state = Arc::new(Services {
        engine,
        network,
        kv,
        host_snapshot: Mutex::new(None),
    });

    // A gateway on a follower serves the latest committed routes from the
    // local state machine. Only the leader may touch runtime instances.
    let routes = Arc::downgrade(&state);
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
    let reconcile = Arc::downgrade(&state);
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

async fn list(State(s): State<Shared>) -> Reply<Vec<View>> {
    s.engine.list().await.map(Json).map_err(unavailable)
}

#[derive(Default, Deserialize)]
struct EventQuery {
    app: Option<String>,
    workload: Option<String>,
    node: Option<String>,
    limit: Option<usize>,
}

async fn events(State(s): State<Shared>, Query(q): Query<EventQuery>) -> Reply<Vec<Value>> {
    let events = s.engine.events().await.map_err(unavailable)?;
    let filters = [("app", q.app), ("workload", q.workload), ("node", q.node)];
    Ok(Json(
        events
            .into_iter()
            .filter(|e| {
                filters.iter().all(|(key, filter)| {
                    filter
                        .as_deref()
                        .is_none_or(|v| e[*key].as_str() == Some(v))
                })
            })
            .take(q.limit.unwrap_or(usize::MAX))
            .collect(),
    ))
}

async fn service_nodes(State(s): State<Shared>) -> Reply<Vec<Value>> {
    s.engine.capacities().await.map(Json).map_err(unavailable)
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

async fn health(State(s): State<Shared>) -> Json<Value> {
    let leader = s.kv.leader();
    let mut healthy = leader.is_some();
    let mut checked_apps = None;
    let mut degraded = Vec::new();
    if leader == Some(s.kv.id()) {
        match s.engine.list().await {
            Ok(apps) => {
                checked_apps = Some(apps.len());
                degraded.extend(
                    apps.into_iter()
                        .filter(|v| v.state == "degraded")
                        .map(|v| v.name),
                );
                healthy = degraded.is_empty();
            }
            Err(_) => healthy = false,
        }
    }
    Json(json!({
        "healthy":healthy, "status":if healthy {"ok"} else {"unhealthy"}, "timestamp_ms":unix_ms(),
        "node":s.kv.id(), "leader":leader, "checked_apps":checked_apps, "degraded":degraded,
        "dns":s.network.dns_addr, "ingress":s.network.ingress_addr,
    }))
}

fn collect_host() -> Value {
    use sysinfo::{Disks, System};
    let mut system = System::new();
    system.refresh_cpu_all();
    let start = Instant::now();
    let disks: Vec<_> = Disks::new_with_refreshed_list()
        .iter()
        .take(24)
        .map(|disk| {
            let total = disk.total_space();
            let used = total.saturating_sub(disk.available_space());
            json!({
                "device": disk.name().to_string_lossy(),
                "mountpoint": disk.mount_point().to_string_lossy(),
                "fstype": disk.file_system().to_string_lossy(),
                "total_bytes": total,
                "free_bytes": disk.available_space(),
                "used_bytes": used,
                "used_percent": 100.0 * used as f64 / total.max(1) as f64
            })
        })
        .collect();
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.saturating_sub(start.elapsed()));
    system.refresh_cpu_usage();
    system.refresh_memory();
    let load = System::load_average();
    json!({
        "timestamp_ms":unix_ms(),
        "host":{"hostname":System::host_name(),"os":std::env::consts::OS,"arch":std::env::consts::ARCH,
            "platform":System::name(),"os_version":System::os_version(),"kernel_version":System::kernel_version(),
            "uptime_seconds":System::uptime(),"boot_time_unix":System::boot_time()},
        "cpu":{"logical_cores":system.cpus().len(),"model":system.cpus().first().map(|c|c.brand()),
            "usage_percent":system.global_cpu_usage()},
        "memory":{"total_bytes":system.total_memory(),"available_bytes":system.available_memory(),
            "used_bytes":system.used_memory(),"used_percent":100.0*system.used_memory() as f64/system.total_memory().max(1) as f64},
        "load":{"load1":load.one,"load5":load.five,"load15":load.fifteen},
        "disks":disks,
    })
}

async fn hostinfo(State(s): State<Shared>) -> Reply<Value> {
    // Share one CPU interval and disk enumeration across concurrent polling clients.
    let mut cache = s.host_snapshot.lock().await;
    if let Some((at, snapshot)) = cache.as_ref()
        && at.elapsed() < Duration::from_secs(2)
    {
        return Ok(Json(snapshot.clone()));
    }
    let snapshot = tokio::task::spawn_blocking(collect_host)
        .await
        .map_err(|e| unavailable(e.to_string()))?;
    *cache = Some((Instant::now(), snapshot.clone()));
    Ok(Json(snapshot))
}

async fn describe(State(s): State<Shared>, Path(name): Path<String>) -> Reply<View> {
    s.engine
        .list()
        .await
        .map_err(unavailable)?
        .into_iter()
        .find(|v| v.name == name)
        .map(Json)
        .ok_or_else(missing)
}

async fn revisions(State(s): State<Shared>, Path(name): Path<String>) -> Reply<Vec<u64>> {
    s.engine.revisions(&name).await.map(Json).map_err(conflict)
}

async fn instances(State(s): State<Shared>) -> Reply<Vec<Value>> {
    Ok(Json(instance_rows(
        s.engine.list().await.map_err(unavailable)?,
    )))
}

fn instance_rows(views: Vec<View>) -> Vec<Value> {
    let mut rows = Vec::new();
    for view in views {
        for instance in view.workloads {
            let mut row = json!(instance);
            row["app"] = json!(view.name);
            row["workload"] = json!(instance.name);
            row["revision"] = json!(view.revision);
            row["app_state"] = json!(view.state);
            rows.push(row);
        }
    }
    rows
}

async fn status(
    State(s): State<Shared>,
    Path((app, name)): Path<(String, String)>,
) -> Reply<Value> {
    let view = describe(State(s), Path(app)).await?.0;
    view.workloads
        .iter()
        .find(|w| w.name == name)
        .map(|instance| Json(json!(instance)))
        .ok_or_else(missing)
}

async fn volumes(State(s): State<Shared>) -> Reply<Vec<Value>> {
    s.engine.volumes().await.map(Json).map_err(unavailable)
}

async fn routes_snapshot(State(s): State<Shared>) -> Json<Vec<Route>> {
    Json(s.engine.routes())
}

async fn deploy(s: Shared, app: App) -> Reply<View> {
    app.validate()
        .map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    let outcome = s.engine.apply(app).await;
    s.network.update(s.engine.routes());
    outcome.map(Json).map_err(conflict)
}

async fn apply(State(s): State<Shared>, body: Result<Json<App>, JsonRejection>) -> Reply<View> {
    deploy(s, parse(body)?).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    filename: String,
    source: String,
}

async fn source(State(s): State<Shared>, body: Result<Json<Source>, JsonRejection>) -> Reply<View> {
    let input = parse(body)?;
    // Only the format is inferred from the name. Never open a caller-supplied path.
    let app = orch_manifest::parse(std::path::Path::new(&input.filename), &input.source)
        .map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    deploy(s, app).await
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Operation {
    target: Option<String>,
}

type OperationBody = Result<Option<Json<Operation>>, JsonRejection>;

fn parse_operation(body: OperationBody) -> Result<Operation, Failure> {
    body.map_err(|e| error(e.status(), e.body_text()))
        .map(|op| op.map(|b| b.0).unwrap_or_default())
}

async fn workload_action(
    State(s): State<Shared>,
    Path((app, workload, operation)): Path<(String, String, String)>,
    body: OperationBody,
) -> Reply<View> {
    let op = parse_operation(body)?;
    if !matches!(
        operation.as_str(),
        "start" | "stop" | "restart" | "migrate" | "failover" | "rebalance"
    ) {
        return Err(error(StatusCode::NOT_FOUND, "unknown workload operation"));
    }
    let outcome = s
        .engine
        .workload_action(&app, &workload, &operation, op.target.as_deref())
        .await;
    s.network.update(s.engine.routes());
    outcome.map(Json).map_err(conflict)
}

async fn action(
    State(s): State<Shared>,
    Path((name, operation)): Path<(String, String)>,
    body: OperationBody,
) -> Reply<View> {
    let op = parse_operation(body)?;
    change(s, &name, &operation, op.target.as_deref()).await
}

async fn remove(State(s): State<Shared>, Path(name): Path<String>) -> Reply<View> {
    change(s, &name, "delete", None).await
}

async fn change(s: Shared, name: &str, operation: &str, target: Option<&str>) -> Reply<View> {
    if !matches!(
        operation,
        "start" | "stop" | "restart" | "delete" | "rollback" | "migrate" | "failover" | "rebalance"
    ) {
        return Err(error(StatusCode::NOT_FOUND, "unknown service operation"));
    }
    let outcome = s.engine.action(name, operation, target).await;
    s.network.update(s.engine.routes());
    outcome.map(Json).map_err(conflict)
}

#[derive(Default, Deserialize)]
struct LogQuery {
    workload: Option<String>,
    tail: Option<usize>,
}

async fn logs(
    State(s): State<Shared>,
    Path(app): Path<String>,
    Query(query): Query<LogQuery>,
) -> Reply<Value> {
    let workload = match query.workload.filter(|name| !name.is_empty()) {
        Some(name) => name,
        None => {
            let view = describe(State(s.clone()), Path(app.clone())).await?.0;
            if view.workloads.len() != 1 {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "specify workload for multi-workload app",
                ));
            }
            view.workloads[0].name.clone()
        }
    };
    read_logs(s, app, workload, query.tail).await
}

async fn workload_logs(
    State(s): State<Shared>,
    Path((app, name)): Path<(String, String)>,
    Query(query): Query<LogQuery>,
) -> Reply<Value> {
    read_logs(s, app, name, query.tail).await
}

async fn read_logs(s: Shared, app: String, workload: String, tail: Option<usize>) -> Reply<Value> {
    let count = tail.unwrap_or(100);
    if !(1..=10000).contains(&count) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "tail must be between 1 and 10000",
        ));
    }
    let text = s
        .engine
        .logs(&app, &workload, count)
        .await
        .map_err(conflict)?;
    Ok(Json(json!({"logs":text})))
}

async fn driver(
    State(s): State<Shared>,
    body: Result<Json<DriverRequest>, JsonRejection>,
) -> Reply<DriverResponse> {
    s.engine
        .driver_request(parse(body)?)
        .await
        .map(Json)
        .map_err(conflict)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request},
    };
    use tower::ServiceExt;

    async fn request(router: &Router, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder().uri(format!("/api/v1/{path}"));
        let payload = if let Some(json) = body {
            req = req
                .method(Method::POST)
                .header("content-type", "application/json");
            Body::from(json.to_string())
        } else {
            Body::empty()
        };
        let response = router
            .clone()
            .oneshot(req.body(payload).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[test]
    fn stopped_workload_does_not_inherit_its_apps_state() {
        let view = View {
            name: "shop".into(),
            revision: 2,
            state: "running".into(),
            workloads: vec![orch_services::Instance {
                name: "api".into(),
                state: "stopped".into(),
                node: "node-a".into(),
                runtime: "docker".into(),
                healthy: false,
                address: String::new(),
                restarts: 0,
            }],
            errors: vec![],
        };
        let rows = instance_rows(vec![view]);
        assert_eq!(rows[0]["app"], "shop");
        assert_eq!(rows[0]["workload"], "api");
        assert_eq!(rows[0]["app_state"], "running");
        assert_eq!(rows[0]["state"], "stopped");
    }

    #[tokio::test]
    async fn temporary_control_plane_checks_all_service_routes_without_starting_workloads() {
        let temp = tempfile::tempdir().unwrap();
        let kv = Kv::open(orch_consensus::Config::single(temp.path().join("raft")))
            .await
            .unwrap();
        let routes = router(
            Config {
                dir: temp.path().to_owned(),
                node_id: "local".into(),
                peers: Vec::new(),
                token: "unused".into(),
                dns: None,
                ingress: None,
            },
            kv.clone(),
        )
        .await
        .unwrap();
        for path in [
            "apps",
            "assignments",
            "volumes",
            "workloads",
            "routes",
            "events",
            "events?node=local&limit=1",
        ] {
            let (code, body) = request(&routes, path, None).await;
            assert_eq!(code, StatusCode::OK, "GET {path}");
            assert_eq!(body, json!([]));
        }
        let (code, body) = request(&routes, "health", None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["healthy"], true);
        assert_eq!(body["checked_apps"], 0);
        let (code, body) = request(&routes, "service-nodes", None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body[0]["reachable"], true);
        assert_eq!(body[0]["node"], "local");
        let (code, body) = request(&routes, "hostinfo", None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["host"]["os"], std::env::consts::OS);
        assert!(body["memory"]["total_bytes"].is_u64());
        assert!(body["disks"].is_array());
        for path in ["apps/not-here", "workloads/no/such/status"] {
            let (code, body) = request(&routes, path, None).await;
            assert_eq!(code, StatusCode::NOT_FOUND);
            assert!(body["error"].is_string());
        }
        for (path, body, expected) in [
            (
                "apps",
                json!({"name":"bad","workloads":[]}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "deploy/source",
                json!({"filename":"bad.json","source":"{"}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            ("apps/missing/rollback", json!({}), StatusCode::CONFLICT),
            ("apps/missing/unsupported", json!({}), StatusCode::NOT_FOUND),
            (
                "workloads/missing/api/delete",
                json!({}),
                StatusCode::NOT_FOUND,
            ),
            (
                "workloads/missing/api/rollback",
                json!({}),
                StatusCode::NOT_FOUND,
            ),
            (
                "workloads/missing/api/stop",
                json!({"extra":true}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let (code, reply) = request(&routes, path, Some(body)).await;
            assert_eq!(code, expected, "POST {path}");
            assert!(reply["error"].is_string());
        }
        for op in [
            "start",
            "stop",
            "restart",
            "migrate",
            "failover",
            "rebalance",
        ] {
            let body = if op == "migrate" {
                json!({"target":"node-b"})
            } else {
                json!({})
            };
            let path = format!("workloads/missing/api/{op}");
            let (code, reply) = request(&routes, &path, Some(body)).await;
            assert_eq!(code, StatusCode::CONFLICT, "POST {path}");
            assert!(reply["error"].is_string());
        }
        let (code, reply) = request(&routes, "apps/abc/logs?workload=api&tail=20000", None).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(reply["error"].is_string());
        let (code, body) = request(
            &routes,
            "worker/service",
            Some(json!({
                "node":"local","op":"capacity","app":"","workload":{},"tail":0
            })),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert!(body["cpu"].as_u64().is_some_and(|v| v > 0));
        drop(routes);
        kv.shutdown().await.unwrap();
    }
}
