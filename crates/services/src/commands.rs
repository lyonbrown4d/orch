//! Prepare and commit application revisions before invoking the reconciler.
use crate::{App, Engine, View};
use std::collections::BTreeSet;

impl Engine {
    pub async fn apply(&self, mut app: App) -> Result<View, String> {
        crate::volume::normalize(&mut app)?;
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
        let selected = if action == "failover" {
            let failed: BTreeSet<_> = app
                .workloads
                .iter()
                .filter(|w| record.failed(&w.name))
                .map(|w| w.name.clone())
                .collect();
            if failed.is_empty() {
                return Err("no failed workloads to fail over".into());
            }
            Some(failed)
        } else {
            None
        };
        let nodes = if matches!(action, "stop" | "delete") {
            record.nodes.clone()
        } else {
            self.place_many(&db, &app, action, target, selected.as_ref())
                .await?
        };
        if nodes == record.nodes
            && record.state() == "running"
            && matches!(action, "start" | "migrate" | "rebalance")
        {
            return Ok(record.view());
        }
        record.transition(app, nodes, action)?;
        if let Some(selected) = &selected {
            for workload in selected {
                db.note(&record, action, Some(workload));
            }
        } else {
            record.errors.clear();
            db.note(&record, action, None);
        }
        db.insert(name.to_string(), record);
        self.save(&mut raw, &db).await?;
        if let Some(selected) = &selected {
            return self.drive_selected(name, &mut raw, &mut db, selected).await;
        }
        self.drive(name, &mut raw, &mut db).await
    }
}
