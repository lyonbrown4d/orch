//! containerd CRI lifecycle and sandbox configuration via crictl.
use super::{label, one, resolver::Resolver};
use crate::{Outcome, Spec, command::run, err};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

pub(super) fn command() -> Command {
    let mut c = Command::new("crictl");
    let endpoint = std::env::var("CONTAINERD_ADDRESS")
        .unwrap_or_else(|_| "/run/containerd/containerd.sock".into());
    c.arg("--runtime-endpoint")
        .arg(format!("unix://{}", endpoint.trim_start_matches("unix://")));
    c
}

pub(super) fn id(n: &str, pod: bool) -> Outcome<Option<String>> {
    let mut cmd = command();
    if pod {
        cmd.arg("pods");
    } else {
        cmd.args(["ps", "-a"]);
    }
    one(run(cmd.args(["-q", "--label", &label(n)]))?)
}

pub(crate) fn running(n: &str) -> Outcome<bool> {
    Ok(one(run(command().args(["ps", "-q", "--label", &label(n)]))?)?.is_some())
}

pub(crate) fn stop(n: &str) -> Outcome<()> {
    if let Some(id) = id(n, false)? {
        if running(n)? {
            run(command().args(["stop", &id]))?;
        }
        run(command().args(["rm", &id]))?;
    }
    if let Some(id) = id(n, true)? {
        run(command().args(["stopp", &id]))?;
        run(command().args(["rmp", &id]))?;
    }
    Ok(())
}

fn cri_config(n: &str, s: &Spec, dir: &Path) -> (Value, Value) {
    let mut ports = Vec::new();
    for (protocol, mappings) in [(0, &s.ports), (1, &s.container.udp_ports)] {
        for (host, guest) in mappings {
            let mut entry = json!({"protocol":protocol,"host_port":host,"container_port":guest});
            if let Some(ip) = s.container.host_ips.get(host) {
                entry["host_ip"] = json!(ip);
            }
            ports.push(entry);
        }
    }
    let mounts: Vec<_> = s
        .volumes
        .iter()
        .map(|(src, dst)| json!({"container_path":dst,"host_path":src,"readonly":s.container.read_only.contains(src)}))
        .collect();
    let envs: Vec<_> = s
        .env
        .iter()
        .map(|(key, value)| json!({"key":key,"value":value}))
        .collect();
    let pod = json!({"metadata":{"name":n,"namespace":"orch","uid":n,"attempt":0},
                   "labels":{"orch.io/service":n},"log_directory":dir,"linux":{},"port_mappings":ports});
    let resources = json!({"cpu_period":100000,"cpu_quota":s.cpu_millis*100,"memory_limit_in_bytes":s.memory_bytes});
    let container = json!({"metadata":{"name":n},"image":{"image":s.image},"log_path":"service.log",
        "labels":{"orch.io/service":n},"working_dir":s.cwd,"command":s.command,"envs":envs,
        "mounts":mounts,"linux":{"resources":resources}});
    (pod, container)
}

pub(crate) fn start(n: &str, s: &Spec, root: &Path, app: &str, zone: &str) -> Outcome<()> {
    if !cfg!(target_os = "linux") {
        return Err("CRI needs Linux".into());
    }
    let dir = root.join(n);
    fs::create_dir_all(&dir).map_err(err)?;
    let (mut pod, container) = cri_config(n, s, &dir.canonicalize().map_err(err)?);
    if let Some(dns) = Resolver::from_env(app, zone)? {
        dns.apply_cri(&mut pod);
    }
    let mut pf = tempfile::NamedTempFile::new().map_err(err)?;
    let mut cf = tempfile::NamedTempFile::new().map_err(err)?;
    serde_json::to_writer(&mut pf, &pod).map_err(err)?;
    serde_json::to_writer(&mut cf, &container).map_err(err)?;
    stop(n)?;
    run(command().args(["pull", &s.image]))?;
    let pod_id = run(command().arg("runp").arg(pf.path()))?;
    let start = (|| {
        let id = run(command()
            .args(["create", &pod_id])
            .arg(cf.path())
            .arg(pf.path()))?;
        run(command().args(["start", &id]))?;
        Ok(())
    })();
    if start.is_err() {
        let _ = stop(n);
    }
    start
}

pub(super) fn address(n: &str) -> Outcome<String> {
    let pod = id(n, true)?.ok_or("sandbox not found")?;
    let body = run(command().args(["inspectp", "-o", "json", &pod]))?;
    let status: Value = serde_json::from_str(&body).map_err(err)?;
    Ok(status
        .pointer("/status/network/ip")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

pub(super) fn exit_code(n: &str) -> Outcome<Option<i32>> {
    let Some(id) = id(n, false)? else {
        return Ok(None);
    };
    let json = run(command().args(["inspect", "-o", "json", &id]))?;
    let data: Value = serde_json::from_str(&json).map_err(err)?;
    cri_exit_code(&data)
}

fn cri_exit_code(data: &Value) -> Outcome<Option<i32>> {
    let status = &data["status"];
    if status["state"] != "CONTAINER_EXITED" && status["state"] != 2 {
        return Ok(None);
    }
    let code = status
        .get("exitCode")
        .or_else(|| status.get("exit_code"))
        .and_then(Value::as_i64)
        .ok_or("missing CRI exit code")?;
    i32::try_from(code).map(Some).map_err(err)
}

#[cfg(test)]
mod tests {
    use super::{Path, Spec, cri_config, cri_exit_code, json};
    #[test]
    fn cri_ports_and_readonly_mounts() {
        let mut s = Spec {
            runtime: "containerd".into(),
            image: "demo".into(),
            ..Default::default()
        };
        s.ports.insert(8053, 53);
        s.container.udp_ports.insert(8053, 53);
        s.container.host_ips.insert(8053, "::1".into());
        s.volumes.insert("/data".into(), "/app".into());
        s.container.read_only.insert("/data".into());
        s.validate().unwrap();
        let (pod, container) = cri_config("orch-api", &s, Path::new("/logs"));
        assert_eq!(
            pod["port_mappings"],
            json!([
                {"protocol":0,"host_port":8053,"container_port":53,"host_ip":"::1"},
                {"protocol":1,"host_port":8053,"container_port":53,"host_ip":"::1"}
            ])
        );
        assert_eq!(container["mounts"][0]["readonly"], true);
    }
    #[test]
    fn cri_exit_requires_terminated_state() {
        assert_eq!(
            cri_exit_code(&json!({"status":{"state":"CONTAINER_RUNNING","exitCode":0}})).unwrap(),
            None
        );
        assert_eq!(
            cri_exit_code(&json!({"status":{"state":"CONTAINER_EXITED","exitCode":42}})).unwrap(),
            Some(42)
        );
        assert_eq!(
            cri_exit_code(&json!({"status":{"state":2,"exit_code":0}})).unwrap(),
            Some(0)
        );
    }
    #[test]
    fn cri_names_and_limits() {
        let s = Spec {
            cpu_millis: 750,
            ..Default::default()
        };
        let (pod, container) = cri_config("orch-api", &s, Path::new("/var/log/orch"));
        assert_eq!(pod["metadata"]["name"], "orch-api");
        assert_eq!(container["linux"]["resources"]["cpu_quota"], 75000);
    }
}
