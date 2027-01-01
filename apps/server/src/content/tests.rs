use super::*;
use orch_consensus::Config;
use std::fs;

#[tokio::test]
async fn storage_migration_reuses_raw_files_and_preserves_snapshot_identity() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    fs::create_dir(&work).unwrap();
    let binary = [0, 255, 128, 13, 10];
    fs::write(work.join("first"), binary).unwrap();
    fs::write(work.join("second"), binary).unwrap();
    let original = orch_workspace::capture(&work).unwrap();
    let plain = Kv::open(Config::single(dir.path().join("raft")))
        .await
        .unwrap();
    let legacy = encode(&plain, &original).await.unwrap();
    assert_eq!(legacy, serde_json::to_string(&original).unwrap());

    assert!(
        plain
            .replace(orch_storage::FENCE, None, "generation-1".into())
            .await
            .unwrap()
    );
    let kv = plain.clone().with_local_storage(dir.path()).await;
    let storage = kv.storage().unwrap();
    assert_eq!(decode(&kv, &legacy).await.unwrap().id, original.id);
    let first = encode(&kv, &original).await.unwrap();
    assert!(decode(&plain, &first).await.is_err());
    let reference: Reference = serde_json::from_str(&first).unwrap();
    assert_eq!(reference.fence.as_deref(), Some("generation-1"));
    assert_eq!(reference.blobs.len(), 2);
    let bytes = storage.read(&reference.manifest).await.unwrap();
    assert_eq!(reference.blobs[&reference.manifest], bytes.len() as u64);
    let manifest: Transfer = serde_json::from_slice(&bytes).unwrap();
    let wire = Transfer::from(&original);
    let hash = &manifest.blobs[wire.blobs.keys().next().unwrap()];
    assert_eq!(storage.read(hash).await.unwrap(), binary);
    assert_eq!(reference.blobs[hash], binary.len() as u64);

    fs::write(work.join("second"), []).unwrap();
    let updated = orch_workspace::capture(&work).unwrap();
    let second = encode(&kv, &updated).await.unwrap();
    let next: Reference = serde_json::from_str(&second).unwrap();
    assert_ne!(next.manifest, reference.manifest);
    assert_eq!(next.blobs.len(), 3);
    assert_eq!(next.blobs[hash], binary.len() as u64);
    assert_eq!(decode(&kv, &second).await.unwrap().id, updated.id);
    assert_eq!(decode(&kv, &first).await.unwrap().id, original.id);

    let mut invalid = updated;
    invalid.id = original.id;
    assert!(encode(&kv, &invalid).await.is_err());
    assert!(
        decode(&kv, &serde_json::to_string(&invalid).unwrap())
            .await
            .is_err()
    );
    storage.shutdown().await.unwrap();
    kv.shutdown().await.unwrap();
}

#[tokio::test]
async fn reject_corrupt_inventory_and_wrong_wire_digest() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    fs::create_dir(&work).unwrap();
    fs::write(work.join("a"), b"abc").unwrap();
    fs::write(work.join("b"), b"abc").unwrap();
    let snapshot = orch_workspace::capture(&work).unwrap();
    let kv = Kv::open(Config::single(dir.path().join("raft")))
        .await
        .unwrap()
        .with_local_storage(dir.path())
        .await;
    let storage = kv.storage().unwrap();
    let raw = encode(&kv, &snapshot).await.unwrap();
    let mut reference: Reference = serde_json::from_str(&raw).unwrap();
    let bytes = storage.read(&reference.manifest).await.unwrap();
    let mut manifest: Transfer = serde_json::from_slice(&bytes).unwrap();
    let file = manifest.blobs.values().next().unwrap().clone();
    let size = reference.blobs.remove(&file).unwrap();
    assert!(check_manifest(&reference, &manifest).is_err());
    reference
        .blobs
        .insert(file.clone(), MAX_BYTES as u64 / 2 + 1);
    assert!(check_manifest(&reference, &manifest).is_err());
    reference.blobs.insert(file.clone(), size + 1);
    assert!(
        decode(&kv, &serde_json::to_string(&reference).unwrap())
            .await
            .is_err()
    );
    reference.blobs.insert(file.clone(), size);
    let wrong = storage.put(b"xyz".to_vec()).await.unwrap();
    reference.blobs.insert(wrong.clone(), size);
    assert!(check_manifest(&reference, &manifest).is_err());

    // The replacement bytes, addresses and inventory are self-consistent, but
    // the original wire digest and snapshot ID must still bind the old bytes.
    reference.blobs.remove(&file);
    *manifest.blobs.values_mut().next().unwrap() = wrong;
    reference.blobs.remove(&reference.manifest);
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let size = bytes.len() as u64;
    reference.manifest = storage.put(bytes).await.unwrap();
    reference.blobs.insert(reference.manifest.clone(), size);
    check_manifest(&reference, &manifest).unwrap();
    assert!(
        decode(&kv, &serde_json::to_string(&reference).unwrap())
            .await
            .is_err()
    );
    storage.shutdown().await.unwrap();
    kv.shutdown().await.unwrap();
}
