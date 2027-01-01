//! Account for resource and socket reservations across workloads.
use crate::{DriverResponse, Workload};
use std::cmp::Reverse;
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
pub(super) struct Capacity {
    host: DriverResponse,
    pub(super) retired_names: BTreeSet<String>,
    // Only assignments created during the current planning pass consume this
    // sample. Previously started workloads are already reflected by sysinfo.
    live_cpu: u64,
    live_memory: u64,
    used_cpu: u64,
    used_memory: u64,
    ports: BTreeMap<(Protocol, u16), BTreeSet<IpAddr>>,
    count: usize,
    retained: BTreeMap<String, (u64, u64)>,
}

impl Capacity {
    pub(super) fn new(host: DriverResponse) -> Self {
        Self {
            live_cpu: host.available_cpu,
            live_memory: host.available_memory,
            host,
            ..Default::default()
        }
    }

    fn cpu(&self) -> u64 {
        self.host.cpu.saturating_sub(self.host.compute_cpu)
    }

    fn memory(&self) -> u64 {
        self.host.memory.saturating_sub(self.host.compute_memory)
    }

    pub(super) fn describe(
        &self,
        node: String,
        address: String,
        reachable: bool,
    ) -> serde_json::Value {
        serde_json::json!({
            "node": node, "address": address, "reachable": reachable,
            "runtimes": self.host.runtimes,
            "cpu_millis": self.host.cpu,
            "memory_bytes": self.host.memory,
            "available_cpu_millis": self.host.available_cpu,
            "available_memory_bytes": self.host.available_memory,
            "compute_cpu_millis": self.host.compute_cpu,
            "compute_memory_bytes": self.host.compute_memory,
            "reserved_cpu_millis": self.used_cpu,
            "reserved_memory_bytes": self.used_memory,
            "free_cpu_millis": self.live_cpu.min(self.cpu().saturating_sub(self.used_cpu)),
            "free_memory_bytes": self.live_memory.min(self.memory().saturating_sub(self.used_memory)),
        })
    }

    // For an in-place update, reserve the full new spec against the ledger
    // but only its increase against the measured free resources.
    pub(super) fn retain_running(&mut self, w: &Workload) {
        self.retained
            .insert(w.name.clone(), (w.spec.cpu_millis, w.spec.memory_bytes));
    }

    fn growth(&self, w: &Workload) -> (u64, u64) {
        let (cpu, memory) = self.retained.get(&w.name).copied().unwrap_or_default();
        (
            w.spec.cpu_millis.saturating_sub(cpu),
            w.spec.memory_bytes.saturating_sub(memory),
        )
    }

    pub(super) fn fits(&self, w: &Workload) -> bool {
        let (cpu, memory) = self.growth(w);
        self.host.runtimes.contains(&w.spec.runtime)
            && !self.retired_names.contains(&w.name.to_ascii_lowercase())
            && self.cpu().saturating_sub(self.used_cpu) >= w.spec.cpu_millis
            && self.memory().saturating_sub(self.used_memory) >= w.spec.memory_bytes
            && self.live_cpu >= cpu
            && self.live_memory >= memory
            && bindings(w).all(|(key, ip)| {
                self.ports.get(&key).is_none_or(|used| {
                    !ip.is_unspecified()
                        && !used
                            .iter()
                            .any(|other| other.is_unspecified() || *other == ip)
                })
            })
    }
    pub(super) fn score(&self, w: &Workload) -> (u128, usize, Reverse<u128>, Reverse<u64>) {
        let ratio = |v: u64, cap: u64| u128::from(v) * 10000 / u128::from(cap.max(1));
        (
            ratio(self.used_cpu.saturating_add(w.spec.cpu_millis), self.cpu()).max(ratio(
                self.used_memory.saturating_add(w.spec.memory_bytes),
                self.memory(),
            )),
            self.count,
            Reverse(ratio(self.live_cpu, self.host.cpu)),
            Reverse(self.live_memory),
        )
    }

    pub(super) fn reserve(&mut self, w: &Workload) {
        let (cpu, memory) = self.growth(w);
        self.live_cpu = self.live_cpu.saturating_sub(cpu);
        self.live_memory = self.live_memory.saturating_sub(memory);
        self.account(w);
    }

    pub(super) fn account(&mut self, w: &Workload) {
        self.used_cpu = self.used_cpu.saturating_add(w.spec.cpu_millis);
        self.used_memory = self.used_memory.saturating_add(w.spec.memory_bytes);
        for (key, ip) in bindings(w) {
            self.ports.entry(key).or_default().insert(ip);
        }
        self.count += 1;
    }
}

#[test]
fn capacity_accounts_for_reservations_and_host_ports() {
    let mut c = Capacity::new(DriverResponse {
        available_cpu: 2000,
        available_memory: 4096,
        runtimes: vec!["docker".into()],
        cpu: 2000,
        memory: 4096,
        ..Default::default()
    });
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
