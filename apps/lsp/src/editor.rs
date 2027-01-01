//! Local field documentation shared by hover and completion requests.
use serde_json::{Value, json};
use std::path::Path;

fn field_help(field: &str) -> Option<&'static str> {
    Some(match field {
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

pub(super) fn hover(source: &str, position: &Value) -> Option<Value> {
    let line = source.lines().nth(position["line"].as_u64()? as usize)?;
    let offset = position["character"].as_u64()? as usize;
    let (left, _) = line.split_once(['=', ':'])?;
    let field = left.trim().trim_matches('"');
    let start = left[..left.find(field)?].encode_utf16().count();
    if !(start..start + field.encode_utf16().count()).contains(&offset) {
        return None;
    }
    Some(json!({"contents":{"kind":"plaintext","value":field_help(field)?}}))
}

pub(super) fn completions(path: &Path, source: &str, line: usize) -> Vec<Value> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let prefix: Vec<_> = source.lines().take(line).map(str::trim).collect();
    let short = ext.eq_ignore_ascii_case("orch");
    let is_json = ext.eq_ignore_ascii_case("json");
    let section = prefix.iter().rev().find(|l| l.starts_with('[')).copied();
    let keys: &[&str] = if short && section == Some("[defaults]") {
        &["runtime", "node", "env"]
    } else if short && section.is_none() {
        return vec![
            json!({"label":"name","insertText":"name = \"demo\"","kind":10}),
            json!({"label":"defaults","insertText":"[defaults]\nruntime = \"docker\"","kind":15}),
            json!({"label":"service","insertText":"[service.web]\nimage = \"nginx:alpine\"\nports = [\"8080:80\"]","kind":15}),
        ];
    } else if !is_json && prefix.iter().any(|line| line.starts_with("services:")) {
        &[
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
        ]
    } else if short {
        &[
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
        ]
    } else {
        &[
            "name",
            "workloads",
            "spec",
            "kind",
            "restart_policy",
            "rollout_order",
            "rollout_deadline_secs",
            "health_exec",
            "health_path",
            "runtime",
            "image",
            "ports",
            "command",
            "env",
            "cwd",
            "volumes",
            "cpu_millis",
            "memory_bytes",
            "depends_on",
            "host",
            "port",
            "path",
            "health_port",
            "health_timeout_secs",
            "auto_rollback",
            "max_restarts",
            "restart_delay_secs",
            "node",
        ]
    };
    keys.iter()
        .map(|key| {
            let insertion = if short {
                format!("{key} = ")
            } else if is_json {
                format!("\"{key}\": ")
            } else {
                format!("{key}: ")
            };
            let mut item = json!({"label":key, "kind":10, "insertText":insertion});
            if let Some(help) = field_help(key) {
                item["documentation"] = json!(help);
            }
            item
        })
        .collect()
}
