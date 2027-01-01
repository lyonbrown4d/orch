//! Reconcile committed service plans, including cleanup and automatic rollback.
use crate::{Engine, KEY, Record, Store, View, state::now_ms};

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
        let view = self.drive_once(name, raw, db, None).await?;
        let Some(r) = db.get(name) else {
            return Ok(view);
        };
        if !r.pending_update
            || !r.retiring.is_empty()
            || r.errors.is_empty()
            || !r
                .app
                .workloads
                .iter()
                .any(|w| w.auto_rollback && r.active(&w.name) && !r.addresses.contains_key(&w.name))
        {
            return Ok(view);
        }
        let mut r = r.clone();
        let prior = r.history.last().ok_or("no rollback revision")?.1.clone();
        let nodes = self.place(db, &prior, "rollback", None).await?;
        for w in r.app.ordered()?.into_iter().rev() {
            if !prior
                .workloads
                .iter()
                .any(|prev| prev.name == w.name && prev.spec == w.spec)
                || nodes.get(&w.name) != r.nodes.get(&w.name)
            {
                r.retiring.push((r.nodes[&w.name].clone(), w.clone()));
            }
        }
        if r.history.len() >= 10 {
            r.history.remove(0);
        }
        r.retain_assignments(&prior, &nodes, true);
        r.history.push((r.revision, r.app));
        r.revision += 1;
        r.app = prior;
        r.nodes = nodes;
        r.errors.clear();
        r.pending_update = false;
        db.note(&r, "auto_rollback", None);
        db.insert(name.into(), r);
        self.save(raw, db).await?;
        let restored = self.drive_once(name, raw, db, None).await?;
        if restored.state == "running" {
            return Err(format!(
                "rollout failed, rolled back to revision {}: {}",
                restored.revision,
                view.errors.join(", ")
            ));
        }
        Ok(restored)
    }
    pub(super) async fn drive_once(
        &self,
        name: &str,
        raw: &mut Option<String>,
        db: &mut Store,
        only: Option<&str>,
    ) -> Result<View, String> {
        let mut r = db[name].clone();
        if let Some(selected) = only {
            r.errors
                .retain(|error| error.split_whitespace().next() != Some(selected));
        } else {
            r.errors.clear();
        }
        for (node, w) in std::mem::take(&mut r.detached) {
            if only.is_some_and(|selected| selected != w.name) {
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
        // Record stop completion before attempting replacements. After a crash
        // a pending stop is safe to retry, never against the new generation.
        while let Some((node, w)) = r.retiring.first() {
            self.confirm(raw).await?;
            if let Err(e) = self.dispatch(node, "stop", name, w, 0).await {
                r.errors.push(format!("stop {} on {node}: {e}", w.name));
                break;
            }
            r.retiring.remove(0);
            db.insert(name.into(), r.clone());
            self.save(raw, db).await?;
        }
        if r.deleting && r.retiring.is_empty() && r.detached.is_empty() {
            db.note(&r, "deleted", None);
            db.remove(name);
            self.save(raw, db).await?;
            return Ok(View {
                state: "deleted".into(),
                ..r.view()
            });
        }
        if r.enabled && r.retiring.is_empty() {
            self.reconcile_workloads(name, raw, db, &mut r, only)
                .await?;
            if r.errors.is_empty() {
                r.pending_update = false;
            }
        }
        let view = r.view();
        db.insert(name.into(), r);
        self.save(raw, db).await?;
        Ok(view)
    }

    async fn reconcile_workloads(
        &self,
        name: &str,
        raw: &mut Option<String>,
        db: &mut Store,
        r: &mut Record,
        only: Option<&str>,
    ) -> Result<(), String> {
        for w in r.app.ordered()? {
            if only.is_some_and(|selected| selected != w.name) || !r.active(&w.name) {
                continue;
            }
            let was_healthy = r.addresses.remove(&w.name).is_some();
            if let Some(dep) = w
                .depends_on
                .iter()
                .find(|d| !r.addresses.contains_key(*d) && !r.completed.contains(*d))
            {
                r.errors.push(format!("{} waiting for {dep}", w.name));
                continue;
            }
            let node = &r.nodes[&w.name];
            let mut retry = r.retries.get(&w.name).cloned().unwrap_or_default();
            let mut op = if was_healthy || retry.pending {
                "probe"
            } else {
                "ensure"
            };
            if op == "ensure" && w.effective_restart() != "always" {
                // Persist the launch attempt before executing a one-shot
                // job. Recovery must inspect its exit status first.
                r.retries.entry(w.name.clone()).or_default().pending = true;
                db.insert(name.into(), r.clone());
                self.save(raw, db).await?;
            }
            self.confirm(raw).await?;
            let mut outcome = self.dispatch(node, op, name, w, 0).await;
            // A missing worker is not evidence of a dead process. Probe
            // first, even at the limit, so a returning healthy worker
            // rejoins routes without burning a restart attempt.
            if op == "probe"
                && let Ok(probe) = &outcome
                && let Some(reason) = &probe.unhealthy
            {
                if !retry.pending {
                    db.note(r, "failed", Some(&w.name));
                    retry.pending = true;
                    retry.next_ms = now_ms().saturating_add(w.restart_delay_secs * 1000);
                    r.retries.insert(w.name.clone(), retry.clone());
                }
                if w.effective_restart() == "never" {
                    r.errors
                        .push(format!("{} restart disabled: {reason}", w.name));
                    continue;
                }
                if w.max_restarts > 0 && retry.count >= w.max_restarts {
                    r.errors
                        .push(format!("{} reached restart limit: {reason}", w.name));
                    continue;
                }
                if now_ms() < retry.next_ms {
                    r.errors
                        .push(format!("{} waiting for restart delay: {reason}", w.name));
                    continue;
                }
                db.note(r, "restarting", Some(&w.name));
                retry.count = retry.count.saturating_add(1);
                retry.next_ms = now_ms().saturating_add(w.restart_delay_secs * 1000);
                r.retries.insert(w.name.clone(), retry.clone());
                db.insert(name.into(), r.clone());
                self.save(raw, db).await?;
                self.confirm(raw).await?;
                op = "recover";
                outcome = self.dispatch(node, op, name, w, 0).await;
            }
            match outcome.and_then(|mut response| match response.unhealthy.take() {
                Some(reason) => Err(reason),
                None => Ok(response),
            }) {
                Ok(result) if result.completed => {
                    r.completed.insert(w.name.clone());
                    r.retries.entry(w.name.clone()).or_default().pending = false;
                    db.note(r, "completed", Some(&w.name));
                }
                Ok(result) => {
                    if !was_healthy || retry.pending {
                        db.note(r, "running", Some(&w.name));
                    }
                    if let Some(s) = r.retries.get_mut(&w.name) {
                        s.pending = false;
                    }
                    r.addresses.insert(w.name.clone(), result.address);
                }
                Err(e) => {
                    if !retry.pending || op != "probe" {
                        db.note(r, "failed", Some(&w.name));
                    }
                    let s = r.retries.entry(w.name.clone()).or_default();
                    if !s.pending || op != "probe" {
                        s.next_ms = now_ms().saturating_add(w.restart_delay_secs * 1000);
                    }
                    s.pending = true;
                    r.errors.push(format!("{} on {node}: {e}", w.name));
                }
            }
        }
        Ok(())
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
