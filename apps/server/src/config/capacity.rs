//! Resolve the fixed Compute partition once, before advertising either node role.
use anyhow::{Result, ensure};
use serde_json::{Map, Value};

pub(super) fn local_defaults(settings: &mut Map<String, Value>) -> Result<()> {
    let mut host = sysinfo::System::new();
    host.refresh_memory();
    let cores = std::thread::available_parallelism()?.get() as u64;
    let total = host.total_memory();
    let memory = host
        .cgroup_limits()
        .map_or(total, |c| total.min(c.total_memory));
    partition(settings, cores, memory / (1024 * 1024))
}

fn partition(settings: &mut Map<String, Value>, cores: u64, memory_mb: u64) -> Result<()> {
    for (key, total, default) in [
        ("cpu", cores, cores / 2),
        ("memory_mb", memory_mb, (memory_mb / 2).min(2048)),
    ] {
        let value = settings
            .entry(key)
            .or_insert_with(|| Value::from(default.max(1)));
        ensure!(
            value
                .as_u64()
                .is_some_and(|requested| (1..=total).contains(&requested)),
            "local worker {key} must fit host capacity 1..={total}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_uses_half_a_small_host_and_preserves_overrides() {
        let mut settings = Map::new();
        partition(&mut settings, 8, 2048).unwrap();
        assert_eq!(settings["cpu"], 4);
        assert_eq!(settings["memory_mb"], 1024);
        settings.insert("cpu".into(), 6.into());
        partition(&mut settings, 8, 8192).unwrap();
        assert_eq!(settings["cpu"], 6);
        assert!(partition(&mut settings, 4, 8192).is_err());
        assert!(partition(&mut settings, 8, 512).is_err());
    }

    #[test]
    fn partition_is_nonzero_and_keeps_default_memory_bounded() {
        let mut settings = Map::new();
        partition(&mut settings, 1, 32768).unwrap();
        assert_eq!(settings["cpu"], 1);
        assert_eq!(settings["memory_mb"], 2048);
    }
}
