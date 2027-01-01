//! Persist the facts the controller can safely act on. A claim without either
//! a never-started record or a completed report is deliberately not replayed.
mod delivery;
#[cfg(test)]
mod tests;

use crate::{execution::failed, logs::Logs};
use orch_model::Finish;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tempfile::NamedTempFile;
use tokio::sync::Notify;

#[derive(serde::Serialize, serde::Deserialize)]
struct Report {
    finish: Finish,
    logs: Logs,
}

pub(super) struct Outbox {
    dir: PathBuf,
    _owner: File,
    wake: Notify,
}

pub(super) struct Pending(PathBuf);

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

impl Pending {
    // Flush revocation before launch so even a stale directory entry
    // cannot authorize a negative acknowledgement after a crash.
    pub fn disarm(self) -> io::Result<()> {
        let file = File::options().write(true).open(&self.0)?;
        file.set_len(0)?;
        file.sync_all()?;
        drop(file);
        fs::remove_file(self.0)
    }

    pub fn reject(self) -> io::Result<()> {
        fs::rename(&self.0, self.0.with_extension("ready"))
    }
}

impl Outbox {
    pub fn open(root: &Path, base: &str, node: &str) -> io::Result<Self> {
        let scope = Sha256::new()
            .chain_update(base)
            .chain_update([0])
            .chain_update(node)
            .finalize();
        let dir = root.join(format!("reports-{scope:x}"));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&dir)?;
        if !dir.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("worker outbox must be a directory"));
        }
        sync_dir(root)?;
        let owner = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(".owner"))?;
        owner
            .try_lock()
            .map_err(|_| io::Error::other("another worker owns this outbox"))?;
        // Exclusive ownership proves any remaining pre-launch records are
        // from an interrupted worker, never a concurrent handshake.
        for file in fs::read_dir(&dir)? {
            let file = file?;
            if !file.file_type()?.is_file() {
                continue;
            }
            let path = file.path();
            match path.extension().and_then(|v| v.to_str()) {
                Some("starting") if file.metadata()?.len() != 0 => Pending(path).reject()?,
                Some("starting" | "partial") => fs::remove_file(path)?,
                _ => {}
            }
        }
        sync_dir(&dir)?;
        Ok(Self {
            dir,
            _owner: owner,
            wake: Notify::new(),
        })
    }

    fn write(&self, report: Report, extension: &str) -> io::Result<PathBuf> {
        // tempfile creates private files. Only a complete and synced document
        // appears under a name visible to the sender.
        let mut file: NamedTempFile = tempfile::Builder::new()
            .suffix(".partial")
            .tempfile_in(&self.dir)?;
        let mut out = io::BufWriter::new(file.as_file_mut());
        serde_json::to_writer(&mut out, &report)?;
        out.flush()?;
        drop(out);
        file.as_file().sync_all()?;
        let path = self
            .dir
            .join(format!("{}.{extension}", uuid::Uuid::new_v4()));
        file.persist(&path).map_err(|e| e.error)?;
        sync_dir(&self.dir)?;
        Ok(path)
    }

    pub fn prepare(&self, id: &str, attempt: &str) -> io::Result<Pending> {
        let finish = failed(
            id.into(),
            attempt.into(),
            "worker stopped before execution".into(),
        );
        self.write(
            Report {
                finish,
                logs: Logs::default(),
            },
            "starting",
        )
        .map(Pending)
    }

    pub async fn complete(self: &Arc<Self>, finish: Finish, logs: Logs) -> Result<(), String> {
        let outbox = self.clone();
        tokio::task::spawn_blocking(move || outbox.write(Report { finish, logs }, "ready"))
            .await
            .map_err(|e| format!("worker result writer: {e}"))?
            .map_err(|e| format!("persisting worker result: {e}"))?;
        self.wake.notify_one();
        Ok(())
    }
}
