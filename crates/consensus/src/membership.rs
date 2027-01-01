//! All changes, including discovery promotions, recheck authority under the
//! same lock. OpenRaft handles learner catch-up and joint consensus.
use super::{
    Kv, bounded,
    directory::{Admission, Entry},
};
use openraft::{BasicNode, ChangeMembers};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
};

impl Kv {
    /// The caller must authenticate the administrator and validate API origins.
    pub async fn admit(
        &self,
        request: Admission,
        routes: &BTreeMap<u64, String>,
    ) -> Result<(), String> {
        let _guard = self.0.membership.lock().await;
        if self.0.server.is_none() {
            return Err("standalone mode does not have a Raft listener".into());
        }
        let (raw, mut book) = self.read_book().await?;
        let id = request.id;
        let address = request
            .address
            .or_else(|| book.get(&id).map(|p| p.address))
            .ok_or("provide the new peer's Raft address")?;
        self.validate_address(id, address, &book)?;
        let peer = book.entry(id).or_insert(Entry {
            address,
            api_url: None,
            authorized: true,
        });
        peer.authorized = true;
        if let Some(url) = request.api_url {
            if routes
                .get(&id)
                .is_some_and(|known| known.trim_end_matches('/') != url.trim_end_matches('/'))
            {
                return Err("new API URL conflicts with configured controller".into());
            }
            peer.api_url = Some(url);
        }
        for (node, peer) in &mut book {
            if peer.api_url.is_none() {
                peer.api_url = routes.get(node).cloned();
            }
        }
        // Commit routing information first so that every future leader can
        // connect to this learner, even after an interrupted promotion.
        self.save_book(raw, book).await?;
        if !request.authorize_only {
            self.promote(id, address).await?;
        }
        Ok(())
    }

    pub async fn add_voter(&self, id: u64) -> Result<(), String> {
        self.admit(
            Admission {
                id,
                address: None,
                api_url: None,
                authorize_only: false,
            },
            &BTreeMap::new(),
        )
        .await
    }

    /// A gossip announcement can trigger promotion, never authorization.
    pub async fn promote_discovered(
        &self,
        id: u64,
        advertised: SocketAddr,
    ) -> Result<bool, String> {
        let _guard = self.0.membership.lock().await;
        let (raw, book) = self.read_book().await?;
        if !book
            .get(&id)
            .is_some_and(|p| p.authorized && p.address == advertised)
        {
            return Ok(false);
        }
        self.validate_address(id, advertised, &book)?;
        self.save_book(raw, book).await?;
        self.promote(id, advertised).await?;
        Ok(true)
    }

    async fn promote(&self, id: u64, address: SocketAddr) -> Result<(), String> {
        let mut members = self.members();
        if members.insert(id) {
            let learner = bounded(self.0.raft.add_learner(
                id,
                BasicNode::new(address.to_string()),
                false,
            ))
            .await?;
            // OpenRaft's default lag threshold can cover an entire small log.
            // Require actual acknowledgement of the learner membership entry
            // before increasing the quorum, even on a freshly bootstrapped node.
            let index = learner.log_id.index;
            bounded(self.0.raft.wait(None).metrics(
                |m| {
                    m.current_leader == Some(self.id())
                        && m.replication
                            .as_ref()
                            .and_then(|r| r.get(&id))
                            .and_then(|log| log.as_ref())
                            .is_some_and(|log| log.index >= index)
                },
                "wait for learner to acknowledge admission",
            ))
            .await?;
            bounded(self.0.raft.change_membership(members, false)).await?;
        }
        Ok(())
    }

    pub async fn remove_voter(&self, id: u64) -> Result<(), String> {
        let _guard = self.0.membership.lock().await;
        let (raw, mut book) = self.read_book().await?;
        let mut members = self.members();
        let voter = members.remove(&id);
        if voter && members.is_empty() {
            return Err("cannot remove last voter".into());
        }
        let learner = self
            .0
            .raft
            .metrics()
            .borrow()
            .membership_config
            .nodes()
            .any(|(&node, _)| node == id);
        // Deny automatic re-entry before changing membership. Keep the pinned
        // RPC route for the final joint consensus round, including retries.
        let peer = book.get_mut(&id).ok_or("unknown Raft peer")?;
        if !voter && !learner && !peer.authorized {
            return Err("Raft peer already removed".into());
        }
        peer.authorized = false;
        self.save_book(raw, book).await?;
        if voter {
            bounded(self.0.raft.change_membership(members, false)).await?;
        } else if learner {
            let changes = ChangeMembers::RemoveNodes(BTreeSet::from([id]));
            bounded(self.0.raft.change_membership(changes, false)).await?;
        }
        Ok(())
    }
}
