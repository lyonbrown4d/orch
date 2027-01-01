//! Service driver availability is evaluated once, on the host performing dispatch.
//! MXC has a separate compute-only authorization and discovery path.
use serde_json::{Value, json};
use std::{collections::BTreeMap, env, path::Path, sync::OnceLock};

const RUNTIMES: [&str; 7] = [
    "containerd",
    "docker",
    "firecracker",
    "podman",
    "process",
    "systemd",
    "windows-service",
];

#[derive(Debug, PartialEq, Eq)]
struct Provider {
    policy: String,
    missing: Option<String>,
}

impl Provider {
    fn enabled(&self) -> bool {
        self.policy != "disabled" && self.missing.is_none()
    }

    fn reason(&self) -> Option<&str> {
        if self.policy == "disabled" {
            Some("disabled by host policy")
        } else {
            self.missing.as_deref()
        }
    }
}

type Providers = BTreeMap<&'static str, Provider>;
static ACTIVE: OnceLock<Providers> = OnceLock::new();

fn executable(name: &str) -> bool {
    let file = format!("{name}{}", env::consts::EXE_SUFFIX);
    let Some(path) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .any(|dir| {
            let Ok(metadata) = dir.join(&file).metadata() else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            metadata.is_file()
        })
}

fn probe(runtime: &str) -> Option<String> {
    // Discovery checks local prerequisites only. Do not start a service or
    // connect to the Docker daemon as a side effect of loading configuration.
    let linux = cfg!(target_os = "linux");
    let binaries: &[&str] = match runtime {
        "process" => return None,
        "windows-service" if cfg!(windows) => return None,
        "windows-service" => return Some("Windows SCM requires Windows".into()),
        "docker" => &["docker"],
        "podman" => &["podman"],
        "containerd" if linux => {
            let endpoint = env::var("CONTAINERD_ADDRESS")
                .unwrap_or_else(|_| "/run/containerd/containerd.sock".into());
            let socket = Path::new(endpoint.trim_start_matches("unix://"));
            if !socket.is_absolute() || !socket.exists() {
                return Some("containerd socket missing, check CONTAINERD_ADDRESS".into());
            }
            &["crictl"]
        }
        "firecracker" if linux => {
            if !Path::new("/dev/kvm").exists() {
                return Some("/dev/kvm missing".into());
            }
            &["firecracker"]
        }
        "systemd" if linux => {
            if !Path::new("/run/systemd/system").is_dir() {
                return Some("systemd is not running".into());
            }
            &["systemctl", "systemd-run", "journalctl"]
        }
        _ => return Some(format!("{runtime} requires Linux")),
    };
    binaries
        .iter()
        .find(|bin| !executable(bin))
        .map(|bin| format!("{bin} missing from PATH"))
}

fn resolve(
    options: &BTreeMap<String, String>,
    detect: impl Fn(&str) -> Option<String>,
) -> Result<Providers, String> {
    for (runtime, policy) in options {
        if !RUNTIMES.contains(&runtime.as_str()) {
            return Err(format!("unknown service runtime {runtime}"));
        }
        if !matches!(policy.as_str(), "auto" | "required" | "disabled") {
            return Err(format!(
                "provider {runtime}: expected auto, required or disabled"
            ));
        }
    }
    let mut providers = Providers::new();
    for name in RUNTIMES {
        let policy = options.get(name).map_or("auto", String::as_str);
        let missing = detect(name);
        if policy == "required"
            && let Some(reason) = &missing
        {
            return Err(format!("required runtime {name} unavailable: {reason}"));
        }
        providers.insert(
            name,
            Provider {
                policy: policy.into(),
                missing,
            },
        );
    }
    Ok(providers)
}

/// Call at startup before accepting driver requests. A running server must
/// restart to change policies, so parallel requests always see the same table.
pub fn configure(options: &BTreeMap<String, String>) -> Result<(), String> {
    let table = resolve(options, probe)?;
    ACTIVE
        .set(table)
        .map_err(|_| "runtime policies already initialized".to_owned())
}

fn active() -> &'static Providers {
    ACTIVE
        .get_or_init(|| resolve(&BTreeMap::new(), probe).expect("automatic providers are optional"))
}

fn authorize(providers: &Providers, runtime: &str) -> Result<(), String> {
    let provider = providers
        .get(runtime)
        .ok_or_else(|| format!("unsupported runtime {runtime}"))?;
    if let Some(reason) = provider.reason() {
        return Err(format!("{runtime} unavailable: {reason}"));
    }
    Ok(())
}

pub fn require(runtime: &str) -> Result<(), String> {
    authorize(active(), runtime)
}

pub fn runtimes() -> Vec<Value> {
    active()
        .iter()
        .map(|(name, provider)| {
            let status = if provider.enabled() {
                "registered"
            } else if provider.policy == "disabled" {
                "disabled"
            } else {
                "missing"
            };
            json!({
                "kind":"service", "runtime":name,
                "policy":provider.policy, "status":status,
                "detected":provider.missing.is_none(), "available":provider.enabled(),
                "registered":provider.enabled(), "reason":provider.reason(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_is_independent_of_policy() {
        let settings = BTreeMap::from([("docker".into(), "disabled".into())]);
        let providers = resolve(&settings, |name| {
            (name == "podman").then(|| "missing CLI".into())
        })
        .unwrap();
        assert_eq!(providers.len(), 7);
        assert!(providers["docker"].missing.is_none());
        assert!(!providers["docker"].enabled());
        assert!(
            authorize(&providers, "docker")
                .unwrap_err()
                .contains("disabled")
        );
        assert!(
            authorize(&providers, "podman")
                .unwrap_err()
                .contains("missing CLI")
        );
        assert!(authorize(&providers, "process").is_ok());
        assert!(authorize(&providers, "other").is_err());
    }

    #[test]
    fn invalid_or_missing_required_runtime_blocks_startup() {
        for (kind, policy) in [("mxc", "auto"), ("docker", "yes"), ("docker", "required")] {
            let opts = BTreeMap::from([(kind.into(), policy.into())]);
            assert!(resolve(&opts, |_| Some("not installed".into())).is_err());
        }
        let opts = BTreeMap::from([("process".into(), "required".into())]);
        assert!(resolve(&opts, probe).unwrap()["process"].enabled());
    }
}
