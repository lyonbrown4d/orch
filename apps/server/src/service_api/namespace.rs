use super::{Failure, error};
use axum::http::StatusCode;
use orch_services::{App, View};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Filter {
    namespace: Option<String>,
}

#[derive(Deserialize)]
#[serde(try_from = "Filter")]
pub(super) struct Namespace(pub Option<String>);

impl TryFrom<Filter> for Namespace {
    type Error = String;

    fn try_from(filter: Filter) -> Result<Self, Self::Error> {
        App::service_key("a", filter.namespace.as_deref())?;
        Ok(Self(filter.namespace))
    }
}

impl Namespace {
    pub fn key(&self, name: &str) -> Result<String, Failure> {
        App::service_key(name, self.0.as_deref()).map_err(|e| error(StatusCode::BAD_REQUEST, e))
    }

    pub fn contains(&self, key: &str) -> bool {
        self.0
            .as_deref()
            .is_none_or(|ns| App::service_identity(key).1 == ns)
    }

    /// Split internal keys before serializing events, volumes or assignments.
    pub fn rows(&self, rows: Vec<Value>) -> Vec<Value> {
        rows.into_iter()
            .filter_map(|mut row| {
                let key = row["app"].as_str()?;
                if !self.contains(key) {
                    return None;
                }
                let (name, ns) = App::service_identity(key);
                let name = json!(name);
                let ns = json!(ns);
                row["app"] = name;
                row["namespace"] = ns;
                Some(row)
            })
            .collect()
    }
}

#[derive(Serialize)]
pub(super) struct ScopedView {
    namespace: String,
    #[serde(flatten)]
    pub app: View,
}

impl From<View> for ScopedView {
    fn from(mut app: View) -> Self {
        let (name, ns) = App::service_identity(&app.name);
        let namespace = ns.to_owned();
        app.name = name.to_owned();
        Self { namespace, app }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_disambiguate_same_dns_labels_before_filtering() {
        let rows = vec![json!({"app":"db.dev"}), json!({"app":"db.dev.default"})];
        let dev = Namespace(Some("dev".into()));
        assert_eq!(
            dev.rows(rows.clone()),
            vec![json!({"app":"db","namespace":"dev"})]
        );
        let all = Namespace(None).rows(rows);
        assert_eq!(all[1], json!({"app":"db.dev","namespace":"default"}));
    }
}
