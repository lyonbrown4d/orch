use super::{Record, Workload};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    ops::{Deref, DerefMut},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Retry {
    pub count: u32,
    pub pending: bool,
    pub next_ms: u64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Store {
    pub apps: BTreeMap<String, Record>,
    pub events: VecDeque<Value>,
    last_id: u64,
}

impl Deref for Store {
    type Target = BTreeMap<String, Record>;
    fn deref(&self) -> &Self::Target {
        &self.apps
    }
}
impl DerefMut for Store {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.apps
    }
}
impl Store {
    pub(super) fn note(&mut self, record: &Record, state: &str, only: Option<&str>) {
        for w in &record.app.workloads {
            if only.is_some_and(|n| n != w.name) {
                continue;
            }
            self.note_source(
                record,
                state,
                record.nodes.get(&w.name).map_or("", String::as_str),
                w,
            );
        }
    }
    pub(super) fn note_source(&mut self, record: &Record, state: &str, node: &str, w: &Workload) {
        self.last_id = self.last_id.saturating_add(1);
        if self.events.len() >= 512 {
            self.events.pop_front();
        }
        self.events.push_back(json!({
            "id": self.last_id,
            "timestamp_ms":now_ms(),
            "app":record.app.name,
            "workload":w.name,
            "runtime":w.spec.runtime,
            "revision":record.revision,
            "state":state,
            "node":node,
        }));
    }
}
