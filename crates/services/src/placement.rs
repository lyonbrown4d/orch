//! Choose eligible nodes, then verify persistent volume ownership.
mod capacity;
mod catalog;
#[cfg(test)]
mod tests;

use crate::{App, Engine, Store, Workload};
use capacity::Capacity;
use std::collections::{BTreeMap, BTreeSet};

impl Engine {
    pub(crate) async fn place(
        &self,
        db: &Store,
        app: &App,
        action: &str,
        target: Option<&str>,
    ) -> Result<BTreeMap<String, String>, String> {
        self.place_many(db, app, action, target, None).await
    }

    pub(crate) async fn place_many(
        &self,
        db: &Store,
        app: &App,
        action: &str,
        target: Option<&str>,
        only: Option<&BTreeSet<String>>,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut caps = self.available_capacity(db, &app.name, only, action).await?;
        plan(&mut caps, db, app, action, target, only)
    }
}

fn candidate_rank(w: &Workload, node: &str) -> Option<usize> {
    if w.candidates.is_empty() {
        Some(0)
    } else {
        w.candidates.iter().position(|n| n == node)
    }
}

fn plan(
    caps: &mut BTreeMap<String, Capacity>,
    db: &Store,
    app: &App,
    action: &str,
    target: Option<&str>,
    only: Option<&BTreeSet<String>>,
) -> Result<BTreeMap<String, String>, String> {
    let prior = db.get(&app.name);
    let mut result = BTreeMap::new();
    let mut candidates = Vec::new();
    for w in &app.workloads {
        let previous = prior.and_then(|r| r.nodes.get(&w.name));
        if action == "failover"
            && only.is_some_and(|set| set.contains(&w.name))
            && !prior.is_some_and(|r| r.failed(&w.name))
        {
            return Err(format!("{} is not a failed workload", w.name));
        }
        if prior.is_some_and(|r| !catalog::selected(r, &w.name, action, only)) {
            result.insert(
                w.name.clone(),
                previous.ok_or("unassigned workload")?.clone(),
            );
            continue;
        }
        let pinned = if w.node.is_empty() {
            None
        } else {
            Some(&w.node)
        };
        let bound = !w.spec.volumes.is_empty()
            || prior.is_some_and(|r| {
                r.app
                    .workloads
                    .iter()
                    .any(|x| x.name == w.name && !x.spec.volumes.is_empty())
            });
        let should_move = matches!(action, "migrate" | "failover");
        let required = if should_move {
            if target.is_some() && pinned.is_some() && target != pinned.map(String::as_str) {
                return Err(format!("{} pinned by node policy", w.name));
            }
            target.or(pinned.map(String::as_str))
        } else if action == "rebalance" && !bound {
            pinned.map(String::as_str)
        } else {
            pinned
                .or(previous.filter(|node| candidate_rank(w, node).is_some()))
                .map(String::as_str)
        };
        if bound && previous.is_some() && required != previous.map(String::as_str) {
            return Err(format!(
                "{} has local volumes; automatic relocation refused",
                w.name
            ));
        }
        if action == "failover" && required.is_some() && required == previous.map(String::as_str) {
            return Err(format!("{}: failover requires a different node", w.name));
        }
        if let Some(node) = required {
            if candidate_rank(w, node).is_none() {
                return Err(format!("{}: node {node} is outside candidates", w.name));
            }
            let c = caps.get_mut(node).filter(|c| c.fits(w)).ok_or_else(|| {
                    format!(
                        "{}: node {node} unavailable, runtime unsupported, at capacity or port occupied",
                        w.name
                    )
                })?;
            c.reserve(w);
            result.insert(w.name.clone(), node.to_string());
        } else {
            candidates.push((w, if should_move { previous } else { None }));
        }
    }
    // Place constrained workloads first so an unrestricted sibling
    // cannot take the only eligible node before its turn.
    candidates.sort_by_key(|(w, _)| {
        if w.candidates.is_empty() {
            usize::MAX
        } else {
            w.candidates.len()
        }
    });
    for (w, excluded) in candidates {
        let node = caps
            .iter()
            .filter(|(name, c)| Some(*name) != excluded && c.fits(w))
            .filter_map(|(node, c)| Some((c.score(w), candidate_rank(w, node)?, node)))
            .min()
            .map(|(_, _, n)| n.clone())
            .ok_or_else(|| {
                format!(
                    "{}: no eligible node with {} runtime, available resources and ports",
                    w.name, w.spec.runtime
                )
            })?;
        caps.get_mut(&node).unwrap().reserve(w);
        result.insert(w.name.clone(), node);
    }
    validate_volume_ownership(db, app, &result)?;
    Ok(result)
}

fn validate_volume_ownership(
    db: &Store,
    app: &App,
    result: &BTreeMap<String, String>,
) -> Result<(), String> {
    // Volume ownership follows its concrete source even after a workload
    // rename. Never silently attach a different empty volume on another node.
    let mut bindings = BTreeMap::new();
    for (owner, r) in db.iter() {
        for (node, w) in r.retiring.iter().chain(r.replacements.values()) {
            for source in w.spec.volumes.keys() {
                bindings.insert(
                    source.clone(),
                    (owner.clone(), node.clone(), w.spec.runtime.clone()),
                );
            }
        }
        for w in &r.app.workloads {
            for source in w.spec.volumes.keys() {
                bindings.insert(
                    source.clone(),
                    (
                        owner.clone(),
                        r.nodes[&w.name].clone(),
                        w.spec.runtime.clone(),
                    ),
                );
            }
        }
    }
    for w in &app.workloads {
        for source in w.spec.volumes.keys() {
            let wanted = (
                app.name.clone(),
                result[&w.name].clone(),
                w.spec.runtime.clone(),
            );
            if let Some(binding) = bindings.insert(source.clone(), wanted.clone())
                && binding != wanted
            {
                return Err(format!(
                    "{}: volume source already assigned to another app, runtime or node",
                    w.name
                ));
            }
        }
    }
    Ok(())
}
