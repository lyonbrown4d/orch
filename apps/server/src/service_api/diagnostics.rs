//! Node diagnostics and cluster health.

use super::{Reply, Shared, unavailable};
use axum::{Json, extract::State};
use serde_json::{Value, json};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) async fn service_nodes(State(s): State<Shared>) -> Reply<Vec<Value>> {
    s.engine.capacities().await.map(Json).map_err(unavailable)
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub(super) async fn health(State(s): State<Shared>) -> Json<Value> {
    let leader = s.kv.leader();
    let mut healthy = leader.is_some();
    let mut checked_apps = None;
    let mut degraded = Vec::new();
    if leader == Some(s.kv.id()) {
        match s.engine.list().await {
            Ok(apps) => {
                checked_apps = Some(apps.len());
                degraded.extend(
                    apps.into_iter()
                        .filter(|v| v.state == "degraded")
                        .map(|v| v.name),
                );
                healthy = degraded.is_empty();
            }
            Err(_) => healthy = false,
        }
    }
    Json(json!({
        "healthy": healthy,
        "status": if healthy { "ok" } else { "unhealthy" },
        "timestamp_ms": unix_ms(),
        "node": s.kv.id(),
        "leader": leader,
        "checked_apps": checked_apps,
        "degraded": degraded,
        "dns": s.network.dns_addr,
        "ingress": s.network.ingress_addr,
        "dns_zone": s.network.dns_zone,
        "ingress_http": s.network.ingress_http,
        "ingress_https": s.network.ingress_https,
    }))
}

fn collect_host() -> Value {
    use sysinfo::{Disks, System};
    let mut system = System::new();
    system.refresh_cpu_all();
    let start = Instant::now();
    let disks: Vec<_> = Disks::new_with_refreshed_list()
        .iter()
        .take(24)
        .map(|disk| {
            let total = disk.total_space();
            let used = total.saturating_sub(disk.available_space());
            json!({
                "device": disk.name().to_string_lossy(),
                "mountpoint": disk.mount_point().to_string_lossy(),
                "fstype": disk.file_system().to_string_lossy(),
                "total_bytes": total,
                "free_bytes": disk.available_space(),
                "used_bytes": used,
                "used_percent": 100.0 * used as f64 / total.max(1) as f64
            })
        })
        .collect();
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.saturating_sub(start.elapsed()));
    system.refresh_cpu_usage();
    system.refresh_memory();
    let load = System::load_average();
    json!({
        "timestamp_ms": unix_ms(),
        "host": {
            "hostname": System::host_name(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "platform": System::name(),
            "os_version": System::os_version(),
            "kernel_version": System::kernel_version(),
            "uptime_seconds": System::uptime(),
            "boot_time_unix": System::boot_time()
        },
        "cpu": {
            "logical_cores": system.cpus().len(),
            "model": system.cpus().first().map(|c| c.brand()),
            "usage_percent": system.global_cpu_usage()
        },
        "memory": {
            "total_bytes": system.total_memory(),
            "available_bytes": system.available_memory(),
            "used_bytes": system.used_memory(),
            "used_percent": 100.0 * system.used_memory() as f64 / system.total_memory().max(1) as f64
        },
        "load": {
            "load1": load.one,
            "load5": load.five,
            "load15": load.fifteen
        },
        "disks": disks,
    })
}

pub(super) async fn hostinfo(State(s): State<Shared>) -> Reply<Value> {
    // Share one CPU interval and disk enumeration across concurrent polling clients.
    let mut cache = s.host_snapshot.lock().await;
    if let Some((at, snapshot)) = cache.as_ref()
        && at.elapsed() < Duration::from_secs(2)
    {
        return Ok(Json(snapshot.clone()));
    }
    let snapshot = tokio::task::spawn_blocking(collect_host)
        .await
        .map_err(|e| unavailable(e.to_string()))?;
    *cache = Some((Instant::now(), snapshot.clone()));
    Ok(Json(snapshot))
}
