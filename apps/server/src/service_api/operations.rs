//! Deployment, lifecycle actions and authenticated service driver requests.

use super::{
    Failure, Reply, Shared, conflict, error,
    namespace::{Namespace, ScopedView},
};
use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
};
use orch_services::{App, DriverRequest, DriverResponse};
use serde::Deserialize;

fn parse<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Failure> {
    body.map(|b| b.0)
        .map_err(|e| error(e.status(), e.body_text()))
}

async fn deploy(s: Shared, ns: Namespace, mut app: App) -> Reply<ScopedView> {
    app.name = ns.key(&app.name)?;
    app.validate()
        .map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    let outcome = s.engine.apply(app).await;
    s.network.update(s.engine.routes());
    outcome.map(ScopedView::from).map(Json).map_err(conflict)
}

pub(super) async fn apply(
    State(s): State<Shared>,
    Query(ns): Query<Namespace>,
    body: Result<Json<App>, JsonRejection>,
) -> Reply<ScopedView> {
    deploy(s, ns, parse(body)?).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    filename: String,
    source: String,
}

pub(super) async fn source(
    State(s): State<Shared>,
    Query(ns): Query<Namespace>,
    body: Result<Json<Source>, JsonRejection>,
) -> Reply<ScopedView> {
    let input = parse(body)?;
    // Only the format is inferred from the name. Never open a caller-supplied path.
    let app = orch_manifest::parse(std::path::Path::new(&input.filename), &input.source)
        .map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    deploy(s, ns, app).await
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Operation {
    target: Option<String>,
    #[serde(default, deserialize_with = "selection")]
    workloads: Option<Vec<String>>,
}

// Explicit null or an empty selection must never expand to the entire app.
fn selection<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    let names = Vec::<String>::deserialize(d)?;
    if !(1..=256).contains(&names.len()) || names.iter().any(|n| n.trim().is_empty()) {
        return Err(serde::de::Error::custom("expected 1..256 workload names"));
    }
    Ok(Some(names))
}

type OperationBody = Result<Option<Json<Operation>>, JsonRejection>;

fn parse_operation(body: OperationBody) -> Result<Operation, Failure> {
    body.map_err(|e| error(e.status(), e.body_text()))
        .map(|op| op.map(|b| b.0).unwrap_or_default())
}

pub(super) async fn workload_action(
    State(s): State<Shared>,
    Query(ns): Query<Namespace>,
    Path((app, workload, operation)): Path<(String, String, String)>,
    body: OperationBody,
) -> Reply<ScopedView> {
    let op = parse_operation(body)?;
    if op.workloads.is_some() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "use the app endpoint for a batch",
        ));
    }
    let app = ns.key(&app)?;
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
    outcome.map(ScopedView::from).map(Json).map_err(conflict)
}

pub(super) async fn action(
    State(s): State<Shared>,
    Query(ns): Query<Namespace>,
    Path((name, operation)): Path<(String, String)>,
    body: OperationBody,
) -> Reply<ScopedView> {
    let op = parse_operation(body)?;
    change(s, &ns.key(&name)?, &operation, op).await
}

pub(super) async fn remove(
    State(s): State<Shared>,
    Query(ns): Query<Namespace>,
    Path(name): Path<String>,
) -> Reply<ScopedView> {
    change(s, &ns.key(&name)?, "delete", Operation::default()).await
}

async fn change(s: Shared, name: &str, operation: &str, op: Operation) -> Reply<ScopedView> {
    if !matches!(
        operation,
        "start" | "stop" | "restart" | "delete" | "rollback" | "migrate" | "failover" | "rebalance"
    ) {
        return Err(error(StatusCode::NOT_FOUND, "unknown service operation"));
    }
    let target = op.target.as_deref();
    let outcome = match op.workloads {
        Some(_) if matches!(operation, "delete" | "rollback") => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "operation requires a whole app",
            ));
        }
        Some(names) => {
            s.engine
                .workloads_action(name, &names, operation, target)
                .await
        }
        None => s.engine.action(name, operation, target).await,
    };
    s.network.update(s.engine.routes());
    outcome.map(ScopedView::from).map(Json).map_err(conflict)
}

pub(super) async fn driver(
    State(s): State<Shared>,
    body: Result<Json<DriverRequest>, JsonRejection>,
) -> Reply<DriverResponse> {
    s.engine
        .driver_request(parse(body)?)
        .await
        .map(Json)
        .map_err(conflict)
}
