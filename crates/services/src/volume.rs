//! Resolve local names once on ingress. Persisted revisions, retries and
//! rollbacks use the exact same physical names as the worker.
use crate::{App, Store, Workload};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

#[cfg(test)]
mod tests;

const PRIVATE_PREFIX: &str = "orch-v1-";

pub(super) fn validate(workload: &Workload) -> Result<(), String> {
    for key in &workload.external_volumes {
        if !workload.spec.volumes.contains_key(key) || key.contains(['/', '\\']) {
            return Err(format!(
                "{}: external_volumes must reference named volume sources",
                workload.name
            ));
        }
        if key.starts_with(PRIVATE_PREFIX) {
            return Err(format!(
                "{}: {PRIVATE_PREFIX} is reserved for managed volumes",
                workload.name
            ));
        }
    }
    Ok(())
}

fn physical_name(app: &str, source: &str) -> String {
    // A length-delimited owner keeps e.g. (a-b, c) distinct from (a, b-c).
    let name = format!("{PRIVATE_PREFIX}{}-{app}-{source}", app.len());
    if name.len() <= 110 {
        name
    } else {
        // Both names can be valid individually yet exceed the driver's limit.
        format!("{PRIVATE_PREFIX}h-{:x}", Sha256::digest(name.as_bytes()))
    }
}

pub(super) fn normalize(app: &mut App) -> Result<(), String> {
    // Validate the original names before a prefix or digest can mask invalid
    // input. Every valid cross-platform host path contains a separator.
    app.validate()?;
    for w in &mut app.workloads {
        let mounts = &mut w.spec.volumes;
        let flags = std::mem::take(&mut w.spec.container.read_only);
        for (source, target) in std::mem::take(mounts) {
            let read_only = flags.contains(&source);
            let physical = if source.contains(['/', '\\']) || w.external_volumes.contains(&source) {
                source
            } else {
                physical_name(&app.name, &source)
            };
            if read_only {
                w.spec.container.read_only.insert(physical.clone());
            }
            if mounts.insert(physical, target).is_some() {
                return Err(format!("{}: conflicting physical volume names", w.name));
            }
        }
    }
    Ok(())
}

pub(super) fn bindings(db: &Store) -> Vec<Value> {
    let mut rows = Vec::new();
    for (app, r) in db.iter() {
        // Superseded mounts can outlive their desired workload. Show the old
        // owner's state first until the worker has confirmed the stop.
        let previous = r.retiring.iter().map(|(node, w)| {
            let error = r.stop_errors.get(&w.name);
            let state = if error.is_some() {
                "failed"
            } else {
                "stopping"
            };
            (node.as_str(), w, state, error)
        });
        let current = r.app.workloads.iter().map(|next| {
            // A queued rolling replacement can still serve the previous spec.
            let (node, w) = r.serving(next);
            let state = if r.failed(&w.name) {
                "failed"
            } else if r.addresses.contains_key(&w.name) {
                "bound"
            } else if r.completed.contains(&w.name) {
                "completed"
            } else if !r.active(&w.name) {
                "released"
            } else {
                "pending"
            };
            (node, w, state, None)
        });
        let mut seen = BTreeSet::new();
        for (node, w, state, error) in previous.chain(current) {
            for (source, target) in &w.spec.volumes {
                if !seen.insert((&w.name, node, &w.spec.runtime, source, target)) {
                    continue;
                }
                rows.push(json!({
                    "app":app, "workload":w.name, "node":node, "runtime":w.spec.runtime,
                    "source":source, "target":target, "state":state, "error":error,
                    "read_only":w.spec.container.read_only.contains(source)
                }));
            }
        }
    }
    rows
}
