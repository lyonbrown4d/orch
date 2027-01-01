use super::*;
use crate::commands::{Cli, Command};
use clap::Parser;
use serde_json::json;

#[test]
fn bridge_requires_a_fixed_workspace() {
    assert!(Cli::try_parse_from(["orch", "mcp"]).is_err());
    assert!(matches!(
        Cli::try_parse_from(["orch", "mcp", "--workspace", "."])
            .unwrap()
            .command,
        Command::Mcp(_)
    ));
}

#[test]
fn only_compute_tools_are_advertised() {
    let tools = Compute::tool_router().list_all();
    let names = tools
        .iter()
        .map(|t| t.name.as_ref())
        .collect::<std::collections::BTreeSet<_>>();
    let expected: std::collections::BTreeSet<&str> = [
        "orch_jobs",
        "orch_job",
        "orch_logs",
        "orch_pool",
        "orch_cancel",
        "orch_run",
        "orch_group_run",
        "orch_groups",
        "orch_group",
        "orch_group_cancel",
        "orch_workspaces",
        "orch_workspace",
        "orch_workspace_run",
    ]
    .into_iter()
    .collect();
    assert_eq!(names, expected);
    let run = tools.iter().find(|t| t.name == "orch_run").unwrap();
    let schema = json!(run.input_schema);
    assert!(schema["properties"]["argv"].is_object(), "{schema}");
    assert!(schema["properties"].get("workspace").is_none());
}

#[test]
fn tools_reject_extra_authority_before_capture() {
    assert!(serde_json::from_value::<Pool>(json!({"workspace":"other"})).is_err());
    for key in [
        "workspace",
        "url",
        "env",
        "token",
        "output",
        "cwd",
        "server",
        "admin",
    ] {
        let task = json!({"argv":["test"],(key):"/tmp/other"});
        assert!(
            serde_json::from_value::<Run>(task.clone()).is_err(),
            "{key}"
        );
        let mut named = task;
        named["name"] = "unit".into();
        assert!(
            serde_json::from_value::<Group>(json!({"tasks":[named.clone()]})).is_err(),
            "{key}"
        );
        named["revision"] = "a".repeat(64).into();
        assert!(serde_json::from_value::<SavedRun>(named).is_err(), "{key}");
    }
}

#[test]
fn group_summaries_discard_argv_and_do_not_panic_on_bad_members() {
    let malformed = json!({"id":"one","status":"failed","tasks":[["bad"]]});
    assert!(output::group(malformed).is_err());
    let valid = json!({"id":"one","status":"running","tasks":[
        {"name":"unit","job":{"id":"two","status":"succeeded","argv":["sensitive"],"exit_code":0}}
    ]});
    let out = output::group(valid).unwrap();
    assert_eq!(out["tasks"][0]["job"]["exit_code"], 0);
    assert!(out["tasks"][0]["job"].get("argv").is_none());
}

#[test]
fn typed_jobs_keep_arguments_and_defaults() {
    let run: Run = serde_json::from_value(json!({"argv":["test","a b","; exit 1"]})).unwrap();
    run.task.validate().unwrap();
    let request = run.task.request("stable-key".into(), "revision");
    assert_eq!(request.argv, ["test", "a b", "; exit 1"]);
    assert_eq!(
        (request.cpu, request.memory_mb, request.timeout_secs),
        (1, 512, 600)
    );
    for value in [
        json!({"argv":[]}),
        json!({"argv":["test"],"timeout_secs":0}),
        json!({"argv":["test"],"memory_mb":0}),
        json!({"argv":["test"],"artifacts":["../file"]}),
        json!({"argv":["test"],"artifacts":["C:/file"]}),
    ] {
        assert!(
            serde_json::from_value::<Run>(value)
                .unwrap()
                .task
                .validate()
                .is_err()
        );
    }
    for invalid in ["../read", "a/b", "a%2fb", ".", ""] {
        assert!(input::name(invalid).is_err());
        assert!(input::id(invalid).is_err());
    }
}

#[test]
fn groups_have_unique_named_tasks() {
    let group: Group = serde_json::from_value(json!({
        "tasks":[{"name":"unit","argv":["test"]},{"name":"lint","argv":["check"]}]
    }))
    .unwrap();
    group.validate().unwrap();
    let member = serde_json::to_value(&group.tasks[0]).unwrap();
    assert_eq!(member["name"], "unit");
    assert_eq!(member["argv"], json!(["test"]));
    let dup: Group = serde_json::from_value(json!({"tasks":[member.clone(),member]})).unwrap();
    assert!(dup.validate().is_err());
}

#[test]
fn output_bounds_preserve_ids_and_continuation() {
    let out = output::lines(vec!["🐈".repeat(4096), "next".into()], 7, 1).unwrap();
    assert_eq!(out["next_offset"], 8);
    assert_eq!(out["has_more"], true);
    assert_eq!(out["truncated_lines"], 1);
    output::bounded(out).unwrap();
    let escaped = output::lines(vec!["\0".repeat(8192); 32], 0, 256).unwrap();
    assert_eq!(escaped["next_offset"], 1);
    output::bounded(escaped).unwrap();
    assert!(output::bounded(json!({"v":"a".repeat(65536)})).is_err());
    let result =
        output::job(json!({"id":"1","status":"failed","argv":["hidden"],"error":"é".repeat(4096)}))
            .unwrap();
    assert!(result.get("argv").is_none());
    assert_eq!(result["error_truncated"], true);
    assert_eq!(output::error("bad input").is_error, Some(true));
}
