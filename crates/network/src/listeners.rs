//! Bind every requested socket before starting any ingress server.
use super::{Network, Settings, Table, dns, ingress, invalid, setting, tls};
use arc_swap::ArcSwap;
use std::{io, net::SocketAddr, sync::Arc};
use tokio::{
    net::{TcpListener, UdpSocket},
    task::JoinSet,
};

/// Reserve space for two 48-byte service labels and the separating dots.
pub fn normalize_zone(zone: &str) -> Result<String, String> {
    let zone = zone.trim();
    let zone = zone.strip_suffix('.').unwrap_or(zone).to_ascii_lowercase();
    if zone.len() > 253 - 2 * (48 + 1) || !valid_domain(&zone) {
        return Err("DNS zone must contain valid DNS labels and fit within 155 bytes".into());
    }
    Ok(zone)
}

pub(super) fn valid_domain(domain: &str) -> bool {
    domain.len() <= 253
        && domain.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

pub struct Listeners {
    pub dns: Option<SocketAddr>,
    pub dns_zone: String,
    /// Single listener choosing its protocol from the certificate settings.
    pub ingress: Option<SocketAddr>,
    pub ingress_http: Vec<SocketAddr>,
    pub ingress_https: Vec<SocketAddr>,
}

impl Default for Listeners {
    fn default() -> Self {
        Self {
            dns: None,
            dns_zone: "orch".into(),
            ingress: None,
            ingress_http: Vec::new(),
            ingress_https: Vec::new(),
        }
    }
}

impl Listeners {
    pub async fn bind(self) -> io::Result<Network> {
        self.bind_with_settings(&setting).await
    }

    pub(super) async fn bind_with_settings(
        mut self,
        settings: Settings<'_>,
    ) -> io::Result<Network> {
        let dns_zone = normalize_zone(&self.dns_zone).map_err(|err| invalid(&err))?;
        if self.ingress.is_some()
            && (!self.ingress_http.is_empty() || !self.ingress_https.is_empty())
        {
            return Err(invalid(
                "choose --ingress or the explicit HTTP and HTTPS listeners",
            ));
        }
        let table = Arc::new(ArcSwap::from_pointee(Table::default()));
        let mut tasks = JoinSet::new();
        let dns = if let Some(addr) = self.dns {
            let tcp = TcpListener::bind(addr).await?;
            let local = tcp.local_addr()?;
            let udp = UdpSocket::bind(local).await?;
            let resolver = dns::Resolver::from_settings(table.clone(), local, &dns_zone, settings)?;
            Some((local, tcp, udp, resolver))
        } else {
            None
        };

        // Do not start DNS or ACME if even one requested port is unavailable.
        if let Some(addr) = self.ingress {
            self.ingress_http.push(addr);
        }
        let mut http = bind_all(&mut self.ingress_http).await?;
        let mut https = bind_all(&mut self.ingress_https).await?;
        let tls = if self.ingress.is_some() || !https.is_empty() {
            tls::Config::from_settings(&mut tasks, settings)?
        } else {
            None
        };
        if self.ingress.is_some() && tls.is_some() {
            https = std::mem::take(&mut http);
            self.ingress_https = std::mem::take(&mut self.ingress_http);
        }
        if !https.is_empty() && tls.is_none() {
            return Err(invalid(
                "HTTPS ingress requires TLS certificate and key or ACME domains",
            ));
        }
        let dns_addr = dns.map(|(local, tcp, udp, resolver)| {
            tasks.spawn(dns::tcp(tcp, resolver.clone()));
            tasks.spawn(dns::udp(udp, resolver));
            local
        });
        for listener in http {
            tasks.spawn(ingress::serve(listener, table.clone(), None));
        }
        for listener in https {
            tasks.spawn(ingress::serve(listener, table.clone(), tls.clone()));
        }
        Ok(Network {
            table,
            _tasks: tasks,
            dns_addr,
            dns_zone,
            ingress_addr: self
                .ingress_http
                .first()
                .or(self.ingress_https.first())
                .copied(),
            ingress_http: self.ingress_http,
            ingress_https: self.ingress_https,
        })
    }
}

async fn bind_all(addresses: &mut [SocketAddr]) -> io::Result<Vec<TcpListener>> {
    let mut listeners = Vec::with_capacity(addresses.len());
    for addr in addresses {
        let listener = TcpListener::bind(*addr).await?;
        *addr = listener.local_addr()?;
        listeners.push(listener);
    }
    Ok(listeners)
}

#[cfg(test)]
mod tests;
