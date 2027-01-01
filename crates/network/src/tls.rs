//! Ingress may use operator-supplied PEM files or ACME TLS-ALPN-01.
//! Domain names for ACME come only from operator configuration.
use super::{Settings, invalid};
use axum::{Extension, Router, extract::ConnectInfo};
use futures_util::StreamExt;
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use rustls_acme::{AcmeConfig, caches::DirCache, is_tls_alpn_challenge};
use std::{fs, io, sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{sleep, timeout},
};
use tokio_rustls::{
    LazyConfigAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
    server::TlsStream,
};

#[derive(Clone)]
pub(super) struct Config {
    server: Arc<ServerConfig>,
    challenge: Option<Arc<ServerConfig>>,
}

fn domains(value: &str) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for value in value.split(',') {
        let name = value.trim().to_ascii_lowercase();
        if name.len() > 253
            || !name.contains('.')
            || name.parse::<std::net::IpAddr>().is_ok()
            || name.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err(invalid("ACME requires explicit DNS names"));
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() || names.len() > 100 {
        return Err(invalid("ACME requires 1 to 100 domains"));
    }
    Ok(names)
}

impl Config {
    pub(super) fn from_settings(
        tasks: &mut JoinSet<()>,
        setting: Settings,
    ) -> io::Result<Option<Self>> {
        let cert = setting("ORCH_INGRESS_TLS_CERT")?;
        let key = setting("ORCH_INGRESS_TLS_KEY")?;
        let Some(raw) = setting("ORCH_ACME_DOMAINS")? else {
            if setting("ORCH_ACME_CACHE")?.is_some()
                || setting("ORCH_ACME_EMAIL")?.is_some()
                || setting("ORCH_ACME_PRODUCTION")?.is_some()
            {
                return Err(invalid("ORCH_ACME_DOMAINS missing"));
            }
            return match (cert, key) {
                (None, None) => Ok(None),
                (Some(cert), Some(key)) => {
                    let certs = CertificateDer::pem_file_iter(cert)
                        .map_err(io::Error::other)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(io::Error::other)?;
                    let key = PrivateKeyDer::from_pem_file(key).map_err(io::Error::other)?;
                    #[allow(
                        deprecated,
                        reason = "use the same ring provider as rustls-acme, without post-quantum groups"
                    )]
                    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
                    let server = ServerConfig::builder_with_provider(Arc::new(provider))
                        .with_safe_default_protocol_versions()
                        .map_err(io::Error::other)?
                        .with_no_client_auth()
                        .with_single_cert(certs, key)
                        .map_err(io::Error::other)?;
                    Ok(Some(Self {
                        server: Arc::new(server),
                        challenge: None,
                    }))
                }
                _ => Err(invalid(
                    "set both ORCH_INGRESS_TLS_CERT and ORCH_INGRESS_TLS_KEY",
                )),
            };
        };
        if cert.is_some() || key.is_some() {
            return Err(invalid("choose manual TLS or ACME, not both"));
        }
        let names = domains(&raw)?;
        let cache = setting("ORCH_ACME_CACHE")?
            .ok_or_else(|| invalid("ORCH_ACME_CACHE must be a private directory"))?;
        let prod = match setting("ORCH_ACME_PRODUCTION")?.as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            _ => return Err(invalid("ORCH_ACME_PRODUCTION expects true or false")),
        };
        let contact = setting("ORCH_ACME_EMAIL")?.map(|email| format!("mailto:{email}"));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&cache)?;
        let meta = fs::symlink_metadata(&cache)?;
        if !meta.is_dir() {
            return Err(invalid("ACME cache cannot be a symlink"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(invalid("ACME cache must be private (0700)"));
            }
        }
        let mut state = AcmeConfig::new(names)
            .contact(contact)
            .cache(DirCache::new(cache))
            .directory_lets_encrypt(prod)
            .state();
        let config = Self {
            server: state.default_rustls_config(),
            challenge: Some(state.challenge_rustls_config()),
        };
        tasks.spawn(async move {
            while let Some(event) = state.next().await {
                match event {
                    Ok(info) => tracing::info!(?info, "ACME certificate status"),
                    Err(err) => tracing::error!(%err,"ACME certificate operation failed"),
                }
            }
        });
        Ok(Some(config))
    }

    async fn handshake(&self, tcp: TcpStream) -> io::Result<Option<TlsStream<TcpStream>>> {
        let hello = LazyConfigAcceptor::new(Default::default(), tcp).await?;
        if let Some(challenge) = &self.challenge
            && is_tls_alpn_challenge(&hello.client_hello())
        {
            let mut tls = hello.into_stream(challenge.clone()).await?;
            tls.shutdown().await?;
            return Ok(None);
        }
        hello.into_stream(self.server.clone()).await.map(Some)
    }

    pub(super) async fn serve(self, listener: TcpListener, router: Router) {
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = sessions.join_next(), if !sessions.is_empty() => {},
                result=listener.accept(), if sessions.len()<1024=>{
                    let Ok((tcp,peer))=result else {
                        sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    let config=self.clone();
                    let app=router.clone();
                    sessions.spawn(async move{
                        let Ok(Ok(Some(tls)))=timeout(Duration::from_secs(10),config.handshake(tcp)).await else{return};
                        let service=TowerToHyperService::new(app.layer(Extension(ConnectInfo(peer))));
                        if let Err(err)=hyper::server::conn::http1::Builder::new()
                            .timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(Duration::from_secs(30))
                            .serve_connection(TokioIo::new(tls),service).with_upgrades().await{
                            tracing::debug!(%err,"HTTPS session ended");
                        }
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn acme_only_uses_fixed_names() {
        assert_eq!(
            domains("Example.Org, example.org").unwrap(),
            vec!["example.org"]
        );
        for name in [
            "",
            "*.example.org",
            "example.org:443",
            "a..b",
            "-invalid.com",
            "127.0.0.1",
        ] {
            assert!(domains(name).is_err());
        }
    }
}
