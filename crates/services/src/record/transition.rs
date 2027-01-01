//! Plan from the assignment that is actually serving. A superseding apply,
//! rollback or delete may arrive before the previous plan reaches every item.
use super::{App, BTreeMap, BTreeSet, Record};

impl Record {
    pub(crate) fn transition(
        &mut self,
        app: App,
        nodes: BTreeMap<String, String>,
        action: &str,
    ) -> Result<(), String> {
        let enabled = !matches!(action, "stop" | "delete");
        let update = action == "apply" && self.state() == "running";
        let prior = self.app.clone();
        let sources = std::mem::take(&mut self.replacements);
        // Reconstruct the physical sources only for planning. Revision history
        // continues to capture the desired manifests, including failed applies.
        if self.enabled {
            // The mixed physical generations can reference removed dependencies.
            // Only the committed desired graph is guaranteed to be complete.
            for desired in prior.ordered()?.into_iter().rev() {
                let old = sources
                    .get(&desired.name)
                    .cloned()
                    .unwrap_or_else(|| (self.nodes[&desired.name].clone(), desired.clone()));
                let w = &old.1;
                let next = app.workloads.iter().find(|next| next.name == w.name);
                if self.retiring.iter().any(|(_, item)| item.name == w.name)
                    || (enabled
                        && action != "restart"
                        && nodes.get(&w.name) == Some(&old.0)
                        && next.is_some_and(|next| next.spec == w.spec))
                {
                    continue;
                }
                if enabled
                    && action != "restart"
                    && next.is_some()
                    && (sources.contains_key(&w.name) || self.addresses.contains_key(&w.name))
                {
                    self.replacements.insert(w.name.clone(), old);
                } else if action == "failover" && w.spec.volumes.is_empty() && w.kind != "stateful"
                {
                    self.detached.push(old);
                } else {
                    self.retiring.push(old);
                }
            }
        }
        for w in &mut self.app.workloads {
            if let Some((node, old)) = sources.get(&w.name) {
                self.nodes.insert(w.name.clone(), node.clone());
                *w = old.clone();
            }
        }
        self.retain_assignments(&app, &nodes, enabled && action != "restart");
        if prior != app {
            self.pending_update = update;
            if self.revision > 0 {
                if self.history.len() >= 10 {
                    self.history.remove(0);
                }
                self.history.push((self.revision, prior));
            }
            self.revision += 1;
        }
        self.app = app;
        self.nodes = nodes;
        self.enabled = enabled;
        self.deleting = action == "delete";
        if !enabled || action == "restart" {
            self.pending_update = false;
        }
        if action == "start" {
            self.retries.clear();
            self.suspended.clear();
            self.completed.clear();
        }
        Ok(())
    }

    pub(crate) fn retain_assignments(
        &mut self,
        next: &App,
        nodes: &BTreeMap<String, String>,
        keep: bool,
    ) {
        let unchanged: BTreeSet<_> = next
            .workloads
            .iter()
            .filter(|w| {
                keep && (self.replacements.contains_key(&w.name)
                    || (self.nodes.get(&w.name) == nodes.get(&w.name)
                        && self.app.workloads.contains(w)))
            })
            .map(|w| w.name.as_str())
            .collect();
        self.addresses
            .retain(|name, _| unchanged.contains(name.as_str()));
        self.retries
            .retain(|name, _| unchanged.contains(name.as_str()));
        self.not_ready
            .retain(|name| unchanged.contains(name.as_str()));
        self.completed
            .retain(|name| unchanged.contains(name.as_str()));
        self.suspended
            .retain(|name| unchanged.contains(name.as_str()));
    }
}
