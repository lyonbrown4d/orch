use super::{
    Config,
    cli::Cli,
    sources::{parse_document, resolve},
};
use anyhow::Result;
use clap::Parser;
use serde_json::Value;
use std::{collections::BTreeMap, net::SocketAddr, path::Path};

fn parse(args: &[&str], vars: &[(&str, &str)]) -> Result<Config> {
    let cli = Cli::try_parse_from(std::iter::once("orch-server").chain(args.iter().copied()))?;
    let mut vars: BTreeMap<_, _> = vars
        .iter()
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    vars.entry("ORCH_NODE".into())
        .or_insert_with(|| "test-node".into());
    resolve(cli, &vars)
}

#[test]
fn advertising_requires_explicit_opt_in_and_worker_ready_https_origin() {
    let vars = [
        ("ORCH_TOKEN", "client"),
        ("ORCH_WORKER_TOKEN", "worker"),
        ("ORCH_ADVERTISE", "true"),
    ];
    let public = ["--public-url", "https://pool.example.test:17443"];
    assert!(!parse(&public, &vars).unwrap().advertise);
    assert!(parse(&["--advertise"], &vars).is_err());
    assert!(
        parse(
            &["--advertise", "--public-url", "http://127.0.0.1:17443"],
            &vars
        )
        .is_err()
    );
    let args = ["--advertise", public[0], public[1]];
    assert!(parse(&args, &vars[..1]).is_err());
    assert!(parse(&args, &vars).unwrap().advertise);
    assert!(
        parse(
            &[
                "--worker-only",
                "--controller",
                public[1],
                "--advertise",
                public[0],
                public[1]
            ],
            &vars
        )
        .is_err()
    );
}

#[test]
fn explicit_ingress_is_repeatable_and_respects_listener_guards() {
    let env = [
        ("ORCH_TOKEN", "client"),
        ("ORCH_INGRESS_HTTPS", "127.0.0.1:8443,127.0.0.1:8444"),
    ];
    let cfg = parse(
        &[
            "--ingress-http",
            "127.0.0.1:80",
            "--ingress-http",
            "127.0.0.1:81",
            "--dns-zone",
            "test.local",
        ],
        &env,
    )
    .unwrap();
    assert_eq!(cfg.ingress_http.len(), 2);
    assert_eq!(cfg.ingress_https.len(), 2);
    assert_eq!(cfg.dns_zone, "test.local");
    assert!(parse(&["--ingress-http", "0.0.0.0:80"], &env).is_err());
    assert!(parse(&["--ingress-http", "127.0.0.1:8443"], &env).is_err());
    assert!(parse(&["--ingress", "127.0.0.1:80"], &env).is_err());
    assert!(parse(&["--dns-zone", "x..y"], &env).is_err());
}

#[test]
fn cli_overrides_the_provider_map() {
    let cfg = parse(
        &["--provider", "process=disabled,docker=required"],
        &[
            ("ORCH_TOKEN", "test"),
            ("ORCH__RUNTIME__PROVIDERS", "process=auto,systemd=disabled"),
        ],
    )
    .unwrap();
    assert_eq!(cfg.providers.len(), 2);
    assert_eq!(cfg.providers["process"], "disabled");
    assert_eq!(cfg.providers["docker"], "required");
}

#[test]
fn file_env_and_cli_have_deterministic_precedence() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/server.yaml");
    let cfg = parse(
        &[
            "--config",
            path.to_str().unwrap(),
            "--concurrency",
            "5",
            "--allow-remote=false",
        ],
        &[
            ("ORCH_TOKEN", "client"),
            ("ORCH_CONCURRENCY", "2"),
            ("ORCH__WORKER__CONCURRENCY", "3"),
            ("ORCH_MEMORY_MB", "1"),
            ("ORCH__WORKER__MEMORY_MB", "1024"),
            ("ORCH_ALLOW_REMOTE", "true"),
        ],
    )
    .unwrap();
    assert_eq!(cfg.memory_mb, 1024);
    assert_eq!(cfg.concurrency, 5);
    assert!(!cfg.allow_remote);
    assert_eq!(cfg.bind, "127.0.0.1:17443".parse::<SocketAddr>().unwrap());
}

#[test]
fn reject_unsafe_defaults_and_mistyped_settings() {
    assert!(parse(&[], &[]).is_err());
    let auth = [("ORCH_TOKEN", "client")];
    assert!(parse(&["--bind", "0.0.0.0:17443"], &auth).is_err());
    assert!(parse(&["--bind", "0.0.0.0:17443", "--allow-remote"], &auth).is_err());
    assert!(
        parse(
            &[
                "--bind",
                "0.0.0.0:17443",
                "--allow-remote",
                "--admin-token",
                "admin"
            ],
            &auth
        )
        .is_ok()
    );
    assert!(parse(&["--worker-token", "client"], &auth).is_err());
    assert!(parse(&["--concurrency", "0"], &auth).is_err());
    assert!(parse(&["--gossip", "127.0.0.1:17946"], &auth).is_err());
    assert!(parse(&["--node", ".."], &auth).is_err());
    assert!(parse(&["--public-url", "http://example.org"], &auth).is_err());
    assert!(parse(&["--public-url", "https://user:pass@example.org"], &auth).is_err());
}

#[test]
fn json_and_toml_accept_mapping_keys() {
    for (name, content) in [
        (
            "server.json",
            r#"{"controllers":{"7":"https://control.example.org"}}"#,
        ),
        (
            "server.toml",
            "[controllers]\n7 = 'https://control.example.org'",
        ),
    ] {
        let obj = parse_document(Path::new(name), content).unwrap();
        let cfg: Config = serde_json::from_value(Value::Object(obj)).unwrap();
        assert_eq!(&cfg.controllers[&7], "https://control.example.org");
    }
}

#[test]
fn worker_can_start_without_control_plane_credentials() {
    let worker = [
        ("ORCH__AUTH__WORKER_TOKEN", "worker"),
        ("ORCH_TOOLCHAINS", "go,rust"),
    ];
    let cfg = parse(
        &["--controller", "http://[::1]:17443", "--worker-only"],
        &worker,
    )
    .unwrap();
    assert!(cfg.token.is_empty());
    assert_eq!(cfg.toolchains, ["go", "rust"]);
    assert!(parse(&["--worker-only"], &worker).is_err());
}

#[test]
fn peer_id_must_be_unique() {
    let auth = [("ORCH_TOKEN", "client"), ("ORCH_ADMIN_TOKEN", "admin")];
    let args = [
        "--service-peer",
        "peer=https://node.example.org",
        "--service-peer",
        "peer=https://alt.example.org",
    ];
    assert!(parse(&args, &auth).is_err());
    let cfg = parse(
        &[
            "--raft-controller",
            "1=https://server.example.org,2=https://server2.example.org",
        ],
        &auth,
    )
    .unwrap();
    assert_eq!(cfg.controllers.len(), 2);
    assert_eq!(cfg.controllers[&1], "https://server.example.org");
}

#[test]
fn storage_is_opt_in_for_controllers_and_workers() {
    let auth = [("ORCH_TOKEN", "client")];
    assert!(parse(&[], &auth).unwrap().storage.is_none());
    assert!(parse(&["--storage", ""], &auth).is_err());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.toml");
    std::fs::write(&path, "storage = 'file.yaml'").unwrap();
    let file = ["--config", path.to_str().unwrap()];
    let env = [auth[0], ("ORCH_STORAGE", "env.toml")];
    let cli = [file[0], file[1], "--storage", "cli.json"];
    for (args, vars, expected) in [
        (&file[..], &auth[..], "file.yaml"),
        (&file[..], &env[..], "env.toml"),
        (&cli[..], &env[..], "cli.json"),
    ] {
        assert_eq!(
            parse(args, vars).unwrap().storage.as_deref(),
            Some(Path::new(expected))
        );
    }
    let worker = parse(
        &[
            "--worker-only",
            "--controller",
            "http://127.0.0.1:17443",
            "--storage",
            "worker.yaml",
        ],
        &[("ORCH_WORKER_TOKEN", "worker")],
    )
    .unwrap();
    assert_eq!(worker.storage.as_deref(), Some(Path::new("worker.yaml")));
}
