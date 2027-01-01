use super::{Join, Worker, launch, select};
use anyhow::Result;
use clap::Parser;
use orch_rendezvous::Controller;
use std::path::Path;

#[derive(Parser)]
struct TestCli {
    #[command(subcommand)]
    worker: Worker,
}

fn args() -> Join {
    let parsed = TestCli::try_parse_from([
        "worker",
        "join",
        "--trust",
        "pool.example.test:8443",
        "--node",
        "builder-a",
        "--data-dir",
        "worker-space",
        "--cpu",
        "4",
        "--memory-mb",
        "2048",
        "--concurrency",
        "2",
        "--toolchain",
        "go",
        "--label",
        "lane-a",
    ])
    .unwrap();
    let Worker::Join(options) = parsed.worker else {
        panic!("expected join")
    };
    options
}

#[test]
fn command_uses_adjacent_server_and_the_existing_worker_preflight_path() -> Result<()> {
    let args = args();
    let url = select(None, args.trust.as_deref(), || {
        Ok(vec![Controller::parse("https://pool.example.test:8443")?])
    })?;
    let path = Path::new("dist/orch-server");
    let cmd = launch::command(path, args, &url)?;
    assert_eq!(cmd.get_program(), path.as_os_str());
    let argv: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(
        argv,
        [
            "--worker-only",
            "--controller",
            "https://pool.example.test:8443",
            "--node",
            "builder-a",
            "--data-dir",
            "worker-space",
            "--cpu",
            "4",
            "--memory-mb",
            "2048",
            "--concurrency",
            "2",
            "--toolchain",
            "go",
            "--toolchain",
            "lane-a"
        ]
    );
    Ok(())
}

#[test]
fn trust_is_explicit_and_direct_join_never_multicasts() {
    let never = || panic!("must not browse");
    assert!(select(None, None, never).is_err());
    assert!(select(Some("https://a"), Some("b:443"), never).is_err());
    assert!(select(None, Some("pool.example.test"), never).is_err());
    assert_eq!(
        select(Some("http://127.0.0.1:17443"), None, never).unwrap(),
        "http://127.0.0.1:17443"
    );
    assert!(select(Some("http://pool.example.test"), None, never).is_err());
    assert!(
        select(None, Some("pool.example.test:443"), || {
            Ok(vec![Controller::parse("https://other.example.test")?])
        })
        .is_err()
    );
}
