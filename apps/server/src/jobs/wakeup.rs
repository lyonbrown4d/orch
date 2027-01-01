//! Local notifications are hints. Only a committed claim grants a lease.
use super::nodes;
use crate::api::{Error, Result};
use orch_consensus::Kv;
use orch_model::Poll;
use serde::Deserialize;
use std::time::Duration;
use tokio::{
    sync::watch,
    time::{Instant, timeout_at},
};

const MAX_WAIT_MS: u64 = 10_000;
// A leader change, an expired reservation or an interrupted submit response
// can leave new work in Raft without a signal on this controller.
const RECHECK: Duration = Duration::from_secs(1);

#[derive(Deserialize, Default)]
pub(super) struct Wait {
    #[serde(default)]
    wait_ms: u64,
}

impl Wait {
    fn duration(&self) -> Result<Duration> {
        if self.wait_ms > MAX_WAIT_MS {
            return Err(Error::bad("wait_ms must be between 0 and 10000"));
        }
        Ok(Duration::from_millis(self.wait_ms))
    }
}

#[derive(Clone)]
pub(super) struct Wakeup(watch::Sender<()>);

impl Default for Wakeup {
    fn default() -> Self {
        Self(watch::channel(()).0)
    }
}

impl Wakeup {
    pub(super) fn notify(&self) {
        // Workers have different capabilities. A single arbitrary waiter may
        // be unable to run the newly submitted command.
        self.0.send_replace(());
    }

    pub(super) async fn claim(
        &self,
        kv: &Kv,
        request: &Poll,
        wait: Wait,
    ) -> Result<Option<(String, String, String)>> {
        let deadline = Instant::now() + wait.duration()?;
        let mut events = self.0.subscribe();
        loop {
            // Observe the version *before* looking for work. A notification
            // racing the scan remains visible even if we have yet to await it.
            events.mark_unchanged();
            let choice = nodes::claim(kv, request).await?;
            if choice.is_some() || Instant::now() >= deadline {
                return Ok(choice);
            }
            // Never interrupt a CAS to enforce the wait budget. Only the
            // idle part can time out. Dropping the request drops its receiver.
            let next = deadline.min(Instant::now() + RECHECK);
            let _ = timeout_at(next, events.changed()).await;
        }
    }
}

#[cfg(test)]
mod tests;
