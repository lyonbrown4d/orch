//! Durable queue access. A concurrent writer can force the change closure to run again.
use super::queue::Queue;
use crate::api::{Error, Result};
use orch_consensus::Kv;

const INDEX: &str = "compute/jobs/v1";

pub(super) async fn read(kv: &Kv) -> Result<(Option<String>, Queue)> {
    let prev = kv.get(INDEX).await?;
    let q = prev
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    Ok((prev, q))
}

pub(super) async fn update<T>(kv: &Kv, change: impl Fn(&mut Queue) -> Result<T>) -> Result<T> {
    for _ in 0..32 {
        let (prev, mut q) = read(kv).await?;
        q.expire();
        let result = change(&mut q)?;
        let next = serde_json::to_string(&q)?;
        if prev.as_ref() == Some(&next) || kv.replace(INDEX, prev, next).await? {
            return Ok(result);
        }
    }
    Err(Error::conflict("concurrent updates; retry"))
}

pub async fn reap(kv: Kv) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    loop {
        tick.tick().await;
        if kv.leader() == Some(kv.id())
            && let Err(e) = update(&kv, |_| Ok(())).await
        {
            tracing::warn!(?e, "job lease sweep");
        }
    }
}
