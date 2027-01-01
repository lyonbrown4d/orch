use super::*;
use clap::Parser;
use serde_json::json;

#[derive(Parser)]
struct TestWorkspace {
    #[command(subcommand)]
    command: Workspace,
}

#[test]
fn push_serializes_an_explicit_null_only_on_creation() {
    let snapshot: orch_model::Snapshot =
        serde_json::from_value(json!({"id":"empty","files":[]})).unwrap();
    let revision = "c".repeat(64);
    for base in [None, Some(revision.as_str())] {
        let payload = serde_json::to_value(Save {
            snapshot: Transfer::from(&snapshot),
            base,
        })
        .unwrap();
        assert_eq!(payload.get("base"), Some(&json!(base)));
    }
}

#[test]
fn remote_run_submits_the_exact_revision_and_shared_execution_options() {
    let revision = "a".repeat(64);
    let cli = TestWorkspace::try_parse_from([
        "workspace",
        "run",
        "review.1",
        "--revision",
        &revision,
        "--os",
        "macos",
        "--arch",
        "aarch64",
        "--cpu",
        "2",
        "--memory",
        "2Gi",
        "--timeout",
        "100",
        "--toolchain",
        "go",
        "--toolchain",
        "rust",
        "--detach",
        "--artifact",
        "test.log",
        "--key",
        "retry",
        "--",
        "cargo",
        "test",
        "--offline",
    ])
    .unwrap();
    let Workspace::Run { pin, options } = cli.command else {
        panic!("expected run")
    };
    assert!(options.detach);
    let request = options.request(pin.revision).unwrap();
    assert_eq!(request.snapshot, revision);
    assert_eq!(request.os.as_deref(), Some("darwin"));
    assert_eq!(request.arch.as_deref(), Some("arm64"));
    assert_eq!(
        (request.cpu, request.memory_mb, request.timeout_secs),
        (2, 2048, 100)
    );
    assert_eq!(request.toolchains, ["go", "rust"]);
    assert_eq!(request.argv, ["cargo", "test", "--offline"]);
    assert_eq!(request.artifacts, ["test.log"]);
    assert_eq!(request.key, "retry");
    let mut job: Job = serde_json::from_value(json!({
        "id":"job-id","snapshot_id":revision,"argv":request.argv,
        "status":"queued","created_ms":1,"snapshot_bytes":10,"cancel_requested":false,
        "cpu":2,"memory_mb":2048,
    }))
    .unwrap();
    check_job(&job, &request).unwrap();
    job.snapshot_id = "b".repeat(64);
    assert!(check_job(&job, &request).is_err());
}

#[test]
fn reject_unpinned_changes_and_bad_names() {
    for line in [
        "workspace checkout review --output tmp",
        "workspace delete review",
        "workspace run review -- cargo test",
        "workspace push review --base nope",
        "workspace get ../other",
        "workspace list --limit 501",
        "workspace list --after other/x",
    ] {
        assert!(
            TestWorkspace::try_parse_from(line.split_whitespace()).is_err(),
            "{line}"
        );
    }
    assert!(name_arg(&"a".repeat(128)).is_ok());
    assert!(name_arg(&"a".repeat(129)).is_err());
    assert!(revision_arg(&"A".repeat(64)).is_err());
}

#[test]
fn metadata_must_match_name_revision_and_page_order() {
    let meta = |name: &str| Metadata {
        name: name.into(),
        revision: "a".repeat(64),
        files: 1,
        bytes: 2,
        updated_ms: 1,
    };
    let rows = [meta("b"), meta("c")];
    check_page(&rows, 2, Some("a")).unwrap();
    assert!(check_page(&rows, 1, None).is_err());
    assert!(check_page(&rows, 2, Some("b")).is_err());
    assert!(check_page(&[meta("b"), meta("b")], 2, None).is_err());
    assert!(rows[0].check("c", None).is_err());
    assert!(rows[0].check("b", Some(&"b".repeat(64))).is_err());
}
