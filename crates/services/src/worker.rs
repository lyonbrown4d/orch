use crate::{Engine, Workload, model::valid_name};
use serde::{Deserialize, Serialize};
use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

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

    // Dispatch can queue behind a long-running driver invocation. Check the
    // latest replicated intent again after acquiring the per-instance lock.
    async fn authorize_mutation(&self, request: &DriverRequest) -> Result<(), String> {
        let kv = &self.0.kv;
        let controller = request.controller.ok_or("missing controller id")?;
        if kv.members().len() < 2 {
            // A standalone service worker has no copy of the caller's Raft log.
            return Ok(());
        }
        for _ in 0..20 {
            if kv.leader() != Some(controller) {
                return Err("service request is not from the current leader".into());
            }
            let raw = kv.get_local(crate::KEY).await?;
            if let Some(r) = crate::decode(raw.as_deref())?.get(&request.app) {
                let w = &request.workload;
                let intended = if request.op == "stop" {
                    r.retiring
                        .iter()
                        .chain(&r.detached)
                        .any(|(node, old)| node == &request.node && old == w)
                } else {
                    r.active(&w.name)
                        && !r.deleting
                        && r.retiring.is_empty()
                        && r.nodes.get(&w.name) == Some(&request.node)
                        && r.app.workloads.contains(w)
                };
                if intended {
                    return Ok(());
                }
            }
            // The follower may still be applying the just-committed plan.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err("service request does not match committed assignment".into())
    }

    /// Only reachable via an authenticated service-worker endpoint, never a Compute token.
    pub async fn driver_request(&self, request: DriverRequest) -> Result<DriverResponse, String> {
        if request.node != self.0.node {
            return Err("wrong worker".into());
        }
        if request.op == "capacity" {
            let mut info = sysinfo::System::new();
            info.refresh_memory();
            let cores = std::thread::available_parallelism()
                .map_err(|e| e.to_string())?
                .get();
            return Ok(DriverResponse {
                cpu: cores as u64 * 1000,
                memory: info.total_memory(),
                runtimes: [
                    "process",
                    "docker",
                    "podman",
                    "containerd",
                    "systemd",
                    "windows-service",
                    "firecracker",
                ]
                .into_iter()
                .filter(|runtime| match *runtime {
                    "systemd" | "firecracker" => cfg!(target_os = "linux"),
                    "windows-service" => cfg!(windows),
                    _ => true,
                })
                .filter(|runtime| orch_drivers::policy::require(runtime).is_ok())
                .map(String::from)
                .collect(),
                ..Default::default()
            });
        }
        let w = &request.workload;
        if !valid_name(&request.app)
            || !valid_name(&w.name)
            || w.health_timeout_secs > 300
            || w.rollout_deadline_secs > 86400
        {
            return Err("invalid driver request".into());
        }
        w.spec.validate()?;
        // Length prefix disambiguates a-b/c vs a/b-c.
        let id = format!("{}-{}-{}", request.app.len(), request.app, w.name);
        let lock = {
            let mut locks = self.0.driver_locks.lock().await;
            locks.retain(|_, value| value.strong_count() != 0);
            let weak = locks.entry(id.clone()).or_default();
            let lock = weak.upgrade().unwrap_or_default();
            *weak = std::sync::Arc::downgrade(&lock);
            lock
        };
        let requested = Instant::now();
        let permit = lock.lock_owned().await;
        if matches!(request.op.as_str(), "ensure" | "recover" | "stop") {
            self.authorize_mutation(&request).await?;
        }
        let driver = self.0.driver.clone();
        tokio::task::spawn_blocking(move || {
            // Keep serializing operations even after an HTTP caller disconnects.
            let _permit = permit;
            let mut out = DriverResponse::default();
            let w = request.workload;
            match request.op.as_str() {
                "stop" => driver.stop(&id, &w.spec)?,
                "logs" => out.logs = driver.logs(&id, &w.spec, request.tail)?,
                "ensure" | "recover" | "probe" => {
                    return observe(&driver, &id, &request.app, &w, &request.op, requested);
                }
                _ => return Err("unknown driver operation".to_string()),
            }
            Ok(out)
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

fn exited(driver: &orch_drivers::Driver, id: &str, w: &Workload) -> Result<DriverResponse, String> {
    let code = driver.exit_code(id, &w.spec)?;
    if code == Some(0) && w.effective_restart() != "always" {
        return Ok(DriverResponse {
            completed: true,
            ..Default::default()
        });
    }
    Ok(DriverResponse {
        unhealthy: Some(code.map_or_else(
            || "service exited".into(),
            |v| format!("service exited with code {v}"),
        )),
        ..Default::default()
    })
}

fn observe(
    driver: &orch_drivers::Driver,
    id: &str,
    app: &str,
    w: &Workload,
    op: &str,
    requested: Instant,
) -> Result<DriverResponse, String> {
    let spec = &w.spec;
    let deadline = (op != "probe" && w.rollout_deadline_secs > 0)
        .then(|| requested + Duration::from_secs(w.rollout_deadline_secs));
    let expired = || deadline.is_some_and(|d| Instant::now() >= d);
    let has_probe = w.health_port != 0 || !spec.health_exec.is_empty();
    if op == "recover" && has_probe && driver.running(id, spec)? {
        let address = driver.address(id, spec).unwrap_or_default();
        if driver
            .probe(id, spec, &address, w.health_port, Duration::from_secs(1))
            .is_err()
        {
            driver.stop(id, spec)?;
        }
    }
    let launch = !driver.running(id, spec)?;
    if launch {
        if op == "probe" {
            return exited(driver, id, w);
        }
        if expired() {
            return Err("rollout deadline exceeded".into());
        }
        let attempt = driver.start_in_app(id, spec, app);
        orch_observability::record_deploy(&spec.runtime, attempt.is_ok());
        attempt?;
    }
    let delay = if w.health_timeout_secs == 0 {
        10
    } else {
        w.health_timeout_secs
    };
    let limit = Instant::now() + Duration::from_secs(delay);
    let limit = deadline.map_or(limit, |d| d.min(limit));
    loop {
        if expired() {
            // Blocking provider calls can finish after the caller timed out.
            // Only remove an instance launched by this particular invocation.
            if launch {
                driver.stop(id, spec)?;
            }
            return Err("rollout deadline exceeded".into());
        }
        if !driver.running(id, spec)? {
            return exited(driver, id, w);
        }
        let address = driver.address(id, spec).unwrap_or_default();
        if has_probe {
            let timeout = limit
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(2));
            if timeout.is_zero() {
                return Ok(DriverResponse {
                    unhealthy: Some("health probe timed out".into()),
                    ..Default::default()
                });
            }
            if let Err(reason) = driver.probe(id, spec, &address, w.health_port, timeout) {
                if expired() {
                    continue;
                }
                if Instant::now() >= limit {
                    return Ok(DriverResponse {
                        unhealthy: Some(reason),
                        ..Default::default()
                    });
                }
                std::thread::sleep(
                    Duration::from_millis(200).min(limit.saturating_duration_since(Instant::now())),
                );
                continue;
            }
        }
        if expired() {
            continue;
        }
        if (!w.host.is_empty() || w.port != 0) && address.parse::<IpAddr>().is_err() {
            return Err("service has no routable address".into());
        }
        return Ok(DriverResponse {
            address,
            ..Default::default()
        });
    }
}
