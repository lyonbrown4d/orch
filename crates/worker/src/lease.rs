//! A session renews a committed attempt and reports its result without rerunning it.
use crate::{
    HEARTBEAT,
    client::Control,
    execution::{claim, execute, failed},
    logs::Logs,
    recovery::Outbox,
};
use orch_executor::ExecutionError;
use orch_model::{Ack, Heartbeat, Lease};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    task::spawn_blocking,
    time::{Instant, sleep, timeout_at},
};

const DISCONNECT: Duration = Duration::from_secs(20);

struct Cancellation(Arc<AtomicBool>);

impl Drop for Cancellation {
    fn drop(&mut self) {
        // Dropping an async task does not stop spawn_blocking.
        self.0.store(true, Ordering::Release);
    }
}

struct Session {
    id: String,
    attempt: String,
    logs: Arc<Mutex<Logs>>,
    cancel: Cancellation,
    control: Control,
}

impl Session {
    async fn renew(&self) -> Result<(), String> {
        let body = {
            let logs = self.logs.lock().unwrap();
            Heartbeat {
                id: self.id.clone(),
                attempt: self.attempt.clone(),
                offset: logs.offset,
                logs: logs.batch(),
            }
        };
        let ack: Ack = self.control.post("heartbeat", &body).await?;
        if ack.cancel {
            self.cancel.0.store(true, Ordering::Release);
        }
        self.logs
            .lock()
            .unwrap()
            .acknowledge(ack.offset, body.logs.len())
    }
}

pub(super) async fn handle(
    control: Control,
    root: &Path,
    lease: Lease,
    stop: Arc<AtomicBool>,
    outbox: Arc<Outbox>,
) -> Result<(), String> {
    let Lease {
        id,
        attempt,
        submit,
    } = lease;
    claim(root, &id, &attempt)?;
    let pending = outbox
        .prepare(&id, &attempt)
        .map_err(|e| format!("recording lease: {e}"))?;
    let session = Session {
        id,
        attempt,
        control,
        cancel: Cancellation(Arc::new(AtomicBool::new(false))),
        logs: Arc::new(Mutex::new(Logs::default())),
    };
    // An old lease may have expired during transfer. Confirm before doing work.
    let mut deadline = Instant::now() + DISCONNECT;
    let confirmed = loop {
        if Instant::now() >= deadline {
            break false;
        }
        match timeout_at(deadline, session.renew()).await {
            Ok(Ok(())) => break true,
            Ok(Err(_)) => sleep(Duration::from_secs(1)).await,
            Err(_) => break false,
        }
    };
    if !confirmed || stop.load(Ordering::Acquire) || session.cancel.0.load(Ordering::Acquire) {
        pending
            .reject()
            .map_err(|e| format!("rejecting lease: {e}"))?;
        return Ok(());
    }
    pending.disarm().map_err(|e| format!("arming lease: {e}"))?;
    let cancel = session.cancel.0.clone();
    let logs = session.logs.clone();
    let dir = root.to_owned();
    let mut work = spawn_blocking(move || execute(&dir, submit, cancel, logs));
    deadline = Instant::now() + DISCONNECT;
    let result = loop {
        let delay = if session.logs.lock().unwrap().empty() {
            HEARTBEAT
        } else {
            Duration::from_millis(100)
        };
        tokio::select! {
            outcome = &mut work => break outcome,
            _ = tokio::time::sleep_until(deadline) => {
                session.cancel.0.store(true, Ordering::Release);
                break work.await;
            }
            _ = sleep(delay) => {}
        }
        if stop.load(Ordering::Acquire) {
            session.cancel.0.store(true, Ordering::Release);
        }
        match timeout_at(deadline, session.renew()).await {
            Ok(Ok(())) => deadline = Instant::now() + DISCONNECT,
            Ok(Err(e)) => {
                eprintln!("{e}");
                sleep(Duration::from_millis(500)).await;
            }
            Err(_) => {
                session.cancel.0.store(true, Ordering::Release);
                break work.await;
            }
        }
    };
    let finish = match result.map_err(|e| format!("executor failed: {e}"))? {
        Ok(completed) => completed.finish(session.id.clone(), session.attempt.clone()),
        Err(ExecutionError::Failed(error)) => {
            failed(session.id.clone(), session.attempt.clone(), error)
        }
        Err(ExecutionError::Unconfirmed(error)) => {
            return Err(format!(
                "{}: termination unconfirmed, reservation retained: {error}",
                session.id
            ));
        }
    };
    let logs = std::mem::take(&mut *session.logs.lock().unwrap());
    outbox.complete(finish, logs).await
}
