//! Local attempt markers, private workspaces, execution, and artifact collection.
use crate::logs::Logs;
use orch_model::{Finish, Submit};
use orch_workspace::Snapshot;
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

// Once the command exits, preserve its result even if post-processing fails.
// The server treats a zero exit with an error as a failed job.
pub(super) struct Completed {
    exit_code: i32,
    artifacts: Result<Option<Snapshot>, String>,
    cleanup: std::io::Result<()>,
}

fn collect(root: &Path, paths: &[String]) -> Result<Option<Snapshot>, String> {
    if paths.is_empty() {
        Ok(None)
    } else {
        orch_workspace::artifacts(root, paths).map(Some)
    }
}

impl Completed {
    pub(super) fn finish(self, id: String, attempt: String) -> Finish {
        let mut errors = Vec::new();
        let artifacts = match self.artifacts {
            Ok(snapshot) => snapshot,
            Err(error) => {
                errors.push(format!("collecting artifacts: {error}"));
                None
            }
        };
        if let Err(error) = self.cleanup {
            errors.push(format!("cleaning workspace: {error}"));
        }
        Finish {
            id,
            attempt,
            exit_code: Some(self.exit_code),
            error: (!errors.is_empty()).then(|| errors.join("; ")),
            timed_out: false,
            artifacts,
        }
    }
}

pub(super) fn execute(
    root: &Path,
    submit: Submit,
    cancel: Arc<AtomicBool>,
    logs: Arc<Mutex<Logs>>,
) -> Result<Completed, orch_executor::ExecutionError> {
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
    let exit = orch_executor::execute_checked(
        dir.path(),
        &submit.argv,
        Duration::from_secs(submit.timeout_secs),
        cancel,
        move |line| logs.lock().unwrap().push(line),
    )?;
    Ok(Completed {
        exit_code: exit,
        artifacts: collect(dir.path(), &submit.artifacts),
        cleanup: dir.close(),
    })
}

#[cfg(test)]
mod tests {
    use super::{Completed, claim, collect};
    use std::fs;

    #[test]
    fn missing_or_oversized_reports_keep_the_process_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ["report.xml".to_owned()];
        for code in [42, 0] {
            let finish = Completed {
                exit_code: code,
                artifacts: collect(dir.path(), &paths),
                cleanup: Ok(()),
            }
            .finish("job".into(), "attempt".into());
            assert_eq!(finish.exit_code, Some(code));
            assert!(finish.error.unwrap().contains("missing file: report.xml"));
            assert!(finish.artifacts.is_none());
            assert!(!finish.timed_out);
        }
        fs::File::create(dir.path().join("report.xml"))
            .unwrap()
            .set_len(24 * 1024 * 1024 + 1)
            .unwrap();
        let finish = Completed {
            exit_code: 19,
            artifacts: collect(dir.path(), &paths),
            cleanup: Err(std::io::Error::other("busy")),
        }
        .finish("job".into(), "attempt".into());
        assert_eq!(finish.exit_code, Some(19));
        let error = finish.error.unwrap();
        assert!(error.contains("24 MiB"));
        assert!(error.contains("cleaning workspace: busy"));
    }

    #[test]
    fn cleanup_errors_keep_collected_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("report"), "ok").unwrap();
        let finish = Completed {
            exit_code: 7,
            artifacts: collect(dir.path(), &["report".into()]),
            cleanup: Err(std::io::Error::other("busy")),
        }
        .finish("job".into(), "attempt".into());
        assert_eq!(finish.exit_code, Some(7));
        assert_eq!(finish.artifacts.unwrap().file_count(), 1);
        assert!(finish.error.unwrap().contains("cleaning workspace: busy"));
    }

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
