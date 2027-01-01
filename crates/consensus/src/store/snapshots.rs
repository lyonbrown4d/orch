//! Capture committed values, membership and applied index in one redb transaction.
use super::{DATA, DbResult, META, Meta, StorageResult, Store, Types, put, read};
use openraft::{RaftSnapshotBuilder, Snapshot};
use redb::{ReadableTable, WriteTransaction};
use std::{collections::BTreeMap, io::Cursor};
pub(super) fn snapshot(meta: Meta, data: Vec<u8>) -> Snapshot<Types> {
    Snapshot {
        meta,
        snapshot: Box::new(Cursor::new(data)),
    }
}

pub(super) fn save_snapshot(tx: &WriteTransaction, meta: &Meta, bytes: &[u8]) -> DbResult<()> {
    put(tx, "snapshot_meta", meta)?;
    tx.open_table(META)?.insert("snapshot_data", bytes)?;
    Ok(())
}

impl RaftSnapshotBuilder<Types> for Store {
    async fn build_snapshot(&mut self) -> StorageResult<Snapshot<Types>> {
        self.write(|tx| {
            let table = tx.open_table(META)?;
            let meta = Meta {
                last_log_id: read(&table, "applied")?,
                last_membership: read(&table, "membership")?.unwrap_or_default(),
                snapshot_id: uuid::Uuid::new_v4().to_string(),
            };
            drop(table);
            let mut map = BTreeMap::new();
            for row in tx.open_table(DATA)?.iter()? {
                let (key, value) = row?;
                map.insert(key.value().to_owned(), value.value().to_owned());
            }
            let bytes = serde_json::to_vec(&map)?;
            save_snapshot(tx, &meta, &bytes)?;
            Ok(snapshot(meta, bytes))
        })
        .await
    }
}
