//! A session renews a committed attempt and reports its result without rerunning it.
use crate::{
    HEARTBEAT,
    client::Control,
    execution::{claim, execute, failed},
    logs::Logs,
};
use orch_model::{Ack, Finish, Heartbeat, Lease};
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

    async fn finish(&self, finish: &Finish) -> Result<(), String> {
        // Final acknowledgements advance the lease while draining queued logs.
        let mut deadline = Instant::now() + DISCONNECT;
        let mut retries = 2;
        loop {
            if Instant::now() >= deadline {
                return Err("lease expired during completion".into());
            }
            match timeout_at(deadline, self.renew()).await {
                Ok(Ok(())) => {
                    deadline = Instant::now() + DISCONNECT;
                    if !self.logs.lock().unwrap().empty() {
                        continue;
                    }
                }
                Ok(Err(_)) => {
                    sleep(Duration::from_secs(1)).await;
                    continue;
                }
                Err(_) => return Err("lease expired while flushing logs".into()),
            }
            // Finish is idempotent for this attempt. Never repeat execution
            // when only the response to a successful upload went missing.
            match self.control.post::<_, Ack>("finish", finish).await {
                Ok(_) => return Ok(()),
                Err(error) if retries == 0 => return Err(error),
                Err(_) => {
                    retries -= 1;
                    sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

pub(super) async fn handle(
    control: Control,
    root: &Path,
    lease: Lease,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let Lease {
        id,
        attempt,
        submit,
    } = lease;
    claim(root, &id, &attempt)?;
    let session = Session {
        id,
        attempt,
        control,
        cancel: Cancellation(Arc::new(AtomicBool::new(false))),
        logs: Arc::new(Mutex::new(Logs::default())),
    };
    // An old lease may have expired during transfer. Confirm before doing work.
    let mut deadline = Instant::now() + DISCONNECT;
    loop {
        if Instant::now() >= deadline {
            return Err(format!("unconfirmed lease for {}", session.id));
        }
        match timeout_at(deadline, session.renew()).await {
            Ok(Ok(())) => break,
            Ok(Err(_)) => sleep(Duration::from_secs(1)).await,
            Err(_) => return Err(format!("unconfirmed lease for {}", session.id)),
        }
    }
    if stop.load(Ordering::Acquire) {
        session.cancel.0.store(true, Ordering::Release);
    }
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
        Ok((exit_code, artifacts)) => Finish {
            id: session.id.clone(),
            attempt: session.attempt.clone(),
            exit_code: Some(exit_code),
            error: None,
            timed_out: false,
            artifacts,
        },
        Err(error) => failed(session.id.clone(), session.attempt.clone(), error),
    };
    session.finish(&finish).await
}
