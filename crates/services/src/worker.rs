//! Peer discovery, capacity and transport for service worker requests.
mod local;
use crate::{Engine, Workload, model::valid_name};
use serde::{Deserialize, Serialize};
use std::{net::IpAddr, time::Duration};

#[derive(Clone, Serialize, Deserialize)]
pub struct DriverRequest {
    #[serde(default)]
    controller: Option<u64>,
    node: String,
    op: String,
    app: String,
    workload: Workload,
    tail: usize,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DriverResponse {
    pub(crate) cpu: u64,
    pub(crate) memory: u64,
    pub(crate) address: String,
    pub(crate) logs: String,
    pub(crate) runtimes: Vec<String>,
    pub(crate) unhealthy: Option<String>,
    pub(crate) completed: bool,
}

#[derive(Clone)]
pub(crate) struct Peer {
    url: reqwest::Url,
    token: String,
    pub(crate) ip: Option<IpAddr>,
}

impl Engine {
    pub(crate) async fn refresh_peer_addresses(&self) -> Result<(), String> {
        let pending: Vec<_> = self
            .0
            .peers
            .read()
            .map_err(|_| "poisoned peers")?
            .iter()
            .filter(|(_, p)| p.url.domain().is_some() && p.ip.is_none())
            .map(|(name, p)| (name.clone(), p.url.clone()))
            .collect();
        for (node, url) in pending {
            let Some(host) = url.domain() else { continue };
            if let Ok(Ok(mut addrs)) =
                tokio::time::timeout(Duration::from_secs(1), tokio::net::lookup_host((host, 0)))
                    .await
                && let Some(addr) = addrs.next()
                && let Some(peer) = self
                    .0
                    .peers
                    .write()
                    .map_err(|_| "poisoned peers")?
                    .get_mut(&node)
                && peer.url == url
            {
                peer.ip = Some(addr.ip());
            }
        }
        Ok(())
    }
    pub async fn capacities(&self) -> Result<Vec<serde_json::Value>, String> {
        let mut nodes = vec![(self.0.node.clone(), String::from("local"))];
        nodes.extend(
            self.0
                .peers
                .read()
                .map_err(|_| "poisoned peers")?
                .iter()
                .map(|(node, p)| (node.clone(), p.url.origin().ascii_serialization())),
        );
        let mut out = Vec::with_capacity(nodes.len());
        for (node, address) in nodes {
            let result = self
                .dispatch(&node, "capacity", "", &Workload::default(), 0)
                .await;
            let reachable = result.is_ok();
            let info = result.unwrap_or_default();
            out.push(
                serde_json::json!({"node":node,"address":address,"reachable":reachable,
                "cpu_millis":info.cpu,"memory_bytes":info.memory,"runtimes":info.runtimes}),
            );
        }
        Ok(out)
    }
    pub fn add_peer(&self, node: &str, url: &str, token: &str) -> Result<(), String> {
        let mut url = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if !valid_name(node)
            || node == self.0.node
            || token.trim().is_empty()
            || !(url.scheme() == "https" || (url.scheme() == "http" && local))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "service peer requires distinct node name, HTTPS URL (or loopback HTTP) and token"
                    .into(),
            );
        }
        url.set_path("/api/v1/worker/service");
        let ip = url
            .host_str()
            .and_then(|h| h.trim_matches(['[', ']']).parse().ok());
        self.0.peers.write().map_err(|_| "poisoned peers")?.insert(
            node.to_string(),
            Peer {
                url,
                ip,
                token: token.to_string(),
            },
        );
        Ok(())
    }

    pub(crate) async fn dispatch(
        &self,
        node: &str,
        op: &str,
        app: &str,
        workload: &Workload,
        tail: usize,
    ) -> Result<DriverResponse, String> {
        let operation = self.dispatch_inner(node, op, app, workload, tail);
        if matches!(op, "ensure" | "recover") && workload.rollout_deadline_secs != 0 {
            return tokio::time::timeout(
                Duration::from_secs(workload.rollout_deadline_secs),
                operation,
            )
            .await
            .map_err(|_| "rollout deadline exceeded".to_string())?;
        }
        operation.await
    }

    async fn dispatch_inner(
        &self,
        node: &str,
        op: &str,
        app: &str,
        workload: &Workload,
        tail: usize,
    ) -> Result<DriverResponse, String> {
        let request = DriverRequest {
            controller: Some(self.0.kv.id()),
            node: node.into(),
            app: app.into(),
            op: op.into(),
            workload: workload.clone(),
            tail,
        };
        if node == self.0.node {
            return self.driver_request(request).await;
        }
        let peer = self
            .0
            .peers
            .read()
            .map_err(|_| "poisoned peers")?
            .get(node)
            .cloned()
            .ok_or_else(|| format!("unconfigured service worker {node}"))?;
        let timeout = if op == "capacity" {
            Duration::from_secs(4)
        } else {
            Duration::from_secs(600)
        };
        let response = self
            .0
            .http
            .post(peer.url)
            .bearer_auth(peer.token)
            .timeout(timeout)
            .json(&request)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        response
            .error_for_status()
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())
    }
}
