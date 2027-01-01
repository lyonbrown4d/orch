use crate::{App, Engine, Store, Workload};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Protocol {
    Tcp,
    Udp,
}

fn bindings(w: &Workload) -> impl Iterator<Item = ((Protocol, u16), IpAddr)> + '_ {
    let tcp = w.spec.ports.keys().map(|port| (Protocol::Tcp, *port));
    let udp = w
        .spec
        .container
        .udp_ports
        .keys()
        .map(|port| (Protocol::Udp, *port));
    let host = [w.port, w.health_port]
        .into_iter()
        .filter(move |port| *port != 0 && w.spec.container.network_mode == "host")
        .map(|port| (Protocol::Tcp, port));
    tcp.chain(udp).chain(host).map(move |key| {
        let ip = w
            .spec
            .container
            .host_ips
            .get(&key.1)
            .and_then(|s| s.parse::<IpAddr>().ok())
            .unwrap_or(Ipv4Addr::UNSPECIFIED.into());
        (key, ip)
    })
}

#[derive(Default)]
struct Capacity {
    runtimes: Vec<String>,
    retired_names: BTreeSet<String>,
    cpu: u64,
    memory: u64,
    used_cpu: u64,
    used_memory: u64,
    ports: BTreeMap<(Protocol, u16), BTreeSet<IpAddr>>,
    count: usize,
}
impl Capacity {
    fn fits(&self, w: &Workload) -> bool {
        self.runtimes.contains(&w.spec.runtime)
            && !self.retired_names.contains(&w.name.to_ascii_lowercase())
            && self.cpu.saturating_sub(self.used_cpu) >= w.spec.cpu_millis
            && self.memory.saturating_sub(self.used_memory) >= w.spec.memory_bytes
            && bindings(w).all(|(key, ip)| {
                self.ports.get(&key).is_none_or(|used| {
                    !ip.is_unspecified()
                        && !used
                            .iter()
                            .any(|other| other.is_unspecified() || *other == ip)
                })
            })
    }
    fn score(&self, w: &Workload) -> (u128, usize) {
        let pressure = |used: u64, cap: u64| u128::from(used) * 10000 / u128::from(cap.max(1));
        (
            pressure(self.used_cpu.saturating_add(w.spec.cpu_millis), self.cpu).max(pressure(
                self.used_memory.saturating_add(w.spec.memory_bytes),
                self.memory,
            )),
            self.count,
        )
    }
    fn reserve(&mut self, w: &Workload) {
        self.used_cpu = self.used_cpu.saturating_add(w.spec.cpu_millis);
        self.used_memory = self.used_memory.saturating_add(w.spec.memory_bytes);
        for (key, ip) in bindings(w) {
            self.ports.entry(key).or_default().insert(ip);
        }
        self.count += 1;
    }
}

impl Engine {
    pub(crate) async fn place(
        &self,
        db: &Store,
        app: &App,
        action: &str,
        target: Option<&str>,
    ) -> Result<BTreeMap<String, String>, String> {
        self.place_selected(db, app, action, target, None).await
    }

    pub(crate) async fn place_selected(
        &self,
        db: &Store,
        app: &App,
        action: &str,
        target: Option<&str>,
        only: Option<&str>,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut nodes = vec![self.0.node.clone()];
        nodes.extend(
            self.0
                .peers
                .read()
                .map_err(|_| "poisoned peers")?
                .keys()
                .cloned(),
        );
        let mut caps = BTreeMap::new();
        for node in nodes {
            if let Ok(info) = self
                .dispatch(&node, "capacity", &app.name, &Workload::default(), 0)
                .await
            {
                caps.insert(
                    node,
                    Capacity {
                        runtimes: info.runtimes,
                        cpu: info.cpu,
                        memory: info.memory,
                        ..Default::default()
                    },
                );
            }
        }
        for (name, r) in db.iter() {
            for (node, w) in &r.detached {
                if let Some(c) = caps.get_mut(node) {
                    c.reserve(w);
                    if name == &app.name {
                        c.retired_names.insert(w.name.to_ascii_lowercase());
                    }
                }
            }
            if r.enabled {
                for w in &r.app.workloads {
                    if !r.active(&w.name)
                        || (name == &app.name && only.is_none_or(|selected| selected == w.name))
                    {
                        continue;
                    }
                    if let Some(c) = r.nodes.get(&w.name).and_then(|id| caps.get_mut(id)) {
                        c.reserve(w);
                    }
                }
            }
            for (node, w) in &r.retiring {
                if let Some(c) = caps.get_mut(node) {
                    c.reserve(w);
                }
            }
        }
        let prior = db.get(&app.name);
        let mut result = BTreeMap::new();
        let mut candidates = Vec::new();
        for w in &app.workloads {
            let previous = prior.and_then(|r| r.nodes.get(&w.name));
            if only.is_some_and(|selected| selected != w.name) {
                result.insert(
                    w.name.clone(),
                    previous.ok_or("unassigned workload")?.clone(),
                );
                continue;
            }
            let failed =
                prior.is_some_and(|r| r.active(&w.name) && !r.addresses.contains_key(&w.name));
            let pinned = if w.node.is_empty() {
                None
            } else {
                Some(&w.node)
            };
            let bound = !w.spec.volumes.is_empty()
                || prior.is_some_and(|r| {
                    r.app
                        .workloads
                        .iter()
                        .any(|x| x.name == w.name && !x.spec.volumes.is_empty())
                });
            let should_move =
                action == "migrate" || (action == "failover" && (only.is_some() || failed));
            let required = if should_move {
                if target.is_some() && pinned.is_some() && target != pinned.map(String::as_str) {
                    return Err(format!("{} pinned by node policy", w.name));
                }
                target.or(pinned.map(String::as_str))
            } else if action == "rebalance" && !bound {
                pinned.map(String::as_str)
            } else {
                pinned.or(previous).map(String::as_str)
            };
            if bound && previous.is_some() && required != previous.map(String::as_str) {
                return Err(format!(
                    "{} has local volumes; automatic relocation refused",
                    w.name
                ));
            }
            if action == "failover"
                && should_move
                && required.is_some()
                && required == previous.map(String::as_str)
            {
                return Err(format!("{}: failover requires a different node", w.name));
            }
            if let Some(node) = required {
                let c = caps.get_mut(node).filter(|c| c.fits(w)).ok_or_else(|| {
                    format!(
                        "{}: node {node} unavailable, runtime unsupported, at capacity or port occupied",
                        w.name
                    )
                })?;
                c.reserve(w);
                result.insert(w.name.clone(), node.to_string());
            } else {
                candidates.push((w, if should_move { previous } else { None }));
            }
        }
        for (w, excluded) in candidates {
            let node = caps
                .iter()
                .filter(|(name, c)| Some(*name) != excluded && c.fits(w))
                .min_by_key(|(_, c)| c.score(w))
                .map(|(n, _)| n.clone())
                .ok_or_else(|| {
                    format!(
                        "{}: no eligible node with {} runtime, available resources and ports",
                        w.name, w.spec.runtime
                    )
                })?;
            caps.get_mut(&node).unwrap().reserve(w);
            result.insert(w.name.clone(), node);
        }
        // Volume ownership follows its concrete source even after a workload
        // rename. Never silently attach a different empty volume on another node.
        let mut bindings = BTreeMap::new();
        for (owner, r) in db.iter() {
            for (node, w) in &r.retiring {
                for source in w.spec.volumes.keys() {
                    bindings.insert(
                        source.clone(),
                        (owner.clone(), node.clone(), w.spec.runtime.clone()),
                    );
                }
            }
            for w in &r.app.workloads {
                for source in w.spec.volumes.keys() {
                    bindings.insert(
                        source.clone(),
                        (
                            owner.clone(),
                            r.nodes[&w.name].clone(),
                            w.spec.runtime.clone(),
                        ),
                    );
                }
            }
        }
        for w in &app.workloads {
            for source in w.spec.volumes.keys() {
                let wanted = (
                    app.name.clone(),
                    result[&w.name].clone(),
                    w.spec.runtime.clone(),
                );
                if let Some(binding) = bindings.insert(source.clone(), wanted.clone())
                    && binding != wanted
                {
                    return Err(format!(
                        "{}: volume source already assigned to another app, runtime or node",
                        w.name
                    ));
                }
            }
        }
        Ok(result)
    }
}

#[test]
fn capacity_accounts_for_reservations_and_host_ports() {
    let mut c = Capacity {
        runtimes: vec!["docker".into()],
        cpu: 2000,
        memory: 4096,
        ..Default::default()
    };
    let mut w = Workload::default();
    w.spec.cpu_millis = 1100;
    w.spec.ports.insert(8080, 80);
    assert!(c.fits(&w));
    c.reserve(&w);
    assert!(!c.fits(&w));
    w.spec.cpu_millis = 100;
    assert!(!c.fits(&w));
    w.spec.ports.clear();
    assert!(c.fits(&w));
    w.spec.container.udp_ports.insert(8080, 53);
    w.spec.container.host_ips.insert(8080, "192.0.2.1".into());
    assert!(c.fits(&w));
    c.reserve(&w);
    assert!(!c.fits(&w));
    w.spec.container.host_ips.insert(8080, "192.0.2.2".into());
    assert!(c.fits(&w));
    w.spec.container.host_ips.clear();
    assert!(!c.fits(&w));
}
