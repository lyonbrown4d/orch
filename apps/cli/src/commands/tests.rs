use super::*;
use clap::CommandFactory;

#[test]
fn require_explicit_termination_confirmation_and_bound_history_pages() {
    let args = [
        "orch",
        "confirm-stopped",
        "job",
        "--node",
        "a",
        "--reason",
        "retired",
    ];
    assert!(Cli::try_parse_from(args).is_err());
    assert!(Cli::try_parse_from(args.into_iter().chain(["--confirmed"])).is_ok());
    for command in ["orch jobs --limit 501", "orch get jobs --limit 0"] {
        assert!(Cli::try_parse_from(command.split_whitespace()).is_err());
    }
}

#[test]
fn namespace_is_global() {
    for args in [
        "orch --namespace qa stack list",
        "orch describe workload pg --app db -n qa",
        "orch stack restart db --workload pg --namespace qa",
    ] {
        let cli = Cli::try_parse_from(args.split_whitespace()).unwrap();
        assert_eq!(cli.namespace.as_deref(), Some("qa"));
    }
}

#[test]
fn check_command_structure() {
    Cli::command().debug_assert();
}

#[test]
fn approve_raft_peer_without_promoting() {
    let cli = Cli::try_parse_from([
        "orch",
        "raft",
        "add-voter",
        "5",
        "--address",
        "127.0.0.1:17455",
        "--api-url",
        "http://127.0.0.1:17445",
        "--authorize-only",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Command::Raft(Raft::AddVoter {
            id: 5,
            address: Some(_),
            api_url: Some(_),
            authorize_only: true,
        })
    ));
    assert!(Cli::try_parse_from(["orch", "raft", "add-voter", "5", "--address", "bad"]).is_err());
}

#[test]
fn parse_monitor_commands() {
    for args in [
        "orch wait-app db --for running --timeout 2m",
        "orch ready --wait --timeout 10s",
        "orch stack history db",
        "orch watch apps --count 2",
        "orch describe workload pg --app db",
        "orch compose import -f compose.yaml",
    ] {
        Cli::try_parse_from(args.split_whitespace()).unwrap();
    }
}

#[test]
fn preserve_flags_after_double_dash() {
    let cli = Cli::try_parse_from([
        "orch",
        "run",
        "--workspace",
        ".",
        "--",
        "cargo",
        "test",
        "--json",
    ])
    .unwrap();
    assert!(!cli.json);
    assert!(matches!(cli.command, Command::Run(_)));
}

#[test]
fn scoped_operations_preserve_workload_and_target() {
    for verb in ["start", "stop", "restart", "rebalance", "failover"] {
        Cli::try_parse_from(["orch", verb, "db", "--workload", "pg"]).unwrap();
    }
    let cli = Cli::try_parse_from([
        "orch",
        "stack",
        "migrate",
        "db",
        "--workload",
        "pg",
        "--workload",
        "proxy",
        "--to",
        "node-b",
    ])
    .unwrap();
    assert!(
        matches!(cli.command, Command::Stack(Stack::Action(Action::Migrate { scope, to }))
            if scope.name == "db" && scope.workload == ["pg", "proxy"] && to == "node-b")
    );
    for verb in ["delete", "rollback"] {
        assert!(Cli::try_parse_from(["orch", verb, "db", "--workload", "pg"]).is_err());
    }
}

#[test]
fn action_requires_target_for_migration() {
    assert!(Cli::try_parse_from(["orch", "migrate", "db"]).is_err());
    assert!(Cli::try_parse_from(["orch", "stack", "migrate", "db", "--to", "node-b"]).is_ok());
}
