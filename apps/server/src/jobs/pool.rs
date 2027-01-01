//! Read the admission ledgers and pending index only. No job payloads,
//! snapshots, logs, or historical records are needed for a pool report.
mod telemetry;
#[cfg(test)]
mod tests;

pub(super) use telemetry::{Sample, observe};

use super::{
    nodes::{Ledger, NODES},
    queue::{LEASE_MS, QUEUED, now},
};
use crate::api::Result;
use crate::compute::Kv;
use axum::{Json, extract::State};
use orch_model::{HostLoad, Node};
use serde::Serialize;

#[derive(Default, Serialize)]
pub(super) struct Pool {
    time_ms: u64,
    workers: Vec<Worker>,
    totals: Totals,
    queue: Queue,
}

#[derive(Default, Serialize)]
struct Queue {
    pending: u64,
    reserved: u64,
    running: u64,
    unknown: u64,
    oldest_wait_ms: Option<u64>,
}

#[derive(Default, Serialize)]
struct Totals {
    ready: u64,
    unavailable: u64,
    offline: u64,
    total: Capacity,
    reserved: Capacity,
    free: Capacity,
}

#[derive(Serialize)]
struct Worker {
    node: Node,
    state: &'static str,
    age_ms: u64,
    load: Option<HostLoad>,
    load_age_ms: Option<u64>,
    total: Capacity,
    reserved: Capacity,
    free: Capacity,
}

#[derive(Default, Serialize)]
struct Capacity {
    cpu: u64,
    memory_mb: u64,
    slots: u64,
}

impl Capacity {
    fn add(&mut self, other: &Self) {
        self.cpu = self.cpu.saturating_add(other.cpu);
        self.memory_mb = self.memory_mb.saturating_add(other.memory_mb);
        self.slots = self.slots.saturating_add(other.slots);
    }

    fn remaining(&self, held: &Self) -> Self {
        Self {
            cpu: self.cpu.saturating_sub(held.cpu),
            memory_mb: self.memory_mb.saturating_sub(held.memory_mb),
            slots: self.slots.saturating_sub(held.slots),
        }
    }
}

impl Pool {
    fn include(&mut self, ledger: Ledger) {
        let age_ms = self.time_ms.saturating_sub(ledger.last);
        let total = Capacity {
            cpu: ledger.node.cpu.into(),
            memory_mb: ledger.node.memory_mb,
            slots: ledger.concurrency as u64,
        };
        let reserved = Capacity {
            cpu: ledger.cpu.into(),
            memory_mb: ledger.memory_mb,
            slots: ledger.slots as u64,
        };
        let t = &mut self.totals;
        let (state, free) = if age_ms >= LEASE_MS {
            t.offline += 1;
            ("offline", Capacity::default())
        } else if !ledger.node.sandbox {
            t.unavailable += 1;
            ("unavailable", Capacity::default())
        } else {
            t.ready += 1;
            ("ready", total.remaining(&reserved))
        };
        t.total.add(&total);
        t.reserved.add(&reserved);
        t.free.add(&free);
        let counts = ledger.counts.unwrap_or_default();
        self.queue.reserved += counts.reserved;
        self.queue.running += counts.running;
        self.queue.unknown += reserved
            .slots
            .saturating_sub(counts.reserved + counts.running);
        self.workers.push(Worker {
            node: ledger.node,
            state,
            age_ms,
            load: ledger.sample.map(|s| s.load),
            load_age_ms: ledger
                .sample
                .map(|s| self.time_ms.saturating_sub(s.received_ms)),
            total,
            reserved,
            free,
        });
    }
}

const PAGE: usize = 128;

async fn scan(
    kv: &Kv,
    prefix: &str,
    mut visit: impl FnMut(&str, &str) -> Result<()>,
) -> Result<()> {
    let mut after = None;
    loop {
        let page = kv.scan_prefix(prefix, after.as_deref(), PAGE).await?;
        let done = page.len() < PAGE;
        for (key, value) in page {
            visit(&key, &value)?;
            after = Some(key);
        }
        if done {
            return Ok(());
        }
    }
}

pub(super) async fn get(State(kv): State<Kv>) -> Result<Json<Pool>> {
    let mut report = Pool {
        time_ms: now(),
        ..Pool::default()
    };
    scan(&kv, NODES, |_, raw| {
        report.include(serde_json::from_str(raw)?);
        Ok(())
    })
    .await?;
    report.workers.sort_by(|a, b| a.node.id.cmp(&b.node.id));
    scan(&kv, QUEUED, |key, _| {
        // Queue keys sort by original enqueue timestamp, including retries.
        if report.queue.pending == 0 {
            let timestamp = key
                .strip_prefix(QUEUED)
                .and_then(|suffix| suffix.split_once('/'))
                .and_then(|(time, _)| u64::from_str_radix(time, 16).ok())
                .ok_or_else(|| "invalid pending queue key".to_owned())?;
            report.queue.oldest_wait_ms = Some(report.time_ms.saturating_sub(timestamp));
        }
        report.queue.pending += 1;
        Ok(())
    })
    .await?;
    Ok(Json(report))
}
