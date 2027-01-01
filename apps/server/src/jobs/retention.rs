//! Sweep only time-ordered lease and archive indexes. Unknown attempts have
//! neither deadline: they keep their budget and input until a late completion.
use super::{
    nodes::{Ledger, NODES},
    queue::{ACTIVE, HISTORY, LEASE_MS, now},
    store::{Transaction, identity, read, record, update},
};
use crate::api::Result;
use orch_consensus::Kv;
use std::time::Duration;

pub(super) const RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const PAGE: usize = 128;

pub(super) async fn expire(kv: &Kv, time: u64) -> Result<()> {
    let before = format!("{ACTIVE}{:016x}/", time.saturating_sub(LEASE_MS));
    let mut after = None;
    loop {
        let page = kv.scan_prefix(ACTIVE, after.as_deref(), PAGE).await?;
        let done = page.len() < PAGE;
        for (key, raw) in page {
            if key >= before {
                return Ok(());
            }
            let id: String = serde_json::from_str(&raw)?;
            // The heartbeat may have advanced this deadline since the scan.
            update(kv, &id, |e, _| {
                e.expire(time);
                Ok(())
            })
            .await?;
            after = Some(key);
        }
        if done {
            return Ok(());
        }
    }
}

pub(super) async fn prune(kv: &Kv, time: u64) -> Result<()> {
    let before = format!("{HISTORY}{:016x}/", time.saturating_sub(RETENTION_MS));
    let mut tx = Transaction::default();
    for (key, raw) in kv.scan_prefix(HISTORY, None, PAGE).await? {
        if key >= before {
            break;
        }
        let id: String = serde_json::from_str(&raw)?;
        let e = read(kv, &id).await?;
        // Terminal records are immutable. Checking the archive index also
        // prevents deleting a reused idempotency key after a leader change.
        tx.checks.push((key.clone(), Some(raw)));
        tx.delete(key);
        tx.delete(identity(&e.key));
        tx.delete(record(&id));
        tx.delete(format!("compute/log/{id}"));
        tx.delete(format!("compute/artifacts/{id}"));
    }
    if !tx.writes.is_empty() {
        tx.commit(kv).await?;
    }
    Ok(())
}

async fn prune_nodes(kv: &Kv) -> Result<()> {
    let mut after = None;
    loop {
        let page = kv.scan_prefix(NODES, after.as_deref(), PAGE).await?;
        let done = page.len() < PAGE;
        for (key, raw) in page {
            let ledger: Ledger = serde_json::from_str(&raw)?;
            if ledger.idle() && now().saturating_sub(ledger.last) > RETENTION_MS {
                kv.compare_and_swap(vec![(key.clone(), Some(raw))], vec![(key.clone(), None)])
                    .await?;
            }
            after = Some(key);
        }
        if done {
            return Ok(());
        }
    }
}

pub async fn reap(kv: Kv) {
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut nodes_due = 0;
    loop {
        tick.tick().await;
        if kv.leader() != Some(kv.id()) {
            continue;
        }
        let time = now();
        if let Err(e) = expire(&kv, time).await {
            tracing::warn!(?e, "job lease sweep");
        }
        if let Err(e) = super::groups::prune(&kv, time).await {
            tracing::warn!(?e, "group history sweep");
        }
        if let Err(e) = prune(&kv, time).await {
            tracing::warn!(?e, "job history sweep");
        }
        if time > nodes_due {
            nodes_due = time + 3_600_000;
            if let Err(e) = prune_nodes(&kv).await {
                tracing::warn!(?e, "worker ledger sweep");
            }
        }
    }
}
