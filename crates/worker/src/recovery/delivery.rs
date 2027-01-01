use super::{Outbox, Report};
use crate::client::Control;
use orch_model::{Ack, Heartbeat};
use std::{fs, io, path::PathBuf, sync::Arc, time::Duration};

impl Outbox {
    pub(crate) async fn run(self: Arc<Self>, client: Control) {
        loop {
            self.flush(&client).await;
            tokio::select! {
                _ = self.wake.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(3)) => {},
            }
        }
    }

    pub(crate) async fn flush(&self, client: &Control) {
        let reports = match fs::read_dir(&self.dir) {
            Ok(files) => files,
            Err(e) => {
                eprintln!("cannot inspect worker reports: {e}");
                return;
            }
        };
        for result in reports {
            let file = match result {
                Ok(file) => file,
                Err(e) => {
                    eprintln!("cannot inspect worker report: {e}");
                    continue;
                }
            };
            let path = file.path();
            if path.extension().is_none_or(|s| s != "ready")
                || !file.file_type().is_ok_and(|kind| kind.is_file())
            {
                continue;
            }
            if let Err(e) = deliver(client, path).await {
                eprintln!("worker report pending: {e}");
            }
        }
    }
}

fn load(path: PathBuf) -> io::Result<Report> {
    let bytes = fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn deliver(client: &Control, path: PathBuf) -> Result<(), String> {
    let p = path.clone();
    let mut report = tokio::task::spawn_blocking(move || load(p))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    report.replay(client).await?;
    fs::remove_file(path).map_err(|e| format!("removing delivered report: {e}"))
}

impl Report {
    async fn replay(&mut self, client: &Control) -> Result<(), String> {
        // Check the remote offset before sending a retained log or artifact.
        // This also handles the crash window after the server commits a batch
        // or a result but before the worker receives its acknowledgement.
        if !self.logs.empty() || self.finish.artifacts.is_some() {
            let mut body = Heartbeat {
                id: self.finish.id.clone(),
                attempt: self.finish.attempt.clone(),
                logs: vec![],
                offset: self.logs.offset,
            };
            loop {
                let Some(ack) = client.exchange::<_, Ack>("heartbeat", &body).await? else {
                    return Ok(());
                };
                if !body.logs.is_empty() && ack.offset == body.offset {
                    if ack.cancel {
                        break;
                    }
                    return Err("controller did not advance the log offset".into());
                }
                self.logs.resume(ack.offset)?;
                if self.logs.empty() {
                    break;
                }
                body.offset = self.logs.offset;
                body.logs = self.logs.batch();
            }
        }
        client.exchange::<_, Ack>("finish", &self.finish).await?;
        Ok(())
    }
}
