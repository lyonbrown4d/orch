//! Content-addressed, bounded workspace and artifact transfer.
//! Only regular files are transferred. Paths always use '/' on the wire.

mod capture;
mod paths;
mod transfer;
pub use transfer::{Transfer, TransferError, valid_blob_id};

pub use capture::{artifacts, capture};
use paths::{open_root, path_ok};

use base64::{Engine, engine::general_purpose::STANDARD};
use cap_std::fs::OpenOptions;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::fs;
use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::Path,
};
use unicode_normalization::UnicodeNormalization;

pub const MAX_BYTES: usize = 24 * 1024 * 1024;
pub const MAX_FILES: usize = 16_384;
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

    /// Raw file bytes in a validated snapshot, without decoding the payload again.
    pub fn byte_count(&self) -> usize {
        self.files
            .iter()
            .map(|file| {
                let len = file.data.len();
                let padding = len - file.data.trim_end_matches('=').len();
                base64::decoded_len_estimate(len).saturating_sub(padding)
            })
            .sum()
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

#[cfg(test)]
mod tests;
