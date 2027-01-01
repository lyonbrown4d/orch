mod identity;
#[cfg(test)]
mod tests;

use crate::{Engine, Record, View, Workload};
use std::collections::{BTreeMap, BTreeSet};

impl Engine {
    pub async fn workload_action(
        &self,
        name: &str,
        workload: &str,
        action: &str,
        target: Option<&str>,
    ) -> Result<View, String> {
        self.workloads_action(name, &[workload.to_owned()], action, target)
            .await
    }

    /// Plan and commit the entire selection before invoking a driver.
    pub async fn workloads_action(
        &self,
        name: &str,
        workloads: &[String],
        action: &str,
        target: Option<&str>,
    ) -> Result<View, String> {
        if !matches!(
            action,
            "start" | "stop" | "restart" | "migrate" | "failover" | "rebalance"
        ) {
            return Err("unknown workload operation".into());
        }
        if action == "migrate" && target.is_none() {
            return Err("migration needs a destination node".into());
        }
        let _guard = self.0.changes.lock().await;
        let (mut raw, mut db) = self.read().await?;
        let mut r = db.get(name).ok_or("unknown app")?.clone();
        if r.deleting || !r.retiring.is_empty() || !r.replacements.is_empty() {
            return Err("app shutdown still pending".into());
        }
        let mut selected = selection(&r, workloads, action)?;
        if selected.is_empty() {
            return Ok(r.view());
        }
        let nodes = if action == "stop" {
            r.nodes.clone()
        } else {
            self.place_many(&db, &r.app, action, target, Some(&selected))
                .await?
        };
        if moving(action) {
            selected.retain(|w| r.nodes.get(w) != nodes.get(w));
        }
        if selected.is_empty() {
            return Ok(r.view());
        }
        for workload in transition(&mut r, &selected, action, &nodes)? {
            db.note(&r, action, Some(&workload));
        }
        db.insert(name.to_string(), r);
        self.save(&mut raw, &db).await?;
        self.drive_selected(name, &mut raw, &mut db, &selected)
            .await
    }
}

fn moving(action: &str) -> bool {
    matches!(action, "migrate" | "failover" | "rebalance")
}

fn selection(r: &Record, workloads: &[String], action: &str) -> Result<BTreeSet<String>, String> {
    if workloads.is_empty() || workloads.len() > 256 {
        return Err("select between 1 and 256 workloads".into());
    }
    let mut selected = BTreeSet::new();
    for name in workloads {
        if !r.app.workloads.iter().any(|w| w.name == *name) || !r.nodes.contains_key(name) {
            return Err(format!("unknown workload {name:?}"));
        }
        if moving(action) && !r.active(name) {
            return Err(format!("cannot move stopped or completed workload {name}"));
        }
        if action == "failover" && !r.failed(name) {
            return Err(format!("{name} is not a failed workload"));
        }
        let stopped = !r.enabled || r.suspended.contains(name);
        if (action == "stop" && stopped) || (action == "start" && r.addresses.contains_key(name)) {
            continue;
        }
        selected.insert(name.clone());
    }
    Ok(selected)
}

fn transition(
    r: &mut Record,
    selected: &BTreeSet<String>,
    action: &str,
    nodes: &BTreeMap<String, String>,
) -> Result<Vec<String>, String> {
    let mut ordered: Vec<Workload> = r
        .app
        .ordered()?
        .into_iter()
        .filter(|w| selected.contains(&w.name))
        .cloned()
        .collect();
    // Stop dependents before dependencies. The reconciler starts in forward order.
    ordered.reverse();
    if !r.enabled {
        r.suspended = r.app.workloads.iter().map(|w| w.name.clone()).collect();
        r.enabled = true;
    }
    let mut changed = Vec::new();
    for w in ordered {
        let name = w.name.clone();
        if !r.suspended.contains(&name)
            && (matches!(action, "stop" | "restart")
                || moving(action)
                || r.completed.contains(&name))
        {
            let current = r.nodes[&name].clone();
            if action == "failover"
                && w.kind != "stateful"
                && w.spec.volumes.is_empty()
                && !r.addresses.contains_key(&name)
            {
                r.detached.push((current, w));
            } else {
                r.retiring.push((current, w));
            }
        }
        if action == "stop" {
            r.suspended.insert(name.clone());
        } else {
            r.suspended.remove(&name);
        }
        r.nodes.insert(
            name.clone(),
            nodes.get(&name).ok_or("unassigned workload")?.clone(),
        );
        r.completed.remove(&name);
        r.addresses.remove(&name);
        r.retries.remove(&name);
        r.not_ready.remove(&name);
        changed.push(name);
    }
    r.pending_update = false;
    if action != "stop" {
        changed.reverse();
    }
    Ok(changed)
}
