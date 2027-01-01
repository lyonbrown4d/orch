//! Worker-local physical capacity and live demand, independent of the Raft ledger.
use super::DriverResponse;
use sysinfo::{MINIMUM_CPU_UPDATE_INTERVAL, System};

pub(super) fn snapshot(compute: Option<(u32, u64)>) -> Result<DriverResponse, String> {
    let mut info = System::new();
    // A first CPU refresh sets the baseline. This runs in a blocking worker.
    info.refresh_cpu_all();
    std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL);
    info.refresh_cpu_usage();
    info.refresh_memory();
    let cores = std::thread::available_parallelism()
        .map_err(|e| e.to_string())?
        .get();
    let cpu = cores as u64 * 1000;
    let mut memory = info.total_memory();
    let mut available_memory = info.available_memory();
    if let Some(limits) = info.cgroup_limits() {
        memory = memory.min(limits.total_memory);
        available_memory = available_memory.min(limits.free_memory);
    }
    let (compute_cores, compute_mb) = compute.unwrap_or_default();
    Ok(DriverResponse {
        cpu,
        memory,
        available_cpu: idle_millis(cpu, info.global_cpu_usage()),
        available_memory: available_memory.min(memory),
        compute_cpu: u64::from(compute_cores) * 1000,
        compute_memory: compute_mb.saturating_mul(1024 * 1024),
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
    })
}

fn idle_millis(cpu: u64, usage: f32) -> u64 {
    if !usage.is_finite() {
        return 0;
    }
    ((100.0 - f64::from(usage.clamp(0.0, 100.0))) * cpu as f64 / 100.0) as u64
}

#[test]
fn cpu_sample_is_clamped_and_invalid_samples_cannot_admit_work() {
    assert_eq!(idle_millis(8000, 75.0), 2000);
    assert_eq!(idle_millis(8000, -1.0), 8000);
    assert_eq!(idle_millis(8000, 101.0), 0);
    assert_eq!(idle_millis(8000, f32::NAN), 0);
}
