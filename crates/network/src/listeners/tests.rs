use super::*;
use std::{fs, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore},
};

#[test]
fn zone_reserves_space_for_service_names() {
    assert_eq!(normalize_zone("  Lab.Example. ").unwrap(), "lab.example");
    for zone in [
        "", ".", ".lab", "bad..lab", "-lab", "lab-", "lab:53", "mañana", "a..",
    ] {
        assert!(normalize_zone(zone).is_err(), "{zone}");
    }
    assert!(normalize_zone(&"x".repeat(64)).is_err());
    let long = format!("{}.{}.{}", "a".repeat(63), "b".repeat(63), "c".repeat(27));
    assert!(normalize_zone(&long).is_ok());
    assert!(normalize_zone(&(long + "x")).is_err());
}

#[tokio::test]
async fn dns_never_reassigns_an_explicit_port_if_udp_is_busy() {
    let (addr, tcp, _udp) = bind_dns("127.0.0.1:0".parse().unwrap()).await.unwrap();
    drop(tcp);
    assert!(bind_dns(addr).await.is_err());
}

#[tokio::test]
async fn invalid_listener_combinations_fail_closed() {
    let addr = "127.0.0.1:0".parse().unwrap();
    let options = Listeners {
        ingress: Some(addr),
        ingress_http: vec![addr],
        ..Default::default()
    };
    assert!(options.bind_with_settings(&|_| Ok(None)).await.is_err());
    let options = Listeners {
        ingress_http: vec![addr],
        ingress_https: vec![addr],
        ..Default::default()
    };
    assert!(options.bind_with_settings(&|_| Ok(None)).await.is_err());
}

async fn check_status(mut stream: impl AsyncRead + AsyncWrite + Unpin, code: u16) {
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status).await.unwrap();
    assert!(status.starts_with(&format!("HTTP/1.1 {code} ")), "{status}");
}

#[tokio::test]
async fn simultaneous_http_and_https_share_route_updates() {
    let root = tempfile::tempdir().unwrap();
    let pair = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert_path = root.path().join("cert.pem");
    let key_path = root.path().join("key.pem");
    fs::write(&cert_path, pair.cert.pem()).unwrap();
    fs::write(&key_path, pair.key_pair.serialize_pem()).unwrap();
    let settings = |key: &str| {
        Ok(match key {
            "ORCH_INGRESS_TLS_CERT" => Some(cert_path.to_string_lossy().into_owned()),
            "ORCH_INGRESS_TLS_KEY" => Some(key_path.to_string_lossy().into_owned()),
            _ => None,
        })
    };
    let addr = "127.0.0.1:0".parse().unwrap();
    let network = Listeners {
        ingress_http: vec![addr, addr],
        ingress_https: vec![addr, addr],
        ..Default::default()
    }
    .bind_with_settings(&settings)
    .await
    .unwrap();
    assert_eq!(network.ingress_http.len(), 2);
    assert_eq!(network.ingress_https.len(), 2);
    assert_eq!(network.ingress_addr, network.ingress_http.first().copied());

    let mut roots = RootCertStore::empty();
    roots.add(pair.cert.der().clone()).unwrap();
    let client = ClientConfig::builder_with_provider(tls::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client));
    timeout(Duration::from_secs(10), async {
        for code in [404, 503] {
            for addr in &network.ingress_http {
                let stream = TcpStream::connect(*addr).await.unwrap();
                check_status(stream, code).await;
            }
            for addr in &network.ingress_https {
                let stream = TcpStream::connect(*addr).await.unwrap();
                let tls = connector
                    .connect("localhost".try_into().unwrap(), stream)
                    .await
                    .unwrap();
                check_status(tls, code).await;
            }
            network.update(vec![("localhost".into(), "/".into(), vec![])]);
        }
    })
    .await
    .unwrap();
}
