//! Local attempt markers, private workspaces, execution, and artifact collection.
use crate::logs::Logs;
use orch_model::{Finish, Submit};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

// Use an irreversible local claim. Even if the worker dies after launching
// the command, redelivery of the same attempt must never start it again.
pub(super) fn claim(root: &Path, id: &str, attempt: &str) -> Result<(), String> {
    let key = Sha256::new()
        .chain_update((id.len() as u64).to_le_bytes())
        .chain_update(id)
        .chain_update(attempt)
        .finalize();
    let dir = root.join("attempts");
    let path = dir.join(format!("{key:x}"));
    let marker = File::create_new(path).map_err(|e| format!("cannot claim attempt {id}: {e}"))?;
    marker
        .sync_all()
        .map_err(|e| format!("syncing attempt: {e}"))?;
    #[cfg(unix)]
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("syncing marker directory: {e}"))?;
    Ok(())
}

pub(super) fn failed(id: String, attempt: String, error: String) -> Finish {
    Finish {
        id,
        attempt,
        exit_code: None,
        timed_out: error == "timed out",
        error: Some(error),
        artifacts: None,
    }
}

pub(super) fn execute(
    root: &Path,
    submit: Submit,
    cancel: Arc<AtomicBool>,
    logs: Arc<Mutex<Logs>>,
) -> Result<(i32, Option<orch_workspace::Snapshot>), String> {
    if submit.argv.is_empty() || !(1..=86400).contains(&submit.timeout_secs) {
        return Err("invalid command or timeout".into());
    }
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    let dir = tempfile::tempdir_in(root).map_err(|e| format!("creating job workspace: {e}"))?;
    // materialize verifies file hashes and the snapshot identifier before writing.
    orch_workspace::materialize(&submit.snapshot, dir.path())?;
    drop(submit.snapshot);
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    let exit = orch_executor::execute(
        dir.path(),
        &submit.argv,
        Duration::from_secs(submit.timeout_secs),
        cancel,
        move |line| logs.lock().unwrap().push(line),
    )?;
    let artifacts = if submit.artifacts.is_empty() {
        None
    } else {
        Some(orch_workspace::artifacts(dir.path(), &submit.artifacts)?)
    };
    dir.close()
        .map_err(|e| format!("cleaning workspace: {e}"))?;
    Ok((exit, artifacts))
}

#[cfg(test)]
mod tests {
    use super::claim;
    use std::fs;

    #[test]
    fn claims_are_durable_unique_and_never_trust_identifiers_as_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("attempts")).unwrap();
        claim(dir.path(), "../job", "a").unwrap();
        assert!(claim(dir.path(), "../job", "a").is_err());
        claim(dir.path(), "../job", "b").unwrap();
        assert_eq!(
            fs::read_dir(dir.path().join("attempts")).unwrap().count(),
            2
        );
    }
}
