//! The final DNS label represents the namespace. A bare single-label
//! application keeps its existing default DNS name. Dotted application names
//! always carry an explicit final namespace, including in the default namespace.
use crate::{App, Engine, Route, model::valid_name};

impl App {
    pub fn service_key(name: &str, namespace: Option<&str>) -> Result<String, String> {
        let ns = namespace.unwrap_or("default");
        if !valid_name(ns)
            || ns.len() > 46
            || ns.contains('.')
            || (ns.eq_ignore_ascii_case("default") && ns != "default")
        {
            return Err("expected one namespace label of up to 46 characters".into());
        }
        if !name.split('.').all(valid_name) {
            return Err("invalid application name".into());
        }
        let key = if ns == "default" && !name.contains('.') {
            name.to_owned()
        } else {
            format!("{name}.{ns}")
        };
        if key.len() > 48 {
            return Err("application and namespace exceed the 48-character DNS key limit".into());
        }
        Ok(key)
    }

    /// Return (app, namespace) for an internal registry key.
    pub fn service_identity(key: &str) -> (&str, &str) {
        key.rsplit_once('.').unwrap_or((key, "default"))
    }
}

impl Engine {
    /// Look up route ownership before flattening DNS and custom ingress routes.
    pub async fn namespace_routes(&self, namespace: &str) -> Result<Vec<Route>, String> {
        let (_, db) = self.read().await?;
        let peers = self.0.peers.read().map_err(|_| "poisoned peers")?;
        Ok(db
            .iter()
            .filter(|(key, _)| App::service_identity(key).1 == namespace)
            .flat_map(|(_, r)| r.routes(&self.0.node, &peers, &self.0.dns_zone))
            .collect())
    }
}
