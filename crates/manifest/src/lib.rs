//! Local deployment formats normalized into the control plane's App model.

mod compose;
mod ports;
mod quantity;
mod variables;

use orch_drivers::{ContainerOptions, Spec};
pub use orch_services::App;
use orch_services::Workload;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

pub fn load(path: &Path) -> Result<App, String> {
    load_with(path, &BTreeMap::new())
}

pub fn load_with(path: &Path, vars: &BTreeMap<String, String>) -> Result<App, String> {
    let source = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_with(path, &source, vars).map_err(|e| format!("{}: {e}", path.display()))
}

/// Parse in memory. The language server uses the same validation as the CLI.
/// Never resolve environment variables or read additional files during parsing.
pub fn parse(path: &Path, source: &str) -> Result<App, String> {
    parse_with(path, source, &BTreeMap::new())
}

/// Expand only explicit variables in already parsed string values, never keys.
pub fn parse_with(
    path: &Path,
    source: &str,
    vars: &BTreeMap<String, String>,
) -> Result<App, String> {
    let source = source.trim_start_matches('\u{feff}');
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("orch"))
    {
        let mut short: toml::Table = toml::from_str(source).map_err(|error| {
            // TOML's Display includes a source excerpt that may contain secrets.
            let line = error
                .span()
                .map(|span| {
                    source.as_bytes()[..span.start]
                        .iter()
                        .filter(|&&b| b == b'\n')
                        .count()
                        + 1
                })
                .unwrap_or(1);
            format!("line {line}: {}", error.message())
        })?;
        for (_, value) in short.iter_mut() {
            variables::toml(value, vars)?;
        }
        let normalized: ShortApp = toml::Value::Table(short)
            .try_into()
            .map_err(|e: toml::de::Error| e.message().to_owned())?;
        return normalized.normalize();
    }
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        // JSON object keys are always strings, including numeric host ports.
        let mut doc: serde_json::Value = serde_json::from_str(source).map_err(|e| e.to_string())?;
        variables::json(&mut doc, vars)?;
        let app: App = serde_json::from_value(doc).map_err(|e| e.to_string())?;
        app.validate()?;
        return Ok(app);
    }
    let mut doc: serde_yaml::Value = serde_yaml::from_str(source).map_err(|e| e.to_string())?;
    let compose = doc.get("services").is_some();
    variables::yaml(&mut doc, vars, compose)?;
    if compose {
        return compose::import(doc);
    }
    let app: App = serde_yaml::from_value(doc).map_err(|e| e.to_string())?;
    app.validate()?;
    Ok(app)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShortApp {
    name: String,
    #[serde(default)]
    defaults: Defaults,
    service: BTreeMap<String, Service>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Defaults {
    runtime: Option<String>,
    node: String,
    env: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Service {
    runtime: Option<String>,
    image: String,
    command: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: String,
    ports: Vec<String>,
    volumes: BTreeMap<String, String>,
    read_only: BTreeSet<String>,
    network_mode: String,
    privileged: bool,
    cpu_millis: Option<u64>,
    memory_bytes: Option<u64>,
    resources: Option<String>,
    depends_on: Vec<String>,
    node: String,
    host: String,
    path: String,
    port: u16,
    health_port: u16,
    health_path: String,
    health_exec: Vec<String>,
    health_timeout_secs: Option<u64>,
    kind: String,
    restart_policy: String,
    rollout_deadline_secs: u64,
    rollout_order: u32,
    auto_rollback: bool,
    restart_delay_secs: u64,
    max_restarts: u32,
}

impl ShortApp {
    fn normalize(self) -> Result<App, String> {
        let mut workloads = Vec::with_capacity(self.service.len());
        for (name, service) in self.service {
            let mut container = ContainerOptions {
                read_only: service.read_only,
                network_mode: service.network_mode,
                privileged: service.privileged,
                ..Default::default()
            };
            let ports =
                ports::parse(&service.ports, &mut container).map_err(|e| format!("{name}: {e}"))?;
            let (cpu_millis, memory_bytes) = match service.resources {
                Some(_) if service.cpu_millis.is_some() || service.memory_bytes.is_some() => {
                    return Err(format!(
                        "{name}: resources conflicts with cpu_millis or memory_bytes"
                    ));
                }
                Some(pair) => quantity::pair(&pair).map_err(|e| format!("{name}: {e}"))?,
                None => (
                    service.cpu_millis.unwrap_or_default(),
                    service.memory_bytes.unwrap_or_default(),
                ),
            };
            let mut env = self.defaults.env.clone();
            env.extend(service.env);
            let spec = Spec {
                runtime: service
                    .runtime
                    .or_else(|| self.defaults.runtime.clone())
                    .unwrap_or_else(|| "docker".to_owned()),
                image: service.image,
                command: service.command,
                env,
                cwd: service.cwd,
                ports,
                volumes: service.volumes,
                container,
                cpu_millis,
                memory_bytes,
                health_path: service.health_path,
                health_exec: service.health_exec,
            };
            workloads.push(Workload {
                name,
                spec,
                depends_on: service.depends_on,
                node: if service.node.is_empty() {
                    self.defaults.node.clone()
                } else {
                    service.node
                },
                host: service.host,
                path: service.path,
                port: service.port,
                health_port: service.health_port,
                health_timeout_secs: service.health_timeout_secs.unwrap_or_default(),
                kind: service.kind,
                restart_policy: service.restart_policy,
                rollout_deadline_secs: service.rollout_deadline_secs,
                rollout_order: service.rollout_order,
                auto_rollback: service.auto_rollback,
                restart_delay_secs: service.restart_delay_secs,
                max_restarts: service.max_restarts,
            });
        }
        let app = App {
            name: self.name,
            workloads,
        };
        app.validate()?;
        Ok(app)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
