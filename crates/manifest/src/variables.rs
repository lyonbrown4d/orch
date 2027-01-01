//! Explicit, single-pass substitutions. Parsing first keeps quotes and newlines
//! in supplied values from modifying the structure of the deployment.
use std::collections::BTreeMap;
type Vars = BTreeMap<String, String>;
type Result = std::result::Result<(), String>;

fn expand(value: &mut String, vars: &Vars, compose: bool) -> Result {
    if !value.contains('$') {
        return Ok(());
    }
    let mut rest = value.as_str();
    let mut out = String::new();
    while let Some((prefix, tail)) = rest.split_once('$') {
        out.push_str(prefix);
        if let Some(next) = tail.strip_prefix('$') {
            out.push('$');
            rest = next;
            continue;
        }
        let (key, fallback) = if let Some(expr) = tail.strip_prefix('{') {
            let (expr, next) = expr
                .split_once('}')
                .ok_or("unterminated variable expression")?;
            rest = next;
            match expr.split_once(":-") {
                Some((key, fallback)) => (key, Some(fallback)),
                None => (expr, None),
            }
        } else if compose {
            let end = tail
                .bytes()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
                .count();
            rest = &tail[end..];
            (&tail[..end], None)
        } else {
            out.push('$');
            rest = tail;
            continue;
        };
        if !key
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || fallback.is_some_and(|s| s.contains('$'))
        {
            return Err(
                "invalid variable, use ${NAME}, ${NAME:-default} or $$ for a dollar sign".into(),
            );
        }
        let replacement = vars
            .get(key)
            .map(String::as_str)
            .filter(|s| !s.is_empty() || fallback.is_none())
            .or(fallback)
            .ok_or_else(|| format!("missing manifest variable {key}"))?;
        out.push_str(replacement);
        if out.len() > 1_048_576 {
            return Err("expanded manifest value exceeds 1 MiB".into());
        }
    }
    out.push_str(rest);
    *value = out;
    Ok(())
}

pub(super) fn yaml(v: &mut serde_yaml::Value, vars: &Vars, compose: bool) -> Result {
    use serde_yaml::Value;
    match v {
        Value::Mapping(map) => map
            .values_mut()
            .try_for_each(|val| yaml(val, vars, compose)),
        Value::Sequence(seq) => seq.iter_mut().try_for_each(|val| yaml(val, vars, compose)),
        Value::String(text) => expand(text, vars, compose),
        Value::Tagged(_) => Err("YAML tags are unsupported in manifests".into()),
        _ => Ok(()),
    }
}

pub(super) fn toml(v: &mut toml::Value, vars: &Vars) -> Result {
    use toml::Value;
    match v {
        Value::Table(map) => map.iter_mut().try_for_each(|(_, val)| toml(val, vars)),
        Value::Array(seq) => seq.iter_mut().try_for_each(|val| toml(val, vars)),
        Value::String(text) => expand(text, vars, false),
        _ => Ok(()),
    }
}

pub(super) fn json(v: &mut serde_json::Value, vars: &Vars) -> Result {
    use serde_json::Value;
    match v {
        Value::Object(map) => map.values_mut().try_for_each(|val| json(val, vars)),
        Value::Array(seq) => seq.iter_mut().try_for_each(|val| json(val, vars)),
        Value::String(text) => expand(text, vars, false),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn substitution_is_explicit_and_non_recursive() {
        let vars = Vars::from([("A".to_owned(), "${B}".to_owned())]);
        let mut input = "${A}:${B:-tag} $$X $A".to_string();
        expand(&mut input, &vars, true).unwrap();
        assert_eq!(input, "${B}:tag $X ${B}");
        assert!(expand(&mut "${PATH}".into(), &vars, false).is_err());
        assert!(expand(&mut "${unfinished".into(), &vars, false).is_err());
    }
}
