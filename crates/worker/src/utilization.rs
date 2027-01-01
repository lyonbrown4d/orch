//! Sample host demand independently of the worker's configured limits.
use orch_model::HostLoad;
use std::time::{Duration, Instant};
use sysinfo::{MINIMUM_CPU_UPDATE_INTERVAL, System};

#[derive(Default)]
pub(super) struct Sampler {
    baseline: Option<(System, Instant)>,
}

impl Sampler {
    pub(super) async fn sample(&mut self) -> Option<HostLoad> {
        // Do not stall a burst of claims or report the previous sample as new.
        if let Some((_, time)) = &self.baseline
            && time.elapsed() < MINIMUM_CPU_UPDATE_INTERVAL
        {
            return None;
        }
        let baseline = self.baseline.take();
        let (sys, sample) = tokio::task::spawn_blocking(move || {
            let mut sys = match baseline {
                Some((system, time)) if time.elapsed() < Duration::from_secs(30) => system,
                _ => {
                    let mut system = System::new();
                    system.refresh_cpu_all();
                    std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL);
                    system
                }
            };
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            let data = load(
                sys.global_cpu_usage(),
                sys.total_memory(),
                sys.used_memory(),
            );
            (sys, data)
        })
        .await
        .ok()?;
        self.baseline = Some((sys, Instant::now()));
        sample
    }
}

fn load(usage: f32, total: u64, used: u64) -> Option<HostLoad> {
    const MIB: u64 = 1024 * 1024;
    if !usage.is_finite() || total < MIB {
        return None;
    }
    Some(HostLoad {
        cpu_percent: usage.clamp(0.0, 100.0),
        memory_total_mb: total / MIB,
        memory_used_mb: used.min(total) / MIB,
    })
}

#[test]
fn telemetry_uses_mib_and_ignores_missing_measurements() {
    let mib = 1024 * 1024;
    assert!(load(f32::NAN, mib, 0).is_none());
    assert!(load(10.0, 0, 0).is_none());
    let sample = load(25.5, 10 * mib, 4 * mib).unwrap();
    assert_eq!(sample.cpu_percent, 25.5);
    assert_eq!((sample.memory_total_mb, sample.memory_used_mb), (10, 4));
    let sample = load(101.0, mib, 2 * mib).unwrap();
    assert_eq!(sample.cpu_percent, 100.0);
    assert_eq!(sample.memory_used_mb, 1);
}
