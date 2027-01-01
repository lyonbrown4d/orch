//! Blocking, trusted service runtimes. Run these on a blocking worker thread.
//! Agent tasks must go through the sandbox executor, never this module.
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

mod container;
mod native;
pub mod policy;
mod probe;
#[cfg(windows)]
mod scm;
#[cfg(windows)]
mod winproc;

type Outcome<T> = Result<T, String>;
const MAX_BYTES: u64 = 1024 * 1024;

/// Administrative service options. Never use these for compute submissions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ContainerOptions {
    /// Existing network name or an engine mode such as host, bridge or none.
    pub network_mode: String,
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

fn name(id: &str) -> Outcome<String> {
    if id.len() > 110
        || !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    {
        return Err(format!("invalid service identifier {id:?}"));
    }
    Ok(format!("orch-{id}"))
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
                if !self.image.starts_with('/') || !self.command.is_empty() {
                    return Err("firecracker image must specify an absolute VM JSON config path, without command".into());
                }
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

    fn validate_host(&self) -> Outcome<()> {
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

#[derive(Debug, Clone)]
pub struct Driver {
    root: PathBuf,
}

impl Driver {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn start(&self, id: &str, spec: &Spec) -> Outcome<()> {
        self.start_in_app(id, spec, "")
    }

    pub fn start_in_app(&self, id: &str, spec: &Spec, app: &str) -> Outcome<()> {
        policy::require(&spec.runtime)?;
        spec.validate_host()?;
        let n = name(id)?;
        fs::create_dir_all(&self.root).map_err(err)?;
        if self.running(id, spec)? {
            return Ok(());
        }
        match spec.runtime.as_str() {
            "docker" | "podman" => container::start(&n, spec, app),
            "containerd" => container::cri_start(&n, spec, &self.root, app),
            "process" | "firecracker" => native::start(&n, spec, &self.root),
            "systemd" => native::unit_start(&n, spec),
            #[cfg(windows)]
            "windows-service" => scm::start(&n, spec),
            _ => Err(format!("{} unavailable on this host", spec.runtime)),
        }
    }
    pub fn stop(&self, id: &str, spec: &Spec) -> Outcome<()> {
        policy::require(&spec.runtime)?;
        let n = name(id)?;
        match spec.runtime.as_str() {
            "docker" | "podman" => container::stop(&n, spec),
            "containerd" => container::cri_stop(&n),
            "process" | "firecracker" => native::stop(&n, &self.root),
            "systemd" => native::unit_stop(&n),
            #[cfg(windows)]
            "windows-service" => scm::stop(&n),
            _ => Err(format!("{} unavailable on this host", spec.runtime)),
        }
    }
    pub fn running(&self, id: &str, spec: &Spec) -> Outcome<bool> {
        policy::require(&spec.runtime)?;
        let n = name(id)?;
        match spec.runtime.as_str() {
            "docker" | "podman" => container::running(&n, spec),
            "containerd" => container::cri_running(&n),
            "process" | "firecracker" => native::running(&n, &self.root),
            "systemd" => native::unit_running(&n),
            #[cfg(windows)]
            "windows-service" => scm::running(&n),
            _ => Err(format!("{} unavailable on this host", spec.runtime)),
        }
    }
    /// Query before stopping or replacing an exited instance.
    pub fn exit_code(&self, id: &str, spec: &Spec) -> Outcome<Option<i32>> {
        policy::require(&spec.runtime)?;
        let n = name(id)?;
        match spec.runtime.as_str() {
            "docker" | "podman" | "containerd" => container::exit_code(&n, spec),
            "process" | "firecracker" => native::exit_code(&n, &self.root),
            _ => Ok(None),
        }
    }
    pub fn logs(&self, id: &str, spec: &Spec, lines: usize) -> Outcome<String> {
        policy::require(&spec.runtime)?;
        let n = name(id)?;
        let count = lines.clamp(1, 10000);
        match spec.runtime.as_str() {
            "docker" | "podman" | "containerd" => container::logs(&n, spec, count),
            "process" | "firecracker" => native::logs(&n, &self.root, count),
            "systemd" => run(Command::new("journalctl").args([
                "--no-pager",
                "-u",
                &format!("{n}.service"),
                "-n",
                &count.to_string(),
            ])),
            #[cfg(windows)]
            "windows-service" => run(Command::new("wevtutil.exe").args([
                "qe",
                "Application",
                &format!("/q:*[System[Provider[@Name='{n}']]]"),
                "/rd:true",
                "/f:text",
                &format!("/c:{count}"),
            ])),
            _ => Err(format!("{} unavailable on this host", spec.runtime)),
        }
    }
    pub fn address(&self, id: &str, spec: &Spec) -> Outcome<String> {
        policy::require(&spec.runtime)?;
        let n = name(id)?;
        match spec.runtime.as_str() {
            "docker" | "podman" | "containerd" => container::address(&n, spec),
            "process" | "systemd" | "windows-service" => Ok("127.0.0.1".into()),
            _ => Err("no discoverable address for this runtime".into()),
        }
    }
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn tail(mut file: File) -> Outcome<String> {
    let len = file.metadata().map_err(err)?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(MAX_BYTES)))
        .map_err(err)?;
    let mut out = Vec::new();
    file.take(MAX_BYTES).read_to_end(&mut out).map_err(err)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

// Drain both streams to temporary files so large image pulls and logs cannot
// block on a full pipe. Only expose bounded output, never a dumped argv.
fn output(cmd: &mut Command) -> Outcome<(String, String)> {
    output_until(cmd, Instant::now() + Duration::from_secs(180))
}

fn output_until(cmd: &mut Command, deadline: Instant) -> Outcome<(String, String)> {
    let title = cmd.get_program().to_string_lossy().into_owned();
    let stdout = tempfile::tempfile().map_err(err)?;
    let stderr = tempfile::tempfile().map_err(err)?;
    let child = cmd
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(err)?)
        .stderr(stderr.try_clone().map_err(err)?)
        .spawn()
        .map_err(|e| format!("launch {title}: {e}"))?;
    let status = wait_until(child, deadline, &title)?;
    let error = tail(stderr)?;
    if !status.success() {
        return Err(format!("{title} {status}: {}", error.trim()));
    }
    Ok((tail(stdout)?, error))
}

fn wait_until(
    mut child: std::process::Child,
    deadline: Instant,
    title: &str,
) -> Outcome<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait().map_err(err)? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{title} timed out"));
        }
        thread::sleep(
            Duration::from_millis(30).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}
fn run(cmd: &mut Command) -> Outcome<String> {
    Ok(output(cmd)?.0.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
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
