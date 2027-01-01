use orch_drivers::Spec;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct App {
    pub name: String,
    pub workloads: Vec<Workload>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Workload {
    pub name: String,
    pub spec: Spec,
    /// Named volume sources whose runtime names are supplied by the caller.
    pub external_volumes: BTreeSet<String>,
    pub depends_on: Vec<String>,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub node: String,
    /// Nonempty lists restrict placement and break equal-score ties in order.
    pub candidates: Vec<String>,
    pub health_port: u16,
    pub health_timeout_secs: u64,
    pub health: crate::Health,
    pub auto_rollback: bool,
    pub restart_delay_secs: u64,
    /// Zero means unlimited retries.
    pub max_restarts: u32,
    pub kind: String,
    pub restart_policy: String,
    pub rollout_deadline_secs: u64,
    pub rollout_order: u32,
}

impl Workload {
    pub(crate) fn effective_restart(&self) -> &str {
        match self.restart_policy.as_str() {
            "" if self.kind == "job" => "never",
            "" => "always",
            policy => policy,
        }
    }
}

pub(crate) fn valid_name(s: &str) -> bool {
    s.len() <= 48
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl App {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let app: Self = if raw.trim_start().starts_with('{') {
            serde_json::from_str(raw).map_err(|e| e.to_string())?
        } else {
            serde_yaml::from_str(raw).map_err(|e| e.to_string())?
        };
        app.validate()?;
        Ok(app)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.name) || self.workloads.is_empty() || self.workloads.len() > 256 {
            return Err("expected a valid app name and 1..256 workloads".into());
        }
        let mut seen = BTreeSet::new();
        for w in &self.workloads {
            if !valid_name(&w.name) || !seen.insert(w.name.to_ascii_lowercase()) {
                return Err(format!("invalid or duplicate workload: {}", w.name));
            }
            if !w.node.is_empty() && !valid_name(&w.node) {
                return Err(format!("invalid node for {}", w.name));
            }
            let mut candidates = BTreeSet::new();
            if w.candidates
                .iter()
                .any(|n| !valid_name(n) || !candidates.insert(n))
                || (!w.node.is_empty() && !candidates.is_empty() && !candidates.contains(&w.node))
            {
                return Err(format!(
                    "{}: invalid or duplicate candidates, or pinned node outside candidates",
                    w.name
                ));
            }
            w.health
                .validate(w)
                .map_err(|e| format!("{}: {e}", w.name))?;
            if w.health_timeout_secs > 300 {
                return Err("health_timeout_secs cannot exceed 300".into());
            }
            if !w.spec.health_path.is_empty() && w.health_port == 0 {
                return Err(format!("{}: HTTP probe requires health_port", w.name));
            }
            if !w.spec.health_exec.is_empty() && w.health_port != 0 {
                return Err(format!("{}: exec probe cannot specify health_port", w.name));
            }
            if w.restart_delay_secs > 86400 {
                return Err("restart_delay_secs cannot exceed one day".into());
            }
            if !matches!(
                w.kind.as_str(),
                "" | "service" | "worker" | "job" | "stateful"
            ) {
                return Err(format!("{}: invalid workload kind", w.name));
            }
            if !matches!(w.effective_restart(), "always" | "on-failure" | "never") {
                return Err(format!("{}: invalid restart policy", w.name));
            }
            if w.rollout_deadline_secs > 86400 {
                return Err("rollout_deadline_secs cannot exceed one day".into());
            }
            if !w.host.is_empty()
                && (w.host.len() > 253
                    || w.host.split('.').any(|s| {
                        s.len() > 63
                            || s.is_empty()
                            || s.starts_with('-')
                            || s.ends_with('-')
                            || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    }))
            {
                return Err(format!("invalid route host for {}", w.name));
            }
            if !w.path.is_empty()
                && (w.host.is_empty()
                    || !w.path.starts_with('/')
                    || w.port == 0
                    || w.path.contains(char::is_whitespace))
            {
                return Err("HTTP route requires host, absolute path and port".into());
            }
            w.spec.validate().map_err(|e| format!("{}: {e}", w.name))?;
            crate::volume::validate(w)?;
        }
        self.ordered()?;
        Ok(())
    }

    pub(crate) fn ordered(&self) -> Result<Vec<&Workload>, String> {
        let mut remaining: BTreeMap<_, _> = self
            .workloads
            .iter()
            .map(|w| (w.name.as_str(), w))
            .collect();
        let mut ordered = Vec::new();
        let mut ready = BTreeSet::<&str>::new();
        while !remaining.is_empty() {
            let (&name, &workload) = remaining
                .iter()
                .filter(|(_, w)| w.depends_on.iter().all(|d| ready.contains(d.as_str())))
                .min_by_key(|(_, w)| w.rollout_order)
                .ok_or("missing dependency or cycle in workload graph")?;
            ready.insert(name);
            remaining.remove(name);
            ordered.push(workload);
        }
        Ok(ordered)
    }
}

/// Read model intentionally excludes environment variables and commands.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct View {
    pub name: String,
    pub revision: u64,
    pub state: String,
    pub workloads: Vec<Instance>,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Instance {
    pub name: String,
    pub state: String,
    pub node: String,
    pub runtime: String,
    pub healthy: bool,
    pub address: String,
    pub restarts: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn graph_rejects_cycles_and_missing_dependencies() {
        let mut app = App {
            name: "demo".into(),
            workloads: vec![
                Workload {
                    name: "api".into(),
                    depends_on: vec!["db".into()],
                    ..Default::default()
                },
                Workload {
                    name: "db".into(),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(app.ordered().unwrap()[0].name, "db");
        app.workloads[1].depends_on.push("api".into());
        assert!(app.ordered().is_err());
        app.workloads.pop();
        assert!(app.ordered().is_err());
    }
}
