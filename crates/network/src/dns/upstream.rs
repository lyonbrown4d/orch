//! Check upstream replies against the forwarded query and retry truncated UDP over TCP.
use hickory_proto::op::{Message, MessageType, OpCode};
use std::net::SocketAddr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
};

pub(super) async fn forward(addr: SocketAddr, bytes: &[u8], query: &Message) -> Option<Message> {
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
