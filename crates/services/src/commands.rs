//! Prepare and commit application revisions before invoking the reconciler.
use crate::{App, Engine, View};

impl Engine {
    pub async fn apply(&self, app: App) -> Result<View, String> {
        let name = app.name.clone();
        self.change(&name, "apply", Some(app), None).await
    }
    pub async fn action(
        &self,
        name: &str,
        action: &str,
        target: Option<&str>,
    ) -> Result<View, String> {
        if !matches!(
            action,
            "start"
                | "stop"
                | "restart"
                | "delete"
                | "migrate"
                | "failover"
                | "rebalance"
                | "rollback"
        ) {
            return Err("unknown service operation".into());
        }
        if action == "migrate" && target.is_none() {
            return Err("migration needs a destination node".into());
        }
        self.change(name, action, None, target).await
    }
    async fn change(
        &self,
        name: &str,
        action: &str,
        app: Option<App>,
        target: Option<&str>,
    ) -> Result<View, String> {
        let _guard = self.0.changes.lock().await;
        let (mut raw, mut db) = self.read().await?;
        let mut record = db.get(name).cloned().unwrap_or_default();
        if record.revision == 0 && app.is_none() {
            return Err("unknown app".into());
        }
        if db.keys().any(|k| k != name && k.eq_ignore_ascii_case(name)) {
            return Err("app name collision".into());
        }
        if record.deleting && action != "delete" {
            return Err("app deletion still pending".into());
        }
        if !record.retiring.is_empty() && !matches!(action, "delete" | "stop") {
            return Err("workloads still pending shutdown; retry after reconciliation".into());
        }
        let app = match action {
            "rollback" => record.history.last().ok_or("no prior revision")?.1.clone(),
            _ => app.unwrap_or_else(|| record.app.clone()),
        };
        app.validate()?;
        if action == "apply" && record.enabled && record.app == app {
            // Replayed requests must neither reschedule healthy instances nor
            // reset the backoff or restart budget of a failed generation.
            if record.state() == "running" {
                return Ok(record.view());
            }
            return self.drive(name, &mut raw, &mut db).await;
        }
        if action == "stop" && record.state() == "stopped" && record.detached.is_empty() {
            return Ok(record.view());
        }
        let enabled = !matches!(action, "stop" | "delete");
        let nodes = if enabled {
            self.place(&db, &app, action, target).await?
        } else {
            record.nodes.clone()
        };
        let updating = action == "apply" && record.state() == "running";
        if enabled
            && nodes == record.nodes
            && record.state() == "running"
            && matches!(action, "start" | "migrate" | "rebalance" | "failover")
        {
            return Ok(record.view());
        }
        if record.enabled {
            for w in record.app.ordered()?.into_iter().rev() {
                if !enabled
                    || action == "restart"
                    || nodes.get(&w.name) != record.nodes.get(&w.name)
                    || !app
                        .workloads
                        .iter()
                        .any(|next| next.name == w.name && next.spec == w.spec)
                {
                    let old = (record.nodes[&w.name].clone(), w.clone());
                    if action == "failover"
                        && w.spec.volumes.is_empty()
                        && w.kind != "stateful"
                        && !record.addresses.contains_key(&w.name)
                    {
                        record.detached.push(old);
                    } else if !record.retiring.contains(&old) {
                        record.retiring.push(old);
                    }
                }
            }
        }
        record.retain_assignments(&app, &nodes, enabled && action != "restart");
        if record.app != app {
            record.pending_update = updating;
            if record.revision > 0 {
                if record.history.len() >= 10 {
                    record.history.remove(0);
                }
                record.history.push((record.revision, record.app));
            }
            record.revision += 1;
            record.app = app;
        }
        record.nodes = nodes;
        record.enabled = enabled;
        record.deleting = action == "delete";
        if !enabled || action == "restart" {
            record.pending_update = false;
        }
        if action == "start" {
            record.retries.clear();
            record.suspended.clear();
            record.completed.clear();
        }
        record.errors.clear();
        db.note(&record, action, None);
        db.insert(name.to_string(), record);
        self.save(&mut raw, &db).await?;
        self.drive(name, &mut raw, &mut db).await
    }
}
