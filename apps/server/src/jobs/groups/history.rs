//! The first tasks may finish days before the last. Process each expiry
//! marker once, retaining all group records until every member can be pruned.
use super::{Plan, group_key};
use crate::{
    api::Result,
    jobs::{
        retention::RETENTION_MS,
        store::{Transaction, record},
    },
};
use orch_consensus::Kv;
use std::collections::BTreeMap;

const HISTORY: &str = "compute/group-history/";

fn marker(group: &str, id: &str, finished: u64) -> String {
    format!("{HISTORY}{finished:016x}/{group}/{id}")
}

pub(in crate::jobs) fn archive(
    tx: &mut Transaction,
    group: &str,
    id: &str,
    finished: u64,
) -> Result<()> {
    tx.put(marker(group, id, finished), &group)
}

pub(in crate::jobs) async fn prune(kv: &Kv, time: u64) -> Result<()> {
    let deadline = time.saturating_sub(RETENTION_MS);
    let before = format!("{HISTORY}{deadline:016x}/");
    let mut due = BTreeMap::<String, Vec<(String, Option<String>)>>::new();
    for (key, raw) in kv.scan_prefix(HISTORY, None, 128).await? {
        if key >= before {
            break;
        }
        let group: String = serde_json::from_str(&raw)?;
        due.entry(group).or_default().push((key, Some(raw)));
    }
    for (group, checks) in due {
        let key = group_key(&group);
        let Some(raw) = kv.get(&key).await? else {
            continue;
        };
        let plan: Plan = serde_json::from_str(&raw)?;
        let view = plan.view(kv).await?;
        let mut tx = Transaction {
            checks,
            ..Transaction::default()
        };
        if view
            .tasks
            .iter()
            .all(|t| t.job.finished_ms.is_some_and(|ms| ms < deadline))
        {
            // All jobs are immutable. A competing sweep or reuse of the
            // idempotency key cannot satisfy the same original marker checks.
            tx.delete(key);
            tx.delete(plan.identity);
            for member in view.tasks {
                let id = &member.job.id;
                tx.delete(record(id));
                tx.delete(format!("compute/log/{id}"));
                tx.delete(format!("compute/artifacts/{id}"));
                tx.delete(marker(
                    &group,
                    id,
                    member.job.finished_ms.expect("checked terminal"),
                ));
            }
        } else {
            // A later terminal transition has, or will add, its own marker.
            for (key, _) in &tx.checks {
                tx.writes.push((key.clone(), None));
            }
        }
        tx.commit(kv).await?;
    }
    Ok(())
}
