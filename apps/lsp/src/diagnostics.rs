//! Parse with the CLI's schema. Use parser spans to point semantic errors at
//! an exact key, and only suggest edits that validate the resulting buffer.
use crate::{document_path, fields, syntax::Index};
use serde_json::{Value, json};
use std::{ops::Range, path::Path};

pub fn diagnose(path: &Path, source: &str) -> Vec<Value> {
    let Err(message) = orch_manifest::parse(path, source) else {
        return vec![];
    };
    let range = if fields::short(path) {
        let index = Index::new(source);
        problem(&index, &message).map(|(span, _)| index.range(&span))
    } else {
        None
    };
    vec![diagnostic(
        &message,
        range.unwrap_or_else(|| line_range(source, &message)),
    )]
}

fn diagnostic(message: &str, range: Value) -> Value {
    json!({"range":range,"severity":1,"source":"orch","message":message})
}

fn line_range(source: &str, message: &str) -> Value {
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
    json!({"start":{"line":line,"character":0},"end":{"line":line,"character":end}})
}

enum Hint<'a> {
    Dependency(&'a str, &'a str),
    Key(&'a str, &'a [String]),
}

fn problem<'a>(index: &'a Index<'_>, message: &str) -> Option<(Range<usize>, Option<Hint<'a>>)> {
    if message == "missing dependency or cycle in workload graph" {
        let item = index.dependencies.iter().find(|item| {
            !index
                .fields
                .iter()
                .any(|f| f.is_service() && f.name() == item.target)
        })?;
        return Some((
            item.span.clone(),
            Some(Hint::Dependency(&item.target, &item.owner)),
        ));
    }
    if let Some(key) = message
        .strip_prefix("unknown field `")
        .and_then(|s| s.split_once('`'))
        .map(|(key, _)| key)
    {
        let field = index.fields.iter().find(|f| {
            let expected = fields::native(&f.path[..f.path.len() - 1]);
            f.name() == key && !expected.is_empty() && !expected.contains(&key)
        })?;
        return Some((
            field.span.clone(),
            Some(Hint::Key(field.name(), &field.path[..field.path.len() - 1])),
        ));
    }
    let (owner, error) = message.split_once(": ")?;
    let field = index
        .fields
        .iter()
        .filter(|f| f.path.len() >= 3 && f.path[0] == "service" && f.path[1] == owner)
        .find(|f| error.contains(f.name()))?;
    Some((field.span.clone(), None))
}

pub fn actions(uri: &str, index: &Index<'_>, params: &Value) -> Value {
    let Some(action) = quickfix(uri, index, params) else {
        return json!([]);
    };
    json!([action])
}

fn quickfix(uri: &str, index: &Index<'_>, params: &Value) -> Option<Value> {
    let path = document_path(uri);
    let error = orch_manifest::parse(path, index.source).err()?;
    let (span, hint) = problem(index, &error)?;
    if index.offset(&params["range"]["start"])? > span.end
        || index.offset(&params["range"]["end"])? < span.start
    {
        return None;
    }
    let (current, candidates): (&str, Vec<&str>) = match hint? {
        Hint::Key(current, path) => (current, fields::native(path).to_vec()),
        Hint::Dependency(current, owner) => (
            current,
            index
                .fields
                .iter()
                .filter(|f| f.is_service() && f.name() != owner && f.name().len() <= 48)
                .map(|f| f.name())
                .collect(),
        ),
    };
    if current.len() > 64 {
        return None;
    }
    let mut ranked: Vec<_> = candidates
        .into_iter()
        .map(|key| (strsim::damerau_levenshtein(key, current), key))
        .collect();
    ranked.sort_unstable();
    ranked.dedup();
    let &(score, best) = ranked.first()?;
    if score > 2 || ranked.get(1).is_some_and(|(other, _)| *other == score) {
        return None;
    }
    let replacement = json!(best).to_string();
    let mut updated = index.source.to_owned();
    updated.replace_range(span.clone(), &replacement);
    orch_manifest::parse(path, &updated).ok()?;
    let range = index.range(&span);
    Some(json!({
        "title":format!("Replace {current} with {best}"),"kind":"quickfix","isPreferred":true,
        "diagnostics":[diagnostic(&error,range.clone())],
        "edit":{"changes":{(uri):[{"range":range,"newText":replacement}]}}
    }))
}
