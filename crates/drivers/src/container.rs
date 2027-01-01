use super::*;
use serde_json::{Value, json};
use std::io::Write;

pub(super) fn validate_options(s: &Spec) -> Outcome<()> {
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

#[derive(Debug)]
struct Resolver {
    ip: std::net::IpAddr,
    searches: Vec<String>,
}

impl Resolver {
    fn from_env(app: &str) -> Outcome<Option<Self>> {
        fn value(key: &str) -> Outcome<Option<String>> {
            std::env::var_os(key)
                .map(|s| s.into_string().map_err(|_| format!("{key} must be UTF-8")))
                .transpose()
        }
        let mut resolver = Self::parse(
            value("ORCH_CONTAINER_DNS")?.as_deref(),
            value("ORCH_CONTAINER_DNS_SEARCH")?.as_deref(),
        )?;
        if let Some(dns) = &mut resolver {
            dns.prepend_app(app)?;
        }
        Ok(resolver)
    }

    fn prepend_app(&mut self, app: &str) -> Outcome<()> {
        if app.is_empty() {
            return Ok(());
        }
        if name(app).is_err()
            || app
                .split('.')
                .any(|part| part.is_empty() || part.len() > 63)
        {
            return Err("invalid application name for DNS search".into());
        }
        let suffix = format!("{}.orch", app.to_ascii_lowercase());
        self.searches.retain(|s| s != &suffix);
        self.searches.insert(0, suffix);
        Ok(())
    }

    fn parse(ip: Option<&str>, search: Option<&str>) -> Outcome<Option<Self>> {
        let Some(ip) = ip else {
            if search.is_some() {
                return Err("ORCH_CONTAINER_DNS_SEARCH requires ORCH_CONTAINER_DNS".into());
            }
            return Ok(None);
        };
        let ip = ip
            .trim()
            .parse::<std::net::IpAddr>()
            .map_err(|_| "ORCH_CONTAINER_DNS must be an IP address without a port")?;
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
            return Err(
                "ORCH_CONTAINER_DNS must be a resolver reachable from the container".into(),
            );
        }
        let mut searches = Vec::new();
        for entry in search.unwrap_or("orch").split(',') {
            let suffix = entry
                .trim()
                .strip_suffix('.')
                .unwrap_or(entry.trim())
                .to_ascii_lowercase();
            if suffix.len() > 253
                || suffix.split('.').any(|label| {
                    label.is_empty()
                        || label.len() > 63
                        || label.starts_with('-')
                        || label.ends_with('-')
                        || !label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
            {
                return Err("invalid ORCH_CONTAINER_DNS_SEARCH domain".into());
            }
            if !searches.contains(&suffix) {
                searches.push(suffix);
            }
        }
        Ok(Some(Self { ip, searches }))
    }

    fn apply(&self, cmd: &mut Command) {
        cmd.arg("--dns").arg(self.ip.to_string());
        for suffix in &self.searches {
            cmd.arg("--dns-search").arg(suffix);
        }
    }

    fn apply_cri(&self, pod: &mut Value) {
        pod["dns_config"] = json!({"servers":[self.ip.to_string()],"searches":self.searches});
    }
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
        let mut query = cri();
        query.args(["ps", "-q", "--label", &label(n)]);
        (query, cri())
    } else {
        (list(n, s), Command::new(&s.runtime))
    };
    let id = one(output_until(&mut query, deadline)?.0)?.ok_or("probe container not found")?;
    exec.args(["exec", &id]).args(&s.health_exec);
    Ok(exec)
}

pub(super) fn exit_code(n: &str, s: &Spec) -> Outcome<Option<i32>> {
    if s.runtime == "containerd" {
        let Some(id) = cri_id(n, false)? else {
            return Ok(None);
        };
        let json = run(cri().args(["inspect", "-o", "json", &id]))?;
        let data: Value = serde_json::from_str(&json).map_err(err)?;
        return cri_exit_code(&data);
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

pub(super) fn start(n: &str, s: &Spec, app: &str) -> Outcome<()> {
    let resolver = Resolver::from_env(app)?;
    if let Some(id) = managed(n, s)? {
        // Never delete a running instance if a concurrent start won the race.
        remove(&id, s)?;
    }
    let mut cmd = launch(n, s);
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
    run(cmd.arg(&s.image).args(s.command.iter().skip(1)))?;
    Ok(())
}

pub(super) fn address(n: &str, s: &Spec) -> Outcome<String> {
    if s.container.network_mode == "host" {
        return Ok("127.0.0.1".into());
    }
    let raw = if s.runtime == "containerd" {
        let pod = cri_id(n, true)?.ok_or("sandbox not found")?;
        let body = run(cri().args(["inspectp", "-o", "json", &pod]))?;
        let status: Value = serde_json::from_str(&body).map_err(err)?;
        status
            .pointer("/status/network/ip")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    } else {
        let id = managed(n, s)?.ok_or("container not found")?;
        inspect_id(
            &id,
            s,
            "{{range .NetworkSettings.Networks}}{{println .IPAddress}}{{end}}",
        )?
    };
    raw.split_whitespace()
        .find_map(|x| x.parse::<std::net::IpAddr>().ok())
        .map(|a| a.to_string())
        .ok_or("no container address".into())
}

pub(super) fn logs(n: &str, s: &Spec, lines: usize) -> Outcome<String> {
    let (mut cmd, id) = if s.runtime == "containerd" {
        (cri(), cri_id(n, false)?)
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

fn cri() -> Command {
    let mut c = Command::new("crictl");
    let endpoint = std::env::var("CONTAINERD_ADDRESS")
        .unwrap_or_else(|_| "/run/containerd/containerd.sock".into());
    c.arg("--runtime-endpoint")
        .arg(format!("unix://{}", endpoint.trim_start_matches("unix://")));
    c
}

fn cri_id(n: &str, pod: bool) -> Outcome<Option<String>> {
    let mut cmd = cri();
    if pod {
        cmd.arg("pods");
    } else {
        cmd.args(["ps", "-a"]);
    }
    one(run(cmd.args(["-q", "--label", &label(n)]))?)
}

pub(super) fn cri_running(n: &str) -> Outcome<bool> {
    Ok(one(run(cri().args(["ps", "-q", "--label", &label(n)]))?)?.is_some())
}

pub(super) fn cri_stop(n: &str) -> Outcome<()> {
    if let Some(id) = cri_id(n, false)? {
        if cri_running(n)? {
            run(cri().args(["stop", &id]))?;
        }
        run(cri().args(["rm", &id]))?;
    }
    if let Some(id) = cri_id(n, true)? {
        run(cri().args(["stopp", &id]))?;
        run(cri().args(["rmp", &id]))?;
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

pub(super) fn cri_start(n: &str, s: &Spec, root: &Path, app: &str) -> Outcome<()> {
    if !cfg!(target_os = "linux") {
        return Err("CRI needs Linux".into());
    }
    let dir = root.join(n);
    fs::create_dir_all(&dir).map_err(err)?;
    let (mut pod, container) = cri_config(n, s, &dir.canonicalize().map_err(err)?);
    if let Some(dns) = Resolver::from_env(app)? {
        dns.apply_cri(&mut pod);
    }
    let mut pf = tempfile::NamedTempFile::new().map_err(err)?;
    let mut cf = tempfile::NamedTempFile::new().map_err(err)?;
    serde_json::to_writer(&mut pf, &pod).map_err(err)?;
    serde_json::to_writer(&mut cf, &container).map_err(err)?;
    cri_stop(n)?;
    run(cri().args(["pull", &s.image]))?;
    let pod_id = run(cri().arg("runp").arg(pf.path()))?;
    let start = (|| {
        let id = run(cri()
            .args(["create", &pod_id])
            .arg(cf.path())
            .arg(pf.path()))?;
        run(cri().args(["start", &id]))?;
        Ok(())
    })();
    if start.is_err() {
        let _ = cri_stop(n);
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn admin_options_are_explicit_and_well_scoped() {
        let mut s: Spec = serde_json::from_str(
            r#"{
            "image":"demo","ports":{"8080":80},"volumes":{"state":"/data","conf":"/config"},
            "container":{"read_only":["conf"],"udp_ports":{"8053":53},
            "host_ips":{"8080":"127.0.0.1","8053":"::1"},"network_mode":"app-bridge"}
        }"#,
        )
        .unwrap();
        s.validate().unwrap();
        assert!(!s.container.privileged);
        assert!(
            !launch("orch-api", &s)
                .get_args()
                .any(|a| a == "--privileged")
        );
        s.container.privileged = true;
        for runtime in ["docker", "podman"] {
            s.runtime = runtime.into();
            s.validate().unwrap();
            let cmd = launch("orch-api", &s);
            let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
            assert!(args.contains(&"--privileged"));
            assert!(args.windows(2).any(|w| w == ["--network", "app-bridge"]));
            assert!(args.contains(&"127.0.0.1:8080:80/tcp"));
            assert!(args.contains(&"[::1]:8053:53/udp"));
            assert!(args.contains(&"type=volume,src=conf,dst=/config,readonly"));
            assert!(args.contains(&"type=volume,src=state,dst=/data"));
        }
    }

    #[test]
    fn bad_options_cannot_be_silently_ignored() {
        let mut s = Spec {
            image: "app".into(),
            ..Default::default()
        };
        s.container.host_ips.insert(80, "127.0.0.1".into());
        assert!(s.validate().is_err());
        s.container.udp_ports.insert(80, 80);
        s.validate().unwrap();
        s.container.host_ips.insert(80, "--privileged".into());
        assert!(s.validate().is_err());
        s.container.host_ips.clear();
        for mode in [
            "host",
            "none",
            "--privileged",
            "bridge,host",
            "network with spaces",
        ] {
            s.container.network_mode = mode.into();
            assert!(s.validate().is_err());
        }
        s.container.network_mode.clear();
        s.container.read_only.insert("missing".into());
        assert!(s.validate().is_err());
        s.container.read_only.clear();
        s.container.udp_ports.insert(80, 0);
        assert!(s.validate().is_err());
        s.container.udp_ports.clear();
        s.container.privileged = true;
        s.runtime = "containerd".into();
        assert!(s.validate().is_err());
        s.runtime = "process".into();
        s.command.push("app".into());
        assert!(s.validate().is_err());
    }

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
    fn app_dns_is_first_and_unique() {
        let mut dns = Resolver::parse(Some("10.0.0.2"), Some("orch,app.orch,corp"))
            .unwrap()
            .unwrap();
        dns.prepend_app("APP").unwrap();
        dns.prepend_app("").unwrap();
        assert_eq!(dns.searches, ["app.orch", "orch", "corp"]);
        assert!(dns.prepend_app("bad,corp").is_err());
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
    fn dns_is_opt_in_and_validated() {
        assert!(Resolver::parse(None, None).unwrap().is_none());
        assert!(Resolver::parse(None, Some("orch")).is_err());
        for ip in ["127.0.0.1", "::", "10.0.0.2:5353", "--privileged"] {
            assert!(Resolver::parse(Some(ip), None).is_err());
        }
        assert!(Resolver::parse(Some("10.0.0.2"), Some("bad..suffix")).is_err());
        assert_eq!(
            Resolver::parse(Some("10.0.0.2"), None)
                .unwrap()
                .unwrap()
                .searches,
            ["orch"]
        );
    }
    #[test]
    fn resolver_options_match_oci_and_cri() {
        let dns = Resolver::parse(Some("fd00::2"), Some("Site.orch., orch,ORCH"))
            .unwrap()
            .unwrap();
        for runtime in ["docker", "podman"] {
            let mut cmd = Command::new(runtime);
            dns.apply(&mut cmd);
            assert_eq!(
                cmd.get_args()
                    .map(|v| v.to_str().unwrap())
                    .collect::<Vec<_>>(),
                [
                    "--dns",
                    "fd00::2",
                    "--dns-search",
                    "site.orch",
                    "--dns-search",
                    "orch"
                ]
            );
        }
        let mut pod = json!({});
        dns.apply_cri(&mut pod);
        assert_eq!(
            pod["dns_config"],
            json!({"servers":["fd00::2"],"searches":["site.orch","orch"]})
        );
    }
    #[test]
    fn launch_uses_distinct_args_and_labels() {
        let mut s = Spec {
            command: vec!["/start me".into()],
            image: "demo".into(),
            cpu_millis: 50,
            ..Default::default()
        };
        s.volumes.insert("app-data".into(), "/data".into());
        let cmd = launch("orch-db", &s);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.contains(&"orch.io/service=orch-db"));
        assert!(args.contains(&"type=volume,src=app-data,dst=/data"));
        assert!(args.contains(&"0.050"));
        assert!(args.contains(&"/start me"));
    }
    #[test]
    fn ambiguous_runtime_ids_fail_closed() {
        assert_eq!(one("".into()).unwrap(), None);
        assert!(one("aabb\nccdd".into()).is_err());
        assert!(one("--force".into()).is_err());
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
