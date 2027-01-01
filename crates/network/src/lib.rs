//! DNS and HTTP consume one immutable snapshot of ready service endpoints.
//! A refresh never takes a listener offline or resets round-robin cursors.
mod dns;
mod ingress;
mod tls;

use arc_swap::ArcSwap;
use std::{
    collections::{BTreeSet, HashMap},
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    net::{TcpListener, UdpSocket},
    task::JoinSet,
};

/// Host name, path prefix and healthy backend addresses. An empty prefix
/// publishes DNS only. A slash publishes HTTP at the root of the host.
pub type Route = (String, String, Vec<SocketAddr>);
type Shared = Arc<ArcSwap<Table>>;
type Settings = fn(&str) -> io::Result<Option<String>>;

#[derive(Default)]
struct Table {
    dns: HashMap<String, BTreeSet<IpAddr>>,
    http: HashMap<String, HashMap<String, Pool>>,
}

#[derive(Default)]
struct Pool {
    addresses: Vec<SocketAddr>,
    cursor: Arc<AtomicUsize>,
}

fn canon(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn setting(key: &str) -> io::Result<Option<String>> {
    match std::env::var(key) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value.trim().to_owned())),
        Err(std::env::VarError::NotPresent) => Ok(None),
        _ => Err(invalid(&format!("{key} must be nonempty UTF-8"))),
    }
}

impl Table {
    fn refresh(&self, routes: Vec<Route>) -> Self {
        let mut new = Self::default();
        for (host, prefix, addresses) in routes {
            let host = canon(&host);
            if host.is_empty() {
                continue;
            }
            if prefix.is_empty() {
                new.dns
                    .entry(host)
                    .or_default()
                    .extend(addresses.iter().map(SocketAddr::ip));
            } else if prefix.starts_with('/') {
                let key = prefix.trim_end_matches('/').to_string();
                let pool = new.http.entry(host).or_default().entry(key).or_default();
                pool.addresses
                    .extend(addresses.into_iter().filter(|a| a.port() != 0));
            }
        }
        for (host, paths) in &mut new.http {
            for (prefix, pool) in paths {
                pool.addresses.sort_unstable();
                pool.addresses.dedup();
                if let Some(previous) = self.http.get(host).and_then(|p| p.get(prefix)) {
                    pool.cursor = previous.cursor.clone();
                }
            }
        }
        new
    }

    /// Longest segment match. An empty pool masks a broader route so an
    /// outage on a private endpoint cannot accidentally send traffic elsewhere.
    fn select<'a>(&self, host: &str, path: &'a str) -> Option<(Option<SocketAddr>, &'a str)> {
        let routes = self.http.get(&canon(host))?;
        let mut key = path;
        loop {
            if let Some(pool) = routes.get(key) {
                let next = pool.cursor.fetch_add(1, Ordering::Relaxed);
                let address = next
                    .checked_rem(pool.addresses.len())
                    .map(|i| pool.addresses[i]);
                let suffix = &path[key.len()..];
                return Some((address, if suffix.is_empty() { "/" } else { suffix }));
            }
            key = key.rsplit_once('/')?.0;
        }
    }
}

/// Dropping the handle stops accepting new connections.
pub struct Network {
    table: Shared,
    _tasks: JoinSet<()>,
    pub dns_addr: Option<SocketAddr>,
    pub ingress_addr: Option<SocketAddr>,
}

impl Network {
    /// Bind TCP and UDP to the same DNS port, even for ephemeral port zero.
    pub async fn bind(dns: Option<SocketAddr>, ingress: Option<SocketAddr>) -> io::Result<Self> {
        Self::bind_with_settings(dns, ingress, setting).await
    }

    async fn bind_with_settings(
        dns: Option<SocketAddr>,
        ingress: Option<SocketAddr>,
        settings: Settings,
    ) -> io::Result<Self> {
        let table = Arc::new(ArcSwap::from_pointee(Table::default()));
        let mut tasks = JoinSet::new();
        let mut dns_addr = None;
        let mut ingress_addr = None;
        if let Some(addr) = dns {
            let tcp = TcpListener::bind(addr).await?;
            let local = tcp.local_addr()?;
            let udp = UdpSocket::bind(local).await?;
            dns_addr = Some(local);
            let resolver = dns::Resolver::from_settings(table.clone(), local, settings)?;
            tasks.spawn(dns::tcp(tcp, resolver.clone()));
            tasks.spawn(dns::udp(udp, resolver));
        }
        if let Some(addr) = ingress {
            let listener = TcpListener::bind(addr).await?;
            ingress_addr = Some(listener.local_addr()?);
            let tls = tls::Config::from_settings(&mut tasks, settings)?;
            tasks.spawn(ingress::serve(listener, table.clone(), tls));
        }
        Ok(Self {
            table,
            _tasks: tasks,
            dns_addr,
            ingress_addr,
        })
    }

    /// Replace the entire route set, removing stale DNS and HTTP records.
    pub fn update(&self, routes: Vec<Route>) {
        let next = self.table.load().refresh(routes);
        self.table.store(Arc::new(next));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_uses_segments_and_survives_refresh() {
        let first = "127.0.0.1:80".parse().unwrap();
        let second = "127.0.0.1:81".parse().unwrap();
        let snapshot = vec![
            ("EXAMPLE.".into(), "/".into(), vec![first]),
            ("example".into(), "/api/".into(), vec![first, second, first]),
            ("example".into(), "/api/private".into(), vec![]),
        ];
        let table = Table::default().refresh(snapshot.clone());
        assert_eq!(table.select("Example", "/api"), Some((Some(first), "/")));
        let table = table.refresh(snapshot);
        assert_eq!(
            table.select("example", "/api/xyz"),
            Some((Some(second), "/xyz"))
        );
        assert_eq!(
            table.select("example", "/apix"),
            Some((Some(first), "/apix"))
        );
        assert_eq!(table.select("example", "/api/private"), Some((None, "/")));
        assert!(table.dns.is_empty());
        assert!(table.refresh(vec![]).select("example", "/").is_none());
    }
}
