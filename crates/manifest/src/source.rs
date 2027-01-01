//! Parse source documents without consulting the host environment.
use crate::{App, ShortApp, compose, variables};
use std::{collections::BTreeMap, fs, path::Path};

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
