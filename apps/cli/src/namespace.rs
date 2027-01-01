use anyhow::{Result, ensure};
use orch_manifest::App;
use serde_json::Value;

/// A client-side service naming convention. Authorization remains server-wide.
pub struct Namespace(Option<String>);

fn valid_label(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

impl Namespace {
    pub fn new(name: Option<String>) -> Result<Self> {
        if let Some(ns) = &name {
            ensure!(
                valid_label(ns) && ns.len() <= 46,
                "namespace must be 1–46 ASCII letters, digits, underscores or hyphens and start with a letter or digit"
            );
        }
        Ok(Self(name))
    }

    pub fn app_name(&self, name: &str) -> Result<String> {
        let Some(ns) = &self.0 else {
            return Ok(name.to_owned());
        };
        ensure!(
            name.split('.').all(valid_label),
            "invalid app name {name:?}"
        );
        ensure!(
            name.len() + 1 + ns.len() <= 48,
            "APP.NAMESPACE exceeds 48 characters"
        );
        Ok(format!("{name}.{ns}"))
    }

    pub fn qualify(&self, mut app: App) -> Result<App> {
        let Some(ns) = &self.0 else { return Ok(app) };
        app.name = self.app_name(&app.name)?;
        for workload in &mut app.workloads {
            let qualify = |source: String| {
                if source.contains(['/', '\\']) {
                    source
                } else {
                    format!("{ns}.{source}")
                }
            };
            let read_only = &mut workload.spec.container.read_only;
            *read_only = std::mem::take(read_only).into_iter().map(qualify).collect();
            let volumes = &mut workload.spec.volumes;
            *volumes = std::mem::take(volumes)
                .into_iter()
                .map(|(source, target)| {
                    // Manifests are already validated. Every host path (including
                    // Windows drive and UNC paths on Unix clients) contains a separator.
                    (qualify(source), target)
                })
                .collect();
        }
        app.validate().map_err(anyhow::Error::msg)?;
        Ok(app)
    }

    pub fn filter(&self, resource: &str, mut value: Value) -> Value {
        let (Some(ns), Some(rows)) = (&self.0, value.as_array_mut()) else {
            return value;
        };
        let suffix = format!(".{ns}");
        rows.retain(|row| {
            let app = match resource {
                "apps" => row["name"].as_str(),
                "assignments" | "workloads" | "events" | "volumes" => row["app"].as_str(),
                // Route rows carry only a hostname, path and address pool.
                "routes" => row[0].as_str().and_then(|host| host.strip_suffix(".orch")),
                _ => return true,
            };
            app.is_some_and(|name| name.ends_with(&suffix))
        });
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dev() -> Namespace {
        Namespace::new(Some("dev".into())).unwrap()
    }

    #[test]
    fn validates_both_parts_and_combined_length() {
        for bad in ["", "-dev", "a.b", "../dev", "dev/test"] {
            assert!(Namespace::new(Some(bad.into())).is_err());
        }
        for bad in ["", "-db", "../app", "a..b", "app/other"] {
            assert!(dev().app_name(bad).is_err());
        }
        assert_eq!(dev().app_name(&"a".repeat(44)).unwrap().len(), 48);
        assert!(dev().app_name(&"a".repeat(45)).is_err());
        assert_eq!(Namespace::new(None).unwrap().app_name("db").unwrap(), "db");
    }

    #[test]
    fn prefixes_only_named_volumes_across_platforms() {
        let app = App::parse(&json!({
            "name":"db","workloads":[{"name":"pg","spec":{"image":"postgres",
                "container":{"read_only":["data","/host"]},
                "volumes":{"data":"/data","/host":"/unix",r"D:\host":"/win",r"\\server\share":"/unc"}
            }}]
        }).to_string()).unwrap();
        let app = dev().qualify(app).unwrap();
        assert_eq!(app.name, "db.dev");
        let mounts = &app.workloads[0].spec.volumes;
        assert_eq!(mounts["dev.data"], "/data");
        assert!(
            app.workloads[0]
                .spec
                .container
                .read_only
                .contains("dev.data")
        );
        assert!(app.workloads[0].spec.container.read_only.contains("/host"));
        assert_eq!(mounts["/host"], "/unix");
        assert_eq!(mounts[r"D:\host"], "/win");
        assert_eq!(mounts[r"\\server\share"], "/unc");
    }

    #[test]
    fn lists_match_complete_namespace_only() {
        let rows = json!([{"app":"db.dev"},{"app":"db.otherdev"},{"app":"db.dev.prod"},{}]);
        for resource in ["events", "volumes", "assignments", "workloads"] {
            assert_eq!(
                dev().filter(resource, rows.clone()),
                json!([{"app":"db.dev"}])
            );
        }
        assert_eq!(dev().filter("jobs", rows.clone()), rows);
        assert_eq!(
            dev().filter("apps", json!([{"name":"db.dev"},{"name":"db"}])),
            json!([{"name":"db.dev"}])
        );
        assert_eq!(
            dev().filter(
                "routes",
                json!([["pg.db.dev.orch"], ["pg.db.other.orch"], ["db.example"]])
            ),
            json!([["pg.db.dev.orch"]])
        );
    }
}
