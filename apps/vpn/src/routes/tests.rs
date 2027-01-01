use super::{Snapshot, endpoint};
use crate::profile::{Role, parse};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;

#[test]
fn discovery_url_restricts_admin_token_to_https_or_loopback() {
    for server in [
        "https://gateway.example/control",
        "https://gateway.example/control/api/v1/",
    ] {
        assert_eq!(
            endpoint(server).unwrap().as_str(),
            "https://gateway.example/control/api/v1/orch-vpn/bootstrap"
        );
    }
    assert!(endpoint("http://127.0.0.1:17443").is_ok());
    for bad in [
        "http://gateway.example",
        "http://localhost.example",
        "https://user:pass@gateway.example",
        "https://gateway.example?token=bad",
        "https://gateway.example/#bad",
    ] {
        assert!(endpoint(bad).is_err());
    }
}

fn hints(routes: &[&str]) -> Snapshot {
    serde_json::from_value(json!({
        "backend":"wireguard",
        "dns_zone":"dev.orch",
        "container_routes": routes,
        "domains": {"db.app.dev.orch": routes}
    }))
    .unwrap()
}

fn workstation() -> crate::profile::Plan {
    let raw = format!(
        "[Interface]\nAddress = 10.98.0.1/32\nPrivateKey = {}\n[Peer]\nPublicKey = {}\nAllowedIPs = 10.98.0.2/32, 172.20.0.0/24\nEndpoint = 192.168.1.1:51820\n",
        STANDARD.encode([1; 32]),
        STANDARD.encode([2; 32])
    );
    parse(&raw, Role::Workstation).unwrap()
}

#[test]
fn distinguishes_subnet_coverage_and_conflicts_without_revealing_keys() {
    let preview = hints(&[
        "10.98.0.1/32",
        "192.168.1.1/32",
        "172.20.0.3/32",
        "172.20.0.3/32",
        "172.20.1.4/32",
    ])
    .preview("orch-lab", &workstation())
    .unwrap();
    assert_eq!(preview["missing"], json!(["172.20.1.4/32"]));
    assert_eq!(preview["covered"], json!(["172.20.0.3/32"]));
    assert_eq!(
        preview["conflicts"],
        json!(["10.98.0.1/32", "192.168.1.1/32"])
    );
    assert_eq!(preview["unmatched_allowed_ips"], json!(["10.98.0.2/32"]));
    assert!(!preview.to_string().contains(&STANDARD.encode([1; 32])));
}

#[test]
fn rejects_unsafe_or_inconsistent_suggestions() {
    let profile = workstation();
    for invalid in [
        "10.2.0.0/24",
        "0.0.0.0/0",
        "127.0.0.1/32",
        "8.8.8.8/32",
        "::1/128",
    ] {
        assert!(hints(&[invalid]).preview("orch-lab", &profile).is_err());
    }
    let mut snapshot = hints(&["10.2.0.1/32"]);
    snapshot.domains.clear();
    assert!(snapshot.preview("orch-lab", &profile).is_err());
}
