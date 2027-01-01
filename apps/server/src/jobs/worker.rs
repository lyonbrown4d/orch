//! Worker lease endpoints and the bounded, replay-safe output stream.
use super::store::{read, update};
use crate::api::{Error, Result};
use axum::{Json, extract::State};
use orch_consensus::Kv;
use orch_model::{Ack, Finish, Heartbeat, Lease, Node, Status};
use serde::{Deserialize, Serialize};

const MAX_LOG: usize = 2 * 1024 * 1024;

pub(super) async fn poll(
    State(kv): State<Kv>,
    Json(node): Json<Node>,
) -> Result<Json<Option<Lease>>> {
    if node.id.trim().is_empty()
        || node.id.len() > 128
        || node.cpu == 0
        || node.memory_mb == 0
        || serde_json::to_vec(&node)?.len() > 16384
    {
        return Err(Error::bad("invalid worker capacity"));
    }
    let choice = update(&kv, |q| Ok(q.claim(&node))).await?;
    let Some((id, attempt, digest)) = choice else {
        return Ok(Json(None));
    };
    let input = kv
        .get(&format!("compute/input/{digest}"))
        .await?
        .ok_or_else(Error::missing)?;
    Ok(Json(Some(Lease {
        id,
        attempt,
        submit: serde_json::from_str(&input)?,
    })))
}

#[derive(Default, Serialize, Deserialize)]
struct Output {
    offset: usize,
    lines: Vec<String>,
    bytes: usize,
}
async fn output(kv: &Kv, id: &str) -> Result<(Option<String>, Output)> {
    let prev = kv.get(&format!("compute/log/{id}")).await?;
    let log = prev
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    Ok((prev, log))
}

pub(super) async fn log_lines(kv: &Kv, id: &str) -> Result<Vec<String>> {
    Ok(output(kv, id).await?.1.lines)
}

pub(super) async fn heartbeat(State(kv): State<Kv>, Json(h): Json<Heartbeat>) -> Result<Json<Ack>> {
    if h.logs.len() > 65536 || h.logs.iter().map(String::len).sum::<usize>() > 256 * 1024 {
        return Err(Error::bad("log batch too large"));
    }
    let cancel = update(&kv, |q| q.renew(&h.id, &h.attempt)).await?;
    let (prev, mut out) = output(&kv, &h.id).await?;
    if h.offset <= out.offset && h.offset.saturating_add(h.logs.len()) > out.offset {
        for line in h.logs.into_iter().skip(out.offset - h.offset) {
            out.offset += 1;
            if out.bytes < MAX_LOG {
                out.bytes += line.len() + 1;
                if out.bytes >= MAX_LOG {
                    out.lines.push("[output truncated]".into())
                } else {
                    out.lines.push(line)
                }
            }
        }
        if !kv
            .replace(
                &format!("compute/log/{}", h.id),
                prev,
                serde_json::to_string(&out)?,
            )
            .await?
        {
            return Err(Error::conflict("log offset changed"));
        }
    }
    Ok(Json(Ack {
        offset: out.offset,
        cancel,
    }))
}

pub(super) async fn finish(State(kv): State<Kv>, Json(f): Json<Finish>) -> Result<Json<Ack>> {
    if f.error.as_ref().is_some_and(|s| s.len() > 65536) {
        return Err(Error::bad("error message too long"));
    }
    read(&kv).await?.1.entry(&f.id)?.verify(&f.attempt)?;
    let output_id = if let Some(s) = f.artifacts {
        orch_workspace::validate(&s).map_err(Error::bad)?;
        kv.replace(
            &format!("compute/artifacts/{}", s.id),
            None,
            serde_json::to_string(&s)?,
        )
        .await?;
        Some(s.id)
    } else {
        None
    };
    update(&kv, |q| {
        let e = q.entry_mut(&f.id)?;
        e.verify(&f.attempt)?;
        if matches!(e.job.status, Status::Running | Status::Unknown) {
            e.job.exit_code = f.exit_code;
            e.artifact = output_id.clone();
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
        }
        Ok(())
    })
    .await?;
    Ok(Json(Ack {
        offset: output(&kv, &f.id).await?.1.offset,
        cancel: false,
    }))
}
