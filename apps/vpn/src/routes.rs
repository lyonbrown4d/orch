//! Compare a local WireGuard profile with the selected gateway's DNS snapshot.
//! The profile never leaves the workstation. No WireGuard process is invoked.
use crate::profile::Plan;
use ipnet::Ipv4Net;
use reqwest::{Certificate, Url, blocking::Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Read,
    time::Duration,
};

#[cfg(test)]
mod tests;

const RESPONSE_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Deserialize)]
pub(super) struct Snapshot {
    backend: String,
    dns_zone: String,
    container_routes: BTreeSet<String>,
    domains: BTreeMap<String, BTreeSet<String>>,
}

fn endpoint(server: &str) -> Result<Url, String> {
    let mut url = Url::parse(server).map_err(|_| "invalid control API URL")?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || (local && url.scheme() == "http"))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("expected HTTPS control API without credentials, query or fragment. HTTP is limited to loopback".into());
    }
    let prefix = url.path().trim_end_matches('/');
    let prefix = prefix.strip_suffix("/api/v1").unwrap_or(prefix);
    url.set_path(&format!("{prefix}/api/v1/orch-vpn/bootstrap"));
    Ok(url)
}

pub(super) fn fetch(server: &str) -> Result<Snapshot, String> {
    let url = endpoint(server)?;
    let token = env::var("ORCH_ADMIN_TOKEN")
        .or_else(|_| env::var("ORCH_TOKEN"))
        .map_err(|_| "set ORCH_ADMIN_TOKEN to the gateway administrator credential")?;
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("invalid administrator credential".into());
    }
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15));
    if let Some(path) = env::var_os("ORCH_CA_FILE") {
        let pem = fs::read(path).map_err(|_| "cannot read ORCH_CA_FILE")?;
        let roots = Certificate::from_pem_bundle(&pem).map_err(|_| "invalid ORCH_CA_FILE")?;
        if roots.is_empty() {
            return Err("no certificates in ORCH_CA_FILE".into());
        }
        for root in roots {
            builder = builder.add_root_certificate(root);
        }
    }
    let response = builder
        .build()
        .map_err(|_| "cannot initialize HTTPS client")?
        .get(url)
        .bearer_auth(token)
        .send()
        .map_err(|_| "cannot reach gateway API, check address and TLS trust")?;
    if !response.status().is_success() {
        return Err(format!(
            "gateway returned HTTP {}",
            response.status().as_u16()
        ));
    }
    let mut bytes = Vec::new();
    response
        .take(RESPONSE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read gateway response")?;
    if bytes.len() as u64 > RESPONSE_LIMIT {
        return Err("gateway response exceeds 4 MiB".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid route discovery response".into())
}

impl Snapshot {
    pub(super) fn preview(&self, name: &str, plan: &Plan) -> Result<Value, String> {
        let suffix = format!(".{}", self.dns_zone);
        let advertised = self.domains.values().flatten().collect::<BTreeSet<_>>();
        if self.backend != "wireguard"
            || self.dns_zone.is_empty()
            || self.domains.keys().any(|host| !host.ends_with(&suffix))
            || !advertised.into_iter().eq(self.container_routes.iter())
        {
            return Err("inconsistent route discovery response".into());
        }
        let mut covered = Vec::new();
        let mut missing = Vec::new();
        let mut conflicts = Vec::new();
        let mut unused: BTreeSet<_> = plan.routes.iter().copied().collect();
        for cidr in &self.container_routes {
            let net = cidr
                .parse::<Ipv4Net>()
                .ok()
                .filter(|n| n.prefix_len() == 32 && n.addr().is_private())
                .ok_or("gateway must advertise only private IPv4 /32 routes")?;
            if net == plan.address || Some(net.addr()) == plan.endpoint {
                conflicts.push(cidr);
            } else if let Some(route) = plan.routes.iter().find(|r| r.contains(&net.addr())) {
                unused.remove(route);
                covered.push(cidr);
            } else {
                missing.push(cidr);
            }
        }
        Ok(json!({
            "interface": name,
            "dns_zone": self.dns_zone,
            "domains": self.domains,
            "allowed_ips": plan.routes.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "covered": covered,
            "missing": missing,
            "conflicts": conflicts,
            "unmatched_allowed_ips": unused.iter().map(ToString::to_string).collect::<Vec<_>>(),
        }))
    }
}
