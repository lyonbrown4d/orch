//! Stdio language server for local orch documents. It never opens the URI,
//! invokes a runtime, contacts the control plane or reads the host environment.
mod editor;

use editor::{completions, hover};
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
