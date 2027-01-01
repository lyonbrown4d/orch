//! Enumerate eligible inputs and build a bounded, deterministic snapshot.
mod git;
use super::{
    Entry, MAX_BYTES, MAX_FILES, MAX_NAMES, Result, Snapshot, at, digest,
    paths::{excluded, inspect, open_root, path_ok, private},
    validate,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cap_std::fs::Dir;
use git::git_manifest;
use std::{collections::BTreeMap, io::Read, path::Path};

#[derive(Default)]
struct Manifest {
    names: BTreeMap<String, bool>,
    name_bytes: usize,
}

impl Manifest {
    fn add(&mut self, path: &str, executable: bool) -> Result<()> {
        path_ok(path)?;
        if self.names.insert(path.to_owned(), executable).is_none() {
            self.name_bytes += path.len();
            if self.names.len() > MAX_FILES || self.name_bytes > MAX_NAMES {
                return Err("workspace file list exceeds limits".into());
            }
        }
        Ok(())
    }

    fn walk(&mut self, root: &Path, dir: &Dir, path: &str, artifact: bool) -> Result<()> {
        if !path.is_empty() {
            let meta = inspect(root, path)?.ok_or_else(|| format!("missing file: {path}"))?;
            if meta.is_file() {
                return self.add(path, false);
            }
            if !meta.is_dir() {
                return Err(format!("not a regular file: {path}"));
            }
            if dir.symlink_metadata(Path::new(path).join(".git")).is_ok() {
                return Err(format!("nested repository at {path}"));
            }
        }
        let entries = if path.is_empty() {
            dir.entries()
        } else {
            dir.read_dir(path)
        }
        .map_err(at(path))?;
        for entry in entries {
            let part = entry
                .map_err(at(path))?
                .file_name()
                .into_string()
                .map_err(|_| "workspace path is not UTF-8")?;
            if private(&part) || (!artifact && excluded(&part)) {
                continue;
            }
            let next = if path.is_empty() {
                part
            } else {
                format!("{path}/{part}")
            };
            self.walk(root, dir, &next, artifact)?;
        }
        Ok(())
    }
}

fn pack(root: &Path, dir: &Dir, manifest: Manifest, allow_deleted: bool) -> Result<Snapshot> {
    let mut files = Vec::new();
    let mut stamps = BTreeMap::new();
    let mut remaining = MAX_BYTES;
    for (path, git_exec) in manifest.names {
        let Some(before) = inspect(root, &path)? else {
            if allow_deleted {
                continue;
            }
            return Err(format!("missing artifact: {path}"));
        };
        if !before.is_file() || before.len() > remaining as u64 {
            return Err(format!(
                "not a regular file or workspace exceeds 24 MiB: {path}"
            ));
        }
        let file = dir.open(&path).map_err(at(&path))?.into_std();
        let opened = file.metadata().map_err(at(&path))?;
        if !opened.is_file() {
            return Err(format!("not a regular file: {path}"));
        }
        #[cfg(windows)]
        if winapi_util::file::information(&file)
            .map_err(at(&path))?
            .number_of_links()
            != 1
        {
            return Err(format!("unsupported hard link: {path}"));
        }
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::MetadataExt;
            if opened.nlink() != 1 {
                return Err(format!("unsupported hard link: {path}"));
            }
            let _ = git_exec;
            opened.mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = git_exec;

        let changed = || format!("workspace changed while capturing {path}, retry");
        let stamp = (before.len(), before.modified().map_err(at(&path))?);
        if stamp != (opened.len(), opened.modified().map_err(at(&path))?) {
            return Err(changed());
        }
        let mut bytes = Vec::with_capacity(before.len() as usize);
        file.take(remaining as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(at(&path))?;
        if bytes.len() as u64 != before.len() {
            return Err(changed());
        }
        if bytes.starts_with(b"version https://git-lfs.github.com/spec/v1") {
            return Err(format!("unresolved Git LFS pointer: {path}"));
        }
        remaining -= bytes.len();
        stamps.insert(path.clone(), stamp);
        files.push(Entry {
            path,
            executable,
            data: STANDARD.encode(bytes),
        });
    }
    for (path, stamp) in stamps {
        let meta = inspect(root, &path)?.ok_or_else(|| format!("workspace changed: {path}"))?;
        if stamp != (meta.len(), meta.modified().map_err(at(&path))?) {
            return Err(format!("workspace changed while capturing {path}, retry"));
        }
    }
    let snapshot = Snapshot {
        id: digest(&files),
        files,
    };
    validate(&snapshot)?;
    Ok(snapshot)
}

/// Snapshot uncommitted edits and non-ignored new files, or a plain directory.
/// A failed Git invocation never falls back to uploading ignored content.
pub fn capture(root: &Path) -> Result<Snapshot> {
    let dir = open_root(root)?;
    let absolute = root.canonicalize().map_err(at("root"))?;
    for parent in absolute.ancestors() {
        if parent
            .join(".git")
            .try_exists()
            .map_err(at("git detection"))?
        {
            return pack(root, &dir, git_manifest(root)?, true);
        }
    }
    let mut manifest = Manifest::default();
    manifest.walk(root, &dir, "", false)?;
    pack(root, &dir, manifest, false)
}

/// Select only explicitly requested artifact files or directory trees.
/// Paths are workspace-relative and literal, never glob expressions.
pub fn artifacts(root: &Path, paths: &[String]) -> Result<Snapshot> {
    let dir = open_root(root)?;
    let mut manifest = Manifest::default();
    for path in paths {
        path_ok(path)?;
        manifest.walk(root, &dir, path, true)?;
    }
    pack(root, &dir, manifest, false)
}
