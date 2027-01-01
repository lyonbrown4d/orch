//! Stdio language server for local orch documents. It never opens the URI,
//! invokes a runtime, contacts the control plane or reads the host environment.
mod diagnostics;
mod editor;
mod fields;
mod navigation;
mod syntax;
#[cfg(test)]
mod tests;

use diagnostics::diagnose;
use editor::{completions, hover};
use lsp_server::{Connection, ErrorCode, Message, Notification, Response};
use serde_json::{Value, json};
use std::{collections::HashMap, error::Error, path::Path};

type Outcome = Result<(), Box<dyn Error>>;

fn main() -> Outcome {
    if matches!(
        std::env::args_os()
            .nth(1)
            .as_deref()
            .and_then(|s| s.to_str()),
        Some("-V" | "--version")
    ) {
        println!(
            "orch-lsp {}",
            option_env!("ORCH_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
        );
        return Ok(());
    }
    let (connection, threads) = Connection::stdio();
    connection.initialize(json!({
        "textDocumentSync": {"openClose": true, "change": 1},
        "completionProvider": {},
        "hoverProvider": true,
        "definitionProvider": true,
        "referencesProvider": true,
        "renameProvider": true,
        "documentSymbolProvider": true,
        "foldingRangeProvider": true,
        "codeActionProvider": {"codeActionKinds": ["quickfix"]}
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
                let response = respond(request, &documents);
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

fn respond(request: lsp_server::Request, documents: &HashMap<String, String>) -> Response {
    let lsp_server::Request { id, method, params } = request;
    let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
        return Response::new_err(
            id,
            ErrorCode::MethodNotFound as i32,
            "unsupported method".into(),
        );
    };
    let Some(source) = documents.get(uri) else {
        return Response::new_ok(id, Value::Null);
    };
    let path = document_path(uri);
    match method.as_str() {
        "textDocument/hover" => Response::new_ok(id, hover(path, source, &params["position"])),
        "textDocument/completion" => {
            let line = params
                .pointer("/position/line")
                .and_then(Value::as_u64)
                .unwrap_or_default() as usize;
            let suggestions = editor::dependencies(path, source, &params["position"])
                .unwrap_or_else(|| completions(path, source, line));
            Response::new_ok(id, suggestions)
        }
        "textDocument/definition"
        | "textDocument/references"
        | "textDocument/rename"
        | "textDocument/documentSymbol"
        | "textDocument/foldingRange"
        | "textDocument/codeAction" => match navigation::query(uri, source, &method, &params) {
            Ok(data) => Response::new_ok(id, data),
            Err(reason) => Response::new_err(id, ErrorCode::InvalidParams as i32, reason.into()),
        },
        _ => Response::new_err(
            id,
            ErrorCode::MethodNotFound as i32,
            "unsupported method".into(),
        ),
    }
}
