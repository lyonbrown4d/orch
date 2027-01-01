//! Expected keys depend on both document format and containing table.
use crate::syntax::Index;
use std::path::Path;

const HEALTH: &[&str] = &["startup", "readiness", "liveness"];
const PROBE: &[&str] = &[
    "port",
    "path",
    "exec",
    "interval_ms",
    "timeout_ms",
    "start_period_ms",
    "retries",
];
const SERVICE: &[&str] = &[
    "kind",
    "restart_policy",
    "rollout_order",
    "rollout_deadline_secs",
    "health_exec",
    "health_path",
    "runtime",
    "resources",
    "image",
    "ports",
    "depends_on",
    "command",
    "env",
    "cwd",
    "volumes",
    "cpu_millis",
    "memory_bytes",
    "host",
    "port",
    "path",
    "health_port",
    "health_timeout_secs",
    "auto_rollback",
    "max_restarts",
    "restart_delay_secs",
    "node",
    "candidates",
    "external_volumes",
    "health",
    "network_mode",
    "additional_networks",
    "labels",
    "read_only",
    "privileged",
];
const COMPOSE: &[&str] = &[
    "image",
    "ports",
    "depends_on",
    "command",
    "environment",
    "volumes",
    "working_dir",
    "cpus",
    "mem_limit",
    "restart",
    "privileged",
    "network_mode",
    "networks",
    "labels",
    "deploy",
];

pub fn short(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("orch"))
}

pub fn native(parent: &[String]) -> &'static [&'static str] {
    match parent {
        [] => &["name", "defaults", "service"],
        [name] if name == "defaults" => &["runtime", "node", "env"],
        [s, _] if s == "service" => SERVICE,
        [s, _, h] if s == "service" && h == "health" => HEALTH,
        [s, _, h, phase] if s == "service" && h == "health" && HEALTH.contains(&phase.as_str()) => {
            PROBE
        }
        _ => &[],
    }
}

// Use indentation even for partially typed YAML, before a parser can produce
// a complete tree. The CLI parser remains authoritative for validation.
fn parents(source: &str, line: usize) -> Vec<&str> {
    let mut stack: Vec<(usize, &str)> = Vec::new();
    for (n, raw) in source.split('\n').take(line.saturating_add(1)).enumerate() {
        let text = raw.trim_start();
        if text.starts_with('#') || (text.is_empty() && (n < line || raw.is_empty())) {
            continue;
        }
        let indent = raw.len() - text.len();
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        if n < line
            && let Some((name, tail)) = text.trim_start_matches("- ").split_once(':')
            && tail.split('#').next().unwrap_or_default().trim().is_empty()
        {
            stack.push((indent, name.trim().trim_matches(['\'', '"'])));
        }
    }
    stack.into_iter().map(|(_, key)| key).collect()
}

pub fn compose(source: &str) -> bool {
    source
        .lines()
        .any(|l| l.trim_start().starts_with("services:"))
}

fn yaml(source: &str, line: usize) -> Vec<&'static str> {
    let parents = parents(source, line);
    let keys: &[&str] = if compose(source) {
        match parents.as_slice() {
            [] => &["name", "services", "volumes", "networks"],
            ["services", _, "deploy"] => &["resources", "labels"],
            ["services", _, "deploy", "resources"] => &["limits", "reservations"],
            [
                "services",
                _,
                "deploy",
                "resources",
                "limits" | "reservations",
            ] => &["cpus", "memory"],
            ["services", ..] => COMPOSE,
            ["networks", _] => &["external", "name", "driver"],
            ["volumes", _] => &["external", "name"],
            _ => &[],
        }
    } else {
        match parents.as_slice() {
            [.., "health"] => HEALTH,
            [.., "health", "startup" | "readiness" | "liveness"] => PROBE,
            [.., "container"] => &[
                "labels",
                "network_mode",
                "additional_networks",
                "privileged",
                "read_only",
                "udp_ports",
                "host_ips",
            ],
            [.., "spec"] => &[
                "runtime",
                "image",
                "command",
                "env",
                "cwd",
                "ports",
                "volumes",
                "container",
                "cpu_millis",
                "memory_bytes",
                "health_path",
                "health_exec",
            ],
            _ => return full(),
        }
    };
    keys.to_vec()
}

fn full() -> Vec<&'static str> {
    let mut keys = vec![
        "name",
        "workloads",
        "spec",
        "container",
        "host_ips",
        "udp_ports",
    ];
    for &key in SERVICE.iter().chain(HEALTH).chain(PROBE) {
        if key != "resources" && !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

pub fn choices(path: &Path, source: &str, line: usize) -> Vec<&'static str> {
    if short(path) {
        let index = Index::new(source);
        let section = index
            .sections
            .iter()
            .rev()
            .find(|(range, _)| index.line(range.start) < line);
        native(section.map(|(_, path)| path.as_slice()).unwrap_or_default()).to_vec()
    } else if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        full()
    } else {
        yaml(source, line)
    }
}
