//! Stream HTTP/1 requests directly to literal service endpoints. Public Host
//! names participate in route selection only, never in the upstream address.
use super::Shared;
use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, Version, header, uri::Authority},
    response::Response,
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo},
};
use std::{net::SocketAddr, time::Duration};
use tokio::{io::copy_bidirectional, net::TcpListener, time::timeout};

#[derive(Clone)]
struct Proxy {
    routes: Shared,
    client: Client<HttpConnector, Body>,
    scheme: &'static str,
}

pub(super) async fn serve(listener: TcpListener, routes: Shared, tls: Option<super::tls::Config>) {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(Duration::from_secs(5)));
    let client = Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(8)
        .build(connector);
    let scheme = if tls.is_some() { "https" } else { "http" };
    let router = Router::new().fallback(proxy).with_state(Proxy {
        routes,
        client,
        scheme,
    });
    if let Some(config) = tls {
        return config.serve(listener, router).await;
    }
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    if let Err(err) = axum::serve(listener, service).await {
        tracing::error!(%err, "HTTP ingress stopped");
    }
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    let names: Vec<String> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_owned())
        .collect();
    for name in names {
        headers.remove(name.as_str());
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

fn is_websocket(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && headers
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|h| h.to_str().ok())
            .flat_map(|s| s.split(','))
            .any(|s| s.trim().eq_ignore_ascii_case("upgrade"))
}

fn websocket_headers(headers: &mut HeaderMap) {
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
}

async fn proxy(
    State(state): State<Proxy>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut req: Request,
) -> Result<Response, StatusCode> {
    if req.method() == Method::CONNECT || !req.uri().path().starts_with('/') {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    let host = req
        .headers()
        .get(header::HOST)
        .cloned()
        .ok_or(StatusCode::BAD_REQUEST)?;
    let authority = host
        .to_str()
        .ok()
        .and_then(|s| s.parse::<Authority>().ok())
        .filter(|a| !a.as_str().contains('@'))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let (endpoint, suffix) = state
        .routes
        .load()
        .select(authority.host(), req.uri().path())
        .ok_or(StatusCode::NOT_FOUND)?;
    let endpoint = endpoint.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mut target = format!("http://{endpoint}{suffix}");
    if let Some(query) = req.uri().query() {
        target.push('?');
        target.push_str(query);
    }
    *req.uri_mut() = target.parse::<Uri>().map_err(|_| StatusCode::BAD_REQUEST)?;
    *req.version_mut() = Version::HTTP_11;
    let ws = req.method() == Method::GET && is_websocket(req.headers());
    let upgrade = ws.then(|| hyper::upgrade::on(&mut req));
    let headers = req.headers_mut();
    strip_hop_headers(headers);
    for name in [
        "forwarded",
        "x-real-ip",
        "x-forwarded-port",
        "x-forwarded-prefix",
    ] {
        headers.remove(name);
    }
    headers.insert(header::HOST, host.clone());
    headers.insert("x-forwarded-host", host);
    headers.insert("x-forwarded-proto", HeaderValue::from_static(state.scheme));
    headers.insert(
        "x-forwarded-for",
        HeaderValue::from_str(&peer.ip().to_string()).map_err(|_| StatusCode::BAD_REQUEST)?,
    );
    if ws {
        websocket_headers(headers);
    }

    let mut response = timeout(Duration::from_secs(60), state.client.request(req))
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|err| {
            tracing::warn!(%endpoint, %err, "HTTP upstream failed");
            StatusCode::BAD_GATEWAY
        })?;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let inbound = upgrade.ok_or(StatusCode::BAD_GATEWAY)?;
        if !is_websocket(response.headers()) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let outbound = hyper::upgrade::on(&mut response);
        strip_hop_headers(response.headers_mut());
        websocket_headers(response.headers_mut());
        tokio::spawn(async move {
            if let Ok((a, b)) = tokio::try_join!(inbound, outbound) {
                let _ = copy_bidirectional(&mut TokioIo::new(a), &mut TokioIo::new(b)).await;
            }
        });
    } else {
        strip_hop_headers(response.headers_mut());
    }
    Ok(response.map(Body::new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Listeners;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn proxies_body_suffix_and_query_without_forged_forwarding() {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = backend.local_addr().unwrap();
        let handler =
            Router::new().fallback(|uri: Uri, headers: HeaderMap, body: String| async move {
                assert_eq!(headers["x-forwarded-for"], "127.0.0.1");
                assert!(!headers.contains_key("x-secret"));
                format!("{}:{}", uri.path_and_query().unwrap(), body)
            });
        let upstream = tokio::spawn(async move { axum::serve(backend, handler).await.unwrap() });
        let net = Listeners {
            ingress: Some("127.0.0.1:0".parse().unwrap()),
            ..Default::default()
        }
        .bind_with_settings(&|_| Ok(None))
        .await
        .unwrap();
        net.update(vec![("example".into(), "/app".into(), vec![endpoint])]);
        let mut stream = tokio::net::TcpStream::connect(net.ingress_addr.unwrap())
            .await
            .unwrap();
        stream.write_all(b"POST /app/foo?q=4 HTTP/1.1\r\nHost: example:8080\r\nConnection: close, x-secret\r\nX-Secret: foo\r\nX-Forwarded-For: bad\r\nContent-Length: 3\r\n\r\nabc").await.unwrap();
        let mut resp = String::new();
        timeout(Duration::from_secs(3), stream.read_to_string(&mut resp))
            .await
            .unwrap()
            .unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.ends_with("/foo?q=4:abc"), "{resp}");
        upstream.abort();
    }
}
