//! Read-only workstation hints derived from this gateway's service DNS routes.
use super::Shared;
use axum::{Json, extract::State};
use orch_network::Route;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

pub(super) async fn bootstrap(State(state): State<Shared>) -> Json<Value> {
    Json(snapshot(&state.network.dns_zone, state.engine.routes()))
}

fn snapshot(zone: &str, routes: Vec<Route>) -> Value {
    let suffix = format!(".{zone}");
    let mut domains = BTreeMap::<String, BTreeSet<String>>::new();
    let mut advertised = BTreeSet::new();
    for (host, path, endpoints) in routes {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        // Empty paths designate DNS records. HTTP-only backends must not
        // become direct workload access suggestions.
        if !path.is_empty() || !host.ends_with(&suffix) {
            continue;
        }
        for endpoint in endpoints {
            let IpAddr::V4(ip) = endpoint.ip() else {
                continue;
            };
            if ip.is_private() {
                let route = format!("{ip}/32");
                advertised.insert(route.clone());
                domains.entry(host.clone()).or_default().insert(route);
            }
        }
    }
    json!({
        "backend": "wireguard",
        "dns_zone": zone,
        "container_routes": advertised,
        "domains": domains,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_private_workload_addresses_in_the_configured_zone_are_advertised() {
        let alias = "10.1.1.2:5432".parse().unwrap();
        let excluded = "10.1.1.4:80".parse().unwrap();
        let routes = vec![
            (
                "DB.Shop.Lab.Orch.".into(),
                String::new(),
                vec![
                    alias,
                    "10.1.1.2:80".parse().unwrap(),
                    "192.168.34.2:0".parse().unwrap(),
                    "127.0.0.1:80".parse().unwrap(),
                    "192.0.2.1:53".parse().unwrap(),
                    "[fd00::1]:443".parse().unwrap(),
                ],
            ),
            ("replica.shop.lab.orch".into(), String::new(), vec![alias]),
            (
                "service.shop.lab.orch".into(),
                "/api".into(),
                vec![excluded],
            ),
            ("other.notlab.orch".into(), String::new(), vec![excluded]),
            ("stopped.shop.lab.orch".into(), String::new(), vec![]),
        ];
        assert_eq!(
            snapshot("lab.orch", routes),
            json!({
                "backend": "wireguard",
                "dns_zone": "lab.orch",
                "container_routes": ["10.1.1.2/32","192.168.34.2/32"],
                "domains": {
                    "db.shop.lab.orch": ["10.1.1.2/32","192.168.34.2/32"],
                    "replica.shop.lab.orch": ["10.1.1.2/32"],
                }
            })
        );
    }
}
