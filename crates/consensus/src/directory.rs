//! Replicate administrator decisions through the existing transactional store.
//! Discovery and uncommitted Raft membership metadata never grant authority.
use super::{Kv, store::Store};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, net::SocketAddr};

pub(super) const KEY: &str = "raft.authorized-peers";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    pub id: u64,
    pub address: Option<SocketAddr>,
    pub api_url: Option<String>,
    #[serde(default)]
    pub authorize_only: bool,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Entry {
    pub address: SocketAddr,
    pub api_url: Option<String>,
    pub authorized: bool,
}

pub(super) type Book = BTreeMap<u64, Entry>;

pub(super) fn decode(raw: Option<&str>) -> Result<Book, String> {
    raw.map(serde_json::from_str)
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(|e| format!("read Raft address book: {e}"))
}

pub(super) async fn load(store: &Store) -> Result<Book, String> {
    decode(store.value(KEY.to_owned()).await?.as_deref())
}

impl Kv {
    pub(super) fn include_config(&self, book: &mut Book) -> Result<(), String> {
        for (&id, &address) in &self.0.peers {
            let peer = book.entry(id).or_insert(Entry {
                address,
                api_url: None,
                authorized: true,
            });
            if peer.address != address {
                return Err(format!(
                    "Raft peer {id} conflicts with the trusted address book"
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn read_book(&self) -> Result<(Option<String>, Book), String> {
        let raw = self.get(KEY).await?;
        let mut book = decode(raw.as_deref())?;
        self.include_config(&mut book)?;
        Ok((raw, book))
    }

    pub(super) async fn save_book(&self, old: Option<String>, book: Book) -> Result<(), String> {
        let value = serde_json::to_string(&book).map_err(|e| e.to_string())?;
        if old.as_ref() != Some(&value) && !self.replace(KEY, old, value).await? {
            return Err("Raft address book changed, retry on the leader".into());
        }
        Ok(())
    }

    pub async fn controller_url(&self, id: u64) -> Result<Option<String>, String> {
        Ok(load(&self.0.store)
            .await?
            .remove(&id)
            .filter(|p| p.authorized)
            .and_then(|p| p.api_url))
    }

    /// A cheap local filter for gossip. Promotion rechecks the current
    /// directory with a quorum before changing the cluster.
    pub async fn approved_peers(&self) -> Result<BTreeMap<u64, SocketAddr>, String> {
        let mut book = load(&self.0.store).await?;
        self.include_config(&mut book)?;
        Ok(book
            .into_iter()
            .filter(|(_, peer)| peer.authorized)
            .map(|(id, peer)| (id, peer.address))
            .collect())
    }

    pub(super) fn validate_address(
        &self,
        id: u64,
        address: SocketAddr,
        book: &Book,
    ) -> Result<(), String> {
        let ip = address.ip();
        if id == 0
            || address.port() == 0
            || ip.is_unspecified()
            || ip.is_multicast()
            || (!self.0.allow_remote && !ip.is_loopback())
        {
            return Err("invalid or disallowed Raft peer ID or address".into());
        }
        if book
            .iter()
            .any(|(&known, p)| (known == id) != (p.address == address))
        {
            return Err("Raft ID or address already bound to another peer".into());
        }
        Ok(())
    }
}
