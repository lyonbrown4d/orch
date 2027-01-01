//! Local field documentation shared by hover and completion requests.
use crate::{fields, syntax::Index};
use serde_json::{Value, json};
use std::path::Path;

fn field_help(field: &str, compose: bool, probe: bool) -> Option<&'static str> {
    Some(match field {
        "name" => "Application, workload, or external resource name.",
        "service" | "services" => "Named workloads in this application.",
        "workloads" => "Workload definitions. Each entry needs a unique name.",
        "spec" => "Workload runtime, image, command, mounts and resource budget.",
        "defaults" => "Default runtime, node and environment for services in this document.",
        "container" => "Options for container runtimes.",
        "candidates" => {
            "Allowed service nodes in priority order. Order breaks equal placement scores. A pinned node must be in the list."
        }
        "external_volumes" => {
            "Named volume sources to mount by their existing physical name. Managed volumes are scoped to this application."
        }
        "external" => "Use an existing external resource by name.",
        "read_only" => "Volume sources to mount read-only.",
        "privileged" => "Request privileged execution from the selected container runtime.",
        "labels" => {
            "Container metadata. Nonempty service labels take precedence over deploy labels."
        }
        "network_mode" => "Container network mode. Compose services cannot also specify networks.",
        "networks" => {
            "Named networks prepared on the target worker. Declare network keys at the top level."
        }
        "additional_networks" => "Additional networks attached at container launch.",
        "driver" => "Only a non-external bridge network can set driver to bridge.",
        "udp_ports" => "UDP host-to-container port map.",
        "host_ips" => "Host bind IPs for published ports.",
        "deploy" => "Compose deployment labels and resource budgets.",
        "resources" if compose => {
            "Compose resource limits and reservations. Each limit takes precedence over its reservation."
        }
        "limits" => "Maximum CPU and memory. Service-level cpus and mem_limit must agree.",
        "reservations" => "Requested CPU and memory. Neither may exceed its corresponding limit.",
        "cpus" => "CPU cores, for example 0.5 for half a core.",
        "memory" | "mem_limit" => "Container memory quantity, for example 256Mi.",
        "health" => {
            "Configure startup, readiness and liveness separately. Omit legacy health_* options."
        }
        "startup" => {
            "Gate the other probes until startup succeeds. Repeated failures can trigger recovery."
        }
        "readiness" => "Remove an unready instance from routes without restarting it.",
        "liveness" => "Repeated failures trigger the workload's restart policy.",
        "port" if probe => "TCP probe port. Add path for HTTP, or use exec instead of port.",
        "path" if probe => "HTTP probe path beginning with a slash. Requires the probe port.",
        "exec" => "Probe command argument array. Omit port and path.",
        "interval_ms" => "Minimum delay between probe samples in milliseconds. Zero selects 1000.",
        "timeout_ms" => "Timeout per probe in milliseconds. Zero selects 2000. Maximum 60000.",
        "start_period_ms" => "Delay before the first check in milliseconds, up to one day.",
        "retries" => {
            "Consecutive failure threshold. Zero selects 1 for readiness and 30 for startup or liveness."
        }
        "runtime" => {
            "Execution provider. Use docker (default), podman, containerd, process, systemd, firecracker, or windows-service."
        }
        "image" => {
            "Container image reference. Firecracker requires an absolute path to the machine JSON on its worker."
        }
        "command" => {
            "Argument array. A process workload starts the first element as the executable."
        }
        "env" | "environment" => {
            "Environment variables. Avoid storing credentials here. Values can appear in rendered output."
        }
        "ports" => {
            "Published TCP ports mapping host to guest. Short form uses an array such as [\"8080:80\"]."
        }
        "volumes" => {
            "Persistent storage from a named volume or an absolute worker path to an absolute container path. This constrains placement."
        }
        "resources" => {
            "CPU/memory pair, e.g. 500m/256Mi. Mutually exclusive with cpu_millis and memory_bytes."
        }
        "cpu_millis" => "CPU request in millicores. 1000 corresponds to one core.",
        "memory_bytes" => "Worker memory request in bytes.",
        "depends_on" => {
            "Names of prerequisites in this app. Unknown names and cycles fail validation."
        }
        "node" => "Pin this workload to a named service node. Omit to use automatic placement.",
        "host" => "Host name for DNS and HTTP routing.",
        "path" => "HTTP route prefix beginning with a slash. Requires host and port.",
        "port" => "Upstream TCP port at the service IP for ingress.",
        "kind" => "Workload type. Choose service (default), stateful, worker or job.",
        "health_port" => "TCP readiness probe on the workload IP. Add health_path for HTTP.",
        "health_path" => "HTTP readiness path beginning with a slash. Requires health_port.",
        "health_exec" => "Readiness command argument array. Omit health_port and health_path.",
        "health_timeout_secs" => {
            "Readiness time limit in seconds. Zero uses the default and the maximum is 300."
        }
        "auto_rollback" => {
            "Restore the preceding application revision when this workload fails during an update."
        }
        "rollout_order" => {
            "Lower numbers deploy first among workloads with satisfied dependencies."
        }
        "rollout_deadline_secs" => "Rollout time limit in seconds, up to 86400. Zero disables it.",
        "restart_policy" => {
            "Choose always, on-failure or never. Jobs default to never and other kinds to always."
        }
        "restart" => "Compose restart policy. Choose no, always, on-failure or on-failure:N.",
        "restart_delay_secs" => "Delay between recovery attempts, up to 86400 seconds.",
        "max_restarts" => "Maximum restart attempts. Zero allows unlimited retries.",
        "cwd" | "working_dir" => "Working directory for the process in its runtime.",
        _ => return None,
    })
}

pub(super) fn hover(path: &Path, source: &str, position: &Value) -> Option<Value> {
    let (field, probe) = if fields::short(path) {
        let index = Index::new(source);
        let byte = index.offset(position)?;
        if let Some(name) = index.service_at(position)
            && let Some(declaration) = index
                .fields
                .iter()
                .find(|f| f.is_service() && f.name() == name)
        {
            let line = index.line(declaration.span.start) + 1;
            return Some(json!({"contents": {
                "kind": "plaintext",
                "value": format!("Service {name}, declared on line {line}.")
            }}));
        }
        let entry = index.fields.iter().find(|f| f.span.contains(&byte))?;
        if entry.is_service() || entry.path.len() > 3 && entry.path[2] != "health" {
            return None;
        }
        (entry.name().to_owned(), entry.path.len() == 5)
    } else {
        let n = position["line"].as_u64()? as usize;
        let line = source.lines().nth(n)?;
        let offset = position["character"].as_u64()? as usize;
        let (left, _) = line.split_once(':')?;
        let field = left
            .trim()
            .trim_start_matches("- ")
            .trim_matches(['\'', '"']);
        let start = left[..left.find(field)?].encode_utf16().count();
        if !(start..start + field.encode_utf16().count()).contains(&offset) {
            return None;
        }
        (
            field.to_owned(),
            fields::choices(path, source, n).first() == Some(&"port"),
        )
    };
    let help = field_help(
        &field,
        !fields::short(path) && fields::compose(source),
        probe,
    )?;
    Some(json!({"contents":{"kind":"plaintext","value":help}}))
}

pub(super) fn completions(path: &Path, source: &str, line: usize) -> Vec<Value> {
    let keys = fields::choices(path, source, line);
    let short = fields::short(path);
    let is_json = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
    let compose = !short && fields::compose(source);
    let probe = keys.first() == Some(&"port");
    keys.into_iter()
        .map(|key| {
            let insertion = if short {
                match key {
                    "name" => "name = \"demo\"".into(),
                    "defaults" => "[defaults]\nruntime = \"docker\"".into(),
                    "service" => {
                        "[service.web]\nimage = \"nginx:alpine\"\nports = [\"8080:80\"]".into()
                    }
                    "health" => {
                        "health = { readiness = { port = 8080, path = \"/ready\" } }".into()
                    }
                    _ => format!("{key} = "),
                }
            } else if is_json {
                format!("\"{key}\": ")
            } else {
                format!("{key}: ")
            };
            json!({
                "label": key, "kind": 10, "insertText": insertion,
                "documentation": field_help(key, compose, probe)
            })
        })
        .collect()
}

pub(super) fn dependencies(path: &Path, source: &str, position: &Value) -> Option<Vec<Value>> {
    if !fields::short(path) {
        return None;
    }
    let index = Index::new(source);
    let byte = index.offset(position)?;
    let reference = index.dependencies.iter().find(|d| d.span.contains(&byte))?;
    let range = index.range(&reference.span);
    let mut names = std::collections::BTreeSet::new();
    let mut items = Vec::new();
    for field in index.fields.iter().filter(|f| f.is_service()) {
        let name = field.name();
        if name == reference.owner
            || !names.insert(name)
            || index
                .dependencies
                .iter()
                .any(|d| d.owner == reference.owner && d.target == name && d.span != reference.span)
        {
            continue;
        }
        items.push(json!({
            "label": name, "kind": 9,
            "textEdit": {"range": range, "newText": json!(name).to_string()}
        }));
    }
    Some(items)
}
