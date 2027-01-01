//! Content-addressed, bounded workspace and artifact transfer.
//! Only regular files are transferred. Paths always use '/' on the wire.
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

const MAX_BYTES: usize = 24 * 1024 * 1024;
const MAX_FILES: usize = 16_384;
const MAX_NAMES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub id: String,
    files: Vec<Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    executable: bool,
    data: String,
}

type Result<T> = std::result::Result<T, String>;

fn at(name: &str) -> impl FnOnce(io::Error) -> String + '_ {
    move |e| format!("workspace {name}: {e}")
}

fn private(name: &str) -> bool {
    let s = name.to_ascii_lowercase();
    matches!(
        s.as_str(),
        ".git"
            | ".hg"
            | ".svn"
            | ".ssh"
            | ".gnupg"
            | ".kube"
            | ".aws"
            | ".azure"
            | ".docker"
            | ".npmrc"
            | ".pypirc"
            | ".netrc"
            | "_netrc"
            | ".git-credentials"
            | "credentials"
            | "credentials.json"
            | "credentials.toml"
            | "secrets.json"
            | "secrets.yaml"
            | "secrets.yml"
            | "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
            | ".env"
    ) || s.starts_with(".env.")
        || [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore"]
            .into_iter()
            .any(|suffix| s.ends_with(suffix))
}

fn excluded(name: &str) -> bool {
    private(name)
        || matches!(
            name,
            "node_modules"
                | "target"
                | ".cache"
                | "__pycache__"
                | ".gradle"
                | ".venv"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".next"
        )
}

// Apply the same conservative cross-platform rules on sender and receiver.
fn path_ok(path: &str) -> Result<()> {
    if path.len() > 1024 || path.split('/').count() > 64 {
        return Err("workspace path exceeds limits".into());
    }
    for part in path.split('/') {
        let base = part
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        let device = matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].into_iter().any(|prefix| {
            base.strip_prefix(prefix).is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
        if part.is_empty()
            || part.len() > 255
            || part.ends_with(['.', ' '])
            || part.contains(['\\', ':', '*', '?', '"', '|', '<', '>'])
            || part.chars().any(char::is_control)
            || device
            || private(part)
        {
            return Err(format!("unsupported or private workspace path {path:?}"));
        }
    }
    Ok(())
}

fn digest(files: &[Entry]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"orch-snapshot-v1\0");
    for f in files {
        hash.update((f.path.len() as u64).to_be_bytes());
        hash.update(f.path.as_bytes());
        hash.update([f.executable as u8]);
        hash.update((f.data.len() as u64).to_be_bytes());
        hash.update(f.data.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

impl Snapshot {
    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

pub fn validate(snapshot: &Snapshot) -> Result<()> {
    if snapshot.files.len() > MAX_FILES || snapshot.id.len() != 64 {
        return Err("invalid snapshot header".into());
    }
    let mut names = BTreeMap::new();
    let mut prev = None;
    let mut total = 0;
    let mut name_bytes = 0;
    for file in &snapshot.files {
        let path = file.path.as_str();
        path_ok(path)?;
        if prev.is_some_and(|p: &str| p >= path) {
            return Err("snapshot paths must be unique and sorted".into());
        }
        prev = Some(path);
        name_bytes += path.len();
        if name_bytes > MAX_NAMES || file.data.len() > MAX_BYTES.div_ceil(3) * 4 {
            return Err("snapshot exceeds transfer limits".into());
        }
        // Remember both files and parent directories to catch A/x vs a/y and x vs x/y.
        for end in path.match_indices('/').map(|(i, _)| i).chain([path.len()]) {
            let name = &path[..end];
            let key = name.nfc().collect::<String>().to_uppercase();
            let is_file = end == path.len();
            if let Some(old) = names.insert(key, (name, is_file))
                && old != (name, is_file)
            {
                return Err(format!("conflicting snapshot path {path:?}"));
            }
        }
        total += STANDARD
            .decode(&file.data)
            .map_err(|_| format!("bad encoding: {path}"))?
            .len();
        if total > MAX_BYTES {
            return Err("snapshot exceeds 24 MiB".into());
        }
    }
    if digest(&snapshot.files) != snapshot.id {
        return Err("snapshot ID mismatch".into());
    }
    Ok(())
}

/// The caller must own the empty destination exclusively until this returns.
/// Discard the directory on I/O failure. Validation precedes all writes.
pub fn materialize(snapshot: &Snapshot, root: &Path) -> Result<()> {
    validate(snapshot)?;
    let dir = open_root(root)?;
    if dir.entries().map_err(at("destination"))?.next().is_some() {
        return Err("workspace destination is not empty".into());
    }
    for entry in &snapshot.files {
        let path = Path::new(&entry.path);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            dir.create_dir_all(parent).map_err(at(&entry.path))?;
        }
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        let f = dir.open_with(path, &options).map_err(at(&entry.path))?;
        let mut f = f.into_std();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(if entry.executable {
                0o700
            } else {
                0o600
            }))
            .map_err(at(&entry.path))?;
        }
        f.write_all(&STANDARD.decode(&entry.data).map_err(|e| e.to_string())?)
            .map_err(at(&entry.path))?;
    }
    Ok(())
}

fn reject_link(m: &fs::Metadata, path: &Path) -> Result<()> {
    #[cfg(windows)]
    let reparse = std::os::windows::fs::MetadataExt::file_attributes(m) & 0x400 != 0;
    #[cfg(not(windows))]
    let reparse = false;
    if m.is_symlink() || reparse {
        return Err(format!(
            "workspace links are not supported: {}",
            path.display()
        ));
    }
    Ok(())
}

fn open_root(root: &Path) -> Result<Dir> {
    let meta = fs::symlink_metadata(root).map_err(at("root"))?;
    reject_link(&meta, root)?;
    Dir::open_ambient_dir(root, ambient_authority()).map_err(at("root"))
}

// Check every path component, including directories supplied as artifact roots.
fn inspect(root: &Path, name: &str) -> Result<Option<fs::Metadata>> {
    path_ok(name)?;
    let mut path = root.to_path_buf();
    let mut found = None;
    for part in name.split('/') {
        path.push(part);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(at(name)(e)),
        };
        reject_link(&meta, &path)?;
        found = Some(meta);
    }
    Ok(found)
}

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

// Read Git's paths and executable bits, never index blobs. The working tree is
// authoritative for local changes, including deletions and untracked files.
fn git_manifest(root: &Path) -> Result<Manifest> {
    let mut child = Command::new("git")
        .current_dir(root)
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-z",
            "--stage",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(at("git ls-files"))?;
    let mut buffer = Vec::new();
    let max = (MAX_NAMES + MAX_FILES * 96) as u64;
    let result = child
        .stdout
        .take()
        .ok_or("missing git output")?
        .take(max + 1)
        .read_to_end(&mut buffer);
    if result.is_err() || buffer.len() as u64 > max {
        let _ = child.kill();
    }
    let status = child.wait().map_err(at("git ls-files"))?;
    result.map_err(at("git ls-files"))?;
    if buffer.len() as u64 > max {
        return Err("git file list exceeds limits".into());
    }
    if !status.success() {
        return Err(format!("git ls-files failed: {status}"));
    }

    let mut manifest = Manifest::default();
    for record in buffer.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let text = std::str::from_utf8(record).map_err(|_| "workspace path is not UTF-8")?;
        let (mode, path) = match text.split_once('\t') {
            None => ("", text),
            Some((stage, path)) => {
                let mut parts = stage.split(' ');
                let mode = parts.next().unwrap_or("");
                if parts.nth(1) != Some("0") {
                    return Err(format!("unmerged git entry: {path}"));
                }
                (mode, path)
            }
        };
        if path.split('/').any(excluded) {
            continue;
        }
        if !matches!(mode, "" | "100644" | "100755") || path.ends_with('/') {
            return Err(format!(
                "unsupported submodule, nested repository or link: {path}"
            ));
        }
        manifest.add(path, mode == "100755")?;
    }
    Ok(manifest)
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

#[cfg(test)]
mod tests;
