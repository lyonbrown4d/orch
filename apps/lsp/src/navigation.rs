//! Document-local navigation over service declarations and depends_on edges.
use crate::{document_path, fields, syntax::Index};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub fn query(uri: &str, source: &str, method: &str, params: &Value) -> Result<Value, &'static str> {
    let path = document_path(uri);
    if !fields::short(path) {
        return Ok(Value::Null);
    }
    let index = Index::new(source);
    match method {
        "textDocument/documentSymbol" => return Ok(symbols(&index)),
        "textDocument/foldingRange" => return Ok(folds(&index)),
        "textDocument/codeAction" => return Ok(crate::diagnostics::actions(uri, &index, params)),
        _ => {}
    }
    let Some(name) = index.service_at(&params["position"]) else {
        return Ok(Value::Null);
    };
    if !index
        .fields
        .iter()
        .any(|f| f.is_service() && f.name() == name)
    {
        return Ok(Value::Null);
    }
    let mut definitions = index
        .fields
        .iter()
        .filter(|f| f.is_service() && f.name() == name)
        .map(|f| &f.span);
    let uses = index
        .dependencies
        .iter()
        .filter(|r| r.target == name)
        .map(|r| &r.span);
    let location = |span| json!({"uri":uri,"range":index.range(span)});
    match method {
        "textDocument/definition" => Ok(definitions.next().map(location).unwrap_or_default()),
        "textDocument/references" => {
            let count = usize::from(
                params["context"]["includeDeclaration"]
                    .as_bool()
                    .unwrap_or(false),
            );
            Ok(Value::Array(
                definitions.take(count).chain(uses).map(location).collect(),
            ))
        }
        "textDocument/rename" => {
            let next = params["newName"].as_str().ok_or("missing newName")?;
            if next.is_empty()
                || next.len() > 48
                || !next
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err("invalid service name");
            }
            let quoted = json!(next).to_string();
            let mut spans: Vec<_> = definitions.chain(uses).collect();
            spans.sort_unstable_by_key(|span| span.start);
            let mut updated = source.to_owned();
            let mut edits = Vec::new();
            // Quoted TOML keys preserve a dotted name as one component. A final
            // parse rejects duplicate names, cycles and any incomplete edit.
            for span in spans.into_iter().rev() {
                updated.replace_range(span.clone(), &quoted);
                edits.push(json!({"range":index.range(span),"newText":quoted}));
            }
            orch_manifest::parse(path, &updated)
                .map_err(|_| "renamed manifest would be invalid")?;
            Ok(json!({"changes":{(uri):edits}}))
        }
        _ => Err("unknown navigation method"),
    }
}

fn symbols(index: &Index<'_>) -> Value {
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    for field in index.fields.iter().filter(|f| f.is_service()) {
        if !seen.insert(field.name()) {
            continue;
        }
        let selection = index.range(&field.span);
        let span = index
            .sections
            .iter()
            .find(|(span, _)| span.contains(&field.span.start))
            .map(|(span, _)| span)
            .unwrap_or(&field.span);
        result.push(json!({
            "name":field.name(),"kind":2,"detail":"Service",
            "range":index.range(span),"selectionRange":selection
        }));
    }
    Value::Array(result)
}

fn folds(index: &Index<'_>) -> Value {
    let sections = index.sections.iter().filter_map(|(span, _)| {
        let start = index.line(span.start);
        let end = index.line(span.end);
        (end > start).then(|| json!({"startLine":start,"endLine":end,"kind":"region"}))
    });
    Value::Array(sections.collect())
}
