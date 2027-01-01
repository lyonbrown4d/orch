//! Host resolver integration for orch DNS.
//!
//! Only an explicit install or uninstall may change the host. Control-plane
//! startup and remote API calls must never implicitly change resolver policy.

mod config;
mod files;
mod nrpt;
mod utility;

use anyhow::{Result, ensure};
use clap::{Args, ValueEnum};
use config::Config;
use serde::Serialize;
use std::{path::Path, process::Command};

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
            nrpt::apply(self.action, &cfg)?
        } else {
            files::update_file(Path::new(&target), &content, self.action, || {
                if os == "linux" {
                    utility::execute(Command::new("/usr/bin/systemctl").args([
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
