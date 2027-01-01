mod profile;
mod routes;

use clap::{Parser, Subcommand};
use profile::Role;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[derive(Parser)]
#[command(
    version = option_env!("ORCH_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
    about = "Manage explicit split tunnels using system WireGuard"
)]
struct Args {
    #[arg(long, value_enum)]
    role: Role,
    /// Trusted WireGuard profile named orch-NAME.conf
    #[arg(long)]
    config: PathBuf,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand, PartialEq, Eq)]
enum Action {
    /// Show proposed routes without invoking WireGuard or revealing keys
    Plan,
    /// Preview private workload routes missing from the workstation profile
    Routes {
        /// Control API on the gateway, using HTTPS outside loopback
        #[arg(long, env = "ORCH_SERVER", default_value = "http://127.0.0.1:17443")]
        server: String,
    },
    /// Activate the requested profile and install its AllowedIPs routes
    Start,
    /// Show the running tunnel's handshake timestamps
    Status,
    /// Remove the named tunnel and its routes
    Stop,
}

fn interface(path: &Path) -> Result<&str, String> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_suffix(".conf"))
        .ok_or("a WireGuard .conf profile is required")?;
    if !name.starts_with("orch-")
        || !(6..=15).contains(&name.len())
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(
            "expected orch-NAME.conf with 1 to 10 lowercase letters, digits or hyphens in NAME"
                .into(),
        );
    }
    Ok(name)
}

#[cfg(unix)]
fn check_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if !rustix::process::geteuid().is_root() {
        return Err("use an authorized root session for WireGuard operations".into());
    }
    for entry in path.ancestors() {
        let meta = fs::metadata(entry).map_err(|e| e.to_string())?;
        let forbidden = if entry == path { 0o077 } else { 0o022 };
        if meta.uid() != 0 || meta.mode() & forbidden != 0 {
            return Err("use a root-owned profile (0600) under root-owned directories without group or public write access".into());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn wireguard(action: &Action, path: &Path, name: &str) -> Result<Command, String> {
    // Retain the Win32 path form for WireGuard's Windows service installer.
    let path = path.to_str().ok_or("invalid Windows profile path")?;
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    if !path.as_bytes().get(1..3).is_some_and(|s| s == b":\\") {
        return Err("expected a local absolute drive path".into());
    }
    let tools = Path::new(r"C:\Program Files\WireGuard");
    let mut command = Command::new(tools.join(if action == &Action::Status {
        "wg.exe"
    } else {
        "wireguard.exe"
    }));
    match action {
        Action::Start => command.args(["/installtunnelservice", path]),
        Action::Stop => command.args(["/uninstalltunnelservice", name]),
        Action::Status => command.args(["show", name, "latest-handshakes"]),
        Action::Plan | Action::Routes { .. } => unreachable!(),
    };
    Ok(command)
}

#[cfg(unix)]
fn wireguard(action: &Action, path: &Path, name: &str) -> Result<Command, String> {
    check_permissions(path)?;
    #[cfg(target_os = "macos")]
    let search = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
    #[cfg(not(target_os = "macos"))]
    let search = "/usr/bin:/bin:/usr/sbin:/sbin";
    let tool = if action == &Action::Status {
        "wg"
    } else {
        "wg-quick"
    };
    let bin = std::env::split_paths(search)
        .map(|p| p.join(tool))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("{tool} missing, install WireGuard tools"))?;
    let mut command = Command::new(bin);
    command.env_clear().env("PATH", search).env("LANG", "C");
    match action {
        Action::Start => command.arg("up").arg(path),
        Action::Stop => command.arg("down").arg(path),
        Action::Status => {
            #[cfg(target_os = "macos")]
            let actual = fs::read_to_string(format!("/var/run/wireguard/{name}.name"))
                .map_err(|e| format!("cannot locate active utun: {e}"))?;
            #[cfg(target_os = "macos")]
            let name = actual.trim();
            command.args(["show", name, "latest-handshakes"])
        }
        Action::Plan | Action::Routes { .. } => unreachable!(),
    };
    Ok(command)
}

fn run(args: Args) -> Result<(), String> {
    let path = args
        .config
        .canonicalize()
        .map_err(|e| format!("open profile: {e}"))?;
    let name = interface(&path)?;
    let metadata = fs::metadata(&path).map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > 64 * 1024 {
        return Err("expected a regular profile up to 64 KiB".into());
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("read profile: {e}"))?;
    let plan = profile::parse(&raw, args.role)?;
    if args.action == Action::Plan {
        println!(
            "{}",
            json!({
                "interface": name,
                "role": format!("{:?}", args.role).to_ascii_lowercase(),
                "address": plan.address.to_string(),
                "routes": plan.routes.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "peers": plan.peers,
                "backend": if cfg!(windows) { "wireguard-service" } else { "wg-quick" },
            })
        );
        return Ok(());
    }
    if let Action::Routes { server } = &args.action {
        if args.role != Role::Workstation {
            return Err("route discovery requires --role workstation".into());
        }
        let hints = routes::fetch(server)?;
        println!("{}", hints.preview(name, &plan)?);
        return Ok(());
    }
    let output = wireguard(&args.action, &path, name)?
        .output()
        .map_err(|e| format!("launch WireGuard: {e}"))?;
    // WireGuard may echo bad configuration fields. Never relay raw diagnostics.
    if !output.status.success() {
        return Err(format!(
            "WireGuard operation on {name} failed ({}), check tunnel status and privileges",
            output.status
        ));
    }
    if args.action == Action::Status {
        let handshakes = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                line.split_whitespace()
                    .nth(1)
                    .and_then(|t| t.parse::<u64>().ok())
                    .ok_or("unexpected WireGuard status")
            })
            .collect::<Result<Vec<_>, _>>()?;
        println!(
            "{}",
            json!({"interface": name, "latestHandshakesUnix": handshakes})
        );
    } else {
        let op = if args.action == Action::Start {
            "start"
        } else {
            "stop"
        };
        println!("{}", json!({"interface": name, "operation": op}));
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("orch-vpn: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restrict_to_dedicated_interfaces() {
        assert_eq!(interface(Path::new("orch-lab.conf")).unwrap(), "orch-lab");
        for invalid in [
            "wg0.conf",
            "orch-.conf",
            "orch-abcdefghijk.conf",
            "orch-;%x.conf",
        ] {
            assert!(interface(Path::new(invalid)).is_err());
        }
    }
}
