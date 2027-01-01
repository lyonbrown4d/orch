//! Authenticated gossip datagrams and replay window.
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, AeadCore, KeyInit, OsRng, Payload},
};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};
use tokio::time::Instant;

// Every peer in a discovery group must use the same dedicated random key.
// Never use a worker or HTTP authentication token here.
const DOMAIN: &[u8] = b"orch/gossip/1";
const WINDOW_MS: u64 = 30_000;
const MAX_RECENT: usize = 32_768;

pub(super) struct Packets {
    cipher: XChaCha20Poly1305,
    recent: HashSet<[u8; 24]>,
    expires: VecDeque<(Instant, [u8; 24])>,
}

impl Packets {
    pub(super) fn new(key: &[u8]) -> Result<Self, String> {
        let cipher = XChaCha20Poly1305::new_from_slice(key)
            .map_err(|_| "gossip secret must be exactly 32 bytes")?;
        Ok(Self {
            cipher,
            recent: HashSet::new(),
            expires: VecDeque::new(),
        })
    }

    pub(super) fn seal(&self, data: &[u8], now: u64) -> Option<Vec<u8>> {
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let payload = [now.to_be_bytes().as_slice(), data].concat();
        let body = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &payload,
                    aad: DOMAIN,
                },
            )
            .ok()?;
        Some([&nonce[..], &body[..]].concat())
    }

    pub(super) fn open(&mut self, packet: &[u8], now: u64) -> Option<Vec<u8>> {
        let nonce: [u8; 24] = packet.get(..24)?.try_into().ok()?;
        let at = Instant::now();
        while self
            .expires
            .front()
            .is_some_and(|(deadline, _)| *deadline <= at)
        {
            if let Some((_, expired)) = self.expires.pop_front() {
                self.recent.remove(&expired);
            }
        }
        if self.recent.len() >= MAX_RECENT || self.recent.contains(&nonce) {
            return None;
        }
        let data = self
            .cipher
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &packet[24..],
                    aad: DOMAIN,
                },
            )
            .ok()?;
        let timestamp = u64::from_be_bytes(data.get(..8)?.try_into().ok()?);
        if now.abs_diff(timestamp) > WINDOW_MS {
            return None;
        }
        self.recent.insert(nonce);
        self.expires
            .push_back((at + Duration::from_millis(2 * WINDOW_MS + 1), nonce));
        Some(data[8..].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::Packets;

    #[test]
    fn authenticated_packets_expire_and_are_consumed_once() {
        assert!(Packets::new(b"short").is_err());
        let mut receiver = Packets::new(&[1; 32]).unwrap();
        let sender = Packets::new(&[1; 32]).unwrap();
        let packet = sender.seal(b"join", 44_000).unwrap();
        let mut wrong_group = Packets::new(&[2; 32]).unwrap();
        assert!(wrong_group.open(&packet, 44_001).is_none());
        assert!(receiver.open(&packet, 75_000).is_none());
        assert!(receiver.open(&packet[..12], 44_001).is_none());
        assert_eq!(receiver.open(&packet, 44_001).unwrap(), b"join");
        assert!(receiver.open(&packet, 44_001).is_none());
    }
}
