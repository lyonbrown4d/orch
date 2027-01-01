//! Map Compose network references to pre-provisioned Docker or Podman networks.
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Network {
    name: Option<String>,
    external: bool,
    driver: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Attachment {}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Networks {
    List(Vec<String>),
    Map(BTreeMap<String, Option<Attachment>>),
}

impl Networks {
    pub fn resolve(
        entries: Option<Self>,
        mode: String,
        definitions: &BTreeMap<String, Option<Network>>,
    ) -> Result<(String, Vec<String>), String> {
        let mut keys = match entries {
            Some(Self::List(keys)) => keys,
            Some(Self::Map(map)) => map.into_keys().collect(),
            None if mode.is_empty() && definitions.contains_key("default") => {
                vec!["default".into()]
            }
            None => Vec::new(),
        };
        if keys.is_empty() {
            return Ok((mode, Vec::new()));
        }
        if !mode.is_empty() {
            return Err("use either network_mode or networks".into());
        }
        keys.sort();
        let mut networks = Vec::new();
        for key in keys {
            let network = definitions
                .get(&key)
                .ok_or_else(|| format!("unknown network {key:?}"))?;
            let name = if let Some(config) = network {
                if let Some(driver) = &config.driver
                    && (driver != "bridge" || config.external)
                {
                    return Err("only a non-external bridge may set driver: bridge".into());
                }
                config.name.as_ref().unwrap_or(&key)
            } else {
                &key
            };
            if name.is_empty() || matches!(name.as_str(), "host" | "none") {
                return Err("network names must not select host or none mode".into());
            }
            networks.push(name.clone());
        }
        Ok((networks.remove(0), networks))
    }
}
