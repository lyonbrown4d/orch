//! Exercise the public request/response shapes used by Swagger clients.
mod compute;
mod storage;
mod transfer;

use super::{models, schema, spec};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn query_names(operation: &Value) -> BTreeSet<&str> {
    operation["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["in"] == "query")
        .map(|p| p["name"].as_str().unwrap())
        .collect()
}

fn request(operation: &Value) -> &Value {
    &operation["requestBody"]["content"]["application/json"]["schema"]
}

fn response(operation: &Value) -> &Value {
    &operation["responses"]["200"]["content"]["application/json"]["schema"]
}

#[test]
fn namespace_and_selection_are_scoped_to_the_right_operations() {
    let doc = spec();
    let paths = &doc["paths"];
    for path in [
        "/api/v1/apps",
        "/api/v1/apps/{name}/logs",
        "/api/v1/deploy/source",
        "/api/v1/events",
        "/api/v1/assignments",
        "/api/v1/workloads/{app}/{workload}/status",
        "/api/v1/volumes",
        "/api/v1/routes",
    ] {
        for op in paths[path].as_object().unwrap().values() {
            assert!(query_names(op).contains("namespace"), "{path}");
        }
    }
    let batch = &paths["/api/v1/apps/{name}/{action}"]["post"];
    let single = &paths["/api/v1/workloads/{app}/{workload}/{action}"]["post"];
    assert_eq!(request(batch), &schema("Operation"));
    assert_eq!(request(single), &schema("WorkloadOperation"));
    let types = &doc["components"]["schemas"];
    let workloads = &types["Operation"]["properties"]["workloads"];
    assert_eq!(workloads["minItems"], 1);
    assert_eq!(workloads["maxItems"], 256);
    assert!(
        types["WorkloadOperation"]["properties"]
            .get("workloads")
            .is_none()
    );
    let app: orch_services::App =
        serde_json::from_value(types["App"]["examples"][0].clone()).unwrap();
    app.validate().unwrap();
}

#[test]
fn jobs_distinguish_list_pagination_and_worker_session() {
    let doc = spec();
    let paths = &doc["paths"];
    let jobs = &paths["/api/v1/jobs"];
    assert_eq!(
        query_names(&jobs["get"]),
        BTreeSet::from(["after", "limit"])
    );
    assert!(query_names(&jobs["post"]).is_empty());
    assert_eq!(
        request(&paths["/api/v1/worker/poll"]["post"]),
        &schema("Poll")
    );

    let types = &doc["components"]["schemas"];
    let fields = &types["Job"]["properties"];
    let job = json!({
        "id":"id","argv":["test"],"status":"reserved","snapshot_id":"snapshot",
        "created_ms":123,"started_ms":null,"cancel_requested":false,
        "snapshot_bytes":1024,"cpu":1,"memory_mb":512
    });
    let decoded: orch_model::Job = serde_json::from_value(job).unwrap();
    let job = json!(decoded);
    let keys = |v: &Value| {
        v.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(keys(fields), keys(&job));
    assert!(
        fields["status"]["enum"]
            .as_array()
            .unwrap()
            .contains(&job["status"])
    );

    let mut input = json!({
        "id":"worker","os":"linux","arch":"amd64","toolchains":[],
        "cpu":1,"memory_mb":512,"sandbox":true
    });
    assert!(serde_json::from_value::<orch_model::Poll>(input.clone()).is_err());
    input["session"] = json!(uuid::Uuid::new_v4().to_string());
    let single: orch_model::Poll = serde_json::from_value(input.clone()).unwrap();
    assert_eq!(single.concurrency, None);
    input["concurrency"] = json!(4);
    let multiple: orch_model::Poll = serde_json::from_value(input).unwrap();
    assert_eq!(multiple.concurrency, Some(4));
    assert_eq!(types["Poll"]["allOf"][0], schema("Node"));
    assert_eq!(types["Poll"]["allOf"][1]["required"], json!(["session"]));
    let concurrency = &types["Poll"]["allOf"][1]["properties"]["concurrency"];
    assert_eq!(concurrency["minimum"], 1);
    assert_eq!(concurrency["default"], 1);
}

#[test]
fn only_administrators_can_confirm_unknown_job_termination() {
    let doc = spec();
    let operation = &doc["paths"]["/api/v1/maintenance/jobs/{id}/confirm-stopped"]["post"];
    assert_eq!(operation["security"], json!([{"Admin":[]}]));
    assert_eq!(operation["requestBody"]["required"], true);
    assert_eq!(request(operation), &schema("Confirmation"));
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"],
        schema("Job")
    );
    let confirmation = &doc["components"]["schemas"]["Confirmation"];
    assert_eq!(
        confirmation["required"],
        json!(["node", "reason", "confirmed"])
    );
    assert_eq!(confirmation["additionalProperties"], false);
    let fields = &confirmation["properties"];
    assert_eq!(fields["node"]["minLength"], 1);
    assert_eq!(fields["confirmed"]["const"], true);
    assert_eq!(fields["reason"]["maxLength"], 1024);
    assert_eq!(fields["reason"]["pattern"], "\\S");
}

#[test]
fn cluster_administration_is_distinct_from_compute_diagnostics() {
    let doc = spec();
    let paths = &doc["paths"];
    for (path, name) in [
        ("/api/v1/raft/add-voter", "AddVoter"),
        ("/api/v1/raft/remove-voter", "RemoveVoter"),
    ] {
        assert_eq!(request(&paths[path]["post"]), &schema(name));
    }
    let vpn = &paths["/api/v1/orch-vpn/bootstrap"]["get"];
    assert_eq!(vpn["security"], json!([{"Admin":[]}]));
    assert_eq!(
        vpn["responses"]["200"]["content"]["application/json"]["schema"],
        schema("VpnBootstrap")
    );
    let types = models();
    assert_eq!(
        types["Diagnostics"]["properties"]["raft"],
        schema("RaftStatus")
    );
    assert!(types["RaftStatus"]["properties"].get("details").is_none());
    assert_eq!(
        types["Raft"]["allOf"][1]["properties"]["details"],
        schema("[]RaftMember")
    );
}
