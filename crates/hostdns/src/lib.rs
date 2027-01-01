//! Host resolver integration for orch DNS.
//!
//! Only an explicit install or uninstall may change the host. Control-plane
//! startup and remote API calls must never implicitly change resolver policy.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use serde::Serialize;
use wait_timeout::ChildExt;

/// Manage split DNS on this machine. Install and uninstall need OS permissions.
#[derive(Args, Debug)]
pub struct HostDns {
    #[arg(value_enum)]
    action: Action,
    /// Hostname suffix routed to orch.
    #[arg(
        long,
        alias = "dns-zone",
        env = "ORCH_DNS_ZONE",
        default_value = "orch"
    )]
    zone: String,
    /// DNS listener address, including port. Windows NRPT requires port 53.
    #[arg(long, aliases = ["dns", "dns-listen"], env = "ORCH_DNS_LISTEN", default_value = "127.0.0.1:53")]
    listen: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    /// Show desired settings without querying or modifying the OS.
    Plan,
    /// Determine if the exact resolver configuration is present.
    Status,
    /// Install only if no conflicting resolver configuration exists.
    Install,
    /// Remove only the matching orch configuration.
    #[value(alias = "remove")]
    Uninstall,
}

#[derive(Debug, Serialize)]
struct Config {
    zone: String,
    nameserver: IpAddr,
    port: u16,
}

impl Config {
    fn new(zone: &str, listen: &str) -> Result<Self> {
        let zone = zone.trim().trim_end_matches('.').to_ascii_lowercase();
        ensure!(
            zone.len() <= 253
                && zone.split('.').all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }),
            "expected a valid non-root DNS zone"
        );
        let listen = listen.trim();
        let addr: SocketAddr =
            if let Some(port) = listen.strip_prefix(':').filter(|s| !s.contains(':')) {
                SocketAddr::new(
                    Ipv4Addr::LOCALHOST.into(),
                    port.parse().context("invalid DNS port")?,
                )
            } else {
                listen.parse().context("expected DNS listener IP:port")?
            };
        ensure!(addr.port() > 0, "DNS port must be non-zero");
        ensure!(
            !matches!(addr, SocketAddr::V6(a) if a.scope_id()!=0),
            "scoped IPv6 DNS addresses are not supported"
        );
        let nameserver = match addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
            ip => ip,
        };
        Ok(Self {
            zone,
            nameserver,
            port: addr.port(),
        })
    }

    fn file(&self, platform: &str) -> Result<(PathBuf, String)> {
        let header = "# Managed by orch. Remove with: orch host-dns uninstall";
        let ip = self.nameserver;
        let port = self.port;
        match platform {
            "linux" => {
                let endpoint = if port == 53 {
                    ip.to_string()
                } else {
                    SocketAddr::new(ip, port).to_string()
                };
                Ok((
                    PathBuf::from("/etc/systemd/resolved.conf.d/orch.conf"),
                    format!(
                        "{header}\n[Resolve]\nDNS={endpoint}\nDomains=~{}\n",
                        self.zone
                    ),
                ))
            }
            "macos" => Ok((
                Path::new("/etc/resolver").join(&self.zone),
                format!("{header}\nnameserver {ip}\nport {port}\n"),
            )),
            _ => bail!("unsupported host DNS platform {platform}"),
        }
    }
}

/// Always put results on stdout in the same format as other local CLI commands.
impl HostDns {
    pub fn run(self) -> Result<()> {
        self.run_with_json(false)
    }

    pub fn run_with_json(self, json: bool) -> Result<()> {
        let cfg = Config::new(&self.zone, &self.listen)?;
        let os = std::env::consts::OS;
        let (target, content) = if os == "windows" {
            (format!("NRPT .{}", cfg.zone), String::new())
        } else {
            let (path, content) = cfg.file(os)?;
            (path.display().to_string(), content)
        };
        let supported = os != "windows" || cfg.port == 53;
        let state = if !supported {
            ensure!(
                matches!(self.action, Action::Plan | Action::Status),
                "Windows NRPT only supports port 53. Set --listen IP:53"
            );
            "unsupported"
        } else if self.action == Action::Plan {
            "planned"
        } else if os == "windows" {
            nrpt(self.action, &cfg)?
        } else {
            update_file(Path::new(&target), &content, self.action, || {
                if os == "linux" {
                    execute(Command::new("/usr/bin/systemctl").args([
                        "--no-ask-password",
                        "restart",
                        "systemd-resolved.service",
                    ]))?;
                }
                Ok(())
            })?
        };
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "action": self.action, "config": cfg, "target": target,
                    "supported": supported, "state": state,
                    "installed": match state { "installed"=>Some(true), "missing"|"conflict"=>Some(false), _=>None },
                    "content": (!content.is_empty()).then_some(content),
                })
            );
        } else {
            println!(
                "host-dns {state}  zone={}  nameserver={}  port={}  target={target}",
                cfg.zone, cfg.nameserver, cfg.port
            );
            if self.action == Action::Plan {
                print!("{content}");
            }
            if !supported {
                println!("Windows NRPT requires port 53.");
            }
        }
        Ok(())
    }
}

fn read_config(path: &Path) -> Result<Option<String>> {
    match path.symlink_metadata() {
        Ok(md) => ensure!(
            md.is_file() && md.len() <= 65536,
            "refusing to use {}",
            path.display()
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    Ok(Some(
        fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?,
    ))
}

fn write_new(path: &Path, desired: &str) -> Result<()> {
    let dir = path.parent().context("missing resolver directory")?;
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "resolver directory may not be a symlink"
    );
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(desired.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .with_context(|| format!("install {}", path.display()))?;
    Ok(())
}

fn update_file(
    path: &Path,
    desired: &str,
    action: Action,
    restart: impl Fn() -> Result<()>,
) -> Result<&'static str> {
    let state = match read_config(path)? {
        None => "missing",
        Some(data) if data == desired => "installed",
        Some(_) => "conflict",
    };
    match (action, state) {
        (Action::Plan | Action::Status, _) => return Ok(state),
        (_, "conflict") => bail!(
            "{} does not match this orch configuration, leaving it untouched",
            path.display()
        ),
        (Action::Install, "missing") => write_new(path, desired)?,
        (Action::Uninstall, "installed") => fs::remove_file(path)?,
        _ => return Ok(state),
    }
    if let Err(error) = restart() {
        if action == Action::Install {
            ensure!(
                read_config(path)?.as_deref() == Some(desired),
                "{error}: resolver configuration changed during rollback"
            );
            fs::remove_file(path)?;
        } else {
            write_new(path, desired)?;
        }
        if let Err(retry) = restart() {
            bail!(
                "resolver settings restored after {error}, service restart still failed: {retry}"
            );
        }
        return Err(error.context("resolver restart failed, restored previous settings"));
    }
    Ok(if action == Action::Install {
        "installed"
    } else {
        "missing"
    })
}

// Avoid deadlocking on full child pipes. All subprocesses are noninteractive.
fn execute(cmd: &mut Command) -> Result<String> {
    let mut out = tempfile::tempfile()?;
    let mut err = tempfile::tempfile()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(err.try_clone()?)
        .spawn()
        .context("start OS resolver utility")?;
    let Some(status) = child.wait_timeout(Duration::from_secs(30))? else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("OS resolver utility timed out")
    };
    let stream = if status.success() { &mut out } else { &mut err };
    stream.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    stream.take(8192).read_to_end(&mut bytes)?;
    let output = String::from_utf8_lossy(&bytes).trim().to_owned();
    ensure!(
        status.success(),
        "OS resolver utility returned {status}: {output}"
    );
    Ok(output)
}

// Values enter through the environment, never through PowerShell syntax.
const NRPT: &str = r#"
$ErrorActionPreference = 'Stop'
$zone = $env:ORCH_NRPT_ZONE
$server = $env:ORCH_NRPT_SERVER
$marker = 'Managed by orch'
$rules = @(Get-DnsClientNrptRule | Where-Object { $_.Namespace -contains $zone })
$state = 'missing'
if ($rules.Count -gt 0) {
    $rule = $rules[0]
    $state = 'conflict'
    if ($rules.Count -eq 1 -and $rule.Comment -eq $marker -and
        @($rule.Namespace).Count -eq 1 -and @($rule.NameServers).Count -eq 1 -and
        $rule.NameServers -contains $server) {
        $state = 'installed'
    }
}
if ($env:ORCH_NRPT_ACTION -ne 'status' -and $state -eq 'conflict') {
    throw 'Conflicting NRPT policy. No rules changed.'
}
if ($env:ORCH_NRPT_ACTION -eq 'install' -and $state -eq 'missing') {
    Add-DnsClientNrptRule -Namespace $zone -NameServers $server -Comment $marker | Out-Null
    $state = 'installed'
} elseif ($env:ORCH_NRPT_ACTION -eq 'uninstall' -and $state -eq 'installed') {
    Remove-DnsClientNrptRule -Name $rule.Name -Force | Out-Null
    $state = 'missing'
}
Write-Output $state
"#;

fn nrpt(action: Action, cfg: &Config) -> Result<&'static str> {
    let system = std::env::var_os("SystemRoot").context("missing SystemRoot")?;
    let shell = PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let result = execute(
        Command::new(shell)
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", NRPT])
            .env("ORCH_NRPT_ZONE", format!(".{}", cfg.zone))
            .env("ORCH_NRPT_SERVER", cfg.nameserver.to_string())
            .env(
                "ORCH_NRPT_ACTION",
                match action {
                    Action::Install => "install",
                    Action::Uninstall => "uninstall",
                    Action::Status => "status",
                    Action::Plan => bail!("plan must not call PowerShell"),
                },
            ),
    )?;
    match result.as_str() {
        "installed" => Ok("installed"),
        "missing" => Ok("missing"),
        "conflict" => Ok("conflict"),
        _ => bail!("unexpected response from Windows NRPT"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn native_resolver_formats() -> Result<()> {
        let cfg = Config::new("Orch.Local.", "0.0.0.0:53")?;
        assert_eq!(cfg.zone, "orch.local");
        let (_, linux) = cfg.file("linux")?;
        assert!(linux.ends_with("DNS=127.0.0.1\nDomains=~orch.local\n"));
        let (path, mac) = cfg.file("macos")?;
        assert_eq!(path, Path::new("/etc/resolver/orch.local"));
        assert!(mac.ends_with("nameserver 127.0.0.1\nport 53\n"));
        let (_, ipv6) = Config::new("orch.local", "[::]:15353")?.file("linux")?;
        assert!(ipv6.contains("DNS=[::1]:15353\n"));
        let (_, ipv4) = Config::new("orch.local", ":15353")?.file("linux")?;
        assert!(ipv4.contains("DNS=127.0.0.1:15353\n"));
        Ok(())
    }

    #[test]
    fn rejects_unsafe_or_invalid_inputs() {
        for zone in [
            "",
            ".",
            "../over",
            "-x.net",
            "x-.net",
            "a..org",
            "x\nfoo",
            ".org",
            "x/y",
            "*.example",
        ] {
            assert!(Config::new(zone, "127.0.0.1:53").is_err());
        }
        for endpoint in ["", "localhost:53", "1.2.3.4", ":0", ":70000", "[::1%9]:53"] {
            assert!(Config::new("orch.local", endpoint).is_err());
        }
    }

    #[test]
    fn idempotent_and_preserves_other_settings() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("dropin/orch.conf");
        let calls = Cell::new(0);
        let apply = |action| {
            update_file(&path, "expected", action, || {
                calls.set(calls.get() + 1);
                Ok(())
            })
        };
        assert_eq!(apply(Action::Status)?, "missing");
        assert!(!path.parent().unwrap().exists());
        for _ in 0..2 {
            assert_eq!(apply(Action::Install)?, "installed");
        }
        assert_eq!(apply(Action::Status)?, "installed");
        for _ in 0..2 {
            assert_eq!(apply(Action::Uninstall)?, "missing");
        }
        assert_eq!(calls.get(), 2);
        fs::write(&path, "admin managed")?;
        assert_eq!(apply(Action::Status)?, "conflict");
        assert!(apply(Action::Install).is_err());
        assert!(apply(Action::Uninstall).is_err());
        assert_eq!(fs::read_to_string(path)?, "admin managed");
        assert_eq!(calls.get(), 2);
        Ok(())
    }

    #[test]
    fn failed_restart_restores_previous_configuration() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("orch.conf");
        for action in [Action::Install, Action::Uninstall] {
            if action == Action::Uninstall {
                fs::write(&path, "expected")?;
            }
            let before = read_config(&path)?;
            let first = Cell::new(true);
            let result = update_file(&path, "expected", action, || {
                ensure!(!first.replace(false), "simulated restart failure");
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(read_config(&path)?, before);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn resolver_symlink_is_never_followed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("target");
        let path = root.path().join("resolver");
        fs::write(&target, "expected")?;
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(update_file(&path, "expected", Action::Uninstall, || Ok(())).is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(target)?, "expected");
        Ok(())
    }
}
