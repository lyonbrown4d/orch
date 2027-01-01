//! Stdio language server for local orch documents. It never opens the URI,
//! invokes a runtime, contacts the control plane or reads the host environment.
use lsp_server::{Connection, ErrorCode, Message, Notification, Response};
use serde_json::{Value, json};
use std::{collections::HashMap, error::Error, path::Path};

type Outcome = Result<(), Box<dyn Error>>;

fn main() -> Outcome {
    let (connection, threads) = Connection::stdio();
    connection.initialize(json!({
        "textDocumentSync": {"openClose": true, "change": 1},
        "completionProvider": {},
        "hoverProvider": true
    }))?;
    serve(&connection)?;
    drop(connection);
    threads.join()?;
    Ok(())
}

fn serve(connection: &Connection) -> Outcome {
    let mut documents = HashMap::<String, String>::new();
    for message in &connection.receiver {
        match message {
            Message::Request(request) => {
                if connection.handle_shutdown(&request)? {
                    return Ok(());
                }
                let response = match request.method.as_str() {
                    "textDocument/hover" => {
                        let info = request
                            .params
                            .pointer("/textDocument/uri")
                            .and_then(Value::as_str)
                            .and_then(|uri| documents.get(uri))
                            .and_then(|source| hover(source, &request.params["position"]));
                        Response::new_ok(request.id, info)
                    }
                    "textDocument/completion" => {
                        let items = request
                            .params
                            .pointer("/textDocument/uri")
                            .and_then(Value::as_str)
                            .and_then(|uri| {
                                documents.get(uri).map(|source| {
                                    let line = request
                                        .params
                                        .pointer("/position/line")
                                        .and_then(Value::as_u64)
                                        .unwrap_or_default()
                                        as usize;
                                    completions(document_path(uri), source, line)
                                })
                            })
                            .unwrap_or_default();
                        Response::new_ok(request.id, items)
                    }
                    _ => Response::new_err(
                        request.id,
                        ErrorCode::MethodNotFound as i32,
                        "unsupported method".to_string(),
                    ),
                };
                connection.sender.send(Message::Response(response))?;
            }
            Message::Notification(note) => {
                let Some(uri) = note
                    .params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let source = match note.method.as_str() {
                    "textDocument/didOpen" => note.params.pointer("/textDocument/text"),
                    "textDocument/didChange" => note
                        .params
                        .get("contentChanges")
                        .and_then(Value::as_array)
                        .and_then(|changes| changes.last())
                        .filter(|last| last.get("range").is_none())
                        .and_then(|last| last.get("text")),
                    "textDocument/didClose" => {
                        documents.remove(uri);
                        publish(connection, uri, None, Vec::new())?;
                        continue;
                    }
                    _ => continue,
                };
                if let Some(source) = source.and_then(Value::as_str) {
                    let version = note
                        .params
                        .pointer("/textDocument/version")
                        .and_then(Value::as_i64);
                    let diagnostics = diagnose(document_path(uri), source);
                    documents.insert(uri.to_owned(), source.to_owned());
                    publish(connection, uri, version, diagnostics)?;
                }
            }
            Message::Response(_) => {}
        }
    }
    Ok(())
}

fn document_path(uri: &str) -> &Path {
    Path::new(uri.split(['?', '#']).next().unwrap_or(uri))
}

fn publish(
    connection: &Connection,
    uri: &str,
    version: Option<i64>,
    diagnostics: Vec<Value>,
) -> Outcome {
    let mut params = json!({"uri": uri, "diagnostics": diagnostics});
    if let Some(version) = version {
        params["version"] = json!(version);
    }
    connection
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/publishDiagnostics".to_string(),
            params,
        )))?;
    Ok(())
}

fn diagnose(path: &Path, source: &str) -> Vec<Value> {
    let Err(message) = orch_manifest::parse(path, source) else {
        return vec![];
    };
    // Validation failures that relate to the whole document use its first line.
    let line = message
        .split_once("line ")
        .and_then(|(_, suffix)| suffix.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|number| number.parse::<usize>().ok())
        .unwrap_or(1)
        .saturating_sub(1)
        .min(source.split('\n').count() - 1);
    let end = source
        .lines()
        .nth(line)
        .unwrap_or_default()
        .encode_utf16()
        .count();
    vec![json!({
        "range": {
            "start": {"line": line, "character": 0},
            "end": {"line": line, "character": end}
        },
        "severity": 1,
        "source": "orch",
        "message": message
    })]
}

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

fn hover(source: &str, position: &Value) -> Option<Value> {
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

fn completions(path: &Path, source: &str, line: usize) -> Vec<Value> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_only_describes_keys() {
        let text = "  resources = '1/2Gi'";
        assert!(hover(text, &json!({"line":0,"character":4})).is_some());
        assert!(hover(text, &json!({"line":0,"character":17})).is_none());
    }

    #[test]
    fn lifecycle_keys_have_completion_help() {
        let items = completions(Path::new("app.orch"), "[service.web]\n", 1);
        for field in [
            "kind",
            "health_path",
            "health_exec",
            "rollout_order",
            "rollout_deadline_secs",
            "restart_policy",
        ] {
            assert!(
                items
                    .iter()
                    .any(|item| item["label"] == field && item["documentation"].is_string())
            );
        }
    }

    #[test]
    fn current_buffer_produces_and_clears_diagnostics() {
        let path = document_path("file:///work/dirty.orch#tag");
        let bad = "name='demo'\n[service.web]\nimage = ?\n";
        assert_eq!(diagnose(path, bad)[0]["range"]["start"]["line"], 2);
        let good = bad.replace('?', "'nginx'");
        assert!(diagnose(path, &good).is_empty());
        assert!(
            completions(path, &good, 2)
                .iter()
                .any(|item| item["insertText"] == "ports = ")
        );
    }
}
