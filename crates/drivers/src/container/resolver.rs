//! Shared resolver settings for OCI and CRI containers.
use crate::{Outcome, name};
use serde_json::{Value, json};
use std::process::Command;

#[derive(Debug)]
pub(super) struct Resolver {
    ip: std::net::IpAddr,
    searches: Vec<String>,
}

impl Resolver {
    pub(super) fn from_env(app: &str, zone: &str) -> Outcome<Option<Self>> {
        fn value(key: &str) -> Outcome<Option<String>> {
            std::env::var_os(key)
                .map(|s| s.into_string().map_err(|_| format!("{key} must be UTF-8")))
                .transpose()
        }
        let search = value("ORCH_CONTAINER_DNS_SEARCH")?;
        let ip = value("ORCH_CONTAINER_DNS")?;
        Self::configured(app, zone, ip.as_deref(), search.as_deref())
    }

    fn configured(
        app: &str,
        zone: &str,
        ip: Option<&str>,
        search: Option<&str>,
    ) -> Outcome<Option<Self>> {
        let mut resolver = Self::parse(ip, search, zone)?;
        if let Some(dns) = &mut resolver {
            dns.prepend_app(app, zone)?;
        }
        Ok(resolver)
    }

    fn prepend_app(&mut self, app: &str, zone: &str) -> Outcome<()> {
        if app.is_empty() {
            return Ok(());
        }
        if name(app).is_err()
            || app
                .split('.')
                .any(|part| part.is_empty() || part.len() > 63)
        {
            return Err("invalid application name for DNS search".into());
        }
        let suffix = format!("{}.{zone}", app.to_ascii_lowercase());
        self.searches.retain(|s| s != &suffix);
        self.searches.insert(0, suffix);
        Ok(())
    }

    fn parse(ip: Option<&str>, search: Option<&str>, zone: &str) -> Outcome<Option<Self>> {
        let Some(ip) = ip else {
            if search.is_some() {
                return Err("ORCH_CONTAINER_DNS_SEARCH requires ORCH_CONTAINER_DNS".into());
            }
            return Ok(None);
        };
        let ip = ip
            .trim()
            .parse::<std::net::IpAddr>()
            .map_err(|_| "ORCH_CONTAINER_DNS must be an IP address without a port")?;
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
            return Err(
                "ORCH_CONTAINER_DNS must be a resolver reachable from the container".into(),
            );
        }
        let mut searches = Vec::new();
        for entry in search.unwrap_or(zone).split(',') {
            let suffix = entry
                .trim()
                .strip_suffix('.')
                .unwrap_or(entry.trim())
                .to_ascii_lowercase();
            if suffix.len() > 253
                || suffix.split('.').any(|label| {
                    label.is_empty()
                        || label.len() > 63
                        || label.starts_with('-')
                        || label.ends_with('-')
                        || !label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
            {
                return Err("invalid ORCH_CONTAINER_DNS_SEARCH domain".into());
            }
            if !searches.contains(&suffix) {
                searches.push(suffix);
            }
        }
        Ok(Some(Self { ip, searches }))
    }

    pub(super) fn apply(&self, cmd: &mut Command) {
        cmd.arg("--dns").arg(self.ip.to_string());
        for suffix in &self.searches {
            cmd.arg("--dns-search").arg(suffix);
        }
    }

    pub(super) fn apply_cri(&self, pod: &mut Value) {
        pod["dns_config"] = json!({"servers":[self.ip.to_string()],"searches":self.searches});
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, Resolver, json};
    #[test]
    fn service_zone_controls_search_for_oci_and_cri() {
        let dns = Resolver::configured("APP", "svc.example", Some("10.0.0.2"), None)
            .unwrap()
            .unwrap();
        assert_eq!(dns.searches, ["app.svc.example", "svc.example"]);
        let dns = Resolver::configured(
            "APP",
            "svc.example",
            Some("10.0.0.2"),
            Some("corp,app.svc.example"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dns.searches, ["app.svc.example", "corp"]);
        assert!(
            Resolver::configured("APP", "svc.example", None, None)
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn app_dns_is_first_and_unique() {
        let mut dns = Resolver::parse(Some("10.0.0.2"), Some("orch,app.orch,corp"), "orch")
            .unwrap()
            .unwrap();
        dns.prepend_app("APP", "orch").unwrap();
        dns.prepend_app("", "orch").unwrap();
        assert_eq!(dns.searches, ["app.orch", "orch", "corp"]);
        assert!(dns.prepend_app("bad,corp", "orch").is_err());
    }
    #[test]
    fn dns_is_opt_in_and_validated() {
        assert!(Resolver::parse(None, None, "orch").unwrap().is_none());
        assert!(Resolver::parse(None, Some("orch"), "orch").is_err());
        for ip in ["127.0.0.1", "::", "10.0.0.2:5353", "--privileged"] {
            assert!(Resolver::parse(Some(ip), None, "orch").is_err());
        }
        assert!(Resolver::parse(Some("10.0.0.2"), Some("bad..suffix"), "orch").is_err());
        assert_eq!(
            Resolver::parse(Some("10.0.0.2"), None, "orch")
                .unwrap()
                .unwrap()
                .searches,
            ["orch"]
        );
    }
    #[test]
    fn resolver_options_match_oci_and_cri() {
        let dns = Resolver::parse(Some("fd00::2"), Some("Site.orch., orch,ORCH"), "orch")
            .unwrap()
            .unwrap();
        for runtime in ["docker", "podman"] {
            let mut cmd = Command::new(runtime);
            dns.apply(&mut cmd);
            assert_eq!(
                cmd.get_args()
                    .map(|v| v.to_str().unwrap())
                    .collect::<Vec<_>>(),
                [
                    "--dns",
                    "fd00::2",
                    "--dns-search",
                    "site.orch",
                    "--dns-search",
                    "orch"
                ]
            );
        }
        let mut pod = json!({});
        dns.apply_cri(&mut pod);
        assert_eq!(
            pod["dns_config"],
            json!({"servers":["fd00::2"],"searches":["site.orch","orch"]})
        );
    }
}
