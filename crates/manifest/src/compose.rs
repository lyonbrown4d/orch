//! Deliberately small Compose importer. Unknown options must not be dropped.
use super::{Service, ShortApp};
use orch_services::App;
use serde::Deserialize;
use serde_yaml::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Compose {
    name: String,
    #[serde(rename = "version")]
    _version: Option<String>,
    services: BTreeMap<String, ComposeService>,
    #[serde(default)]
    volumes: BTreeMap<String, Option<NamedVolume>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedVolume {
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ComposeService {
    image: String,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    working_dir: String,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    ports: Vec<String>,
    #[serde(default)]
    volumes: Vec<String>,
    environment: Option<Environment>,
    cpus: Option<String>,
    mem_limit: Option<String>,
    restart: Option<String>,
    #[serde(default)]
    privileged: bool,
    #[serde(default)]
    network_mode: String,
}

impl Compose {
    fn volume_source(
        project: &str,
        volumes: &BTreeMap<String, Option<NamedVolume>>,
        key: &str,
    ) -> Result<String, String> {
        // Keep absolute paths on the target worker. A relative bind would
        // depend on where the client or controller happened to run.
        let bytes = key.as_bytes();
        let drive = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\');
        if (if drive { &key[2..] } else { key }).contains(':') {
            return Err("unexpected colon in volume source".into());
        }
        if key.starts_with('/') || key.starts_with(r"\\") || drive {
            return Ok(key.to_owned());
        }
        let config = volumes.get(key).ok_or_else(|| {
            format!("declare volume {key:?} at the top level or use an absolute worker path")
        })?;
        let source = config
            .as_ref()
            .and_then(|v| v.name.clone())
            .unwrap_or_else(|| format!("{project}_{key}"));
        if !source
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            || !source
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err("invalid named volume source".into());
        }
        Ok(source)
    }
}

fn restart_policy(setting: Option<&str>) -> Result<(String, u32), String> {
    match setting {
        None => Ok((String::new(), 0)),
        Some("no") => Ok(("never".to_owned(), 0)),
        Some(policy @ ("always" | "on-failure")) => Ok((policy.to_owned(), 0)),
        Some(policy) => {
            let count = policy
                .strip_prefix("on-failure:")
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&count| count > 0)
                .ok_or("expected restart no, always, on-failure or on-failure:N with positive N")?;
            Ok(("on-failure".to_owned(), count))
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Environment {
    List(Vec<String>),
    Map(BTreeMap<String, String>),
}

fn env_pairs(env: Option<Environment>) -> Result<BTreeMap<String, String>, String> {
    let entries = match env {
        Some(Environment::List(entries)) => entries,
        Some(Environment::Map(pairs)) => return Ok(pairs),
        None => return Ok(BTreeMap::new()),
    };
    let mut pairs = BTreeMap::new();
    for entry in entries {
        let (name, value) = entry
            .split_once('=')
            .ok_or("environment entries must be KEY=VALUE")?;
        if pairs.insert(name.to_owned(), value.to_owned()).is_some() {
            return Err("duplicate environment variable".into());
        }
    }
    Ok(pairs)
}

pub(super) fn import(doc: Value) -> Result<App, String> {
    let input: Compose = serde_yaml::from_value(doc).map_err(|e| format!("Compose: {e}"))?;
    let mut service = BTreeMap::new();
    for (name, item) in input.services {
        let (restart_policy, max_restarts) =
            restart_policy(item.restart.as_deref()).map_err(|e| format!("{name}: {e}"))?;
        let mut volumes = BTreeMap::new();
        let mut read_only = BTreeSet::new();
        for mount in item.volumes {
            let pair = mount
                .strip_suffix(":ro")
                .or_else(|| mount.strip_suffix(":rw"))
                .unwrap_or(&mount);
            let (key, target) = pair
                .rsplit_once(':')
                .filter(|(_, target)| target.starts_with('/'))
                .ok_or("expected SOURCE:/target with optional :ro or :rw")?;
            let source = Compose::volume_source(&input.name, &input.volumes, key)
                .map_err(|e| format!("{name}: {e}"))?;
            if mount.ends_with(":ro") {
                read_only.insert(source.clone());
            }
            if volumes.values().any(|v| v == target)
                || volumes.insert(source, target.to_owned()).is_some()
            {
                return Err(format!("{name}: duplicate volume source or target"));
            }
        }
        service.insert(
            name,
            Service {
                image: item.image,
                restart_policy,
                max_restarts,
                command: item.command,
                env: env_pairs(item.environment)?,
                ports: item.ports,
                depends_on: item.depends_on,
                cwd: item.working_dir,
                cpu_millis: item.cpus.as_deref().map(super::quantity::cpu).transpose()?,
                memory_bytes: item
                    .mem_limit
                    .as_deref()
                    .map(super::quantity::memory)
                    .transpose()?,
                volumes,
                read_only,
                network_mode: item.network_mode,
                privileged: item.privileged,
                ..Default::default()
            },
        );
    }
    ShortApp {
        name: input.name,
        defaults: Default::default(),
        service,
    }
    .normalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_named_volumes_and_environment() {
        let source = r#"
name: shop
services:
  db:
    image: postgres:16
    restart: "on-failure:3"
    volumes: ["data:/db"]
    environment: ["KEY=a=b"]
volumes:
  data:
"#;
        let app = import(serde_yaml::from_str(source).unwrap()).unwrap();
        let spec = &app.workloads[0].spec;
        assert_eq!(app.workloads[0].restart_policy, "on-failure");
        assert_eq!(app.workloads[0].max_restarts, 3);
        assert_eq!(spec.volumes["shop_data"], "/db");
        assert_eq!(spec.env["KEY"], "a=b");
    }

    #[test]
    fn maps_container_options_and_read_only_volume_names() {
        let source = r#"
name: shop
services:
  edge:
    image: dns
    network_mode: bridge
    privileged: true
    ports: ["127.0.0.1:5353:53", "127.0.0.1:5353:53/udp", "[::1]:8053:53/udp"]
    volumes: ["cfg:/etc/config:ro", "/srv/assets:/assets:ro", "data:/var/db:rw"]
volumes:
  cfg:
  data: {name: persistent}
"#;
        let app = import(serde_yaml::from_str(source).unwrap()).unwrap();
        let spec = &app.workloads[0].spec;
        assert_eq!(spec.container.network_mode, "bridge");
        assert!(spec.container.privileged);
        assert_eq!(spec.ports[&5353], 53);
        assert_eq!(spec.container.host_ips[&5353], "127.0.0.1");
        assert_eq!(spec.container.host_ips[&8053], "::1");
        assert_eq!(spec.container.udp_ports[&5353], 53);
        assert_eq!(spec.container.udp_ports[&8053], 53);
        assert!(spec.container.read_only.contains("shop_cfg"));
        assert!(spec.container.read_only.contains("/srv/assets"));
        assert!(!spec.container.read_only.contains("persistent"));
    }

    #[test]
    fn refuses_unsupported_compose_semantics() {
        for line in [
            "privileged: 'yes'",
            "restart: unless-stopped",
            "restart: on-failure:0",
            "network_mode: service:other",
            "ports: ['127.0.0.1:8080:80/sctp']",
            "volumes: ['./relative:/web:ro']",
            "volumes: ['/config:/web:shared']",
            "volumes: ['/config:/web:/extra']",
            "environment: [SECRET]",
            "environment: ['IMAGE=${IMAGE}']",
        ] {
            let src = format!("name: app\nservices:\n  db:\n    image: db\n    {line}");
            assert!(super::super::parse(std::path::Path::new("compose.yaml"), &src).is_err());
        }
    }
}
