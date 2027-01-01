//! Container validation, shared inspection and Docker/Podman lifecycle.
mod cri;
mod image;
mod metadata;
mod resolver;
#[cfg(test)]
mod tests;

use crate::{
    Outcome, Spec,
    command::{output, output_until, run},
    err, name,
};
pub(super) use cri::{running as cri_running, start as cri_start, stop as cri_stop};
use resolver::Resolver;
use std::{collections::BTreeSet, io::Write, path::Path, process::Command, time::Instant};

pub(super) fn validate_options(s: &Spec) -> Outcome<()> {
    metadata::validate(s)?;
    let opts = &s.container;
    let mode = opts.network_mode.as_str();
    if s.runtime == "containerd" && (opts.privileged || !mode.is_empty()) {
        return Err("network_mode and privileged require Docker or Podman".into());
    }
    if !mode.is_empty() && name(mode).is_err() {
        return Err("invalid container network name or mode".into());
    }
    if matches!(mode, "host" | "none") && (!s.ports.is_empty() || !opts.udp_ports.is_empty()) {
        return Err(format!(
            "network_mode {mode} does not support published ports"
        ));
    }
    for (port, ip) in &opts.host_ips {
        if !s.ports.contains_key(port) && !opts.udp_ports.contains_key(port) {
            return Err(format!("host_ips includes unpublished port {port}"));
        }
        if ip.parse::<std::net::IpAddr>().is_err() {
            return Err(format!("host_ips requires an IP address for port {port}"));
        }
    }
    if opts
        .read_only
        .iter()
        .any(|source| !s.volumes.contains_key(source))
    {
        return Err("read_only must contain volume source keys".into());
    }
    if s.volumes.values().collect::<BTreeSet<_>>().len() != s.volumes.len() {
        return Err("duplicate container mount target".into());
    }
    Ok(())
}

fn label(n: &str) -> String {
    format!("orch.io/service={n}")
}

fn one(raw: String) -> Outcome<Option<String>> {
    let mut ids = raw.split_whitespace();
    let Some(id) = ids.next() else {
        return Ok(None);
    };
    if ids.next().is_some() || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("unexpected or ambiguous container identity".into());
    }
    Ok(Some(id.to_owned()))
}

fn managed(n: &str, s: &Spec) -> Outcome<Option<String>> {
    one(run(&mut list(n, s))?)
}

fn list(n: &str, s: &Spec) -> Command {
    let mut cmd = Command::new(&s.runtime);
    cmd.args([
        "ps",
        "-aq",
        "--no-trunc",
        "--filter",
        &format!("label={}", label(n)),
    ]);
    cmd
}

pub(super) fn probe_command(n: &str, s: &Spec, deadline: Instant) -> Outcome<Command> {
    let (mut query, mut exec) = if s.runtime == "containerd" {
        let mut query = cri::command();
        query.args(["ps", "-q", "--label", &label(n)]);
        (query, cri::command())
    } else {
        (list(n, s), Command::new(&s.runtime))
    };
    let id = one(output_until(&mut query, deadline)?.0)?.ok_or("probe container not found")?;
    exec.args(["exec", &id]).args(&s.health_exec);
    Ok(exec)
}

pub(super) fn exit_code(n: &str, s: &Spec) -> Outcome<Option<i32>> {
    if s.runtime == "containerd" {
        return cri::exit_code(n);
    }
    let Some(id) = managed(n, s)? else {
        return Ok(None);
    };
    let code = inspect_id(
        &id,
        s,
        r#"{{if eq .State.Status "exited"}}{{.State.ExitCode}}{{end}}"#,
    )?;
    if code.is_empty() {
        Ok(None)
    } else {
        code.parse().map(Some).map_err(err)
    }
}

fn inspect_id(id: &str, s: &Spec, template: &str) -> Outcome<String> {
    run(Command::new(&s.runtime).args(["container", "inspect", "--format", template, id]))
}

pub(super) fn running(n: &str, s: &Spec) -> Outcome<bool> {
    let Some(id) = managed(n, s)? else {
        return Ok(false);
    };
    Ok(inspect_id(&id, s, "{{.State.Running}}")? == "true")
}

fn remove(id: &str, s: &Spec) -> Outcome<()> {
    run(Command::new(&s.runtime).args(["rm", id]))?;
    Ok(())
}

pub(super) fn stop(n: &str, s: &Spec) -> Outcome<()> {
    if let Some(id) = managed(n, s)? {
        if inspect_id(&id, s, "{{.State.Running}}")? == "true" {
            run(Command::new(&s.runtime).args(["stop", "--time", "15", &id]))?;
        }
        remove(&id, s)?;
    }
    Ok(())
}

fn launch(n: &str, s: &Spec) -> Command {
    let mut cmd = Command::new(&s.runtime);
    cmd.args(["run", "-d", "--name", n, "--label", &label(n)]);
    if !s.container.network_mode.is_empty() {
        cmd.args(["--network", &s.container.network_mode]);
    }
    for network in &s.container.additional_networks {
        cmd.args(["--network", network]);
    }
    for (key, value) in &s.container.labels {
        cmd.args(["--label", &format!("{key}={value}")]);
    }
    if s.container.privileged {
        cmd.arg("--privileged");
    }
    if !s.cwd.is_empty() {
        cmd.args(["--workdir", &s.cwd]);
    }
    if s.cpu_millis != 0 {
        cmd.args([
            "--cpus",
            &format!("{}.{:03}", s.cpu_millis / 1000, s.cpu_millis % 1000),
        ]);
    }
    if s.memory_bytes != 0 {
        cmd.args(["--memory", &s.memory_bytes.to_string()]);
    }
    for (protocol, ports) in [("tcp", &s.ports), ("udp", &s.container.udp_ports)] {
        for (host, guest) in ports {
            let bind = match s.container.host_ips.get(host) {
                Some(ip) if ip.contains(':') => format!("[{ip}]:"),
                Some(ip) => format!("{ip}:"),
                None => String::new(),
            };
            cmd.args(["--publish", &format!("{bind}{host}:{guest}/{protocol}")]);
        }
    }
    for (source, target) in &s.volumes {
        let kind = if Path::new(source).is_absolute() {
            "bind"
        } else {
            "volume"
        };
        let access = if s.container.read_only.contains(source) {
            ",readonly"
        } else {
            ""
        };
        cmd.args([
            "--mount",
            &format!("type={kind},src={source},dst={target}{access}"),
        ]);
    }
    if let Some(exe) = s.command.first() {
        cmd.args(["--entrypoint", exe]);
    }
    cmd
}

pub(super) fn start(n: &str, s: &Spec, app: &str, zone: &str) -> Outcome<()> {
    let resolver = Resolver::from_env(app, zone)?;
    let mut cmd = launch(n, s);
    let image = image::prepare(&mut cmd, s, run)?;
    if let Some(id) = managed(n, s)? {
        // Never delete a running instance if a concurrent start won the race.
        remove(&id, s)?;
    }
    if let Some(dns) = resolver {
        dns.apply(&mut cmd);
    }
    let mut env = tempfile::NamedTempFile::new().map_err(err)?;
    if !s.env.is_empty() {
        for (key, value) in &s.env {
            writeln!(env, "{key}={value}").map_err(err)?;
        }
        env.flush().map_err(err)?;
        cmd.arg("--env-file").arg(env.path());
    }
    run(cmd.arg(&image).args(s.command.iter().skip(1)))?;
    tracing::info!(service = n, runtime = %s.runtime, %image, "started container");
    Ok(())
}

pub(super) fn address(n: &str, s: &Spec) -> Outcome<String> {
    if s.container.network_mode == "host" {
        return Ok("127.0.0.1".into());
    }
    let raw = if s.runtime == "containerd" {
        cri::address(n)?
    } else {
        let id = managed(n, s)?.ok_or("container not found")?;
        if s.container.additional_networks.is_empty() {
            inspect_id(
                &id,
                s,
                "{{range .NetworkSettings.Networks}}{{println .IPAddress}}{{end}}",
            )?
        } else {
            // A map traversal can return an unrelated network before the primary.
            let networks = inspect_id(&id, s, "{{json .NetworkSettings.Networks}}")?;
            metadata::primary_address(&networks, &s.container.network_mode)?
        }
    };
    raw.split_whitespace()
        .find_map(|x| x.parse::<std::net::IpAddr>().ok())
        .map(|a| a.to_string())
        .ok_or("no container address".into())
}

pub(super) fn logs(n: &str, s: &Spec, lines: usize) -> Outcome<String> {
    let (mut cmd, id) = if s.runtime == "containerd" {
        (cri::command(), cri::id(n, false)?)
    } else {
        (Command::new(&s.runtime), managed(n, s)?)
    };
    let (out, error) = output(cmd.args([
        "logs",
        &format!("--tail={lines}"),
        &id.ok_or("container not found")?,
    ]))?;
    Ok(out + &error)
}
