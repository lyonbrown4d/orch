use anyhow::{Context, Result, bail};
use std::{ffi::OsString, sync::Arc};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};

pub(super) fn tls_config(
    cert: Option<OsString>,
    key: Option<OsString>,
) -> Result<Option<TlsAcceptor>> {
    let (cert, key) = match (cert, key) {
        (None, None) => return Ok(None),
        (Some(cert), Some(key)) => (cert, key),
        _ => bail!("set both ORCH_TLS_CERT and ORCH_TLS_KEY to enable TLS"),
    };
    let chain = CertificateDer::pem_file_iter(cert)
        .context("open ORCH_TLS_CERT")?
        .collect::<Result<Vec<_>, _>>()
        .context("parse certificate chain")?;
    let key =
        PrivateKeyDer::from_pem_file(key).context("read PEM private key from ORCH_TLS_KEY")?;
    #[allow(
        deprecated,
        reason = "ring is our cross-platform provider, without post-quantum groups"
    )]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("validate TLS identity")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Some(TlsAcceptor::from(Arc::new(config))))
}

#[cfg(test)]
mod tests {
    use super::tls_config;

    #[test]
    fn partial_tls_configuration_must_not_enable_plaintext() {
        assert!(tls_config(Some("cert".into()), None).is_err());
        assert!(tls_config(None, Some("key".into())).is_err());
        assert!(matches!(tls_config(None, None), Ok(None)));
    }
}
