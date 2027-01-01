//! Deployment, lifecycle actions and authenticated service driver requests.

use super::{Failure, Reply, Shared, conflict, error};
use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use orch_services::{App, DriverRequest, DriverResponse, View};
use serde::Deserialize;

fn parse<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Failure> {
    body.map(|b| b.0)
        .map_err(|e| error(e.status(), e.body_text()))
}

async fn deploy(s: Shared, app: App) -> Reply<View> {
    app.validate()
        .map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    let outcome = s.engine.apply(app).await;
    s.network.update(s.engine.routes());
    outcome.map(Json).map_err(conflict)
}

pub(super) async fn apply(
    State(s): State<Shared>,
    body: Result<Json<App>, JsonRejection>,
) -> Reply<View> {
    deploy(s, parse(body)?).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    filename: String,
    source: String,
}

pub(super) async fn source(
    State(s): State<Shared>,
    body: Result<Json<Source>, JsonRejection>,
) -> Reply<View> {
    let input = parse(body)?;
    // Only the format is inferred from the name. Never open a caller-supplied path.
    let app = orch_manifest::parse(std::path::Path::new(&input.filename), &input.source)
        .map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    deploy(s, app).await
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Operation {
    target: Option<String>,
}

type OperationBody = Result<Option<Json<Operation>>, JsonRejection>;

fn parse_operation(body: OperationBody) -> Result<Operation, Failure> {
    body.map_err(|e| error(e.status(), e.body_text()))
        .map(|op| op.map(|b| b.0).unwrap_or_default())
}

pub(super) async fn workload_action(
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

pub(super) async fn action(
    State(s): State<Shared>,
    Path((name, operation)): Path<(String, String)>,
    body: OperationBody,
) -> Reply<View> {
    let op = parse_operation(body)?;
    change(s, &name, &operation, op.target.as_deref()).await
}

pub(super) async fn remove(State(s): State<Shared>, Path(name): Path<String>) -> Reply<View> {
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
