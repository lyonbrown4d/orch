use super::import;

#[test]
fn maps_resource_limits_reservations_networks_and_labels() {
    let src = r#"
name: demo
networks:
  backend: {name: private-back, external: true}
  frontend: {driver: bridge}
services:
  web:
    image: web
    cpus: "1.5"
    networks: [frontend, backend]
    labels: ["team=service", "expr=x=y", "empty"]
    deploy:
      labels: {team: deploy, version: 42, enabled: true, empty: fallback}
      resources:
        limits: {cpus: 1.5, memory: 256M}
        reservations: {cpus: "0.5", memory: 128M}
  worker:
    image: worker
    networks: {backend: {}}
    deploy:
      labels: [team=tasks]
      resources:
        reservations: {cpus: "0.125", memory: 1048576}
"#;
    let app = import(serde_yaml::from_str(src).unwrap()).unwrap();
    let web = &app.workloads[0].spec;
    assert_eq!(web.cpu_millis, 1500);
    assert_eq!(web.memory_bytes, 256 * 1024 * 1024);
    assert_eq!(web.container.network_mode, "private-back");
    assert_eq!(web.container.additional_networks, ["frontend"]);
    assert_eq!(web.container.labels["team"], "service");
    assert_eq!(web.container.labels["empty"], "fallback");
    assert_eq!(web.container.labels["expr"], "x=y");
    assert_eq!(web.container.labels["version"], "42");
    assert_eq!(web.container.labels["enabled"], "true");
    let worker = &app.workloads[1].spec;
    assert_eq!(worker.cpu_millis, 125);
    assert_eq!(worker.memory_bytes, 1048576);
    assert_eq!(worker.container.labels["team"], "tasks");
    assert_eq!(worker.container.network_mode, "private-back");
    assert!(worker.container.additional_networks.is_empty());
}

#[test]
fn deploy_rejects_ambiguous_or_unsafe_options() {
    for setting in [
        "networks: [unknown]",
        "networks: [net, net]",
        "networks: [net]\n    network_mode: host",
        "networks: {net: {aliases: [edge]}}",
        "labels: [orch.io/service=other]",
        "labels: [key=first, key=second]",
        "deploy: {labels: {orch.io/image-id: test}}",
        "deploy: {resources: {limits: {cpus: 0.0001}}}",
        "deploy: {resources: {limits: {cpus: 1}, reservations: {cpus: 2}}}",
        "mem_limit: 1M\n    deploy: {resources: {limits: {memory: 2M}}}",
    ] {
        let src = format!(
            "name: app\nnetworks: {{net: {{}}}}\nservices:\n  web:\n    image: demo\n    {setting}"
        );
        assert!(
            import(serde_yaml::from_str(&src).unwrap()).is_err(),
            "{setting}"
        );
    }
}

#[test]
fn only_explicit_names_bypass_managed_volume_scoping() {
    let src = r#"
name: demo
volumes:
  implicit:
  explicit: {name: legacy}
  existing: {external: true}
services:
  web:
    image: web
    volumes: ["implicit:/data", "explicit:/old", "existing:/shared:ro", "/absolute:/config"]
"#;
    let app = import(serde_yaml::from_str(src).unwrap()).unwrap();
    let w = &app.workloads[0];
    assert_eq!(w.spec.volumes["demo_implicit"], "/data");
    assert_eq!(
        w.external_volumes,
        ["legacy".to_string(), "existing".to_string()].into()
    );
    assert!(w.spec.container.read_only.contains("existing"));
}

#[test]
fn projects_named_volumes_and_environment() {
    let source = r#"
name: shop
services:
  db:
    image: postgres:16
    restart: "on-failure:3"
    volumes: ["data:/db"]
    environment: ["KEY=a=b"]
volumes:
  data:
"#;
    let app = import(serde_yaml::from_str(source).unwrap()).unwrap();
    let spec = &app.workloads[0].spec;
    assert_eq!(app.workloads[0].restart_policy, "on-failure");
    assert_eq!(app.workloads[0].max_restarts, 3);
    assert_eq!(spec.volumes["shop_data"], "/db");
    assert_eq!(spec.env["KEY"], "a=b");
}

#[test]
fn maps_container_options_and_read_only_volume_names() {
    let source = r#"
name: shop
services:
  edge:
    image: dns
    network_mode: bridge
    privileged: true
    ports: ["127.0.0.1:5353:53", "127.0.0.1:5353:53/udp", "[::1]:8053:53/udp"]
    volumes: ["cfg:/etc/config:ro", "/srv/assets:/assets:ro", "data:/var/db:rw"]
volumes:
  cfg:
  data: {name: persistent}
"#;
    let app = import(serde_yaml::from_str(source).unwrap()).unwrap();
    let spec = &app.workloads[0].spec;
    assert_eq!(spec.container.network_mode, "bridge");
    assert!(spec.container.privileged);
    assert_eq!(spec.ports[&5353], 53);
    assert_eq!(spec.container.host_ips[&5353], "127.0.0.1");
    assert_eq!(spec.container.host_ips[&8053], "::1");
    assert_eq!(spec.container.udp_ports[&5353], 53);
    assert_eq!(spec.container.udp_ports[&8053], 53);
    assert!(spec.container.read_only.contains("shop_cfg"));
    assert!(spec.container.read_only.contains("/srv/assets"));
    assert!(!spec.container.read_only.contains("persistent"));
}

#[test]
fn refuses_unsupported_compose_semantics() {
    for line in [
        "privileged: 'yes'",
        "restart: unless-stopped",
        "restart: on-failure:0",
        "network_mode: service:other",
        "ports: ['127.0.0.1:8080:80/sctp']",
        "volumes: ['./relative:/web:ro']",
        "volumes: ['/config:/web:shared']",
        "volumes: ['/config:/web:/extra']",
        "environment: [SECRET]",
        "environment: ['IMAGE=${IMAGE}']",
    ] {
        let src = format!("name: app\nservices:\n  db:\n    image: db\n    {line}");
        assert!(super::super::parse(std::path::Path::new("compose.yaml"), &src).is_err());
    }
}
