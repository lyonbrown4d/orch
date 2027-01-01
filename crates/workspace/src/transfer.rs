//! Wire-only file references. The canonical snapshot hash still binds every
//! path, mode and byte, independently of the cache used during transport.
use super::{Entry, MAX_BYTES, MAX_FILES, MAX_NAMES, Snapshot, validate};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transfer {
    pub id: String,
    files: Vec<FileRef>,
    pub blobs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRef {
    path: String,
    executable: bool,
    blob: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TransferError {
    Missing,
    Invalid(String),
}

pub fn valid_blob_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn digest(data: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"orch-blob-v1\0");
    hash.update(data.as_bytes());
    format!("{:x}", hash.finalize())
}

impl From<&Snapshot> for Transfer {
    fn from(snapshot: &Snapshot) -> Self {
        Self::select(snapshot, |_| true)
    }
}

impl Transfer {
    pub fn references(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|f| f.blob.as_str())
    }

    pub fn select(snapshot: &Snapshot, include: impl Fn(&str) -> bool) -> Self {
        let mut blobs = BTreeMap::new();
        let files = snapshot
            .files
            .iter()
            .map(|entry| {
                let blob = digest(&entry.data);
                if include(&blob) {
                    blobs
                        .entry(blob.clone())
                        .or_insert_with(|| entry.data.clone());
                }
                FileRef {
                    path: entry.path.clone(),
                    executable: entry.executable,
                    blob,
                }
            })
            .collect();
        Self {
            id: snapshot.id.clone(),
            files,
            blobs,
        }
    }

    /// Raw bytes sent, counting repeated data just once.
    pub fn uploaded_bytes(&self) -> usize {
        self.blobs
            .values()
            .map(|s| {
                base64::decoded_len_estimate(s.len())
                    .saturating_sub(s.len() - s.trim_end_matches('=').len())
            })
            .sum()
    }

    /// Resolve references only from trusted, previously validated entries.
    /// Bound *expanded* size before copying any repeated content.
    pub fn resolve(
        &self,
        lookup: impl Fn(&str) -> Option<Arc<str>>,
    ) -> Result<Snapshot, TransferError> {
        use TransferError::{Invalid, Missing};
        if self.files.len() > MAX_FILES
            || self.blobs.len() > self.files.len()
            || !valid_blob_id(&self.id)
        {
            return Err(Invalid("invalid snapshot manifest".into()));
        }
        let referenced: BTreeSet<_> = self.files.iter().map(|f| &f.blob).collect();
        if referenced.iter().any(|id| !valid_blob_id(id))
            || self
                .blobs
                .iter()
                .any(|(id, data)| !referenced.contains(id) || digest(data) != *id)
        {
            return Err(Invalid("unexpected blob or digest mismatch".into()));
        }
        let mut names = 0;
        let mut encoded = 0;
        let mut files = Vec::with_capacity(self.files.len());
        for file in &self.files {
            let pin;
            let data = if let Some(data) = self.blobs.get(&file.blob) {
                data.as_str()
            } else {
                pin = lookup(&file.blob).ok_or(Missing)?;
                pin.as_ref()
            };
            names += file.path.len();
            encoded += data.len();
            // Each independently encoded file can contribute up to two padded bytes.
            if names > MAX_NAMES || encoded > (MAX_BYTES + 2 * MAX_FILES).div_ceil(3) * 4 {
                return Err(Invalid("expanded snapshot exceeds transfer limits".into()));
            }
            files.push(Entry {
                path: file.path.clone(),
                executable: file.executable,
                data: data.to_owned(),
            });
        }
        let snapshot = Snapshot {
            id: self.id.clone(),
            files,
        };
        validate(&snapshot).map_err(Invalid)?;
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> Snapshot {
        let dir = tempfile::tempdir().unwrap();
        for path in ["a", "b"] {
            std::fs::write(dir.path().join(path), b"abc!").unwrap();
        }
        crate::capture(dir.path()).unwrap()
    }

    #[test]
    fn duplicate_contents_cross_the_wire_once() {
        let snapshot = pair();
        let mut transfer = Transfer::from(&snapshot);
        assert_eq!(transfer.blobs.len(), 1);
        assert_eq!(transfer.uploaded_bytes(), 4);
        let full = transfer.resolve(|_| None).unwrap();
        assert_eq!(full.file_count(), 2);
        assert_eq!(full.byte_count(), 8);
        let (id, data) = transfer.blobs.pop_first().unwrap();
        assert_eq!(
            transfer.resolve(|_| None).unwrap_err(),
            TransferError::Missing
        );
        assert_eq!(
            transfer
                .resolve(|key| (key == id).then(|| Arc::from(data.as_str())))
                .unwrap()
                .id,
            snapshot.id
        );
    }

    #[test]
    fn manifest_and_blob_mutation_are_rejected() {
        let transfer = Transfer::from(&pair());
        let mut altered = transfer.clone();
        altered.files[0].executable ^= true;
        assert!(altered.resolve(|_| None).is_err());
        let mut altered = transfer.clone();
        altered.files[0].path = "../a".into();
        assert!(altered.resolve(|_| None).is_err());
        let mut altered = transfer.clone();
        altered.blobs.insert(digest(""), String::new());
        assert!(altered.resolve(|_| None).is_err());
        let mut altered = transfer;
        altered.blobs.values_mut().next().unwrap().clear();
        assert!(altered.resolve(|_| None).is_err());
    }

    #[test]
    fn duplicate_reference_expansion_is_bounded() {
        let mut transfer = Transfer::from(&pair());
        transfer.blobs.clear();
        transfer.files = vec![transfer.files[0].clone(); MAX_FILES];
        let data: Arc<str> = "a".repeat(128 * 1024).into();
        let err = transfer.resolve(|_| Some(data.clone())).unwrap_err();
        assert_eq!(
            err,
            TransferError::Invalid("expanded snapshot exceeds transfer limits".into())
        );
    }
}
