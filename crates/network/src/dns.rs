//! Service records always take priority over optional ACL-restricted forwarding.
use super::{Shared, Table, canon};
use hickory_proto::{
    op::{Edns, Message, MessageType, OpCode, ResponseCode},
    rr::{
        DNSClass, RData, Record, RecordType,
        rdata::{A, AAAA},
    },
};
use ipnet::IpNet;
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    task::JoinSet,
    time::{sleep, timeout},
};

const TTL: u32 = 5;
const UDP_LIMIT: u16 = 1232;

pub(super) struct Resolver {
    table: Shared,
    upstreams: Vec<SocketAddr>,
    clients: Vec<IpNet>,
}

impl Resolver {
    pub(super) fn from_settings(
        table: Shared,
        local: SocketAddr,
        setting: super::Settings,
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
            let name = canon(&query.name.to_ascii());
            if name == "orch" || name.ends_with(".orch") {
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

async fn forward(addr: SocketAddr, bytes: &[u8], query: &Message) -> Option<Message> {
    let valid = |r: &Message| {
        r.metadata.message_type == MessageType::Response
            && r.metadata.id == query.metadata.id
            && r.metadata.op_code == OpCode::Query
            && r.queries == query.queries
    };
    let socket = UdpSocket::bind(if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await
    .ok()?;
    socket.connect(addr).await.ok()?;
    socket.send(bytes).await.ok()?;
    let mut buf = [0; 4096];
    let n = socket.recv(&mut buf).await.ok()?;
    let answer = Message::from_vec(&buf[..n]).ok()?;
    if !valid(&answer) {
        return None;
    }
    if !answer.metadata.truncation {
        return Some(answer);
    }
    let mut stream = TcpStream::connect(addr).await.ok()?;
    stream.write_u16(bytes.len() as u16).await.ok()?;
    stream.write_all(bytes).await.ok()?;
    let mut buf = vec![0; stream.read_u16().await.ok()? as usize];
    stream.read_exact(&mut buf).await.ok()?;
    let full = Message::from_vec(&buf).ok()?;
    valid(&full).then_some(full)
}

fn local_reply(table: &Table, request: &Message) -> Option<Message> {
    let meta = request.metadata;
    if meta.message_type != MessageType::Query {
        return None;
    }
    let mut response = Message::response(meta.id, meta.op_code);
    response.metadata.recursion_desired = meta.recursion_desired;
    if request.edns.is_some() {
        let mut edns = Edns::new();
        edns.set_max_payload(UDP_LIMIT);
        response.edns = Some(edns);
    }
    if meta.op_code != OpCode::Query {
        response.metadata.response_code = ResponseCode::NotImp;
    } else if let [query] = request.queries.as_slice() {
        response.queries.push(query.clone());
        if query.query_class != DNSClass::IN {
            response.metadata.response_code = ResponseCode::Refused;
        } else if let Some(addresses) = table.dns.get(&canon(&query.name.to_ascii())) {
            response.metadata.authoritative = true;
            for ip in addresses {
                let data = match (ip, query.query_type) {
                    (IpAddr::V4(v4), RecordType::A) => RData::A(A(*v4)),
                    (IpAddr::V6(v6), RecordType::AAAA) => RData::AAAA(AAAA(*v6)),
                    _ => continue,
                };
                // Even a compressed A record needs at least sixteen bytes.
                if response.answers.len() >= usize::from(u16::MAX) / 16 {
                    return Some(response.truncate());
                }
                response
                    .answers
                    .push(Record::from_rdata(query.name.clone(), TTL, data));
            }
        } else {
            response.metadata.response_code = ResponseCode::NXDomain;
        }
    } else {
        response.metadata.response_code = ResponseCode::FormErr;
    }
    Some(response)
}

fn encode(request: &Message, response: Message, udp: bool) -> Option<Vec<u8>> {
    let limit = if udp {
        request.max_payload().clamp(512, UDP_LIMIT)
    } else {
        u16::MAX
    };
    match response.to_vec() {
        Ok(bytes) if bytes.len() <= usize::from(limit) => Some(bytes),
        _ => response.truncate().to_vec().ok(),
    }
}

pub(super) async fn udp(socket: UdpSocket, resolver: Arc<Resolver>) {
    let socket = Arc::new(socket);
    let mut pending = JoinSet::new();
    let mut buffer = [0; 4096];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((len, peer)) => {
                while pending.try_join_next().is_some() {}
                if pending.len() >= 128 {
                    continue;
                }
                let resolver = resolver.clone();
                let socket = socket.clone();
                let packet = buffer[..len].to_vec();
                pending.spawn(async move {
                    if let Some(bytes) = resolver.resolve(&packet, peer.ip(), true).await {
                        let _ = socket.send_to(&bytes, peer).await;
                    }
                });
            }
            Err(err) => {
                tracing::warn!(%err, "DNS receive failed");
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn exchange(stream: &mut TcpStream, resolver: &Resolver) -> io::Result<()> {
    let len = stream.read_u16().await?;
    let mut packet = vec![0; usize::from(len)];
    stream.read_exact(&mut packet).await?;
    let response = resolver
        .resolve(&packet, stream.peer_addr()?.ip(), false)
        .await
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid DNS message"))?;
    stream.write_u16(response.len() as u16).await?;
    stream.write_all(&response).await
}

pub(super) async fn tcp(listener: TcpListener, table: Arc<Resolver>) {
    let mut readers = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = readers.join_next(), if !readers.is_empty() => {},
            conn = listener.accept(), if readers.len() < 128 => {
                match conn {
                    Ok((mut stream, _)) => {
                        let state = table.clone();
                        readers.spawn(async move {
                            while let Ok(Ok(())) = timeout(Duration::from_secs(10), exchange(&mut stream, &state)).await {}
                        });
                    },
                    Err(err) => {
                        tracing::warn!(%err, "DNS accept failed");
                        sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Network;
    use hickory_proto::{op::Query, rr::Name};

    fn reply(table: &Table, packet: &[u8], udp: bool) -> Option<Vec<u8>> {
        let request = Message::from_vec(packet).ok()?;
        encode(&request, local_reply(table, &request)?, udp)
    }

    #[test]
    fn upstream_acl_cannot_span_public_ranges() {
        for cidr in [
            "0.0.0.0/0",
            "::/0",
            "172.16.0.0/11",
            "8.8.8.8/32",
            "fc00::/6",
        ] {
            assert!(!private_network(cidr.parse().unwrap()));
        }
        for cidr in [
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.0.0/16",
            "fd00::/8",
            "::1/128",
        ] {
            assert!(private_network(cidr.parse().unwrap()));
        }
    }

    fn query(kind: RecordType) -> Vec<u8> {
        let mut request = Message::query();
        request.queries.push(Query::query(
            Name::from_ascii("DB.APP.orch.").unwrap(),
            kind,
        ));
        request.to_vec().unwrap()
    }

    #[tokio::test]
    async fn both_transports_see_the_same_live_routes() {
        let network =
            Network::bind_with_settings(Some("127.0.0.1:0".parse().unwrap()), None, |_| Ok(None))
                .await
                .unwrap();
        let addr = network.dns_addr.unwrap();
        network.update(vec![(
            "db.app.orch".into(),
            String::new(),
            vec![
                "127.0.0.2:80".parse().unwrap(),
                "127.0.0.2:81".parse().unwrap(),
            ],
        )]);
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(&query(RecordType::A), addr).await.unwrap();
        let mut buffer = [0; 512];
        let len = timeout(Duration::from_secs(3), client.recv(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        let answer = Message::from_vec(&buffer[..len]).unwrap();
        assert_eq!(answer.answers.len(), 1);
        assert!(answer.metadata.authoritative);

        let mut stream = TcpStream::connect(addr).await.unwrap();
        for code in [ResponseCode::NoError, ResponseCode::NXDomain] {
            let req = query(RecordType::AAAA);
            stream.write_u16(req.len() as u16).await.unwrap();
            stream.write_all(&req).await.unwrap();
            let len = timeout(Duration::from_secs(3), stream.read_u16())
                .await
                .unwrap()
                .unwrap();
            stream
                .read_exact(&mut buffer[..len as usize])
                .await
                .unwrap();
            let answer = Message::from_vec(&buffer[..len as usize]).unwrap();
            assert_eq!(answer.metadata.response_code, code);
            assert!(answer.answers.is_empty());
            network.update(vec![]);
        }
    }

    #[test]
    fn oversized_answers_request_retry_over_tcp() {
        let peers = (1..60).map(|i| ([10, 0, 0, i], 8080).into()).collect();
        let table = Table::default().refresh(vec![("db.app.orch".into(), String::new(), peers)]);
        let req = query(RecordType::A);
        let answer = |udp| Message::from_vec(&reply(&table, &req, udp).unwrap()).unwrap();
        assert!(answer(true).metadata.truncation);
        assert_eq!(answer(false).answers.len(), 59);
        assert!(reply(&table, &[], true).is_none());
    }

    #[tokio::test]
    async fn only_authorized_non_orch_queries_go_upstream() {
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let resolver = Resolver {
            table: Arc::new(arc_swap::ArcSwap::from_pointee(Table::default())),
            upstreams: vec![upstream.local_addr().unwrap()],
            clients: vec![],
        };
        let mut req = Message::query();
        req.metadata.recursion_desired = true;
        req.queries.push(Query::query(
            Name::from_ascii("missing.orch.").unwrap(),
            RecordType::A,
        ));
        let localhost = "127.0.0.1".parse().unwrap();
        let decode = |bytes: Option<Vec<u8>>| Message::from_vec(&bytes.unwrap()).unwrap();
        let local = decode(
            resolver
                .resolve(&req.to_vec().unwrap(), localhost, true)
                .await,
        );
        assert!(local.metadata.authoritative);
        assert_eq!(local.metadata.response_code, ResponseCode::NXDomain);
        req.queries[0].name = Name::from_ascii("service.example.").unwrap();
        let request = req.to_vec().unwrap();
        let external = decode(
            resolver
                .resolve(&request, "192.0.2.40".parse().unwrap(), true)
                .await,
        );
        assert_eq!(external.metadata.response_code, ResponseCode::Refused);
        let reply = tokio::spawn(async move {
            let mut buf = [0; 512];
            let (n, peer) = upstream.recv_from(&mut buf).await.unwrap();
            let msg = Message::from_vec(&buf[..n]).unwrap();
            assert_eq!(msg.queries[0].name.to_ascii(), "service.example.");
            let mut answer = Message::response(msg.metadata.id, OpCode::Query);
            answer.queries = msg.queries;
            upstream
                .send_to(&answer.to_vec().unwrap(), peer)
                .await
                .unwrap();
        });
        let remote = decode(resolver.resolve(&request, localhost, true).await);
        assert_eq!(remote.metadata.id, req.metadata.id);
        assert_eq!(remote.metadata.response_code, ResponseCode::NoError);
        reply.await.unwrap();
    }
}
