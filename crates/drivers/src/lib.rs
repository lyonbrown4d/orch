//! Blocking, trusted service runtimes. Run these on a blocking worker thread.
//! Agent tasks must go through the sandbox executor, never this module.

use command::run;
pub use spec::{ContainerOptions, Spec};
use std::{fs, path::PathBuf, process::Command};

mod command;
mod container;
mod native;
pub mod policy;
mod probe;
#[cfg(windows)]
mod scm;
mod spec;
mod systemd;
#[cfg(windows)]
mod winproc;

type Outcome<T> = Result<T, String>;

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

#[derive(Debug, Clone)]
pub struct Driver {
    root: PathBuf,
    dns_zone: String,
}

impl Driver {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            dns_zone: "orch".into(),
        }
    }

    /// Set the same normalized zone used by the controller's DNS publisher.
    pub fn with_dns_zone(mut self, zone: &str) -> Self {
        self.dns_zone = zone.to_owned();
        self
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
            "docker" | "podman" => container::start(&n, spec, app, &self.dns_zone),
            "containerd" => container::cri_start(&n, spec, &self.root, app, &self.dns_zone),
            "process" | "firecracker" => native::start(&n, spec, &self.root),
            "systemd" => systemd::start(&n, spec),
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
            "systemd" => systemd::stop(&n),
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
            "systemd" => systemd::running(&n),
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
