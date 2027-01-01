//! Allow only a small, routable subset of WireGuard configuration. Do not
//! return config lines in errors, even for malformed or unknown properties.
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;

use base64::{Engine, engine::general_purpose::STANDARD};
use clap::ValueEnum;
use ipnet::Ipv4Net;

#[derive(Clone, Copy, ValueEnum, Debug, PartialEq, Eq)]
pub enum Role {
    Gateway,
    Workstation,
}

pub struct Plan {
    pub address: Ipv4Net,
    pub routes: Vec<Ipv4Net>,
    pub peers: usize,
    pub endpoint: Option<std::net::Ipv4Addr>,
}

type Fields<'a> = BTreeMap<&'a str, &'a str>;

fn parse_sections(input: &str) -> Result<Vec<Fields<'_>>, String> {
    let mut sections = Vec::new();
    for (i, raw) in input.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        match line {
            "[Interface]" if sections.is_empty() => sections.push(Fields::new()),
            "[Peer]" if !sections.is_empty() => sections.push(Fields::new()),
            _ => {
                let error = || format!("invalid, duplicate or unsupported field on line {}", i + 1);
                let (key, value) = line.split_once('=').ok_or_else(error)?;
                let (key, value) = (key.trim(), value.trim());
                let allowed = if sections.len() == 1 {
                    matches!(key, "Address" | "PrivateKey" | "ListenPort")
                } else {
                    matches!(
                        key,
                        "PublicKey"
                            | "PresharedKey"
                            | "AllowedIPs"
                            | "Endpoint"
                            | "PersistentKeepalive"
                    )
                };
                if !allowed
                    || value.is_empty()
                    || sections
                        .last_mut()
                        .ok_or_else(error)?
                        .insert(key, value)
                        .is_some()
                {
                    return Err(error());
                }
            }
        }
    }
    if sections.len() < 2 {
        return Err("expected one [Interface] followed by at least one [Peer]".into());
    }
    Ok(sections)
}

fn key(value: Option<&&str>) -> Result<(), String> {
    match value.and_then(|s| STANDARD.decode(s).ok()) {
        Some(bytes) if bytes.len() == 32 && bytes.iter().any(|&b| b != 0) => Ok(()),
        _ => Err("missing or malformed WireGuard key".into()),
    }
}

fn private_network(value: &str) -> Result<Ipv4Net, String> {
    let net: Ipv4Net = value.parse().map_err(|_| "expected IPv4 CIDR")?;
    if !net.network().is_private() || !net.broadcast().is_private() || net.addr() != net.network() {
        return Err("routes must be canonical private IPv4 networks".into());
    }
    Ok(net)
}

pub fn parse(input: &str, role: Role) -> Result<Plan, String> {
    if input
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
        || input.replace("\r\n", "").contains('\r')
    {
        return Err("unsupported control characters in profile".into());
    }
    let sections = parse_sections(input)?;
    let interface = &sections[0];
    key(interface.get("PrivateKey"))?;
    let address = private_network(interface.get("Address").ok_or("missing Address")?)?;
    if address.prefix_len() != 32 {
        return Err("interface Address must be a private IPv4 /32".into());
    }
    let peers = &sections[1..];
    if role == Role::Workstation && peers.len() != 1 {
        return Err("workstation requires exactly one gateway peer".into());
    }
    if role == Role::Gateway || interface.contains_key("ListenPort") {
        interface
            .get("ListenPort")
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|p| *p > 0)
            .ok_or("missing or invalid ListenPort")?;
    }
    let mut keys = HashSet::new();
    let mut routes: Vec<Ipv4Net> = Vec::new();
    for peer in peers {
        key(peer.get("PublicKey"))?;
        if !keys.insert(peer["PublicKey"]) {
            return Err("duplicate peer".into());
        }
        if peer.contains_key("PresharedKey") {
            key(peer.get("PresharedKey"))?;
        }
        if let Some(seconds) = peer.get("PersistentKeepalive") {
            seconds
                .parse::<u16>()
                .map_err(|_| "invalid PersistentKeepalive")?;
        }
        let allowed = peer.get("AllowedIPs").ok_or("missing AllowedIPs")?;
        if role == Role::Gateway && allowed.contains(',') {
            return Err("a gateway grants a single /32 per workstation".into());
        }
        for raw in allowed.split(',') {
            let net = private_network(raw.trim())?;
            if role == Role::Gateway && net.prefix_len() != 32 {
                return Err("a gateway grants a single /32 per workstation".into());
            }
            if net.contains(&address.addr())
                || routes.iter().any(|n| n.contains(&net) || net.contains(n))
            {
                return Err("overlapping peer routes or route includes own address".into());
            }
            routes.push(net);
        }
    }
    let mut workstation_endpoint = None;
    for peer in peers {
        if role == Role::Workstation || peer.contains_key("Endpoint") {
            let endpoint = peer
                .get("Endpoint")
                .and_then(|s| s.parse::<SocketAddr>().ok())
                .filter(|e| e.port() != 0 && !e.ip().is_unspecified() && !e.ip().is_multicast())
                .ok_or("expected Endpoint with literal IP and nonzero port")?;
            if let Some(ip) = match endpoint {
                SocketAddr::V4(v4) => Some(*v4.ip()),
                SocketAddr::V6(v6) => v6.ip().to_ipv4_mapped(),
            } {
                if routes.iter().any(|n| n.contains(&ip)) || address.contains(&ip) {
                    return Err("endpoint conflicts with a tunnel route".into());
                }
                if role == Role::Workstation {
                    workstation_endpoint = Some(ip);
                }
            }
        }
    }
    Ok(Plan {
        address,
        routes,
        peers: peers.len(),
        endpoint: workstation_endpoint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> String {
        format!(
            "[Interface]\nAddress = 10.98.0.1/32\nPrivateKey = {}\nListenPort = 51820\n[Peer]\nPublicKey = {}\nAllowedIPs = 10.98.0.2/32\n",
            STANDARD.encode([1; 32]),
            STANDARD.encode([2; 32])
        )
    }

    #[test]
    fn roles_have_distinct_requirements() {
        assert!(parse(&fixture(), Role::Gateway).is_ok());
        assert!(parse(&fixture(), Role::Workstation).is_err());
        let profile = fixture() + "Endpoint = 192.0.2.1:51820\n";
        assert!(parse(&profile, Role::Workstation).is_ok());
        for ip in ["10.98.0.2", "[::ffff:10.98.0.2]"] {
            assert!(parse(&profile.replace("192.0.2.1", ip), Role::Workstation).is_err());
        }
    }

    #[test]
    fn refuse_hooks_and_unsafe_routes() {
        let profile = fixture() + "Endpoint = 192.0.2.1:51820\n";
        for suffix in [
            "PostUp = command",
            "DNS = 10.0.0.1",
            "SaveConfig = true",
            "AllowedIPs=10.0.0.1/32",
        ] {
            assert!(parse(&format!("{profile}{suffix}"), Role::Workstation).is_err());
        }
        for bad in [
            "0.0.0.0/0",
            "8.8.8.8/32",
            "10.98.0.1/32",
            "10.0.0.0/7",
            "10.0.0.0/24,10.0.0.1/32",
        ] {
            assert!(parse(&profile.replace("10.98.0.2/32", bad), Role::Workstation).is_err());
        }
    }
}
