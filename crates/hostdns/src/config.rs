//! Normalize resolver inputs and render the native file-based configurations.
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
};

#[derive(Debug, Serialize)]
pub(super) struct Config {
    pub(super) zone: String,
    pub(super) nameserver: IpAddr,
    pub(super) port: u16,
}

impl Config {
    pub(super) fn new(zone: &str, listen: &str) -> Result<Self> {
        let zone = zone.trim().trim_end_matches('.').to_ascii_lowercase();
        ensure!(
            zone.len() <= 253
                && zone.split('.').all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }),
            "expected a valid non-root DNS zone"
        );
        let listen = listen.trim();
        let addr: SocketAddr =
            if let Some(port) = listen.strip_prefix(':').filter(|s| !s.contains(':')) {
                SocketAddr::new(
                    Ipv4Addr::LOCALHOST.into(),
                    port.parse().context("invalid DNS port")?,
                )
            } else {
                listen.parse().context("expected DNS listener IP:port")?
            };
        ensure!(addr.port() > 0, "DNS port must be non-zero");
        ensure!(
            !matches!(addr, SocketAddr::V6(a) if a.scope_id()!=0),
            "scoped IPv6 DNS addresses are not supported"
        );
        let nameserver = match addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
            ip => ip,
        };
        Ok(Self {
            zone,
            nameserver,
            port: addr.port(),
        })
    }

    pub(super) fn file(&self, platform: &str) -> Result<(PathBuf, String)> {
        let header = "# Managed by orch. Remove with: orch host-dns uninstall";
        let ip = self.nameserver;
        let port = self.port;
        match platform {
            "linux" => {
                let endpoint = if port == 53 {
                    ip.to_string()
                } else {
                    SocketAddr::new(ip, port).to_string()
                };
                Ok((
                    PathBuf::from("/etc/systemd/resolved.conf.d/orch.conf"),
                    format!(
                        "{header}\n[Resolve]\nDNS={endpoint}\nDomains=~{}\n",
                        self.zone
                    ),
                ))
            }
            "macos" => Ok((
                Path::new("/etc/resolver").join(&self.zone),
                format!("{header}\nnameserver {ip}\nport {port}\n"),
            )),
            _ => bail!("unsupported host DNS platform {platform}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_resolver_formats() -> Result<()> {
        let cfg = Config::new("Orch.Local.", "0.0.0.0:53")?;
        assert_eq!(cfg.zone, "orch.local");
        let (_, linux) = cfg.file("linux")?;
        assert!(linux.ends_with("DNS=127.0.0.1\nDomains=~orch.local\n"));
        let (path, mac) = cfg.file("macos")?;
        assert_eq!(path, Path::new("/etc/resolver/orch.local"));
        assert!(mac.ends_with("nameserver 127.0.0.1\nport 53\n"));
        let (_, ipv6) = Config::new("orch.local", "[::]:15353")?.file("linux")?;
        assert!(ipv6.contains("DNS=[::1]:15353\n"));
        let (_, ipv4) = Config::new("orch.local", ":15353")?.file("linux")?;
        assert!(ipv4.contains("DNS=127.0.0.1:15353\n"));
        Ok(())
    }

    #[test]
    fn rejects_unsafe_or_invalid_inputs() {
        for zone in [
            "",
            ".",
            "../over",
            "-x.net",
            "x-.net",
            "a..org",
            "x\nfoo",
            ".org",
            "x/y",
            "*.example",
        ] {
            assert!(Config::new(zone, "127.0.0.1:53").is_err());
        }
        for endpoint in ["", "localhost:53", "1.2.3.4", ":0", ":70000", "[::1%9]:53"] {
            assert!(Config::new("orch.local", endpoint).is_err());
        }
    }
}
