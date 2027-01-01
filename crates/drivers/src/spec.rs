//! Runtime-neutral manifest data and validation on the target host.
use crate::{Outcome, container, name, probe};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// Administrative service options. Never use these for compute submissions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ContainerOptions {
    /// Existing network name or an engine mode such as host, bridge or none.
    pub network_mode: String,
    /// Additional named networks joined after the primary network.
    pub additional_networks: Vec<String>,
    /// Operator labels. Identity labels under orch.io/ are reserved.
    pub labels: BTreeMap<String, String>,
    pub privileged: bool,
    /// Source keys from Spec.volumes.
    pub read_only: BTreeSet<String>,
    /// Published host port to guest port.
    pub udp_ports: BTreeMap<u16, u16>,
    /// Explicit bind address shared by TCP and UDP on this host port.
    pub host_ips: BTreeMap<u16, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Spec {
    pub runtime: String,
    pub image: String,
    pub command: Vec<String>,
    pub health_path: String,
    pub health_exec: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: String,
    /// Host TCP port to container TCP port.
    pub ports: BTreeMap<u16, u16>,
    /// Named volumes or absolute host paths to absolute container paths.
    pub volumes: BTreeMap<String, String>,
    pub container: ContainerOptions,
    pub cpu_millis: u64,
    pub memory_bytes: u64,
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            runtime: "docker".into(),
            image: String::new(),
            command: Vec::new(),
            health_path: String::new(),
            health_exec: Vec::new(),
            env: BTreeMap::new(),
            cwd: String::new(),
            ports: BTreeMap::new(),
            volumes: BTreeMap::new(),
            container: ContainerOptions::default(),
            cpu_millis: 0,
            memory_bytes: 0,
        }
    }
}

// Manifests can target an OS different from the control plane. At execution
// time the selected worker checks paths against its own host instead.
fn absolute_on_any_host(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with(r"\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

impl Spec {
    pub fn validate(&self) -> Outcome<()> {
        probe::validate(self)?;
        for (k, v) in &self.env {
            if k.is_empty()
                || !k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                || v.contains(['\r', '\n', '\0'])
            {
                return Err("invalid service environment".into());
            }
        }
        if self.command.iter().any(|s| s.contains('\0'))
            || self.command.first().is_some_and(|s| s.trim().is_empty())
        {
            return Err("invalid command".into());
        }
        if self
            .ports
            .iter()
            .chain(&self.container.udp_ports)
            .any(|(k, v)| *k == 0 || *v == 0)
        {
            return Err("ports must be nonzero".into());
        }
        if matches!(self.runtime.as_str(), "docker" | "podman" | "containerd") {
            container::validate_options(self)?;
            if self.image.is_empty()
                || self.image.starts_with('-')
                || self.image.contains(char::is_whitespace)
            {
                return Err("a valid container image is required".into());
            }
            for (src, dst) in &self.volumes {
                if src.is_empty()
                    || src.contains([',', '\0'])
                    || !dst.starts_with('/')
                    || dst.contains([',', '\0'])
                {
                    return Err("volume requires a source and absolute container path".into());
                }
                if !absolute_on_any_host(src)
                    && (self.runtime == "containerd" || name(src).is_err())
                {
                    return Err("invalid volume source (CRI requires an absolute host path)".into());
                }
            }
            if self.cpu_millis > i64::MAX as u64 / 100 || self.memory_bytes > i64::MAX as u64 {
                return Err("resource request too large".into());
            }
            return Ok(());
        }
        if self.container != ContainerOptions::default() {
            return Err("container options require docker, podman or containerd".into());
        }
        if !self.volumes.is_empty() || self.ports.iter().any(|(a, b)| a != b) {
            return Err("host drivers do not support mounts or port translation".into());
        }
        match self.runtime.as_str() {
            "firecracker" => {
                crate::native::firecracker::validate(self)?;
            }
            "process" | "systemd" | "windows-service" => {
                let exe = self.command.first().ok_or("missing service command")?;
                if self.runtime != "process" && !absolute_on_any_host(exe) {
                    return Err("service executable must be absolute".into());
                }
                if self.runtime == "windows-service"
                    && (!self.env.is_empty() || !self.cwd.is_empty())
                {
                    return Err("Windows SCM does not support custom env or cwd".into());
                }
            }
            other => return Err(format!("unsupported runtime {other}")),
        }
        Ok(())
    }

    pub(super) fn validate_host(&self) -> Outcome<()> {
        self.validate()?;
        if matches!(self.runtime.as_str(), "windows-service" | "systemd")
            && !Path::new(&self.command[0]).is_absolute()
        {
            return Err("service executable path does not match host OS".into());
        }
        if self
            .volumes
            .keys()
            .any(|source| absolute_on_any_host(source) && !Path::new(source).is_absolute())
        {
            return Err("mount source path does not match host OS".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Spec, name};
    #[test]
    fn checks_id_and_rejects_option_like_images() {
        assert!(name("../db").is_err());
        assert!(name("-x").is_err());
        assert_eq!(name("default.db-1").unwrap(), "orch-default.db-1");
        let s: Spec = serde_json::from_str(r#"{"image":"--privileged"}"#).unwrap();
        assert!(s.validate().is_err());
    }
    #[test]
    fn host_process_cannot_silently_ignore_mounts() {
        let mut spec = Spec {
            runtime: "process".into(),
            command: vec!["server".into()],
            ..Default::default()
        };
        assert!(spec.validate().is_ok());
        spec.volumes.insert("data".into(), "/data".into());
        assert!(spec.validate().is_err());
    }
    #[test]
    fn parse_port_map() {
        let spec: Spec = serde_json::from_str(r#"{"image":"redis","ports":{"8000":80}}"#).unwrap();
        assert_eq!(spec.runtime, "docker");
        assert_eq!(spec.ports[&8000], 80);
    }
}
