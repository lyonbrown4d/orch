use anyhow::Result;
use orch_manifest::App;
use reqwest::Url;

/// Namespace is a service API parameter. Never rewrite manifest names,
/// volume sources or caller-supplied path components.
pub struct Namespace(Option<String>);

impl Namespace {
    pub fn new(name: Option<String>) -> Result<Self> {
        App::service_key("a", name.as_deref()).map_err(anyhow::Error::msg)?;
        Ok(Self(name))
    }

    pub fn validate(&self, app: App) -> Result<App> {
        App::service_key(&app.name, self.0.as_deref()).map_err(anyhow::Error::msg)?;
        Ok(app)
    }

    pub fn add_query(&self, url: &mut Url, segments: &[&str]) {
        if let Some(ns) = &self.0
            && matches!(
                segments.first().copied(),
                Some(
                    "apps"
                        | "workloads"
                        | "assignments"
                        | "events"
                        | "volumes"
                        | "routes"
                        | "deploy"
                )
            )
        {
            url.query_pairs_mut().append_pair("namespace", ns);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validation_keeps_names_and_mounts_portable() {
        for bad in ["", "-dev", "a.b", "../dev", "dev/test"] {
            assert!(Namespace::new(Some(bad.into())).is_err());
        }
        let app = App::parse(
            &json!({
                "name":"db.dev","workloads":[{"name":"pg","spec":{"image":"postgres",
                    "volumes":{"data":"/data","/host":"/unix"}
                }}]
            })
            .to_string(),
        )
        .unwrap();
        let ns = Namespace::new(Some("qa".into())).unwrap();
        assert_eq!(ns.validate(app.clone()).unwrap(), app);
    }
}
