//! Reconcile committed service plans, including cleanup and automatic rollback.
mod observe;
#[cfg(test)]
mod tests;

use crate::{Engine, KEY, Record, Store, View};
use observe::Progress;
use std::collections::BTreeSet;

impl Engine {
    pub async fn reconcile(&self) -> Result<(), String> {
        let _guard = self.0.changes.lock().await;
        let (mut raw, mut db) = self.read().await?;
        self.publish(&db)?;
        let mut errors = Vec::new();
        for name in db.keys().cloned().collect::<Vec<_>>() {
            if let Err(error) = self.drive(&name, &mut raw, &mut db).await {
                // A failed rollback plan must not starve unrelated services.
                // Reload instead of reusing any uncommitted mutations.
                errors.push(format!("{name}: {error}"));
                (raw, db) = self.read().await?;
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join(", "))
        }
    }
    pub(super) async fn drive(
        &self,
        name: &str,
        raw: &mut Option<String>,
        db: &mut Store,
    ) -> Result<View, String> {
        let (view, failed) = self.advance(name, raw, db, None).await?;
        let Some(failed) = failed else {
            return Ok(view);
        };
        let mut r = db[name].clone();
        let prior = r.history.last().ok_or("no rollback revision")?.1.clone();
        let nodes = self.place(db, &prior, "rollback", None).await?;
        r.transition(prior, nodes, "rollback")?;
        r.errors.clear();
        db.note(&r, "auto_rollback", Some(&failed));
        db.insert(name.into(), r);
        self.save(raw, db).await?;
        let (restored, _) = self.advance(name, raw, db, None).await?;
        if restored.state == "running" {
            return Err(format!(
                "rollout failed, rolled back to revision {}: {}",
                restored.revision,
                view.errors.join(", ")
            ));
        }
        Ok(restored)
    }

    pub(super) async fn drive_selected(
        &self,
        name: &str,
        raw: &mut Option<String>,
        db: &mut Store,
        selected: &BTreeSet<String>,
    ) -> Result<View, String> {
        Ok(self.advance(name, raw, db, Some(selected)).await?.0)
    }

    async fn advance(
        &self,
        name: &str,
        raw: &mut Option<String>,
        db: &mut Store,
        only: Option<&BTreeSet<String>>,
    ) -> Result<(View, Option<String>), String> {
        let mut r = db[name].clone();
        let retrying = only.is_none() && !r.errors.is_empty();
        if let Some(selected) = only {
            r.errors.retain(|error| {
                !error
                    .split_whitespace()
                    .next()
                    .is_some_and(|w| selected.contains(w))
            });
        } else {
            r.errors.clear();
        }
        for (node, w) in std::mem::take(&mut r.detached) {
            if only.is_some_and(|selected| !selected.contains(&w.name)) {
                r.detached.push((node, w));
                continue;
            }
            self.confirm(raw).await?;
            if self.dispatch(&node, "stop", name, &w, 0).await.is_err() {
                if !r.enabled {
                    r.errors
                        .push(format!("{} on {node} still awaiting cleanup", w.name));
                }
                r.detached.push((node, w));
            } else {
                db.note_source(&r, "source_stopped", &node, &w);
            }
        }
        self.stop_retiring(raw, db, &mut r).await?;
        if r.deleting && r.retiring.is_empty() && r.detached.is_empty() {
            db.note(&r, "deleted", None);
            db.remove(name);
            self.save(raw, db).await?;
            return Ok((
                View {
                    state: "deleted".into(),
                    ..r.view()
                },
                None,
            ));
        }
        let mut rollback = None;
        if r.enabled && r.retiring.is_empty() {
            rollback = self.reconcile_workloads(raw, db, &mut r, only).await?;
            if only.is_none() && r.errors.is_empty() && r.replacements.is_empty() {
                r.pending_update = false;
            }
        }
        if retrying && rollback.is_none() && !r.errors.is_empty() {
            self.refresh_sources(raw, &mut r).await?;
        }
        let view = r.view();
        db.insert(name.into(), r);
        self.save(raw, db).await?;
        Ok((view, rollback))
    }

    async fn stop_retiring(
        &self,
        raw: &mut Option<String>,
        db: &mut Store,
        r: &mut Record,
    ) -> Result<(), String> {
        // Record stop completion before starting a replacement. After a crash
        // a pending stop is safe to retry, never against the new generation.
        while let Some((node, w)) = r.retiring.first() {
            self.confirm(raw).await?;
            if let Err(e) = self.dispatch(node, "stop", &r.app.name, w, 0).await {
                r.errors.push(format!("stop {} on {node}: {e}", w.name));
                r.stop_errors.insert(w.name.clone(), e);
                break;
            }
            r.stop_errors.remove(&w.name);
            r.retiring.remove(0);
            self.checkpoint(raw, db, r).await?;
        }
        Ok(())
    }

    async fn reconcile_workloads(
        &self,
        raw: &mut Option<String>,
        db: &mut Store,
        r: &mut Record,
        only: Option<&BTreeSet<String>>,
    ) -> Result<Option<String>, String> {
        let app = r.app.clone();
        let rolling = only.is_none() && (r.pending_update || !r.replacements.is_empty());
        for w in app.ordered()? {
            if only.is_some_and(|scope| !scope.contains(&w.name)) || !r.active(&w.name) {
                continue;
            }
            if let Some(dep) = w.depends_on.iter().find(|d| {
                r.replacements.contains_key(*d)
                    || (!r.addresses.contains_key(*d) && !r.completed.contains(*d))
            }) {
                r.errors.push(format!("{} waiting for {dep}", w.name));
                if rolling {
                    break;
                }
                r.addresses.remove(&w.name);
                continue;
            }
            if let Some(source) = r.replacements.remove(&w.name) {
                // Commit withdrawal and stop intent together. The old routes
                // of later siblings stay published while this one is starting.
                r.addresses.remove(&w.name);
                r.retries.remove(&w.name);
                r.not_ready.remove(&w.name);
                r.retiring.push(source);
                self.checkpoint(raw, db, r).await?;
                self.stop_retiring(raw, db, r).await?;
                if !r.retiring.is_empty() {
                    break;
                }
            }
            match self.observe(raw, db, r, w).await? {
                Progress::Ready => {}
                Progress::Failed
                    if rolling
                        && r.pending_update
                        && w.auto_rollback
                        && r.history
                            .last()
                            .is_some_and(|(_, prior)| !prior.workloads.contains(w)) =>
                {
                    return Ok(Some(w.name.clone()));
                }
                Progress::Waiting | Progress::Failed if rolling => break,
                _ => {}
            }
        }
        Ok(None)
    }

    async fn checkpoint(
        &self,
        raw: &mut Option<String>,
        db: &mut Store,
        r: &Record,
    ) -> Result<(), String> {
        db.insert(r.app.name.clone(), r.clone());
        self.save(raw, db).await
    }
    // A long health check or a slow image pull can outlive a leadership term.
    // Recheck our view before issuing the next external mutation.
    async fn confirm(&self, expected: &Option<String>) -> Result<(), String> {
        if self.0.kv.get(KEY).await?.as_ref() != expected.as_ref() {
            return Err("stale service plan, reconciliation will retry".into());
        }
        Ok(())
    }
}
