//! Service records always take priority over optional ACL-restricted forwarding.
mod records;
#[cfg(test)]
mod tests;
mod transport;
mod upstream;

use super::Shared;
use hickory_proto::{
    op::{Message, ResponseCode},
    rr::{Name, RecordType},
};
use ipnet::IpNet;
use records::{encode, local_reply};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::time::timeout;
pub(super) use transport::{tcp, udp};
use upstream::forward;

pub(super) struct Resolver {
    table: Shared,
    zone: Name,
    upstreams: Vec<SocketAddr>,
    clients: Vec<IpNet>,
}

impl Resolver {
    pub(super) fn from_settings(
        table: Shared,
        local: SocketAddr,
        zone: &str,
        setting: super::Settings<'_>,
    ) -> io::Result<Arc<Self>> {
        let mut upstreams = Vec::new();
        for addr in setting("ORCH_DNS_UPSTREAMS")?
            .iter()
            .flat_map(|s| s.split(','))
        {
            let addr: SocketAddr = addr
                .trim()
                .parse()
                .map_err(|_| super::invalid("ORCH_DNS_UPSTREAMS requires IP:port"))?;
            if addr.port() == 0
                || addr.ip().is_unspecified()
                || addr.ip().is_multicast()
                || addr == local
                || (local.ip().is_unspecified()
                    && addr.port() == local.port()
                    && addr.ip().is_loopback())
            {
                return Err(super::invalid("invalid or self-referential DNS upstream"));
            }
            if !upstreams.contains(&addr) {
                upstreams.push(addr);
            }
        }
        if upstreams.len() > 3 {
            return Err(super::invalid("at most 3 DNS upstreams allowed"));
        }
        let mut clients = Vec::new();
        for net in setting("ORCH_DNS_CLIENTS")?
            .iter()
            .flat_map(|s| s.split(','))
        {
            let net: IpNet = net
                .trim()
                .parse()
                .map_err(|_| super::invalid("ORCH_DNS_CLIENTS requires private CIDRs"))?;
            if !private_network(net) {
                return Err(super::invalid(
                    "ORCH_DNS_CLIENTS permits private or loopback networks only",
                ));
            }
            clients.push(net);
        }
        Ok(Arc::new(Self {
            table,
            zone: Name::from_ascii(zone).map_err(|_| super::invalid("invalid DNS zone"))?,
            upstreams,
            clients,
        }))
    }

    async fn resolve(&self, packet: &[u8], peer: IpAddr, udp: bool) -> Option<Vec<u8>> {
        let request = Message::from_vec(packet).ok()?;
        let mut answer = local_reply(&self.table.load(), &request)?;
        let allowed = !self.upstreams.is_empty()
            && (peer.is_loopback() || self.clients.iter().any(|n| n.contains(&peer)));
        if answer.metadata.response_code == ResponseCode::NXDomain {
            let query = &request.queries[0];
            if self.zone.zone_of(&query.name) {
                answer.metadata.authoritative = true;
            } else if !self.upstreams.is_empty() {
                if !allowed
                    || !request.metadata.recursion_desired
                    || matches!(
                        query.query_type,
                        RecordType::AXFR | RecordType::IXFR | RecordType::ANY
                    )
                {
                    answer.metadata.response_code = ResponseCode::Refused;
                } else {
                    // Rebuild the query. Never forward client-supplied additional records.
                    let mut outbound = Message::query();
                    outbound.metadata.recursion_desired = true;
                    outbound.queries.push(query.clone());
                    let bytes = outbound.to_vec().ok()?;
                    answer.metadata.response_code = ResponseCode::ServFail;
                    for addr in &self.upstreams {
                        let result =
                            timeout(Duration::from_secs(2), forward(*addr, &bytes, &outbound))
                                .await;
                        if let Ok(Some(mut response)) = result {
                            if response.metadata.response_code == ResponseCode::ServFail {
                                continue;
                            }
                            response.metadata.id = request.metadata.id;
                            response.metadata.authoritative = false;
                            response.metadata.authentic_data = false;
                            response.edns = answer.edns.take();
                            answer = response;
                            break;
                        }
                    }
                }
            }
        }
        answer.metadata.recursion_available = allowed;
        encode(&request, answer, udp)
    }
}

fn private_network(net: IpNet) -> bool {
    match net.network() {
        IpAddr::V4(ip) => {
            let prefix = match ip.octets() {
                [10 | 127, ..] => 8,
                [172, 16..=31, ..] => 12,
                [192, 168, ..] => 16,
                _ => return false,
            };
            net.prefix_len() >= prefix
        }
        IpAddr::V6(ip) => {
            (ip.is_loopback() && net.prefix_len() == 128)
                || (ip.is_unique_local() && net.prefix_len() >= 7)
        }
    }
}
