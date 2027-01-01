use super::{query_names, request, response, schema, spec};
use orch_model::{DeltaPoll, Submit};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn parameter<'a>(op: &'a Value, name: &str) -> &'a Value {
    op["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == name)
        .unwrap()
}

#[test]
fn compute_resources_use_scoped_credentials_and_expected_bodies() {
    let doc = spec();
    for (path, method, input, output) in [
        ("pool", "get", "", "Pool"),
        ("workspaces", "get", "", "[]Workspace"),
        ("workspaces/{name}", "get", "", "Workspace"),
        ("workspaces/{name}", "put", "WorkspaceSave", "Workspace"),
        ("workspaces/{name}", "delete", "", "Workspace"),
        ("workspaces/{name}/snapshot", "get", "", "Snapshot"),
        ("workspaces/{name}/run", "post", "WorkspaceRun", "Job"),
        ("groups", "get", "", "[]Group"),
        ("groups", "post", "GroupSubmit", "Group"),
        ("groups/{id}", "get", "", "Group"),
        ("groups/{id}/cancel", "post", "", "Group"),
    ] {
        let op = &doc["paths"][format!("/api/v1/{path}")][method];
        assert_eq!(op["security"], json!([{"Compute":[]}]), "{method} {path}");
        assert_eq!(response(op), &schema(output), "{method} {path}");
        if input.is_empty() {
            assert!(op.get("requestBody").is_none(), "{method} {path}");
        } else {
            assert_eq!(op["requestBody"]["required"], true);
            assert_eq!(request(op), &schema(input));
        }
        if path.contains("{name}") {
            assert_eq!(parameter(op, "name")["schema"], schema("WorkspaceName"));
        }
        if path.contains("{id}") {
            assert_eq!(parameter(op, "id")["schema"], schema("GroupId"));
        }
    }
}

#[test]
fn workspace_and_group_cursors_have_separate_domains() {
    let doc = spec();
    for (path, cursor, default, maximum) in [
        ("/api/v1/workspaces", "WorkspaceName", 100, 500),
        ("/api/v1/groups", "GroupId", 10, 20),
    ] {
        let op = &doc["paths"][path]["get"];
        assert_eq!(query_names(op), BTreeSet::from(["after", "limit"]));
        assert_eq!(parameter(op, "after")["schema"], schema(cursor));
        let limit = &parameter(op, "limit")["schema"];
        assert_eq!(limit["default"], default);
        assert_eq!(limit["minimum"], 1);
        assert_eq!(limit["maximum"], maximum);
    }
    assert!(query_names(&doc["paths"]["/api/v1/groups"]["post"]).is_empty());
}

#[test]
fn saved_workspaces_pin_reads_runs_and_writes_to_a_revision() {
    let doc = spec();
    let paths = &doc["paths"];
    let item = &paths["/api/v1/workspaces/{name}"];
    let checkout = &paths["/api/v1/workspaces/{name}/snapshot"]["get"];
    for op in [&item["delete"], checkout] {
        let revision = parameter(op, "revision");
        assert_eq!(revision["in"], "query");
        assert_eq!(revision["required"], true);
        assert_eq!(revision["schema"], schema("WorkspaceRevision"));
    }
    for op in [
        &item["put"],
        &item["delete"],
        checkout,
        &paths["/api/v1/workspaces/{name}/run"]["post"],
    ] {
        assert!(op["responses"]["404"].is_object());
        assert!(op["responses"]["409"].is_object());
    }
    assert!(item["put"]["responses"]["412"].is_object());
    let types = &doc["components"]["schemas"];
    let save = &types["WorkspaceSave"];
    assert!(
        save["required"]
            .as_array()
            .unwrap()
            .contains(&json!("base"))
    );
    assert_eq!(
        save["properties"]["base"]["anyOf"],
        json!([schema("WorkspaceRevision"),{"type":"null"}])
    );
    assert_eq!(save["properties"]["snapshot"], schema("Transfer"));
    let mut submit = types["Submit"].clone();
    submit["properties"]["snapshot"] = schema("WorkspaceRevision");
    assert_eq!(submit, types["WorkspaceRun"]);
    let pinned: Submit<String> = serde_json::from_value(json!({
        "snapshot":types["Transfer"]["examples"][0]["id"],"key":"verify",
        "argv":["test"],"cpu":1,"memory_mb":512,"timeout_secs":600
    }))
    .unwrap();
    assert!(orch_workspace::valid_blob_id(&pinned.snapshot));
}

#[test]
fn group_input_is_exclusive_and_tasks_share_command_validation() {
    let doc = spec();
    let types = &doc["components"]["schemas"];
    let submit = &types["GroupSubmit"];
    assert_eq!(submit["oneOf"].as_array().unwrap().len(), 2);
    for (field, ty) in [("workspace", "WorkspaceRef"), ("snapshot", "Transfer")] {
        assert!(
            submit["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .any(|branch| branch["required"] == json!([field])
                    && branch["properties"][field] == schema(ty))
        );
    }
    for code in ["404", "409", "412"] {
        assert!(doc["paths"]["/api/v1/groups"]["post"]["responses"][code].is_object());
    }
    let tasks = &submit["properties"]["tasks"];
    assert_eq!(tasks["minItems"], 1);
    assert_eq!(tasks["maxItems"], 64);
    let mut task = types["GroupTask"]["properties"].clone();
    for (key, default) in [("cpu", 1), ("memory_mb", 512), ("timeout_secs", 600)] {
        assert_eq!(
            task[key].as_object_mut().unwrap().remove("default"),
            Some(json!(default))
        );
    }
    for key in [
        "argv",
        "toolchains",
        "os",
        "arch",
        "cpu",
        "memory_mb",
        "timeout_secs",
        "artifacts",
    ] {
        assert_eq!(task[key], types["Submit"]["properties"][key], "{key}");
    }
    assert!(task.get("key").is_none() && task.get("snapshot").is_none());
    assert_eq!(
        types["Group"]["properties"]["tasks"]["items"],
        schema("GroupMember")
    );
    assert_eq!(types["GroupMember"]["properties"]["job"], schema("Job"));
}

#[test]
fn load_samples_are_optional_and_pool_distinguishes_reserved_from_free() {
    let doc = spec();
    let types = &doc["components"]["schemas"];
    let load = json!({"cpu_percent":12.5,"memory_total_mb":8192,"memory_used_mb":4400});
    let mut request = json!({
        "poll":{"id":"node","os":"linux","arch":"amd64","cpu":1,"memory_mb":256,
            "sandbox":true,"toolchains":[],"session":uuid::Uuid::new_v4().to_string()},
        "cached":[],"load":load
    });
    let poll: DeltaPoll = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(json!(poll.load.unwrap()), load);
    request.as_object_mut().unwrap().remove("load");
    assert!(
        serde_json::from_value::<DeltaPoll>(request)
            .unwrap()
            .load
            .is_none()
    );
    let sample = &types["DeltaPoll"]["properties"]["load"]["anyOf"];
    assert_eq!(sample, &json!([schema("HostLoad"),{"type":"null"}]));
    assert_eq!(types["PoolWorker"]["properties"]["load"]["anyOf"], *sample);
    assert_eq!(
        types["HostLoad"]["properties"]["cpu_percent"]["maximum"],
        100
    );
    for ty in ["PoolWorker", "PoolTotals"] {
        for field in ["total", "reserved", "free"] {
            assert_eq!(types[ty]["properties"][field], schema("Capacity"));
        }
    }
    assert_eq!(types["Pool"]["properties"]["queue"], schema("QueueDemand"));
    assert_eq!(
        types["QueueDemand"]["properties"]["oldest_wait_ms"]["type"],
        json!(["integer", "null"])
    );
}
