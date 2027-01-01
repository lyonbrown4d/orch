use super::{Receipt, State, fetch, submit::Source};
use crate::{api::Api, jobs::workspace_warning};
use anyhow::{Context, Result, ensure};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(500);

pub(super) fn interrupt() -> Result<Arc<AtomicBool>> {
    let flag = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&flag);
    ctrlc::set_handler(move || signal.store(true, Ordering::Release))?;
    Ok(flag)
}

pub(super) fn existing(api: &Api, id: &str, timeout: Duration, json: bool) -> Result<i32> {
    let interrupted = interrupt()?;
    let start = Instant::now();
    let group = match fetch(api, id, false, timeout.min(REQUEST_TIMEOUT)) {
        Ok(group) => group,
        Err(_) if interrupted.load(Ordering::Acquire) => return Ok(130),
        Err(_) if start.elapsed() >= timeout => {
            eprintln!("group {id} · wait timed out, resume with 'orch group wait {id}'");
            return Ok(124);
        }
        Err(error) => return Err(error),
    };
    observe(
        api,
        Receipt {
            group,
            metrics: None,
        },
        None,
        interrupted,
        timeout.saturating_sub(start.elapsed()),
        json,
    )
}

#[derive(Debug, PartialEq)]
enum Decision {
    Finished(i32),
    Detach,
    Cancel,
    Expired,
    Poll,
}

fn decide(
    status: State,
    code: Option<i32>,
    owns: bool,
    interrupted: bool,
    remaining: Duration,
) -> Decision {
    if let Some(code) = status.result(code) {
        Decision::Finished(code)
    } else if interrupted && owns {
        Decision::Cancel
    } else if interrupted {
        Decision::Detach
    } else if remaining.is_zero() {
        Decision::Expired
    } else {
        Decision::Poll
    }
}

pub(super) fn observe(
    api: &Api,
    mut receipt: Receipt,
    owner: Option<&Source>,
    interrupted: Arc<AtomicBool>,
    timeout: Duration,
    json: bool,
) -> Result<i32> {
    let deadline = Instant::now() + timeout;
    let id = receipt.group.id.clone();
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let resume = || format!("cannot poll group {id}, resume with 'orch group wait {id}'");
    let mut last = None;
    let code = loop {
        let state = receipt.group.status;
        match decide(
            state,
            receipt.group.exit_code,
            owner.is_some(),
            interrupted.load(Ordering::Acquire),
            remaining(),
        ) {
            Decision::Finished(code) => {
                if let Some(Source::Local(root)) = owner
                    && let Some(warning) = workspace_warning(
                        &receipt.group.snapshot_id,
                        orch_workspace::capture(root).map(|snapshot| snapshot.id),
                    )
                {
                    eprintln!("warning: {warning}");
                }
                break code;
            }
            Decision::Detach => break 130,
            Decision::Cancel => {
                receipt.group = fetch(api, &id, true, REQUEST_TIMEOUT).with_context(|| {
                    format!("cannot confirm cancellation, retry 'orch group cancel {id}'")
                })?;
                eprintln!("group {id} · cancellation requested");
                break 130;
            }
            Decision::Expired => {
                eprintln!("group {id} · wait timed out, resume with 'orch group wait {id}'");
                break 124;
            }
            Decision::Poll => {}
        }
        if !json && last != Some(state) {
            eprintln!("group {id} · {state:?}");
            last = Some(state);
        }
        thread::sleep(POLL.min(remaining()));
        let budget = remaining().min(REQUEST_TIMEOUT);
        if budget.is_zero() || interrupted.load(Ordering::Acquire) {
            continue;
        }
        let next = match fetch(api, &id, false, budget) {
            Ok(next) => next,
            Err(_) if remaining().is_zero() || interrupted.load(Ordering::Acquire) => continue,
            Err(error) => return Err(error).with_context(resume),
        };
        ensure!(
            next.snapshot_id == receipt.group.snapshot_id,
            "snapshot changed for group {id}"
        );
        receipt.group = next;
    };
    receipt.show(json)?;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_cancels_only_an_attached_submission() {
        assert_eq!(
            decide(State::Running, None, true, true, POLL),
            Decision::Cancel
        );
        assert_eq!(
            decide(State::Running, None, false, true, POLL),
            Decision::Detach
        );
        assert_eq!(
            decide(State::Pending, None, true, false, Duration::ZERO),
            Decision::Expired
        );
        assert_eq!(
            decide(State::Running, None, false, false, POLL),
            Decision::Poll
        );
        assert_eq!(
            decide(State::Failed, Some(17), true, true, Duration::ZERO),
            Decision::Finished(17)
        );
    }
}
