//! Short syntax shared between .orch documents and Compose imports.
use orch_drivers::ContainerOptions;
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, Ipv6Addr},
};

fn bind_ip(text: &str) -> Option<String> {
    if let Some(v6) = text.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Some(v6.parse::<Ipv6Addr>().ok()?.to_string());
    }
    Some(text.parse::<Ipv4Addr>().ok()?.to_string())
}

fn port(text: &str) -> Option<u16> {
    text.parse::<u16>()
        .ok()
        .filter(|n| *n > 0 && text.bytes().all(|b| b.is_ascii_digit()))
}

fn mapping(entry: &str) -> Option<(Option<String>, u16, u16)> {
    let (prefix, guest) = entry.rsplit_once(':')?;
    let (ip, host) = match prefix.rsplit_once(':') {
        Some((ip, host)) => (Some(bind_ip(ip)?), host),
        None => (None, prefix),
    };
    Some((ip, port(host)?, port(guest)?))
}

pub(super) fn parse(
    entries: &[String],
    options: &mut ContainerOptions,
) -> Result<BTreeMap<u16, u16>, String> {
    let mut tcp = BTreeMap::new();
    for entry in entries {
        let (pair, protocol) = entry.split_once('/').unwrap_or((entry, "tcp"));
        let (ip, host, guest) = mapping(pair)
            .ok_or("expected [IP:]HOST:GUEST with optional /tcp or /udp, bracket IPv6 addresses")?;
        // Both protocols share a single bind address. Refuse to widen or
        // silently narrow a binding when the two declarations disagree.
        if (tcp.contains_key(&host) || options.udp_ports.contains_key(&host))
            && options.host_ips.get(&host) != ip.as_ref()
        {
            return Err(format!("conflicting bind addresses for host port {host}"));
        }
        let ports = match protocol {
            "tcp" => &mut tcp,
            "udp" => &mut options.udp_ports,
            _ => return Err("published ports require tcp or udp".into()),
        };
        if ports.insert(host, guest).is_some() {
            return Err(format!("duplicate host port {host}/{protocol}"));
        }
        if let Some(ip) = ip {
            options.host_ips.insert(host, ip);
        }
    }
    Ok(tcp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ambiguous_or_invalid_mappings() {
        for entry in [
            "localhost:80:80",
            "127.0.0.1:0:80",
            "127.0.0.1:8080:65536",
            "80:80/sctp",
            "::1:5353:53/udp",
            "8080:80/udp",
            "127.0.0.2:8080:80/udp",
            "127.0.0.1:8080:8080/tcp",
        ] {
            let entries = ["127.0.0.1:8080:80".to_owned(), entry.to_owned()];
            assert!(
                parse(&entries, &mut ContainerOptions::default()).is_err(),
                "{entry}"
            );
        }
    }
}
