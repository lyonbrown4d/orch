//! Worker leases and replay-safe logs. The first successful renewal is the
//! execution barrier. Late reports may finish an Unknown task, never restart it.
use super::{
    inputs,
    queue::now,
    store::{Transaction, update},
    wakeup::{Wait, Wakeup},
};
use crate::api::{Error, Result};
use axum::{
    Extension, Json,
    extract::{Query, State},
};
use orch_consensus::Kv;
use orch_model::{Ack, Finish, Heartbeat, Lease, Poll, Status};
use serde::{Deserialize, Serialize};

const MAX_LOG: usize = 2 * 1024 * 1024;

#[cfg(test)]
pub(super) async fn poll(state: State<Kv>, request: Json<Poll>) -> Result<Json<Option<Lease>>> {
    poll_http(
        state,
        Extension(Wakeup::default()),
        Query(Wait::default()),
        request,
    )
    .await
}

pub(super) async fn poll_http(
    State(kv): State<Kv>,
    Extension(wake): Extension<Wakeup>,
    Query(wait): Query<Wait>,
    Json(request): Json<Poll>,
) -> Result<Json<Option<Lease>>> {
    acquire(kv, wake, wait, request).await.map(Json)
}

pub(super) async fn acquire(
    kv: Kv,
    wake: Wakeup,
    wait: Wait,
    request: Poll,
) -> Result<Option<Lease>> {
    let node = &request.node;
    if node.id.trim().is_empty()
        || node.id.len() > 128
        || uuid::Uuid::parse_str(&request.session).is_err()
        || request.concurrency == Some(0)
        || node.cpu == 0
        || node.memory_mb == 0
        || serde_json::to_vec(node)?.len() > 16384
    {
        return Err(Error::bad("invalid worker session or capacity"));
    }
    let Some((id, attempt, digest)) = wake.claim(&kv, &request, wait).await? else {
        return Ok(None);
    };
    let submit = inputs::load(&kv, &digest).await?;
    Ok(Some(Lease {
        id,
        attempt,
        submit,
    }))
}

#[derive(Default, Serialize, Deserialize)]
struct Output {
    lines: Vec<String>,
    bytes: usize,
}

async fn output(kv: &Kv, id: &str) -> Result<Output> {
    Ok(kv
        .get(&format!("compute/log/{id}"))
        .await?
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default())
}

pub(super) async fn log_lines(kv: &Kv, id: &str) -> Result<Vec<String>> {
    Ok(output(kv, id).await?.lines)
}

pub(super) async fn append_logs(kv: &Kv, id: &str, tx: &mut Transaction) -> Result<()> {
    let key = format!("compute/log/{id}");
    let mut out: Output = tx.get(kv, key.clone()).await?.unwrap_or_default();
    for line in tx.logs.drain(..) {
        if out.bytes < MAX_LOG {
            out.bytes += line.len() + 1;
            if out.bytes >= MAX_LOG {
                out.lines.push("[output truncated]".into())
            } else {
                out.lines.push(line)
            }
        }
    }
    tx.put(key, &out)
}

pub(super) async fn heartbeat(State(kv): State<Kv>, Json(h): Json<Heartbeat>) -> Result<Json<Ack>> {
    if h.logs.len() > 65536 || h.logs.iter().map(String::len).sum::<usize>() > 256 * 1024 {
        return Err(Error::bad("log batch too large"));
    }
    update(&kv, &h.id, |e, tx| {
        e.verify(&h.attempt)?;
        if e.job.status == Status::Reserved {
            e.job.started_ms = Some(now());
            e.job.status = Status::Running;
        }
        let running = e.job.status == Status::Running;
        if running {
            e.last = now();
        }
        // Keep the accepted offset with the job so an idle heartbeat or
        // retransmission never needs to read the whole retained log.
        if e.job.finished_ms.is_none()
            && h.offset <= e.log_offset
            && h.offset.saturating_add(h.logs.len()) > e.log_offset
        {
            tx.logs
                .extend_from_slice(&h.logs[e.log_offset - h.offset..]);
            e.log_offset += tx.logs.len();
        }
        Ok(Json(Ack {
            offset: e.log_offset,
            cancel: !running || e.job.cancel_requested,
        }))
    })
    .await
}

pub(super) async fn finish_http(
    state: State<Kv>,
    Extension(wake): Extension<Wakeup>,
    request: Json<Finish>,
) -> Result<Json<Ack>> {
    let ack = finish(state, request).await?;
    wake.notify();
    Ok(ack)
}

pub(super) async fn finish(State(kv): State<Kv>, Json(f): Json<Finish>) -> Result<Json<Ack>> {
    if f.error.as_ref().is_some_and(|s| s.len() > 65536) {
        return Err(Error::bad("error message too long"));
    }
    if let Some(s) = &f.artifacts {
        orch_workspace::validate(s).map_err(Error::bad)?;
    }
    let offset = update(&kv, &f.id, |e, tx| {
        e.verify(&f.attempt)?;
        if e.job.finished_ms.is_some() {
            return Ok(e.log_offset);
        }
        if e.job.status == Status::Reserved && (f.exit_code.is_some() || f.error.is_none()) {
            return Err(Error::conflict("attempt was never authorized to execute"));
        }
        if let Some(s) = &f.artifacts {
            tx.put(format!("compute/artifacts/{}", f.id), s)?;
            e.artifact = true;
        }
        e.job.exit_code = f.exit_code;
        let status = if e.job.cancel_requested {
            Status::Cancelled
        } else if f.timed_out {
            Status::TimedOut
        } else if f.exit_code == Some(0) && f.error.is_none() {
            Status::Succeeded
        } else {
            Status::Failed
        };
        e.end(status, f.error.clone());
        Ok(e.log_offset)
    })
    .await?;
    Ok(Json(Ack {
        offset,
        cancel: false,
    }))
}
