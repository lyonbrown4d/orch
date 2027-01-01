use super::{Entry, Snapshot, artifacts, capture, digest, materialize, validate};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{fs, process::Command};
use tempfile::tempdir;

fn constructed(paths: &[&str]) -> Snapshot {
    let files: Vec<_> = paths
        .iter()
        .map(|p| Entry {
            path: p.to_string(),
            executable: false,
            data: STANDARD.encode("demo"),
        })
        .collect();
    Snapshot {
        id: digest(&files),
        files,
    }
}

#[test]
fn invalid_snapshots_do_not_write_any_files() {
    for paths in [
        &["../escape"][..],
        &["/absolute"],
        &["C:/file"],
        &["folder\\..\\file"],
        &["file:stream"],
        &["aux.log"],
        &["a/./file"],
        &["folder/../outside"],
        &["a//b"],
        &[".ssh/config"],
        &["a", "a"],
        &["a", "a/b"],
        &["A/b", "a/c"],
        &["X", "x"],
        &["b", "a"],
        &["a", "b/.env.local"],
        &["e\u{301}", "é"],
    ] {
        let dest = tempdir().unwrap();
        let snap = constructed(paths);
        assert!(materialize(&snap, dest.path()).is_err(), "{paths:?}");
        assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 0);
    }
}

#[test]
fn id_binds_content_path_and_mode() {
    let snapshot = constructed(&["a"]);
    validate(&snapshot).unwrap();
    for i in 0..3 {
        let mut copy = snapshot.clone();
        match i {
            0 => copy.files[0].executable = true,
            1 => copy.files[0].path = "b".into(),
            _ => copy.files[0].data = STANDARD.encode("different"),
        }
        assert!(validate(&copy).is_err());
    }
}

#[test]
fn byte_count_excludes_base64_padding_and_file_names() {
    let temp = tempdir().unwrap();
    for size in 0..=4 {
        fs::write(temp.path().join(format!("file-{size}")), vec![0; size]).unwrap();
    }
    assert_eq!(capture(temp.path()).unwrap().byte_count(), 10);
}

#[test]
fn plain_folder_roundtrip_and_explicit_artifacts() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("target")).unwrap();
    fs::write(root.join("src/binary"), [0, 255, 7]).unwrap();
    fs::write(root.join("src/.env.local"), "private").unwrap();
    fs::write(root.join("target/result"), "report").unwrap();
    let snap = capture(root).unwrap();
    assert_eq!(snap.file_count(), 1);
    assert_eq!(snap.id, capture(root).unwrap().id);
    let dest = tempdir().unwrap();
    materialize(&snap, dest.path()).unwrap();
    assert_eq!(
        fs::read(dest.path().join("src/binary")).unwrap(),
        [0, 255, 7]
    );
    assert!(materialize(&snap, dest.path()).is_err());

    let output = artifacts(root, &["target".into()]).unwrap();
    assert_eq!(output.file_count(), 1);
    assert_eq!(output.files[0].path, "target/result");
    assert_eq!(artifacts(root, &[]).unwrap().file_count(), 0);
    assert!(artifacts(root, &["../other".into()]).is_err());
    assert!(artifacts(root, &["src/.env.local".into()]).is_err());
}

#[test]
fn git_snapshot_uses_working_copy() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["init", "-q"]);
    for path in ["file", "deleted", "secret.pem"] {
        fs::write(root.join(path), "old").unwrap();
    }
    git(&["add", "-f", "--", "file", "deleted", "secret.pem"]);
    fs::remove_file(root.join("deleted")).unwrap();
    fs::write(root.join("file"), "new").unwrap();
    fs::write(root.join(".gitignore"), "cache\n").unwrap();
    fs::write(root.join("cache"), "skip").unwrap();
    fs::write(root.join("untracked"), "include").unwrap();
    let snapshot = capture(root).unwrap();
    let paths: Vec<_> = snapshot.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, [".gitignore", "file", "untracked"]);
    assert_eq!(snapshot.files[1].data, STANDARD.encode("new"));
}

#[cfg(unix)]
#[test]
fn links_to_other_paths_are_refused() {
    let temp = tempdir().unwrap();
    let other = tempdir().unwrap();
    fs::write(other.path().join("file"), "secret").unwrap();
    std::os::unix::fs::symlink(other.path(), temp.path().join("link")).unwrap();
    assert!(capture(temp.path()).is_err());
    assert!(artifacts(temp.path(), &["link/file".into()]).is_err());
}

#[test]
fn hard_links_are_not_artifacts() {
    let root = tempdir().unwrap();
    let other = tempdir().unwrap();
    fs::write(other.path().join("secret"), "private").unwrap();
    fs::hard_link(other.path().join("secret"), root.path().join("report")).unwrap();
    assert!(artifacts(root.path(), &["report".into()]).is_err());
}
