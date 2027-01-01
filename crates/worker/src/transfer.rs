//! Advertise the largest blobs of the last verified snapshot. Only this
//! polling loop owns the cache, so no eviction can race reconstruction.
use crate::client::Control;
use orch_model::{DeltaPoll, Lease, MAX_ADVERTISED_BLOBS, Poll};
use orch_workspace::Transfer;
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Cache {
    sampler: crate::utilization::Sampler,
    blobs: BTreeMap<String, Arc<str>>,
    expires: Option<Instant>,
}

impl Cache {
    pub async fn poll(
        &mut self,
        control: &Control,
        request: &Poll,
        wait_ms: u64,
    ) -> Result<Option<Lease>, String> {
        if self.expires.is_some_and(|time| time <= Instant::now()) {
            self.blobs.clear();
            self.expires = None;
        }
        let payload = DeltaPoll {
            poll: request.clone(),
            cached: self.blobs.keys().cloned().collect(),
            load: self.sampler.sample().await,
        };
        let route = format!("poll-delta?wait_ms={wait_ms}");
        let reply: Option<Lease<Transfer>> = control.post(&route, &payload).await?;
        reply
            .map(|lease| {
                let snapshot = self.restore(&lease.submit.snapshot)?;
                Ok(Lease {
                    id: lease.id,
                    attempt: lease.attempt,
                    submit: lease.submit.with_snapshot(snapshot),
                })
            })
            .transpose()
    }

    fn restore(&mut self, transfer: &Transfer) -> Result<orch_workspace::Snapshot, String> {
        let snapshot = transfer
            .resolve(|id| self.blobs.get(id).cloned())
            .map_err(|err| {
                self.blobs.clear();
                format!("invalid lease snapshot: {err:?}")
            })?;
        let mut next = BTreeMap::new();
        for id in transfer.references() {
            if next.contains_key(id) {
                continue;
            }
            let data = if let Some(data) = transfer.blobs.get(id) {
                Arc::<str>::from(data.as_str())
            } else {
                self.blobs
                    .get(id)
                    .cloned()
                    .ok_or("missing pinned content")?
            };
            next.insert(id.to_owned(), data);
        }
        if next.len() > MAX_ADVERTISED_BLOBS {
            let mut items: Vec<_> = next.into_iter().collect();
            items.sort_unstable_by_key(|(_, data)| std::cmp::Reverse(data.len()));
            next = items.into_iter().take(MAX_ADVERTISED_BLOBS).collect();
        }
        self.blobs = next;
        self.expires = Some(Instant::now() + Duration::from_secs(15 * 60));
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_verified_data_survives_a_poll() {
        let root = tempfile::tempdir().unwrap();
        let capture = || orch_workspace::capture(root.path()).unwrap();
        let mut cache = Cache::default();
        std::fs::write(root.path().join("shared"), "read only").unwrap();
        let full = Transfer::from(&capture());
        cache.restore(&full).unwrap();
        std::fs::write(root.path().join("change"), "new").unwrap();
        let original = capture();
        let mut delta = Transfer::select(&original, |id| !cache.blobs.contains_key(id));
        assert_eq!(delta.blobs.len(), 1);
        assert_eq!(cache.restore(&delta).unwrap().id, original.id);
        delta.id = "0".repeat(64);
        assert!(cache.restore(&delta).is_err());
        assert!(cache.blobs.is_empty());
        assert!(
            cache
                .restore(&Transfer::select(&original, |_| false))
                .is_err()
        );
    }
}
