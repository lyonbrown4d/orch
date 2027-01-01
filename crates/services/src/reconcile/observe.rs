//! Observe one instance, independently of the rollout and dependency policy.
use crate::{Engine, Record, Store, Workload, state::now_ms};

pub(super) enum Progress {
    Ready,
    Waiting,
    Failed,
}

impl Engine {
    /// A stalled rollout must not leave obsolete backends indefinitely cached.
    /// Observe old sources without starting, restarting or charging the target.
    pub(super) async fn refresh_sources(
        &self,
        raw: &Option<String>,
        r: &mut Record,
    ) -> Result<(), String> {
        for (node, old) in r.replacements.values() {
            self.confirm(raw).await?;
            let report = self.dispatch(node, "probe", &r.app.name, old, 0).await;
            match report {
                Ok(info)
                    if !info.completed && info.unhealthy.is_none() && info.not_ready.is_none() =>
                {
                    r.not_ready.remove(&old.name);
                    r.addresses.insert(old.name.clone(), info.address);
                }
                _ => {
                    r.addresses.remove(&old.name);
                    r.not_ready.insert(old.name.clone());
                }
            }
        }
        Ok(())
    }

    pub(super) async fn observe(
        &self,
        raw: &mut Option<String>,
        db: &mut Store,
        r: &mut Record,
        w: &Workload,
    ) -> Result<Progress, String> {
        let node = &r.nodes[&w.name];
        let was_healthy = r.addresses.remove(&w.name).is_some();
        let mut retry = r.retries.get(&w.name).cloned().unwrap_or_default();
        let mut op = if was_healthy || retry.pending || r.not_ready.remove(&w.name) {
            "probe"
        } else {
            "ensure"
        };
        if op == "ensure" && w.effective_restart() != "always" {
            // A crash between launching a job and recording its outcome must
            // force inspection first. This is not evidence of a failed job.
            r.not_ready.insert(w.name.clone());
            self.checkpoint(raw, db, r).await?;
        }
        self.confirm(raw).await?;
        let mut outcome = self.dispatch(node, op, &r.app.name, w, 0).await;
        // Probe first, even at the limit, so a returning healthy worker can
        // rejoin routes without burning a restart attempt.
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
                return Ok(Progress::Failed);
            }
            if w.max_restarts > 0 && retry.count >= w.max_restarts {
                r.errors
                    .push(format!("{} reached restart limit: {reason}", w.name));
                return Ok(Progress::Failed);
            }
            if now_ms() < retry.next_ms {
                r.errors
                    .push(format!("{} waiting for restart delay: {reason}", w.name));
                return Ok(Progress::Failed);
            }
            db.note(r, "restarting", Some(&w.name));
            retry.count = retry.count.saturating_add(1);
            retry.next_ms = now_ms().saturating_add(w.restart_delay_secs * 1000);
            r.retries.insert(w.name.clone(), retry.clone());
            self.checkpoint(raw, db, r).await?;
            self.confirm(raw).await?;
            op = "recover";
            outcome = self.dispatch(node, op, &r.app.name, w, 0).await;
        }
        r.not_ready.remove(&w.name);
        match outcome.and_then(|mut response| match response.unhealthy.take() {
            Some(reason) => Err(reason),
            None => Ok(response),
        }) {
            Ok(result) => {
                if let Some(s) = r.retries.get_mut(&w.name) {
                    s.pending = false;
                }
                if let Some(reason) = result.not_ready {
                    r.not_ready.insert(w.name.clone());
                    r.errors
                        .push(format!("{} not ready on {node}: {reason}", w.name));
                    return Ok(Progress::Waiting);
                }
                if result.completed {
                    r.completed.insert(w.name.clone());
                    db.note(r, "completed", Some(&w.name));
                } else {
                    if !was_healthy || retry.pending {
                        db.note(r, "running", Some(&w.name));
                    }
                    r.addresses.insert(w.name.clone(), result.address);
                }
                Ok(Progress::Ready)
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
                Ok(Progress::Failed)
            }
        }
    }
}
