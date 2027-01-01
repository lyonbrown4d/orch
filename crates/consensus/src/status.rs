//! Read-only local diagnostics. Quorum authority still requires a linearizable read.
use super::{Kv, directory};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize)]
pub struct Status {
    pub id: u64,
    pub leader: Option<u64>,
    pub members: BTreeSet<u64>,
    pub state: String,
    pub term: u64,
    pub last_log_index: Option<u64>,
    pub last_applied: Option<u64>,
    pub snapshot: Option<u64>,
    pub millis_since_quorum_ack: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Vec<MemberDetail>>,
}

#[derive(Debug, Serialize)]
pub struct MemberDetail {
    pub id: u64,
    pub role: &'static str,
    pub address: String,
    pub api_url: Option<String>,
    pub matched: Option<u64>,
    pub authorized: bool,
}

impl Kv {
    pub async fn status(&self, detailed: bool) -> Result<Status, String> {
        let metrics = self.0.raft.metrics().borrow().clone();
        let members: BTreeSet<_> = metrics.membership_config.voter_ids().collect();
        let details = if detailed {
            let mut book = directory::load(&self.0.store).await?;
            self.include_config(&mut book)?;
            let mut details = BTreeMap::new();
            for (&id, node) in metrics.membership_config.nodes() {
                let entry = book.remove(&id);
                let matched = metrics
                    .replication
                    .as_ref()
                    .and_then(|replication| replication.get(&id))
                    .and_then(|log| log.as_ref())
                    .map(|log| log.index);
                details.insert(
                    id,
                    MemberDetail {
                        id,
                        role: if members.contains(&id) {
                            "voter"
                        } else {
                            "learner"
                        },
                        address: node.addr.clone(),
                        authorized: entry.as_ref().is_some_and(|p| p.authorized)
                            || (self.0.server.is_none() && self.id() == id),
                        api_url: entry.and_then(|p| p.api_url),
                        matched,
                    },
                );
            }
            for (id, peer) in book.into_iter().filter(|(_, p)| p.authorized) {
                details.insert(
                    id,
                    MemberDetail {
                        id,
                        role: "authorized",
                        address: peer.address.to_string(),
                        api_url: peer.api_url,
                        matched: None,
                        authorized: true,
                    },
                );
            }
            Some(details.into_values().collect())
        } else {
            None
        };
        Ok(Status {
            id: metrics.id,
            leader: metrics.current_leader,
            members,
            state: format!("{:?}", metrics.state),
            term: metrics.current_term,
            last_log_index: metrics.last_log_index,
            last_applied: metrics.last_applied.map(|log| log.index),
            snapshot: metrics.snapshot.map(|log| log.index),
            millis_since_quorum_ack: metrics.millis_since_quorum_ack,
            details,
        })
    }
}
