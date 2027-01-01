//! One Raft entry covers the read set and the whole mutation set. Expected
//! values are hashed to avoid shipping large snapshots twice on each change.
use super::{Kv, bounded};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fmt, io};

#[cfg(test)]
mod tests;

const MAX_KEY_BYTES: usize = 4096;
const MAX_VALUE_BYTES: usize = 48 * 1024 * 1024;
const MAX_ITEMS: usize = 16_384;
// Leave room for the append RPC envelope under its 128 MiB body limit.
const MAX_WIRE_BYTES: usize = 120 * 1024 * 1024;
type Expected = Option<[u8; 32]>;
type Changes = Vec<(String, Option<String>)>;

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum CompareExchange {
    Batch {
        checks: Vec<(String, Expected)>,
        writes: Changes,
    },
    // Previously persisted single-key commands must still replay after restart.
    Single {
        key: String,
        expected: Expected,
        value: String,
    },
}

impl fmt::Debug for CompareExchange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (checks, writes) = match self {
            Self::Batch { checks, writes } => (checks.len(), writes.len()),
            Self::Single { .. } => (1, 1),
        };
        f.debug_struct("CompareExchange")
            .field("checks", &checks)
            .field("writes", &writes)
            .finish_non_exhaustive()
    }
}

pub(super) fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn validate(entries: &Changes) -> Result<(), String> {
    if entries.len() > MAX_ITEMS {
        return Err("too many keys in Raft transaction".into());
    }
    let mut keys = HashSet::with_capacity(entries.len());
    for (key, _) in entries {
        if key.len() > MAX_KEY_BYTES {
            return Err("Raft key exceeds storage limit".into());
        }
        if !keys.insert(key.as_str()) {
            return Err("duplicate key in Raft transaction".into());
        }
    }
    Ok(())
}

// Count encoded bytes without allocating a second copy of the payload.
struct WireBudget(usize);

impl io::Write for WireBudget {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(buf.len())
            .ok_or_else(|| io::Error::other("Raft transaction exceeds RPC limit"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl CompareExchange {
    fn prepare(checks: Changes, writes: Changes) -> Result<Self, String> {
        validate(&checks)?;
        validate(&writes)?;
        let mut remaining = MAX_VALUE_BYTES;
        for value in writes.iter().filter_map(|(_, value)| value.as_ref()) {
            remaining = remaining
                .checked_sub(value.len())
                .ok_or("Raft values exceed storage limit")?;
        }
        let checks = checks
            .into_iter()
            .map(|(key, value)| (key, value.as_deref().map(digest)))
            .collect();
        let cmd = Self::Batch { checks, writes };
        serde_json::to_writer(WireBudget(MAX_WIRE_BYTES), &cmd).map_err(|e| e.to_string())?;
        Ok(cmd)
    }
}

impl Kv {
    /// Commit all writes only if every expected value matches at apply time.
    /// None means absent in checks and delete in writes. A key may appear once
    /// in each set. Unchecked writes are unconditional. A timeout may indicate
    /// that the reply was lost after committing, so re-read before retrying.
    pub async fn compare_and_swap(
        &self,
        checks: Vec<(String, Option<String>)>,
        writes: Vec<(String, Option<String>)>,
    ) -> Result<bool, String> {
        let cmd = tokio::task::spawn_blocking(move || CompareExchange::prepare(checks, writes))
            .await
            .map_err(|e| e.to_string())??;
        Ok(bounded(self.0.raft.client_write(cmd)).await?.data)
    }

    /// A timeout is indeterminate. Re-read the key before issuing another mutation.
    pub async fn replace(
        &self,
        key: &str,
        expected: Option<String>,
        value: String,
    ) -> Result<bool, String> {
        self.compare_and_swap(
            vec![(key.to_owned(), expected)],
            vec![(key.to_owned(), Some(value))],
        )
        .await
    }

    /// Remove an entry only if it still has the supplied value.
    pub async fn delete(&self, key: &str, expected: String) -> Result<bool, String> {
        self.compare_and_swap(
            vec![(key.to_owned(), Some(expected))],
            vec![(key.to_owned(), None)],
        )
        .await
    }

    /// Return at most limit entries in lexicographic key order. The cursor is
    /// the full last key of the previous page (exclusive). Each page is a
    /// separate linearizable read. Check values again in a CAS before GC.
    pub async fn scan_prefix(
        &self,
        prefix: &str,
        start_after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, String)>, String> {
        bounded(self.0.raft.ensure_linearizable()).await?;
        self.0
            .store
            .scan(prefix.to_owned(), start_after.map(str::to_owned), limit)
            .await
    }
}
