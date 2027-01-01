//! Compose deploy metadata and resource precedence. Reuse orch's quantity
//! parser so human-readable values agree with native .orch manifests.
use crate::quantity;
use serde::Deserialize;
use serde_yaml::Value;
use std::collections::BTreeMap;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Deploy {
    pub labels: Labels,
    pub resources: Resources,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Resources {
    limits: Budget,
    reservations: Budget,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Budget {
    cpus: Option<Value>,
    memory: Option<Value>,
}

fn scalar(value: Value) -> Result<String, String> {
    match value {
        Value::Number(n) => Ok(n.to_string()),
        Value::String(s) => Ok(s),
        _ => Err("expected a string or number".into()),
    }
}

fn quantity(
    value: Option<Value>,
    parse: fn(&str) -> Result<u64, String>,
) -> Result<Option<u64>, String> {
    value.map(|val| parse(&scalar(val)?)).transpose()
}

impl Resources {
    pub fn resolve(
        self,
        cpus: Option<Value>,
        memory: Option<Value>,
    ) -> Result<(Option<u64>, Option<u64>), String> {
        let cpu = quantity(cpus, quantity::cpu)?;
        let mem = quantity(memory, quantity::memory)?;
        let cpu_limit = quantity(self.limits.cpus, quantity::cpu)?;
        let mem_limit = quantity(self.limits.memory, quantity::memory)?;
        let cpu_reserved = quantity(self.reservations.cpus, quantity::cpu)?;
        let mem_reserved = quantity(self.reservations.memory, quantity::memory)?;
        if cpu.zip(cpu_limit).is_some_and(|(a, b)| a != b)
            || mem.zip(mem_limit).is_some_and(|(a, b)| a != b)
        {
            return Err("service cpus or mem_limit conflicts with deploy.resources.limits".into());
        }
        let limits = (cpu.or(cpu_limit), mem.or(mem_limit));
        if cpu_reserved.zip(limits.0).is_some_and(|(r, l)| r > l)
            || mem_reserved.zip(limits.1).is_some_and(|(r, l)| r > l)
        {
            return Err("resource reservation exceeds configured limit".into());
        }
        Ok((limits.0.or(cpu_reserved), limits.1.or(mem_reserved)))
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Labels {
    List(Vec<String>),
    Map(BTreeMap<String, Value>),
}

impl Default for Labels {
    fn default() -> Self {
        Self::Map(BTreeMap::new())
    }
}

impl Labels {
    fn pairs(self) -> Result<BTreeMap<String, String>, String> {
        let mut pairs = BTreeMap::new();
        match self {
            Self::List(entries) => {
                for entry in entries {
                    let (key, value) = entry.split_once('=').unwrap_or((&entry, ""));
                    if pairs.insert(key.to_owned(), value.to_owned()).is_some() {
                        return Err("duplicate Compose label".into());
                    }
                }
            }
            Self::Map(entries) => {
                for (key, value) in entries {
                    let value = match value {
                        Value::Null => String::new(),
                        Value::Bool(b) => b.to_string(),
                        value => scalar(value)?,
                    };
                    pairs.insert(key, value);
                }
            }
        }
        Ok(pairs)
    }

    pub fn merge(self, deploy: Self) -> Result<BTreeMap<String, String>, String> {
        let mut labels = self.pairs()?;
        for (key, value) in deploy.pairs()? {
            let entry = labels.entry(key).or_default();
            if entry.is_empty() {
                *entry = value;
            }
        }
        Ok(labels)
    }
}
