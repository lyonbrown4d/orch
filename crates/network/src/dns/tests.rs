use super::{Resolver, encode, local_reply, private_network};
use crate::{Listeners, Table};
use hickory_proto::{
    op::{Message, OpCode, Query, ResponseCode},
    rr::{Name, RecordType},
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    time::timeout,
};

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

fn query(name: &str, kind: RecordType) -> Vec<u8> {
    let mut request = Message::query();
    request
        .queries
        .push(Query::query(Name::from_ascii(name).unwrap(), kind));
    request.to_vec().unwrap()
}

#[tokio::test]
async fn both_transports_see_the_same_live_routes() {
    let network = Listeners {
        dns: Some("127.0.0.1:0".parse().unwrap()),
        dns_zone: "Corp.Example.".into(),
        ..Default::default()
    }
    .bind_with_settings(&|_| Ok(None))
    .await
    .unwrap();
    let addr = network.dns_addr.unwrap();
    assert_eq!(network.dns_zone, "corp.example");
    network.update(vec![(
        "db.app.corp.example".into(),
        String::new(),
        vec![
            "127.0.0.2:80".parse().unwrap(),
            "127.0.0.2:81".parse().unwrap(),
        ],
    )]);
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client
        .send_to(&query("DB.APP.Corp.Example.", RecordType::A), addr)
        .await
        .unwrap();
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
        let req = query("db.app.corp.example.", RecordType::AAAA);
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
        assert!(answer.metadata.authoritative);
        assert!(answer.answers.is_empty());
        network.update(vec![]);
    }
}

#[test]
fn oversized_answers_request_retry_over_tcp() {
    let peers = (1..60).map(|i| ([10, 0, 0, i], 8080).into()).collect();
    let table = Table::default().refresh(vec![("db.app.orch".into(), String::new(), peers)]);
    let req = query("DB.APP.orch.", RecordType::A);
    let answer = |udp| Message::from_vec(&reply(&table, &req, udp).unwrap()).unwrap();
    assert!(answer(true).metadata.truncation);
    assert_eq!(answer(false).answers.len(), 59);
    assert!(reply(&table, &[], true).is_none());
}

#[tokio::test]
async fn only_authorized_queries_outside_the_configured_zone_go_upstream() {
    let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let resolver = Resolver {
        table: Arc::new(arc_swap::ArcSwap::from_pointee(Table::default())),
        zone: Name::from_ascii("svc.local").unwrap(),
        upstreams: vec![upstream.local_addr().unwrap()],
        clients: vec![],
    };
    let mut req = Message::query();
    req.metadata.recursion_desired = true;
    req.queries.push(Query::query(
        Name::from_ascii("missing.SVC.Local.").unwrap(),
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
    req.queries[0].name = Name::from_ascii("svc.local.").unwrap();
    let apex = decode(
        resolver
            .resolve(&req.to_vec().unwrap(), localhost, true)
            .await,
    );
    assert!(apex.metadata.authoritative);
    assert_eq!(apex.metadata.response_code, ResponseCode::NXDomain);
    req.queries[0].name = Name::from_ascii("othersvc.local.").unwrap();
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
        assert_eq!(msg.queries[0].name.to_ascii(), "othersvc.local.");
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
