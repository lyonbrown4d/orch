//! Local DNS record generation and transport-specific payload limits.
use crate::{Table, canon};
use hickory_proto::{
    op::{Edns, Message, MessageType, OpCode, ResponseCode},
    rr::{
        DNSClass, RData, Record, RecordType,
        rdata::{A, AAAA},
    },
};
use std::net::IpAddr;

const TTL: u32 = 5;
const UDP_LIMIT: u16 = 1232;

pub(super) fn local_reply(table: &Table, request: &Message) -> Option<Message> {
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

pub(super) fn encode(request: &Message, response: Message, udp: bool) -> Option<Vec<u8>> {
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
