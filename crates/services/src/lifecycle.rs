use crate::{Engine, View};

impl Engine {
    /// Change one assignment while preserving the intent, restart budgets
    /// and running processes of all other workloads in the app.
    pub async fn workload_action(
        &self,
        name: &str,
        workload: &str,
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
        if r.deleting || !r.retiring.is_empty() {
            return Err("app shutdown still pending".into());
        }
        let w = r
            .app
            .workloads
            .iter()
            .find(|w| w.name == workload)
            .ok_or("unknown workload")?
            .clone();
        let stopped = !r.enabled || r.suspended.contains(workload);
        let moving = matches!(action, "migrate" | "failover" | "rebalance");
        if moving && !r.active(workload) {
            return Err("cannot move a stopped or completed workload".into());
        }
        if (action == "stop" && stopped)
            || (action == "start" && r.addresses.contains_key(workload))
        {
            return Ok(r.view());
        }
        let current = r.nodes[workload].clone();
        let next = if action == "stop" {
            current.clone()
        } else {
            self.place_selected(&db, &r.app, action, target, Some(workload))
                .await?[workload]
                .clone()
        };
        if moving && current == next {
            return Ok(r.view());
        }
        if !stopped
            && (matches!(action, "stop" | "restart") || moving || r.completed.contains(workload))
        {
            if action == "failover"
                && w.kind != "stateful"
                && w.spec.volumes.is_empty()
                && !r.addresses.contains_key(workload)
            {
                r.detached.push((current, w));
            } else {
                r.retiring.push((current, w));
            }
        }
        if !r.enabled {
            r.suspended = r.app.workloads.iter().map(|w| w.name.clone()).collect();
            r.enabled = true;
        }
        if action == "stop" {
            r.suspended.insert(workload.to_string());
        } else {
            r.suspended.remove(workload);
        }
        r.nodes.insert(workload.into(), next);
        r.completed.remove(workload);
        r.addresses.remove(workload);
        r.retries.remove(workload);
        r.pending_update = false;
        db.note(&r, action, Some(workload));
        db.insert(name.to_string(), r);
        self.save(&mut raw, &db).await?;
        self.drive_once(name, &mut raw, &mut db, Some(workload))
            .await
    }
}
