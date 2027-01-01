//! Bounded UDP and TCP listeners sharing one resolver.
use super::Resolver;
use std::{io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    task::JoinSet,
    time::{sleep, timeout},
};

pub(crate) async fn udp(socket: UdpSocket, resolver: Arc<Resolver>) {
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

pub(crate) async fn tcp(listener: TcpListener, table: Arc<Resolver>) {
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
