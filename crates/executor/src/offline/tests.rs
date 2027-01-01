use super::*;
use std::collections::BTreeMap;

#[test]
#[cfg(windows)]
fn cargo_temp_is_private_and_does_not_overwrite_existing_configuration() {
    let base = tempfile::tempdir().unwrap();
    cargo_temp(base.path()).unwrap();
    let file = base.path().join("cargo/config.toml");
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .contains("relative = true")
    );
    fs::write(&file, "user").unwrap();
    assert!(cargo_temp(base.path()).is_err());
    assert_eq!(fs::read_to_string(file).unwrap(), "user");
}

#[test]
fn offline_settings_use_separate_paths_per_execution() {
    let a = environment(Path::new("a"))
        .unwrap()
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let b = environment(Path::new("b"))
        .unwrap()
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    assert_eq!(a["GOPROXY"], "off");
    assert_eq!(a["GOTOOLCHAIN"], "local");
    assert_eq!(a["CARGO_NET_OFFLINE"], "true");
    assert_eq!(a["GOTMPDIR"], "a");
    assert_eq!(b["GOTMPDIR"], "b");
    assert_eq!(a["npm_config_offline"], "true");
    for var in [
        "CARGO_HOME",
        "GOPATH",
        "GOMODCACHE",
        "GOCACHE",
        "npm_config_cache",
        "XDG_CACHE_HOME",
    ] {
        assert!(Path::new(&a[var]).starts_with("a"));
        assert!(Path::new(&b[var]).starts_with("b"));
    }
}

#[test]
fn only_matching_seeds_are_copied_and_jobs_cannot_modify_the_originals() {
    let base = tempfile::tempdir().unwrap();
    let dir = directory(base.path()).unwrap();
    let [seed, root, one, two] = ["cache", "work", "one", "two"].map(|s| {
        let dir = dir.join(s);
        fs::create_dir(&dir).unwrap();
        dir
    });
    let cancel = AtomicBool::new(false);
    for (tool, lock, source, target) in [
        (
            "rust",
            "Cargo.lock",
            "registry/index",
            "cargo/registry/index",
        ),
        (
            "go",
            "go.sum",
            "cache/download",
            "go/pkg/mod/cache/download",
        ),
        ("node", "package-lock.json", "_cacache", "npm/_cacache"),
    ] {
        let key = format!("{:x}", Sha256::digest(lock.as_bytes()));
        let deps = seed.join(tool).join(&key).join(source);
        fs::create_dir_all(&deps).unwrap();
        fs::write(deps.join("item"), "seeded").unwrap();
        fs::write(
            seed.join(tool).join(key).join("credentials"),
            "not for jobs",
        )
        .unwrap();
        fs::write(root.join(lock), lock).unwrap();
        prepare(&seed, &root, &one, &[], &cancel).unwrap();
        assert_eq!(fs::read(one.join(target).join("item")).unwrap(), b"seeded");
        fs::write(one.join(target).join("item"), "private edit").unwrap();
        assert_eq!(fs::read(deps.join("item")).unwrap(), b"seeded");
        fs::write(root.join(lock), "different").unwrap();
        prepare(&seed, &root, &two, &[], &cancel).unwrap();
        assert!(!two.join(target).exists());
    }
}

#[test]
fn rejects_writable_overlap_and_toolchain_mounts() {
    let base = tempfile::tempdir().unwrap();
    let dir = directory(base.path()).unwrap();
    let [seed, root, home] = ["cache", "work", "home"].map(|s| {
        let path = dir.join(s);
        fs::create_dir(&path).unwrap();
        path
    });
    let cancel = AtomicBool::new(false);
    for path in [&dir, &root, &home] {
        assert!(prepare(path, &root, &home, &[], &cancel).is_err());
    }
    assert!(prepare(&seed, &root, &home, &[utf8(&dir).unwrap()], &cancel).is_err());
}

#[test]
fn rejects_private_files_links_and_excessive_payloads() {
    let base = tempfile::tempdir().unwrap();
    let dir = directory(base.path()).unwrap();
    let seed = dir.join("cache");
    fs::create_dir(&seed).unwrap();
    let copy = |target: &str| {
        copy_tree(
            &seed,
            &dir.join(target),
            &mut Budget {
                entries: 10,
                bytes: 5,
                stats: reuse::Stats::default(),
            },
            &AtomicBool::new(false),
        )
    };
    fs::write(seed.join(".npmrc"), "token").unwrap();
    assert!(copy("a").is_err());
    fs::remove_file(seed.join(".npmrc")).unwrap();
    fs::write(seed.join("item"), "larger").unwrap();
    assert!(copy("b").is_err());
    fs::write(seed.join("item"), "data").unwrap();
    fs::hard_link(seed.join("item"), dir.join("other")).unwrap();
    assert!(copy("c").is_err());
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_seed_subtrees() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path();
    std::os::unix::fs::symlink(root, root.join("rust")).unwrap();
    assert!(subtree(root, Path::new("rust/registry/index")).is_err());
}
