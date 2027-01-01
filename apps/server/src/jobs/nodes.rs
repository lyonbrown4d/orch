//! One admission ledger per worker ID. The session generation fences new
//! leases; a previous generation's budget remains charged until completion.
use super::{
    pool::Sample,
    queue::{Constraints, Entry, LEASE_MS, QUEUED, now},
    store::{RETRIES, Transaction, record},
};
use crate::api::{Error, Result};
use crate::compute::Kv;
use orch_model::{Job, Node, Poll, Status};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(super) const NODES: &str = "compute/node/";
const BATCH: usize = 128;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Counts {
    pub(super) reserved: u64,
    pub(super) running: u64,
}

fn default_concurrency() -> usize {
    1
}

fn key(id: &str) -> String {
    format!("{NODES}{:x}", Sha256::digest(id.as_bytes()))
}

#[derive(Serialize, Deserialize)]
pub(super) struct Ledger {
    pub(super) node: Node,
    session: String,
    pub generation: u64,
    pub last: u64,
    pub(super) cpu: u32,
    pub(super) memory_mb: u64,
    pub(super) slots: usize,
    #[serde(default = "default_concurrency")]
    pub(super) concurrency: usize,
    #[serde(default)]
    pub(super) sample: Option<Sample>,
    #[serde(default)]
    pub(super) counts: Option<Counts>,
}

impl Ledger {
    pub async fn read(kv: &Kv, tx: &mut Transaction, name: &str) -> Result<Self> {
        tx.get(kv, key(name))
            .await?
            .ok_or_else(|| Error::conflict("missing worker ledger"))
    }

    pub fn save(&self, tx: &mut Transaction) -> Result<()> {
        tx.put(key(&self.node.id), self)
    }

    pub fn idle(&self) -> bool {
        self.cpu == 0 && self.memory_mb == 0 && self.slots == 0
    }

    pub fn release(&mut self, job: &Job) -> bool {
        if self.slots == 0 || self.cpu < job.cpu || self.memory_mb < job.memory_mb {
            return false;
        }
        self.cpu -= job.cpu;
        self.memory_mb -= job.memory_mb;
        self.slots -= 1;
        if self.idle() {
            self.counts = Some(Counts::default());
        }
        true
    }

    // Counts move in the same CAS as the job. A ledger from before counters
    // were introduced has no safe breakdown until all held slots are drained.
    pub fn transition(&mut self, from: Status, to: Status) {
        let Some(c) = self.counts.as_mut() else {
            return;
        };
        if from == to {
            return;
        }
        match from {
            Status::Reserved => c.reserved = c.reserved.saturating_sub(1),
            Status::Running => c.running = c.running.saturating_sub(1),
            _ => {}
        }
        match to {
            Status::Reserved => c.reserved += 1,
            Status::Running => c.running += 1,
            _ => {}
        }
    }

    fn register(existing: Option<Self>, poll: &Poll) -> Result<(Self, bool)> {
        let time = now();
        let mut ledger = existing.unwrap_or_else(|| Self {
            node: poll.node.clone(),
            session: poll.session.clone(),
            generation: 1,
            last: 0,
            cpu: 0,
            memory_mb: 0,
            slots: 0,
            concurrency: poll.concurrency.unwrap_or(1),
            sample: None,
            counts: Some(Counts::default()),
        });
        let replaced = ledger.session != poll.session;
        if replaced {
            if !ledger.idle() && time.saturating_sub(ledger.last) <= LEASE_MS {
                return Err(Error::conflict(
                    "previous worker session still has live reservations",
                ));
            }
            ledger.generation = ledger
                .generation
                .checked_add(1)
                .ok_or_else(|| Error::conflict("worker session generation exhausted"))?;
            ledger.session.clone_from(&poll.session);
            ledger.sample = None;
        }
        let concurrency = poll.concurrency.unwrap_or(1);
        let refresh = replaced
            || time.saturating_sub(ledger.last) > 5000
            || ledger.node != poll.node
            || ledger.concurrency != concurrency;
        ledger.concurrency = concurrency;
        if ledger.idle() && ledger.counts.is_none() {
            ledger.counts = Some(Counts::default());
        }
        ledger.sample = Sample::latest(ledger.sample);
        ledger.node.clone_from(&poll.node);
        ledger.last = time;
        Ok((ledger, refresh))
    }

    async fn candidate(&self, kv: &Kv, concurrency: usize) -> Result<Option<String>> {
        let cpu = self.node.cpu.saturating_sub(self.cpu);
        let memory = self.node.memory_mb.saturating_sub(self.memory_mb);
        if self.slots >= concurrency || cpu == 0 || memory == 0 || !self.node.sandbox {
            return Ok(None);
        }
        let mut after = None;
        loop {
            let page = kv.scan_prefix(QUEUED, after.as_deref(), BATCH).await?;
            let complete = page.len() < BATCH;
            for (key, raw) in page {
                let req: Constraints = serde_json::from_str(&raw)?;
                if req.fits(&self.node, cpu, memory) {
                    return Ok(Some(req.id));
                }
                after = Some(key);
            }
            if complete {
                return Ok(None);
            }
        }
    }
}

pub(super) async fn claim(kv: &Kv, poll: &Poll) -> Result<Option<(String, String, String)>> {
    for _ in 0..RETRIES {
        let mut tx = Transaction::default();
        let existing = tx.get(kv, key(&poll.node.id)).await?;
        let (mut ledger, refresh) = Ledger::register(existing, poll)?;
        let Some(id) = ledger.candidate(kv, poll.concurrency.unwrap_or(1)).await? else {
            if !refresh {
                return Ok(None);
            }
            ledger.save(&mut tx)?;
            if tx.commit(kv).await? {
                return Ok(None);
            }
            continue;
        };
        let Some(mut e) = tx.get::<Entry>(kv, record(&id)).await? else {
            continue;
        };
        if e.job.status != Status::Queued {
            continue;
        }
        ledger.cpu += e.job.cpu;
        ledger.memory_mb += e.job.memory_mb;
        ledger.slots += 1;
        ledger.transition(Status::Queued, Status::Reserved);
        ledger.save(&mut tx)?;
        let attempt = e.reserve(&poll.node, ledger.generation);
        tx.delete(e.pending_key());
        tx.put(e.lease_key().expect("just reserved"), &id)?;
        tx.put(record(&id), &e)?;
        if tx.commit(kv).await? {
            return Ok(Some((id, attempt, e.digest)));
        }
    }
    Err(Error::conflict("concurrent worker claims; retry"))
}

pub(super) async fn live(kv: &Kv) -> Result<Vec<Node>> {
    let mut nodes = Vec::new();
    let mut after = None;
    loop {
        let page = kv.scan_prefix(NODES, after.as_deref(), BATCH).await?;
        let complete = page.len() < BATCH;
        for (key, raw) in page {
            let ledger: Ledger = serde_json::from_str(&raw)?;
            if now().saturating_sub(ledger.last) < LEASE_MS {
                nodes.push(ledger.node);
            }
            after = Some(key);
        }
        if complete {
            nodes.sort_by(|a, b| a.id.cmp(&b.id));
            return Ok(nodes);
        }
    }
}
