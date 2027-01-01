use anyhow::{Context, Result, ensure};
use serde::Serialize;
use url::{Host, Url};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Controller {
    pub(super) origin: String,
    pub(super) port: u16,
    authority: String,
}

impl Controller {
    pub fn parse(value: &str) -> Result<Self> {
        let url = parse(value, false)?;
        let port = url.port().unwrap_or(443);
        let origin = url.origin().ascii_serialization();
        // One TXT entry is limited to 255 bytes including "api=".
        ensure!(origin.len() <= 251, "public URL too long for DNS-SD");
        Ok(Self {
            authority: format!("{}:{port}", url.host_str().context("missing HTTPS host")?),
            origin,
            port,
        })
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn authority(&self) -> &str {
        &self.authority
    }
}

/// The address supplied by the operator is the sole source of the target URL.
/// Discovery only confirms that a matching authority was visible.
pub struct Trusted(Controller);

impl Trusted {
    pub fn parse(authority: &str) -> Result<Self> {
        let approved = Controller::parse(&format!("https://{authority}"))?;
        ensure!(
            approved.authority.eq_ignore_ascii_case(authority),
            "--trust requires an exact host:port (including :443 for the default HTTPS port)"
        );
        Ok(Self(approved))
    }

    pub fn select(self, records: &[Controller]) -> Result<String> {
        ensure!(
            records.contains(&self.0),
            "no advertisement matched the approved host and port"
        );
        Ok(self.0.origin)
    }
}

pub fn explicit_controller(value: &str) -> Result<String> {
    Ok(parse(value, true)?.origin().ascii_serialization())
}

fn parse(value: &str, explicit: bool) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| anyhow::anyhow!("invalid controller URL"))?;
    let local = match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    // Reject paths before URL normalization can erase dot segments or
    // reinterpret backslashes, credentials or control characters.
    let authority = value
        .split_once("://")
        .map(|(_, s)| s.strip_suffix('/').unwrap_or(s))
        .unwrap_or("");
    ensure!(
        url.has_host()
            && (url.scheme() == "https" || (explicit && local && url.scheme() == "http"))
            && !authority.is_empty()
            && !authority.contains(['/', '\\', '@', '?', '#', '%'])
            && value.bytes().all(|b| b.is_ascii_graphic())
            && !authority.ends_with(':')
            && url.port_or_known_default().is_some_and(|port| port != 0)
            && url.path() == "/"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected an HTTPS origin without credentials, query, fragment or path (direct HTTP only on loopback)"
    );
    if !explicit {
        let reachable = match url.host() {
            Some(Host::Domain(name)) => {
                let name = name.trim_end_matches('.');
                !name.is_empty() && name != "localhost" && !name.ends_with(".localhost")
            }
            Some(Host::Ipv4(ip)) => {
                !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast()
            }
            Some(Host::Ipv6(ip)) => {
                !ip.is_unspecified() && !ip.is_multicast() && ip.to_ipv4_mapped().is_none()
            }
            None => false,
        };
        ensure!(
            !local && reachable,
            "advertised controller requires a non-loopback host or unicast address"
        );
    }
    Ok(url)
}
