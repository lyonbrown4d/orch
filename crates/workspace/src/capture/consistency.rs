//! Exercise edits between enumeration and packing without racing a background writer.
use super::{Selection, open_root, pack};
use std::{fs, path::Path, process::Command};
use tempfile::tempdir;

fn git(root: &Path, args: &[&str]) {
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn new_files_invalidate_the_scan_but_exclusions_do_not() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let dir = open_root(root).unwrap();
    let selection = Selection::Directory;
    fs::write(root.join("main"), "source").unwrap();
    let initial = selection.scan(root, &dir).unwrap();
    fs::write(root.join(".env"), "excluded").unwrap();
    fs::create_dir(root.join("target")).unwrap();
    fs::write(root.join("target/object"), "excluded").unwrap();
    assert_eq!(
        pack(root, &dir, &selection, initial).unwrap().file_count(),
        1
    );

    let initial = selection.scan(root, &dir).unwrap();
    fs::write(root.join("module"), "new").unwrap();
    assert!(
        pack(root, &dir, &selection, initial)
            .unwrap_err()
            .contains("workspace changed")
    );
}

#[test]
fn git_rechecks_untracked_files_and_restored_tracked_files() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    fs::write(root.join("source"), "tracked").unwrap();
    git(root, &["add", "-f", "--", "source"]);
    fs::remove_file(root.join("source")).unwrap();
    let dir = open_root(root).unwrap();
    let selection = Selection::Git;
    for name in ["source", "another"] {
        let initial = selection.scan(root, &dir).unwrap();
        fs::write(root.join(name), "added").unwrap();
        assert!(
            pack(root, &dir, &selection, initial)
                .unwrap_err()
                .contains("workspace changed")
        );
    }
}

#[test]
fn executable_bit_changes_invalidate_the_scan() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    fs::write(root.join("script"), "echo hello").unwrap();
    git(root, &["add", "--chmod=-x", "-f", "--", "script"]);
    let dir = open_root(root).unwrap();
    let selection = Selection::Git;
    let initial = selection.scan(root, &dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("script"), fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(not(unix))]
    git(root, &["update-index", "--chmod=+x", "script"]);
    assert!(
        pack(root, &dir, &selection, initial)
            .unwrap_err()
            .contains("workspace changed")
    );
    assert!(selection.snapshot(root).unwrap().files[0].executable);
}
