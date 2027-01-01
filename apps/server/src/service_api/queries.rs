//! Read-only service and workload endpoints.

use super::{Reply, Shared, conflict, error, missing, unavailable};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use orch_network::Route;
use orch_services::View;
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) async fn list(State(s): State<Shared>) -> Reply<Vec<View>> {
    s.engine.list().await.map(Json).map_err(unavailable)
}

#[derive(Default, Deserialize)]
pub(super) struct EventQuery {
    app: Option<String>,
    workload: Option<String>,
    node: Option<String>,
    limit: Option<usize>,
}

pub(super) async fn events(
    State(s): State<Shared>,
    Query(q): Query<EventQuery>,
) -> Reply<Vec<Value>> {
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

pub(super) async fn describe(State(s): State<Shared>, Path(name): Path<String>) -> Reply<View> {
    s.engine
        .list()
        .await
        .map_err(unavailable)?
        .into_iter()
        .find(|v| v.name == name)
        .map(Json)
        .ok_or_else(missing)
}

pub(super) async fn revisions(
    State(s): State<Shared>,
    Path(name): Path<String>,
) -> Reply<Vec<u64>> {
    s.engine.revisions(&name).await.map(Json).map_err(conflict)
}

pub(super) async fn instances(State(s): State<Shared>) -> Reply<Vec<Value>> {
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

pub(super) async fn status(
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

pub(super) async fn volumes(State(s): State<Shared>) -> Reply<Vec<Value>> {
    s.engine.volumes().await.map(Json).map_err(unavailable)
}

pub(super) async fn routes_snapshot(State(s): State<Shared>) -> Json<Vec<Route>> {
    Json(s.engine.routes())
}

#[derive(Default, Deserialize)]
pub(super) struct LogQuery {
    workload: Option<String>,
    tail: Option<usize>,
}

pub(super) async fn logs(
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

pub(super) async fn workload_logs(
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
