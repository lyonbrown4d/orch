//! A single immutable snapshot can back multiple independent commands. The
//! count, metadata and queue transition commit in the same Raft operation.
use super::store::Transaction;
use crate::api::{Error, Result};
use orch_consensus::Kv;
use orch_model::{Snapshot, Submit};
use sha2::{Digest, Sha256};

pub(super) fn metadata(digest: &str) -> String {
    format!("compute/input/{digest}")
}

fn snapshot(id: &str) -> String {
    format!("compute/snapshot/{id}")
}

fn refs(id: &str) -> String {
    format!("compute/refs/{id}")
}

pub(super) async fn prepare(
    kv: &Kv,
    req: &Submit,
    digest: &str,
    tx: &mut Transaction,
) -> Result<()> {
    retain_snapshot(kv, &req.snapshot, tx).await?;
    tx.put(metadata(digest), &req.with_snapshot(&req.snapshot.id))
}

pub(super) async fn retain_snapshot(kv: &Kv, data: &Snapshot, tx: &mut Transaction) -> Result<()> {
    retain_snapshots(kv, data, 1, tx).await
}

/// Add all references in a batch with one CAS on the shared counter. Each
/// task releases its own reference independently of the workspace head.
pub(super) async fn retain_snapshots(
    kv: &Kv,
    data: &Snapshot,
    amount: u64,
    tx: &mut Transaction,
) -> Result<()> {
    if amount == 0 {
        return Err(Error::bad("expected a positive reference count"));
    }
    let id = &data.id;
    let key = refs(id);
    let count: Option<u64> = tx.get(kv, key.clone()).await?;
    if count.is_none() {
        tx.put(snapshot(id), data)?;
    }
    let next = count
        .unwrap_or(0)
        .checked_add(amount)
        .ok_or_else(|| Error::conflict("snapshot reference count overflow"))?;
    tx.put(key, &next)
}

pub(super) async fn load_snapshot(kv: &Kv, id: &str) -> Result<Snapshot> {
    let bytes = kv.get(&snapshot(id)).await?.ok_or_else(Error::missing)?;
    let data: Snapshot = serde_json::from_str(&bytes)?;
    if data.id != id {
        return Err(Error::conflict("stored snapshot identity mismatch"));
    }
    orch_workspace::validate(&data)
        .map_err(|_| Error::conflict("stored snapshot content mismatch"))?;
    Ok(data)
}

pub(super) async fn load(kv: &Kv, digest: &str) -> Result<Submit> {
    let raw = kv
        .get(&metadata(digest))
        .await?
        .ok_or_else(Error::missing)?;
    let command: Submit<String> = serde_json::from_str(&raw)?;
    if let Some(expected) = digest.strip_prefix("group-") {
        // Groups hash the command and referenced snapshot ID separately so
        // admission does not serialize a large input once per task.
        if format!("{:x}", Sha256::digest(raw.as_bytes())) != expected {
            return Err(Error::conflict("stored group command digest mismatch"));
        }
        let data = load_snapshot(kv, &command.snapshot).await?;
        return Ok(command.with_snapshot(data));
    }
    let bytes = kv
        .get(&snapshot(&command.snapshot))
        .await?
        .ok_or_else(Error::missing)?;
    let data: Snapshot = serde_json::from_str(&bytes)?;
    drop(bytes);
    let request = command.with_snapshot(data);
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &request)?;
    if format!("{:x}", hash.finalize()) != digest {
        return Err(Error::conflict("stored task input digest mismatch"));
    }
    Ok(request)
}

pub(super) async fn release(kv: &Kv, digest: &str, tx: &mut Transaction) -> Result<()> {
    let key = metadata(digest);
    // Another finish may have removed this request since the job was read.
    // The caller also checks the original job record in the same transaction.
    let Some(command) = tx.get::<Submit<String>>(kv, key.clone()).await? else {
        return Ok(());
    };
    release_snapshot(kv, &command.snapshot, tx).await?;
    tx.delete(key);
    Ok(())
}

pub(super) async fn release_snapshot(kv: &Kv, id: &str, tx: &mut Transaction) -> Result<()> {
    let counter = refs(id);
    match tx.get::<u64>(kv, counter.clone()).await? {
        None | Some(0) => return Err(Error::conflict("missing snapshot reference")),
        Some(1) => {
            tx.delete(counter);
            tx.delete(snapshot(id));
        }
        Some(n) => tx.put(counter, &(n - 1))?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_commands_share_input_until_the_last_release() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("src");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join("file"), "payload").unwrap();
        let kv = Kv::open(orch_consensus::Config::single(dir.path().join("raft")))
            .await
            .unwrap();
        let mut req = Submit {
            snapshot: orch_workspace::capture(&work).unwrap(),
            argv: vec!["check".into()],
            arch: None,
            os: None,
            toolchains: vec![],
            artifacts: vec![],
            cpu: 1,
            memory_mb: 128,
            timeout_secs: 10,
            key: "a".into(),
        };
        let id = req.snapshot.id.clone();
        let mut a = Transaction::default();
        let mut b = Transaction::default();
        let first = format!("{:x}", Sha256::digest(serde_json::to_vec(&req).unwrap()));
        prepare(&kv, &req, &first, &mut a).await.unwrap();
        req.key = "b".into();
        let second = format!("{:x}", Sha256::digest(serde_json::to_vec(&req).unwrap()));
        prepare(&kv, &req, &second, &mut b).await.unwrap();
        assert!(a.commit(&kv).await.unwrap());
        assert!(!b.commit(&kv).await.unwrap());
        let mut retry = Transaction::default();
        prepare(&kv, &req, &second, &mut retry).await.unwrap();
        assert!(!retry.writes.iter().any(|(k, _)| *k == snapshot(&id)));
        assert!(retry.commit(&kv).await.unwrap());
        assert_eq!(kv.get(&refs(&id)).await.unwrap().as_deref(), Some("2"));
        for digest in [&first, &second] {
            assert_eq!(load(&kv, digest).await.unwrap().snapshot.id, id);
            let mut tx = Transaction::default();
            release(&kv, digest, &mut tx).await.unwrap();
            assert!(tx.commit(&kv).await.unwrap());
            assert!(kv.get(&metadata(digest)).await.unwrap().is_none());
        }
        assert!(kv.get(&snapshot(&id)).await.unwrap().is_none());
        assert!(kv.get(&refs(&id)).await.unwrap().is_none());
        kv.shutdown().await.unwrap();
    }
}
