use super::*;
use crate::offline::{Budget, copy_tree};
use std::{fs, sync::atomic::AtomicBool, time::SystemTime};

fn prepare(seed: &Path, dest: &Path, limit: u64) -> io::Result<Stats> {
    let mut budget = Budget {
        entries: 10,
        bytes: limit,
        stats: Stats::default(),
    };
    copy_tree(seed, dest, &mut budget, &AtomicBool::new(false))?;
    Ok(budget.stats)
}

fn seed_dir(base: &Path, data: &[u8]) -> PathBuf {
    let seed = base.join("seed");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("item"), data).unwrap();
    seed
}

#[test]
fn hit_saves_source_read_but_does_not_share_writes_or_bypass_limits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let seed = seed_dir(root, b"hello");
    let cold = prepare(&seed, &root.join("first"), 5).unwrap();
    assert_eq!((cold.cache_misses, cold.source_bytes_read), (1, 5));
    fs::write(root.join("first/item"), "owned").unwrap();

    let warm = prepare(&seed, &root.join("second"), 5).unwrap();
    assert_eq!((warm.cache_hits, warm.source_bytes_read), (1, 0));
    assert_eq!(fs::read(root.join("second/item")).unwrap(), b"hello");
    fs::write(root.join("second/item"), "world").unwrap();
    assert_eq!(fs::read(seed.join("item")).unwrap(), b"hello");
    assert_eq!(fs::read(root.join("first/item")).unwrap(), b"owned");
    assert!(prepare(&seed, &root.join("over"), 4).is_err());
    assert!(prepare(&seed, &root.join("second"), 5).is_err());
    assert_eq!(fs::read(root.join("second/item")).unwrap(), b"world");
}

fn set_stamp(path: &Path, time: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

#[test]
fn same_size_rewrite_and_same_timestamp_replacement_each_miss() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let seed = seed_dir(root, b"old");
    let path = seed.join("item");
    prepare(&seed, &root.join("first"), 3).unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    fs::write(&path, "new").unwrap();
    set_stamp(&path, time);
    let update = prepare(&seed, &root.join("second"), 3).unwrap();
    assert_eq!(update.cache_misses, 1);
    assert_eq!(fs::read(root.join("second/item")).unwrap(), b"new");

    // Retaining the original file prevents reuse of its inode / file index.
    fs::rename(&path, root.join("old")).unwrap();
    fs::write(&path, "end").unwrap();
    set_stamp(&path, time);
    let replacement = prepare(&seed, &root.join("third"), 3).unwrap();
    assert_eq!(replacement.cache_misses, 1);
    assert_eq!(fs::read(root.join("third/item")).unwrap(), b"end");
}

#[test]
fn detects_source_mutation_during_materialization() {
    let tmp = tempfile::tempdir().unwrap();
    let path = seed_dir(tmp.path(), b"first").join("item");
    let file = File::open(&path).unwrap();
    let before = Version::read(&file).unwrap();
    fs::write(&path, "changed").unwrap();
    assert!(verify(&file, &path, before).is_err());
}

#[test]
fn cached_path_does_not_bypass_hard_link_check() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let seed = seed_dir(root, b"old");
    prepare(&seed, &root.join("first"), 3).unwrap();
    fs::hard_link(seed.join("item"), root.join("alias")).unwrap();
    assert!(prepare(&seed, &root.join("bad"), 3).is_err());
}

#[cfg(unix)]
#[test]
fn replacing_cached_file_with_symlink_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let seed = seed_dir(root, b"old");
    prepare(&seed, &root.join("first"), 3).unwrap();
    fs::rename(seed.join("item"), root.join("other")).unwrap();
    std::os::unix::fs::symlink(root.join("other"), seed.join("item")).unwrap();
    assert!(prepare(&seed, &root.join("bad"), 3).is_err());
    assert!(!root.join("bad/item").exists());
}

#[test]
fn native_clone_or_fallback_uses_private_files_and_reports_actual_strategy() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let len = MIN_CLONE + 17;
    let payload = vec![33; len as usize];
    let seed = seed_dir(root, &payload);
    let first = prepare(&seed, &root.join("first"), len).unwrap();
    assert_eq!(first.cloned_files + first.copied_files, 1);
    assert_eq!(first.source_bytes_read, len * first.copied_files as u64);
    assert_eq!(fs::read(root.join("first/item")).unwrap(), payload);
    fs::write(root.join("first/item"), "edited").unwrap();
    let second = prepare(&seed, &root.join("second"), len).unwrap();
    assert_eq!(
        second.cloned_files + second.cache_hits + second.copied_files,
        1
    );
    assert_eq!(fs::read(root.join("second/item")).unwrap(), payload);
    assert_eq!(fs::read(seed.join("item")).unwrap(), payload);
}
