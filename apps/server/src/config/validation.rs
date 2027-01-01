//! Host, identity, endpoint and resource constraints on the resolved configuration.
use super::Config;
use anyhow::{Result, ensure};
use url::{Host, Url};

pub(crate) fn check_url(value: &str) -> Result<()> {
    let url = Url::parse(value)?;
    let local = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain("localhost")) => true,
        _ => false,
    };
    ensure!(
        url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/"
            && (url.scheme() == "https" || (url.scheme() == "http" && local)),
        "expected a base HTTPS URL (HTTP is limited to loopback)"
    );
    Ok(())
}

impl Config {
    pub(super) fn validate(&self) -> Result<()> {
        let valid_name = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        ensure!(valid_name(&self.node), "invalid node name");
        if self.advertise {
            ensure!(
                !self.worker_only,
                "worker-only cannot advertise a controller"
            );
            let origin = self.public_url.as_deref().ok_or_else(|| {
                anyhow::anyhow!("--advertise requires --public-url with a reachable HTTPS origin")
            })?;
            orch_rendezvous::Controller::parse(origin)?;
            ensure!(
                self.worker_token.is_some(),
                "--advertise requires ORCH_WORKER_TOKEN"
            );
        }
        ensure!(!self.data_dir.as_os_str().is_empty(), "data_dir is empty");
        if let Some(path) = &self.storage {
            ensure!(!path.as_os_str().is_empty(), "storage path is empty");
        }
        ensure!(
            self.cpu > 0 && self.memory_mb > 0 && self.concurrency > 0,
            "worker capacity must be positive"
        );
        ensure!(
            self.toolchains.iter().all(|s| !s.trim().is_empty()),
            "empty toolchain"
        );
        if self.worker_only {
            ensure!(
                self.controller.is_some() && self.worker_token.is_some(),
                "worker-only requires controller and ORCH_WORKER_TOKEN"
            );
            ensure!(
                !self.local_worker
                    && self.raft.is_none()
                    && self.gossip.is_none()
                    && self.dns.is_none()
                    && self.ingress.is_none()
                    && self.ingress_http.is_empty()
                    && self.ingress_https.is_empty()
                    && self.service_peers.is_empty(),
                "worker-only cannot serve control plane features"
            );
        } else {
            ensure!(!self.token.is_empty(), "set ORCH_TOKEN for the API");
            ensure!(
                self.bind.ip().is_loopback() || self.admin_token.is_some(),
                "a non-loopback API listener requires ORCH_ADMIN_TOKEN"
            );
        }
        let mut credentials = Vec::new();
        for key in [
            (!self.token.is_empty()).then_some(&self.token),
            self.admin_token.as_ref(),
            self.worker_token.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            ensure!(
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()),
                "tokens must contain visible ASCII without whitespace"
            );
            ensure!(
                !credentials.contains(&key),
                "worker, admin and client credentials must be distinct"
            );
            credentials.push(key);
        }
        if !self.service_peers.is_empty() {
            ensure!(
                self.admin_token.is_some(),
                "service_peers require ORCH_ADMIN_TOKEN"
            );
            ensure!(
                self.service_peers
                    .keys()
                    .all(|v| valid_name(v) && v != &self.node),
                "invalid service peer name or self-reference"
            );
        }
        for url in self
            .controller
            .iter()
            .chain(self.public_url.iter())
            .chain(self.controllers.values())
            .chain(self.service_peers.values())
        {
            check_url(url)?;
        }
        ensure!(
            self.ingress.is_none()
                || (self.ingress_http.is_empty() && self.ingress_https.is_empty()),
            "use either ingress or the explicit ingress_http/ingress_https listeners"
        );
        let mut bindings = std::collections::HashSet::new();
        for addr in self.ingress_http.iter().chain(&self.ingress_https) {
            ensure!(
                addr.port() == 0 || bindings.insert(addr),
                "duplicate ingress listener {addr}"
            );
        }
        for addr in [Some(self.bind), self.dns, self.ingress, self.gossip]
            .into_iter()
            .flatten()
            .chain(self.ingress_http.iter().chain(&self.ingress_https).copied())
        {
            ensure!(
                self.allow_remote || addr.ip().is_loopback(),
                "listener {addr} requires explicit allow_remote"
            );
        }
        if self.gossip.is_some() {
            ensure!(
                self.gossip_secret.as_ref().is_some_and(|s| s.len() == 32),
                "ORCH_GOSSIP_SECRET must be exactly 32 bytes"
            );
        } else {
            ensure!(
                !self.gossip_auto_join && self.gossip_advertise.is_none() && self.seeds.is_empty(),
                "gossip options require a gossip listener"
            );
        }
        Ok(())
    }
}
