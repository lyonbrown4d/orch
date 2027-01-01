use crate::{parse, parse_with};
use std::{collections::BTreeMap, path::Path};

#[test]
fn short_form_preserves_node_order_and_phased_probes() {
    let src = r#"
name="demo"
[service.web]
image="web"
labels={role="edge"}
candidates=["node-b","node-a"]
volumes={shared="/data"}
external_volumes=["shared"]
[service.web.health.startup]
port=80
[service.web.health.readiness]
path="/ready"
port=80
interval_ms=1200
timeout_ms=500
retries=2
start_period_ms=600
[service.web.health.liveness]
exec=["true"]
"#;
    let path = Path::new("demo.orch");
    let app = parse(path, src).unwrap();
    let w = &app.workloads[0];
    assert_eq!(w.candidates, ["node-b", "node-a"]);
    assert!(w.external_volumes.contains("shared"));
    assert_eq!(w.spec.container.labels["role"], "edge");
    assert_eq!(w.health.startup.as_ref().unwrap().port, 80);
    let probe = w.health.readiness.as_ref().unwrap();
    assert_eq!((probe.port, probe.path.as_str()), (80, "/ready"));
    assert_eq!(
        (
            probe.interval_ms,
            probe.timeout_ms,
            probe.retries,
            probe.start_period_ms
        ),
        (1200, 500, 2, 600)
    );
    assert_eq!(w.health.liveness.as_ref().unwrap().exec, ["true"]);
    for extra in ["node='node-c'", "health_port=8080"] {
        assert!(
            parse(
                path,
                &src.replace("[service.web]", &format!("[service.web]\n{extra}"))
            )
            .is_err()
        );
    }
}

#[test]
fn checked_in_examples_use_the_same_model() {
    let docs = [
        (
            "quick-start.orch",
            include_str!("../../../examples/quick-start.orch"),
        ),
        (
            "quick-start.yaml",
            include_str!("../../../examples/quick-start.yaml"),
        ),
        (
            "quick-start.json",
            include_str!("../../../examples/quick-start.json"),
        ),
        (
            "compose.yaml",
            include_str!("../../../examples/compose.yaml"),
        ),
    ];
    let expected = parse(Path::new(docs[0].0), docs[0].1).unwrap();
    for (path, source) in docs {
        let app = parse(Path::new(path), source).unwrap();
        assert_eq!(app, expected, "inconsistent App for {path}");
        assert_eq!(app.name, "quick-start");
        assert_eq!(app.workloads.len(), 1);
        let web = &app.workloads[0];
        assert_eq!(web.name, "web");
        assert_eq!(web.spec.runtime, "docker");
        assert_eq!(web.spec.ports.get(&8080), Some(&80));
    }
}

#[test]
fn short_form_routes_and_dependencies() {
    let src = r#"
            name = "shop"
            [service.cache]
            image = "redis"
            volumes = { data = "/data" }
            health_port = 6379
            [service.web]
            runtime = "podman"
            image = "nginx"
            depends_on = ["cache"]
            host = "example.test"
            path = "/"
            port = 80
        "#;
    let path = Path::new("multi.orch");
    let app = parse(path, src).unwrap();
    assert_eq!(app.workloads[0].spec.volumes["data"], "/data");
    assert_eq!(app.workloads[1].spec.runtime, "podman");
    assert!(parse(path, &src.replace("service.cache", "service.unrelated")).is_err());
}

#[test]
fn stateful_example_inherits_defaults_and_expands_only_requested_values() {
    let vars = BTreeMap::from([("NODE".into(), "worker-b".into())]);
    let app = parse_with(
        Path::new("stateful.orch"),
        include_str!("../../../examples/stateful.orch"),
        &vars,
    )
    .unwrap();
    assert_eq!(app.workloads.len(), 2);
    let cache = &app.workloads[0];
    assert_eq!(cache.spec.image, "redis:7-alpine");
    assert_eq!(cache.spec.env["TZ"], "UTC");
    assert_eq!(cache.kind, "stateful");
    assert_eq!(cache.spec.health_exec, ["redis-cli", "ping"]);
    assert_eq!(cache.health_port, 0);
    assert_eq!(cache.restart_policy, "always");
    assert_eq!(cache.rollout_order, 10);
    assert_eq!(cache.rollout_deadline_secs, 180);
    assert_eq!(cache.spec.volumes["cache-stack-data"], "/data");
    assert_eq!(cache.node, "worker-b");
    assert_eq!(cache.max_restarts, 5);
    assert_eq!(cache.spec.memory_bytes, 536870912);
    let console = &app.workloads[1];
    assert!(console.auto_rollback);
    assert_eq!(console.restart_policy, "on-failure");
    assert_eq!(console.node, cache.node);
    assert_eq!(console.spec.cpu_millis, 250);
}

#[test]
fn placement_example_preserves_pins_and_shared_route() {
    let app = parse(
        Path::new("placement.yaml"),
        include_str!("../../../examples/placement.yaml"),
    )
    .unwrap();
    let a = &app.workloads[0];
    let b = &app.workloads[1];
    assert_eq!(a.node, "server-a");
    assert_eq!(b.node, "server-b");
    assert_eq!(a.host, b.host);
    assert_eq!(a.spec.health_path, "/");
    assert!(a.rollout_order < b.rollout_order);
    assert_eq!(a.spec.image, "nginx:alpine");
}

#[test]
fn short_form_validates_probes_and_lifecycle() {
    let path = Path::new("health.orch");
    let src = "name='app'\n[service.web]\nimage='nginx'\nhealth_port=80\nhealth_path='/ready'";
    let app = parse(path, src).unwrap();
    assert_eq!(app.workloads[0].spec.health_path, "/ready");
    for line in [
        "kind='unknown'",
        "restart_policy='sometimes'",
        "rollout_deadline_secs=86401",
        "health_exec=['true']",
    ] {
        assert!(parse(path, &format!("{src}\n{line}")).is_err(), "{line}");
    }
}

#[test]
fn expanding_an_env_value_cannot_create_a_new_workload() {
    let value = "a'\n[service.other]\nimage = 'injected";
    let vars = BTreeMap::from([("DATA".into(), value.to_owned())]);
    let input = "name='x'\n[service.web]\nimage='web'\ncommand=['${DATA}']";
    let app = parse_with(Path::new("x.orch"), input, &vars).unwrap();
    assert_eq!(app.workloads.len(), 1);
    assert_eq!(app.workloads[0].spec.command[0], value);
}

#[test]
fn short_and_canonical_container_options_match() {
    let short = r#"
            name = "example"
            [service.edge]
            runtime = "podman"
            image = "dns"
            network_mode = "bridge"
            privileged = true
            ports = ["127.0.0.1:5353:53/udp", "127.0.0.1:5353:53/tcp"]
            volumes = { config = "/etc/config" }
            read_only = ["config"]
        "#;
    let canonical = r#"
name: example
workloads:
  - name: edge
    spec:
      runtime: podman
      image: dns
      ports: {5353: 53}
      volumes: {config: /etc/config}
      container:
        network_mode: bridge
        privileged: true
        read_only: [config]
        udp_ports: {5353: 53}
        host_ips: {5353: "127.0.0.1"}
"#;
    let path = Path::new("example.orch");
    assert_eq!(
        parse(path, short).unwrap(),
        parse(Path::new("example.yaml"), canonical).unwrap()
    );
    for invalid in [
        short.replace("bridge", "host"),
        short.replace("bridge", "none"),
        short.replace("[\"config\"]", "[\"unknown\"]"),
    ] {
        assert!(parse(path, &invalid).is_err());
    }
}

#[test]
fn duplicate_ports_and_unknown_keys_are_errors() {
    for line in [r#"ports = ["80:80", "80:8000"]"#, "unknown_option = true"] {
        let source = format!("name = 'app'\n[service.web]\nimage = 'web'\n{line}");
        assert!(parse(Path::new("test.orch"), &source).is_err());
    }
}
