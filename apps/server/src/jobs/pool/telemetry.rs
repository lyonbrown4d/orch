//! Scope the measurement to one incoming poll. Long-poll retries run in
//! this same future and must never advance a measurement's timestamp.
use orch_model::HostLoad;
use serde::{Deserialize, Serialize};
use std::future::Future;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(in crate::jobs) struct Sample {
    pub(super) load: HostLoad,
    pub(super) received_ms: u64,
}

tokio::task_local! {
    static SAMPLE: Option<Sample>;
}

impl Sample {
    pub(in crate::jobs) fn latest(previous: Option<Self>) -> Option<Self> {
        // A second poll may have committed while this long poll waited.
        let incoming = SAMPLE.try_with(|value| *value).ok().flatten();
        match (incoming, previous) {
            (Some(next), Some(old)) if next.received_ms < old.received_ms => Some(old),
            _ => incoming.or(previous),
        }
    }
}

pub(in crate::jobs) async fn observe<F: Future>(load: Option<HostLoad>, acquire: F) -> F::Output {
    let sample = load
        .filter(|load| {
            (0.0..=100.0).contains(&load.cpu_percent)
                && load.memory_total_mb > 0
                && load.memory_used_mb <= load.memory_total_mb
        })
        .map(|load| Sample {
            load,
            received_ms: super::now(),
        });
    SAMPLE.scope(sample, acquire).await
}
