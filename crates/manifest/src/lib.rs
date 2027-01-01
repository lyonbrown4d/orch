//! Local deployment formats normalized into the control plane's App model.

mod compose;
mod ports;
mod quantity;
mod source;
#[cfg(test)]
mod tests;
mod variables;

use orch_drivers::{ContainerOptions, Spec};
pub use orch_services::App;
use orch_services::Workload;
use serde::Deserialize;
pub use source::{load, load_with, parse, parse_with};
use std::collections::{BTreeMap, BTreeSet};

// The Compose and .orch readers both use this intermediate model, so runtime
// defaults, resource units and validation stay identical across formats.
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
    external_volumes: BTreeSet<String>,
    read_only: BTreeSet<String>,
    network_mode: String,
    additional_networks: Vec<String>,
    labels: BTreeMap<String, String>,
    privileged: bool,
    cpu_millis: Option<u64>,
    memory_bytes: Option<u64>,
    resources: Option<String>,
    depends_on: Vec<String>,
    node: String,
    candidates: Vec<String>,
    health: orch_services::Health,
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
                additional_networks: service.additional_networks,
                labels: service.labels,
                privileged: service.privileged,
                udp_ports: BTreeMap::new(),
                host_ips: BTreeMap::new(),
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
                external_volumes: service.external_volumes,
                candidates: service.candidates,
                health: service.health,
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
