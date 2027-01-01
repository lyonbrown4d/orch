//! Admission checks shared with the control plane and worker-side VM validation.
use crate::{Outcome, Spec, err};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use tempfile::{NamedTempFile, TempPath};

const MIB: u64 = 1024 * 1024;

fn source(image: &str) -> Outcome<(&str, Option<&str>)> {
    let Some((path, digest)) = image.rsplit_once("@sha256:") else {
        return Ok((image, None));
    };
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Firecracker config needs a 64-digit SHA-256 digest after @sha256:".into());
    }
    Ok((path, Some(digest)))
}

pub(crate) fn validate(spec: &Spec) -> Outcome<()> {
    let (path, _) = source(&spec.image)?;
    if !path.starts_with('/') || path.contains('\0') || !spec.command.is_empty() {
        return Err(
            "firecracker image must specify an absolute VM JSON config path, without command"
                .into(),
        );
    }
    if spec.cpu_millis < 1000 || spec.memory_bytes < MIB {
        return Err(
            "reserve CPU and memory for the Firecracker VM in cpu_millis and memory_bytes".into(),
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct Vm {
    #[serde(rename = "machine-config")]
    machine: Machine,
    #[serde(rename = "boot-source")]
    boot: Boot,
}

#[derive(Deserialize)]
struct Machine {
    vcpu_count: u8,
    mem_size_mib: u64,
}

#[derive(Deserialize)]
struct Boot {
    kernel_image_path: String,
}

fn check(bytes: &[u8], spec: &Spec, expected: Option<&str>) -> Outcome<()> {
    let digest = format!("{:x}", Sha256::digest(bytes));
    if expected.is_some_and(|hash| !hash.eq_ignore_ascii_case(&digest)) {
        return Err("Firecracker config SHA-256 mismatch".into());
    }
    let vm: Vm =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid Firecracker config: {e}"))?;
    if vm.boot.kernel_image_path.trim().is_empty() {
        return Err("Firecracker requires boot-source.kernel_image_path".into());
    }
    let cpu = u64::from(vm.machine.vcpu_count) * 1000;
    let memory = vm
        .machine
        .mem_size_mib
        .checked_mul(MIB)
        .ok_or("Firecracker memory overflow")?;
    if cpu == 0 || memory == 0 {
        return Err("Firecracker vcpu_count and mem_size_mib must be positive".into());
    }
    if spec.cpu_millis < cpu || spec.memory_bytes < memory {
        return Err(format!(
            "Firecracker VM needs at least cpu_millis={cpu} and memory_bytes={memory}"
        ));
    }
    tracing::info!(%digest, cpu, memory, "validated Firecracker VM configuration");
    Ok(())
}

/// Use the exact bytes checked here, even if a deployment changes the original
/// JSON before the VMM has opened its configuration.
pub(super) fn snapshot(spec: &Spec, root: &Path) -> Outcome<TempPath> {
    let (path, expected) = source(&spec.image)?;
    let file = File::open(path).map_err(|e| format!("open Firecracker config: {e}"))?;
    if !file.metadata().map_err(err)?.is_file() {
        return Err("Firecracker config must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(MIB + 1).read_to_end(&mut bytes).map_err(err)?;
    if bytes.len() as u64 > MIB {
        return Err("Firecracker config exceeds 1 MiB".into());
    }
    check(&bytes, spec, expected)?;
    let mut tmp = NamedTempFile::new_in(root.canonicalize().map_err(err)?).map_err(err)?;
    tmp.write_all(&bytes).map_err(err)?;
    Ok(tmp.into_temp_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const CONFIG: &str = r#"{
        "boot-source":{"kernel_image_path":"/vmlinux"},
        "machine-config":{"vcpu_count":2,"mem_size_mib":512},
        "drives":[{"drive_id":"rootfs","path_on_host":"/rootfs.ext4"}]
    }"#;

    fn spec() -> Spec {
        Spec {
            runtime: "firecracker".into(),
            image: "/vm.json".into(),
            cpu_millis: 2000,
            memory_bytes: 512 * MIB,
            ..Default::default()
        }
    }

    #[test]
    fn admission_checks_reservation_and_digest_syntax_without_reading_host_files() {
        let mut service = spec();
        service.validate().unwrap();
        service.cpu_millis = 0;
        assert!(service.validate().is_err());
        service.cpu_millis = 2000;
        service.image.push_str("@sha256:bad");
        assert!(service.validate().is_err());
    }

    #[test]
    fn rejects_under_reserved_or_invalid_vm() {
        let mut service = spec();
        service.cpu_millis -= 1;
        assert!(check(CONFIG.as_bytes(), &service, None).is_err());
        service.cpu_millis += 1;
        service.memory_bytes -= 1;
        assert!(check(CONFIG.as_bytes(), &service, None).is_err());
        for invalid in [
            "{}".into(),
            CONFIG.replace("512", "0"),
            CONFIG.replace("512", &u64::MAX.to_string()),
        ] {
            assert!(check(invalid.as_bytes(), &spec(), None).is_err());
        }
    }

    #[test]
    fn verified_snapshot_survives_config_replacement_and_cleans_up() -> Outcome<()> {
        let root = tempfile::tempdir().map_err(err)?;
        let path = root.path().join("vm.json");
        fs::write(&path, CONFIG).map_err(err)?;
        let mut service = spec();
        service.image = format!(
            "{}@sha256:{:x}",
            path.display(),
            Sha256::digest(CONFIG.as_bytes())
        );
        let snapshot_file = snapshot(&service, root.path())?;
        let copy = snapshot_file.to_path_buf();
        fs::write(&path, CONFIG.replace("512", "256")).map_err(err)?;
        assert_eq!(fs::read_to_string(&copy).map_err(err)?, CONFIG);
        assert!(
            snapshot(&service, root.path())
                .unwrap_err()
                .contains("SHA-256")
        );
        drop(snapshot_file);
        assert!(!copy.exists());
        Ok(())
    }
}
