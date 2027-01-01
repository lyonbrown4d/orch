//! All Raft mutations are immediately durable redb transactions. Applied index,
//! membership, and CAS results advance together. No DB work on Tokio's I/O pool.
use super::{Types, digest};
use openraft::{
    BasicNode, Entry, EntryPayload, ErrorSubject, ErrorVerb, LogId, LogState, OptionalSend,
    RaftLogReader, RaftSnapshotBuilder, RaftStorage, Snapshot, SnapshotMeta, StorageError,
    StoredMembership, Vote,
};
use redb::{Database, ReadableTable, TableDefinition, WriteTransaction};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap, fmt::Debug, io::Cursor, ops::RangeBounds, path::PathBuf, sync::Arc,
};

type Id = LogId<u64>;
type Membership = StoredMembership<u64, BasicNode>;
type Meta = SnapshotMeta<u64, BasicNode>;
type StorageResult<T> = Result<T, StorageError<u64>>;
type DbResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("log");
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const DATA: TableDefinition<&str, &str> = TableDefinition::new("values");

#[derive(Clone)]
pub(super) struct Store(Arc<Database>);

fn read<T: DeserializeOwned>(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> DbResult<Option<T>> {
    match table.get(key)? {
        Some(value) => Ok(Some(serde_json::from_slice(value.value())?)),
        None => Ok(None),
    }
}

fn put(tx: &WriteTransaction, key: &str, value: &impl Serialize) -> DbResult<()> {
    tx.open_table(META)?
        .insert(key, serde_json::to_vec(value)?.as_slice())?;
    Ok(())
}

impl Store {
    pub(super) fn open(dir: PathBuf, id: u64, standalone: bool) -> Result<Self, String> {
        let init = || -> DbResult<Self> {
            std::fs::create_dir_all(&dir)?;
            let db = Database::create(dir.join("control.redb"))?;
            let tx = db.begin_write()?;
            tx.open_table(LOG)?;
            tx.open_table(DATA)?;
            let identity = read::<(u64, bool)>(&tx.open_table(META)?, "identity")?;
            if identity.is_some_and(|old| old != (id, standalone)) {
                return Err(
                    "data directory belongs to another Raft node or deployment mode".into(),
                );
            }
            put(&tx, "identity", &(id, standalone))?;
            tx.commit()?;
            Ok(Self(Arc::new(db)))
        };
        init().map_err(|err| format!("open control database at {}: {err}", dir.display()))
    }

    #[allow(
        clippy::result_large_err,
        reason = "OpenRaft storage methods require StorageError by value"
    )]
    async fn run<T: Send + 'static>(
        &self,
        verb: ErrorVerb,
        op: impl FnOnce(&Database) -> DbResult<T> + Send + 'static,
    ) -> StorageResult<T> {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || op(&db))
            .await
            .map_err(std::io::Error::other)
            .and_then(|result| result.map_err(std::io::Error::other))
            .map_err(|e| StorageError::from_io_error(ErrorSubject::Store, verb, e))
    }

    #[allow(
        clippy::result_large_err,
        reason = "OpenRaft storage methods require StorageError by value"
    )]
    async fn write<T: Send + 'static>(
        &self,
        op: impl FnOnce(&WriteTransaction) -> DbResult<T> + Send + 'static,
    ) -> StorageResult<T> {
        self.run(ErrorVerb::Write, move |db| {
            let tx = db.begin_write()?;
            let outcome = op(&tx)?;
            tx.commit()?;
            Ok(outcome)
        })
        .await
    }

    pub(super) async fn value(&self, key: String) -> Result<Option<String>, String> {
        self.run(ErrorVerb::Read, move |db| {
            let values = db.begin_read()?.open_table(DATA)?;
            Ok(values.get(key.as_str())?.map(|v| v.value().to_owned()))
        })
        .await
        .map_err(|err| err.to_string())
    }
}

impl RaftLogReader<Types> for Store {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + OptionalSend>(
        &mut self,
        range: RB,
    ) -> StorageResult<Vec<Entry<Types>>> {
        let bounds = (range.start_bound().cloned(), range.end_bound().cloned());
        self.run(ErrorVerb::Read, move |db| {
            let log = db.begin_read()?.open_table(LOG)?;
            let mut entries = Vec::new();
            for row in log.range::<u64>(bounds)? {
                let (_, bytes) = row?;
                entries.push(serde_json::from_slice(bytes.value())?);
            }
            Ok(entries)
        })
        .await
    }
}

fn snapshot(meta: Meta, data: Vec<u8>) -> Snapshot<Types> {
    Snapshot {
        meta,
        snapshot: Box::new(Cursor::new(data)),
    }
}

fn save_snapshot(tx: &WriteTransaction, meta: &Meta, bytes: &[u8]) -> DbResult<()> {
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

impl RaftStorage<Types> for Store {
    type LogReader = Self;
    type SnapshotBuilder = Self;

    async fn save_vote(&mut self, vote: &Vote<u64>) -> StorageResult<()> {
        let vote = *vote;
        self.write(move |tx| put(tx, "vote", &vote)).await
    }
    async fn read_vote(&mut self) -> StorageResult<Option<Vote<u64>>> {
        self.run(ErrorVerb::Read, |db| {
            read(&db.begin_read()?.open_table(META)?, "vote")
        })
        .await
    }
    async fn save_committed(&mut self, committed: Option<Id>) -> StorageResult<()> {
        self.write(move |tx| put(tx, "committed", &committed)).await
    }
    async fn read_committed(&mut self) -> StorageResult<Option<Id>> {
        self.run(ErrorVerb::Read, |db| {
            Ok(read(&db.begin_read()?.open_table(META)?, "committed")?.unwrap_or_default())
        })
        .await
    }
    async fn get_log_state(&mut self) -> StorageResult<LogState<Types>> {
        self.run(ErrorVerb::Read, |db| {
            let tx = db.begin_read()?;
            let purged = read(&tx.open_table(META)?, "purged")?;
            let last = match tx.open_table(LOG)?.last()? {
                Some((_, entry)) => {
                    Some(serde_json::from_slice::<Entry<Types>>(entry.value())?.log_id)
                }
                None => purged,
            };
            Ok(LogState {
                last_log_id: last,
                last_purged_log_id: purged,
            })
        })
        .await
    }
    async fn get_log_reader(&mut self) -> Self {
        self.clone()
    }
    async fn append_to_log<I>(&mut self, entries: I) -> StorageResult<()>
    where
        I: IntoIterator<Item = Entry<Types>> + OptionalSend,
    {
        let entries: Vec<_> = entries.into_iter().collect();
        self.write(move |tx| {
            let mut log = tx.open_table(LOG)?;
            for entry in entries {
                log.insert(entry.log_id.index, serde_json::to_vec(&entry)?.as_slice())?;
            }
            Ok(())
        })
        .await
    }
    async fn delete_conflict_logs_since(&mut self, id: Id) -> StorageResult<()> {
        self.write(move |tx| {
            tx.open_table(LOG)?
                .retain_in::<u64, _>(id.index.., |_, _| false)?;
            Ok(())
        })
        .await
    }
    async fn purge_logs_upto(&mut self, id: Id) -> StorageResult<()> {
        self.write(move |tx| {
            tx.open_table(LOG)?
                .retain_in::<u64, _>(..=id.index, |_, _| false)?;
            put(tx, "purged", &id)
        })
        .await
    }
    async fn last_applied_state(&mut self) -> StorageResult<(Option<Id>, Membership)> {
        self.run(ErrorVerb::Read, |db| {
            let table = db.begin_read()?.open_table(META)?;
            Ok((
                read(&table, "applied")?,
                read(&table, "membership")?.unwrap_or_default(),
            ))
        })
        .await
    }
    async fn apply_to_state_machine(
        &mut self,
        entries: &[Entry<Types>],
    ) -> StorageResult<Vec<bool>> {
        let entries = entries.to_vec();
        self.write(move |tx| {
            let mut values = tx.open_table(DATA)?;
            let mut results = Vec::with_capacity(entries.len());
            for entry in entries {
                let id = entry.log_id;
                let changed = match entry.payload {
                    EntryPayload::Blank => false,
                    EntryPayload::Membership(m) => {
                        put(tx, "membership", &Membership::new(Some(id), m))?;
                        false
                    }
                    EntryPayload::Normal(cmd) => {
                        let current = values.get(cmd.key.as_str())?.map(|v| digest(v.value()));
                        if current == cmd.expected {
                            values.insert(cmd.key.as_str(), cmd.value.as_str())?;
                            true
                        } else {
                            false
                        }
                    }
                };
                put(tx, "applied", &id)?;
                results.push(changed);
            }
            Ok(results)
        })
        .await
    }
    async fn get_snapshot_builder(&mut self) -> Self {
        self.clone()
    }
    async fn begin_receiving_snapshot(&mut self) -> StorageResult<Box<Cursor<Vec<u8>>>> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }
    async fn install_snapshot(
        &mut self,
        meta: &Meta,
        data: Box<Cursor<Vec<u8>>>,
    ) -> StorageResult<()> {
        let meta = meta.clone();
        self.write(move |tx| {
            let bytes = data.into_inner();
            let map: BTreeMap<String, String> = serde_json::from_slice(&bytes)?;
            let mut values = tx.open_table(DATA)?;
            values.retain(|_, _| false)?;
            for (k, v) in map {
                values.insert(k.as_str(), v.as_str())?;
            }
            if let Some(id) = meta.last_log_id {
                put(tx, "applied", &id)?;
            } else {
                tx.open_table(META)?.remove("applied")?;
            }
            put(tx, "membership", &meta.last_membership)?;
            save_snapshot(tx, &meta, &bytes)
        })
        .await
    }
    async fn get_current_snapshot(&mut self) -> StorageResult<Option<Snapshot<Types>>> {
        self.run(ErrorVerb::Read, |db| {
            let table = db.begin_read()?.open_table(META)?;
            let Some(meta) = read(&table, "snapshot_meta")? else {
                return Ok(None);
            };
            let data = table
                .get("snapshot_data")?
                .ok_or("missing snapshot bytes")?;
            Ok(Some(snapshot(meta, data.value().to_vec())))
        })
        .await
    }
}
