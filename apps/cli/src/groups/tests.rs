use super::{Group, GroupRecord, Metrics, Receipt, State};
use clap::Parser;
use serde_json::json;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    group: Group,
}

#[test]
fn group_flags_choose_one_workspace_and_bound_waiting() {
    for input in [
        "group run -f plan.json",
        "group run -f plan.json --workspace src --detach",
        "group run -f plan.json --saved repo --revision id --key retry --timeout 20m",
        "group list --after cursor --limit 20",
        "group wait id --timeout 1s",
        "group get id",
        "group cancel id",
    ] {
        Cli::try_parse_from(input.split_whitespace()).unwrap();
    }
    for input in [
        "group run",
        "group run -f f --saved demo",
        "group run -f f --revision rev",
        "group run -f f --workspace src --saved demo --revision rev",
        "group run -f f --detach --timeout 1m",
        "group wait id --timeout 0",
        "group list --limit 21",
    ] {
        assert!(
            Cli::try_parse_from(input.split_whitespace()).is_err(),
            "{input}"
        );
    }
}

#[test]
fn group_failures_preserve_the_server_exit_code() {
    assert_eq!(State::Running.result(None), None);
    assert_eq!(State::Pending.result(None), None);
    assert_eq!(State::Succeeded.result(Some(0)), Some(0));
    assert_eq!(State::Failed.result(Some(37)), Some(37));
    assert_eq!(State::Failed.result(Some(124)), Some(124));
    assert_eq!(State::Failed.result(None), Some(1));
    assert_eq!(State::Failed.result(Some(0)), Some(1));
    assert_eq!(State::Unknown.result(None), Some(125));
    assert_eq!(State::Cancelled.result(None), Some(130));
}

#[test]
fn receipt_keeps_one_top_level_result_and_checks_each_snapshot() {
    let data = json!({
        "id":"suite","status":"succeeded","snapshot_id":"snap","created_ms":1,"exit_code":0,
        "tasks":[{"name":"lint","job":{
            "id":"one","snapshot_id":"snap","snapshot_bytes":5,"argv":["lint"],
            "status":"succeeded","node":"node","exit_code":0,"created_ms":1,
            "cancel_requested":false,"cpu":1,"memory_mb":512
        }}]
    });
    let mut group: GroupRecord = serde_json::from_value(data).unwrap();
    group.verify("suite").unwrap();
    assert!(group.verify("other").is_err());
    group.tasks[0].job.snapshot_id = "wrong".into();
    assert!(group.verify("suite").is_err());
    group.tasks[0].job.snapshot_id = "snap".into();
    let mut receipt = Receipt {
        group,
        metrics: None,
    };
    let output = serde_json::to_value(&receipt).unwrap();
    assert_eq!(output["tasks"][0]["job"]["id"], "one");
    assert_eq!(output["exit_code"], 0);
    assert!(output.get("group").is_none());
    assert!(output.get("uploaded_bytes").is_none());
    receipt.metrics = Some(Metrics {
        snapshot_cache_hits: 3,
        snapshot_cache_misses: 1,
        uploaded_bytes: 10,
        submit_body_bytes: 100,
    });
    let local = serde_json::to_value(receipt).unwrap();
    assert_eq!(local["uploaded_bytes"], 10);
    assert_eq!(local["id"], "suite");
}
