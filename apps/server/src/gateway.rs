//! Control-plane transport. The service ingress and Raft listeners are independent.
use std::{env, ffi::OsString, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use axum::Router;
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::{conn::auto::Builder, graceful::GracefulShutdown},
    service::TowerToHyperService,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};
use utoipa_swagger_ui::{Config, SwaggerUi};

fn tls_config(cert: Option<OsString>, key: Option<OsString>) -> Result<Option<TlsAcceptor>> {
    let (cert, key) = match (cert, key) {
        (None, None) => return Ok(None),
        (Some(cert), Some(key)) => (cert, key),
        _ => bail!("set both ORCH_TLS_CERT and ORCH_TLS_KEY to enable TLS"),
    };
    let chain = CertificateDer::pem_file_iter(cert)
        .context("open ORCH_TLS_CERT")?
        .collect::<Result<Vec<_>, _>>()
        .context("parse certificate chain")?;
    let key =
        PrivateKeyDer::from_pem_file(key).context("read PEM private key from ORCH_TLS_KEY")?;
    #[allow(
        deprecated,
        reason = "ring is our cross-platform provider, without post-quantum groups"
    )]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("validate TLS identity")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Some(TlsAcceptor::from(Arc::new(config))))
}

async fn shutdown() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

pub async fn serve(listener: TcpListener, router: Router) -> Result<()> {
    let tls = tls_config(env::var_os("ORCH_TLS_CERT"), env::var_os("ORCH_TLS_KEY"))?;
    let address = listener.local_addr()?;
    if !address.ip().is_loopback() && tls.is_none() {
        bail!("non-loopback API listeners require ORCH_TLS_CERT and ORCH_TLS_KEY");
    }
    tracing::info!(%address, tls=tls.is_some(), "API listening");
    let graceful = GracefulShutdown::new();
    let signals = shutdown();
    tokio::pin!(signals);
    loop {
        let accepted = tokio::select! {
            result = &mut signals => { result?; break; }
            result = listener.accept() => result,
        };
        let (stream, peer) = match accepted {
            Ok(connection) => connection,
            Err(error) => {
                tracing::warn!(%error, "API accept failed");
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        };
        if graceful.count() >= 1024 {
            continue;
        }
        let watcher = graceful.watcher();
        let tls = tls.clone();
        let service = TowerToHyperService::new(router.clone());
        tokio::spawn(async move {
            let mut http = Builder::new(TokioExecutor::new());
            http.http1()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(15));
            let result = if let Some(tls) = tls {
                match timeout(Duration::from_secs(10), tls.accept(stream)).await {
                    Ok(Ok(session)) => {
                        watcher
                            .watch(http.serve_connection(TokioIo::new(session), service))
                            .await
                    }
                    Ok(Err(error)) => {
                        tracing::debug!(%peer, %error, "TLS handshake rejected");
                        return;
                    }
                    Err(_) => return,
                }
            } else {
                watcher
                    .watch(http.serve_connection(TokioIo::new(stream), service))
                    .await
            };
            if let Err(error) = result {
                tracing::debug!(%peer, %error, "API connection ended");
            }
        });
    }
    drop(listener);
    if timeout(Duration::from_secs(30), graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("API shutdown exceeded 30 seconds");
    }
    Ok(())
}

pub fn docs() -> Router {
    SwaggerUi::new("/swagger-ui")
        .external_url_unchecked("/openapi.json", spec())
        .config(Config::new(["/openapi.json"]).validator_url("none".to_owned()))
        .into()
}

fn schema(name: &str) -> Value {
    if let Some(item) = name.strip_prefix("[]") {
        return json!({"type":"array","items":schema(item)});
    }
    match name {
        "string" | "integer" | "boolean" | "object" => json!({"type":name}),
        "LeaseOrNull" => json!({"anyOf":[schema("Lease"), {"type":"null"}]}),
        _ => json!({"$ref":format!("#/components/schemas/{name}")}),
    }
}

fn models() -> Value {
    let text = schema("string");
    let number = schema("integer");
    let strings = schema("[]string");
    let flag = schema("boolean");
    let positive = json!({"type":"integer","minimum":1});
    let nullable_number = json!({"type":["integer","null"]});
    let nullable_text = json!({"type":["string","null"]});
    let port = json!({"type":"integer","minimum":0,"maximum":65535});
    let delay = json!({"type":"integer","minimum":0,"maximum":86400});
    let mut types = json!({});
    types["Entry"] = json!({
        "type":"object","required":["path","executable","data"],"additionalProperties":false,
        "properties":{"path":text,"executable":flag,"data":{"type":"string","contentEncoding":"base64"}}
    });
    types["Snapshot"] = json!({
        "type":"object","required":["id","files"],"additionalProperties":false,
        "properties":{"id":text,"files":{"type":"array","maxItems":16384,"items":schema("Entry")}}
    });
    types["Submit"] = json!({
        "type":"object","additionalProperties":false,
        "required":["key","argv","cpu","memory_mb","timeout_secs","snapshot"],
        "properties":{
            "key":{"type":"string","maxLength":160,"description":"Idempotency key scoped to this cluster"},
            "argv":{"type":"array","items":text,"minItems":1,"maxItems":1024},
            "cpu":positive,"memory_mb":positive,"timeout_secs":{"type":"integer","minimum":1,"maximum":86400},
            "os":nullable_text,"arch":nullable_text,"artifacts":{"type":"array","items":text,"maxItems":64},
            "toolchains":{"type":"array","maxItems":64,"default":[],
                "items":{"type":"string","minLength":1,"maxLength":128},
                "description":"A worker must advertise every requested label."},
            "snapshot":schema("Snapshot")
        }
    });
    types["Job"] = json!({"type":"object","properties":{
        "id":text,"snapshot_id":text,"argv":strings,"cpu":number,"memory_mb":number,
        "status":{"type":"string","enum":["queued","running","succeeded","failed","cancelled","timed_out","unknown"]},
        "node":{"type":["string","null"]},"exit_code":{"type":["integer","null"]},
        "created_ms":number,"finished_ms":{"type":["integer","null"]},
        "error":{"type":["string","null"]},"cancel_requested":flag
    }});
    types["Node"] = json!({"type":"object","required":["id","os","arch","cpu","memory_mb","sandbox","toolchains"],
        "properties":{"id":text,"os":text,"arch":text,"cpu":positive,"memory_mb":positive,
            "sandbox":flag,"reason":{"type":["string","null"]},"toolchains":strings}});
    types["Lease"] =
        json!({"type":"object","properties":{"id":text,"attempt":text,"submit":schema("Submit")}});
    types["Heartbeat"] = json!({"type":"object","required":["id","attempt","offset","logs"],
        "properties":{"id":text,"attempt":text,"offset":number,"logs":strings}});
    types["Finish"] = json!({"type":"object","required":["id","attempt","timed_out"],
        "properties":{"id":text,"attempt":text,"timed_out":flag,"exit_code":nullable_number,"error":nullable_text,
                      "artifacts":{"anyOf":[schema("Snapshot"),{"type":"null"}]}}});
    types["Ack"] = json!({"type":"object","properties":{"offset":number,"cancel":flag}});
    types["Voter"] = json!({"type":"object","required":["id"],"properties":{"id":positive}});
    types["Raft"] = json!({"type":"object","properties":{
        "id":number,"leader":nullable_number,"members":schema("[]integer")}});
    types["Member"] = json!({"type":"object","properties":{
        "id":number,"node":text,"gossip_addr":text,"api_url":text,"raft_addr":text,
        "version":text,"generation":number,"health":{"enum":["alive","suspect","down"]}}});
    types["Runtime"] = json!({"type":"object","required":["kind","runtime","available"],
        "properties":{"kind":{"enum":["service","compute"]},"runtime":text,"available":flag,
            "policy":{"enum":["auto","required","disabled"]},"status":{"enum":["registered","disabled","missing"]},
            "detected":flag,"registered":flag,"reason":nullable_text}});
    types["Diagnostics"] = json!({"type":"object","properties":{
        "version":text,"node":text,"raft":schema("Raft"),"gossip":schema("[]Member"),
        "runtimes":schema("[]Runtime")}});
    types["ServiceNode"] = json!({"type":"object","properties":{
        "node":text,"address":text,"reachable":flag,"cpu_millis":number,"memory_bytes":number,
        "runtimes":strings}});
    types["Event"] = json!({"type":"object","properties":{
        "id":number,"timestamp_ms":number,"app":text,"workload":text,"runtime":text,
        "revision":number,"state":text,"node":text}});
    types["Health"] = json!({"type":"object","properties":{
        "healthy":flag,"status":{"enum":["ok","unhealthy"]},"timestamp_ms":number,"node":number,
        "leader":nullable_number,"checked_apps":nullable_number,"degraded":strings,
        "dns":nullable_text,"ingress":nullable_text}});
    types["HostInfo"] = json!({"type":"object","properties":{
        "timestamp_ms":number,
        "host":{"type":"object","properties":{"hostname":nullable_text,"os":text,"arch":text,
            "platform":nullable_text,"os_version":nullable_text,"kernel_version":nullable_text,
            "uptime_seconds":number,"boot_time_unix":number}},
        "cpu":{"type":"object","properties":{"logical_cores":number,"model":nullable_text,"usage_percent":{"type":"number"}}},
        "memory":{"type":"object","properties":{"total_bytes":number,"available_bytes":number,"used_bytes":number,"used_percent":{"type":"number"}}},
        "load":{"type":"object","properties":{"load1":{"type":"number"},"load5":{"type":"number"},"load15":{"type":"number"}}},
        "disks":{"type":"array","items":{"type":"object","properties":{
            "device":text,"mountpoint":text,"fstype":text,"total_bytes":number,
            "free_bytes":number,"used_bytes":number,"used_percent":{"type":"number"}}}}
    }});
    types["App"] = json!({"type":"object","required":["name","workloads"],"additionalProperties":false,
        "properties":{"name":text,"workloads":{"type":"array","items":schema("Workload"),"minItems":1,"maxItems":256}}});
    types["Workload"] = json!({"type":"object","required":["name","spec"],"additionalProperties":false,
        "properties":{"name":text,"spec":schema("Spec"),"depends_on":strings,"host":text,"port":port,
            "node":text,"path":text,"health_port":port,
            "health_timeout_secs":{"type":"integer","minimum":0,"maximum":300},
            "auto_rollback":flag,"restart_delay_secs":delay,
            "max_restarts":{"type":"integer","minimum":0,"description":"Zero allows unlimited retries."},
            "kind":{"enum":["","service","worker","job","stateful"]},
            "restart_policy":{"enum":["","always","on-failure","never"],
                "description":"Defaults to never for jobs and always for other kinds."},
            "rollout_deadline_secs":delay,"rollout_order":{"type":"integer","minimum":0}}});
    let published_port = json!({"type":"integer","minimum":1,"maximum":65535});
    types["ContainerOptions"] = json!({"type":"object","additionalProperties":false,
        "properties":{
            "network_mode":{"type":"string","pattern":"^([A-Za-z0-9][A-Za-z0-9_.-]*)?$","maxLength":110,
                "description":"Docker or Podman network. The host and none modes disallow published ports."},
            "privileged":{"type":"boolean","default":false,"description":"Docker or Podman only."},
            "read_only":{"type":"array","items":text,"uniqueItems":true,
                "description":"Source keys from spec.volumes to mount read-only."},
            "udp_ports":{"type":"object","additionalProperties":published_port,"description":"Host UDP port to workload UDP port."},
            "host_ips":{"type":"object","additionalProperties":{"anyOf":[
                {"type":"string","format":"ipv4"},{"type":"string","format":"ipv6"}]},
                "description":"Published host port to bind address. The same address applies to TCP and UDP."}
        }
    });
    types["Spec"] = json!({"type":"object","additionalProperties":false,
        "properties":{"runtime":{"type":"string","default":"docker",
           "enum":["containerd","docker","firecracker","podman","process","systemd","windows-service"]},
           "image":text,"command":strings,"container":schema("ContainerOptions"),
           "health_path":{"type":"string","maxLength":4096,"description":"URL-encoded HTTP probe path starting with /. Requires workload.health_port."},
           "health_exec":{"type":"array","items":text,"description":"Probe command for process, docker, podman or containerd. Leave health_port and health_path unset."},
           "env":{"type":"object","propertyNames":{"pattern":"^[A-Za-z0-9_]+$"},"additionalProperties":text},"cwd":text,
           "ports":{"type":"object","description":"Host TCP port to workload TCP port.",
               "additionalProperties":published_port},
           "volumes":{"type":"object","description":"Named volume or absolute host path to absolute container path.",
               "additionalProperties":text},
           "cpu_millis":{"type":"integer","minimum":0},"memory_bytes":{"type":"integer","minimum":0}}});
    types["Spec"]["examples"] = json!([{
        "runtime":"docker","image":"example/dns:1","volumes":{"zones":"/etc/zones"},
        "ports":{"1053":53},
        "container":{"network_mode":"bridge","privileged":false,"read_only":["zones"],
            "udp_ports":{"1053":53},"host_ips":{"1053":"127.0.0.1"}}
    }]);
    types["Instance"] = json!({"type":"object","properties":{
        "name":text,"node":text,"runtime":text,"healthy":flag,"address":text,"state":text,"restarts":number}});
    types["Assignment"] = json!({"allOf":[schema("Instance"),{"type":"object","properties":{
        "app":text,"workload":text,"revision":number,"app_state":text}}]});
    types["Volume"] = json!({"type":"object","properties":{
        "app":text,"workload":text,"node":text,"source":text,"target":text,"state":text}});
    types["Logs"] = json!({"type":"object","properties":{"logs":text}});
    types["Route"] = json!({"type":"array","minItems":3,"maxItems":3,
        "prefixItems":[text,text,strings],"description":"Host, path prefix, healthy addresses"});
    types["View"] = json!({"type":"object","properties":{"name":text,"revision":number,
        "state":text,"workloads":schema("[]Instance"),"errors":strings}});
    types["Operation"] =
        json!({"type":"object","additionalProperties":false,"properties":{"target":nullable_text}});
    types["Source"] = json!({"type":"object","required":["filename","source"],"additionalProperties":false,
        "properties":{"filename":text,"source":text}});
    types["DriverRequest"] = json!({"type":"object","required":["node","op","app","workload","tail"],
        "properties":{"node":text,"op":text,"app":text,"workload":schema("Workload"),"tail":number,
            "controller":{"type":["integer","null"],"description":"Current leader ID. Required for mutations."}}});
    types["DriverResponse"] = json!({"type":"object","properties":{
        "cpu":number,"memory":number,"address":text,"logs":text,"runtimes":strings,
        "unhealthy":nullable_text,"completed":flag}});
    types
}

fn parameters(path: &str) -> Vec<Value> {
    let mut params = vec![];
    for name in path
        .split('/')
        .filter_map(|s| s.strip_prefix('{')?.strip_suffix('}'))
    {
        let values = if name == "action" && path.starts_with("/workloads/") {
            json!({"type":"string","enum":["start","stop","restart","migrate","failover","rebalance"]})
        } else if name == "action" {
            json!({"type":"string","enum":["start","stop","restart","delete","rollback","migrate","failover","rebalance"]})
        } else {
            schema("string")
        };
        params.push(json!({"name":name,"in":"path","required":true,"schema":values}));
    }
    if path == "/events" {
        for name in ["app", "workload", "node"] {
            params.push(json!({"name":name,"in":"query","schema":schema("string")}));
        }
        params.push(json!({"name":"limit","in":"query","schema":{"type":"integer","minimum":0}}));
    } else if path == "/jobs/{id}/logs" {
        params.push(json!({"name":"offset","in":"query","schema":{"type":"integer","minimum":0,"default":0}}));
    } else if path.ends_with("/logs") {
        params.push(json!({"name":"tail","in":"query","schema":{"type":"integer","minimum":1,"maximum":10000,"default":100}}));
        if path.starts_with("/apps/") {
            params.push(json!({"name":"workload","in":"query","schema":schema("string")}));
        }
    }
    params
}

fn spec() -> Value {
    let mut paths = json!({});
    // Method, path, credential, summary, request, response. Empty input means no body.
    for (method, path, role, summary, input, output) in [
        ("get", "/jobs", "Compute", "List jobs", "", "[]Job"),
        (
            "post",
            "/jobs",
            "Compute",
            "Submit an immutable workspace snapshot",
            "Submit",
            "Job",
        ),
        ("get", "/jobs/{id}", "Compute", "Read a job", "", "Job"),
        (
            "get",
            "/jobs/{id}/logs",
            "Compute",
            "Fetch log chunks",
            "",
            "[]string",
        ),
        (
            "get",
            "/jobs/{id}/artifacts",
            "Compute",
            "Download job outputs",
            "",
            "Snapshot",
        ),
        (
            "post",
            "/jobs/{id}/cancel",
            "Compute",
            "Request cancellation",
            "",
            "Job",
        ),
        (
            "get",
            "/nodes",
            "Compute",
            "List compute nodes",
            "",
            "[]Node",
        ),
        (
            "get",
            "/diagnostics",
            "Compute",
            "Read server diagnostics",
            "",
            "Diagnostics",
        ),
        (
            "get",
            "/runtimes",
            "Compute",
            "Detect runtime availability",
            "",
            "[]Runtime",
        ),
        (
            "get",
            "/gossip/members",
            "Admin",
            "List discovered peers",
            "",
            "[]Member",
        ),
        (
            "post",
            "/worker/poll",
            "Worker",
            "Register capacity and poll for work",
            "Node",
            "LeaseOrNull",
        ),
        (
            "post",
            "/worker/heartbeat",
            "Worker",
            "Renew lease and report logs",
            "Heartbeat",
            "Ack",
        ),
        (
            "post",
            "/worker/finish",
            "Worker",
            "Report attempt result",
            "Finish",
            "Ack",
        ),
        ("get", "/apps", "Admin", "List deployed apps", "", "[]View"),
        ("post", "/apps", "Admin", "Deploy an app", "App", "View"),
        ("get", "/apps/{name}", "Admin", "Inspect an app", "", "View"),
        (
            "delete",
            "/apps/{name}",
            "Admin",
            "Delete an app",
            "",
            "View",
        ),
        (
            "get",
            "/apps/{name}/logs",
            "Admin",
            "Read service logs",
            "",
            "Logs",
        ),
        (
            "get",
            "/apps/{name}/revisions",
            "Admin",
            "List app revisions",
            "",
            "[]integer",
        ),
        (
            "post",
            "/apps/{name}/{action}",
            "Admin",
            "Change service lifecycle or placement",
            "Operation",
            "View",
        ),
        (
            "post",
            "/deploy",
            "Admin",
            "Apply an app document",
            "App",
            "View",
        ),
        (
            "post",
            "/deploy/source",
            "Admin",
            "Parse and apply a manifest",
            "Source",
            "View",
        ),
        (
            "get",
            "/workloads",
            "Admin",
            "List workload instances",
            "",
            "[]Assignment",
        ),
        (
            "get",
            "/assignments",
            "Admin",
            "List service assignments",
            "",
            "[]Assignment",
        ),
        (
            "get",
            "/events",
            "Admin",
            "Filter assignment history",
            "",
            "[]Event",
        ),
        (
            "get",
            "/service-nodes",
            "Admin",
            "List service capacity and available runtimes",
            "",
            "[]ServiceNode",
        ),
        (
            "get",
            "/hostinfo",
            "Admin",
            "Read local host metrics",
            "",
            "HostInfo",
        ),
        (
            "get",
            "/volumes",
            "Admin",
            "List mounted volumes",
            "",
            "[]Volume",
        ),
        ("get", "/routes", "Admin", "List routes", "", "[]Route"),
        (
            "post",
            "/workloads/{app}/{workload}/{action}",
            "Admin",
            "Change one workload's lifecycle or placement",
            "Operation",
            "View",
        ),
        (
            "get",
            "/workloads/{app}/{workload}/status",
            "Admin",
            "Inspect an instance",
            "",
            "Instance",
        ),
        (
            "get",
            "/workloads/{app}/{workload}/logs",
            "Admin",
            "Read instance logs",
            "",
            "Logs",
        ),
        (
            "post",
            "/worker/service",
            "Admin",
            "Dispatch an internal service command",
            "DriverRequest",
            "DriverResponse",
        ),
        (
            "get",
            "/raft/status",
            "Admin",
            "Read consensus status",
            "",
            "Raft",
        ),
        (
            "get",
            "/raft/members",
            "Admin",
            "Read consensus members",
            "",
            "Raft",
        ),
        (
            "post",
            "/raft/add-voter",
            "Admin",
            "Admit a voter",
            "Voter",
            "Raft",
        ),
        (
            "post",
            "/raft/remove-voter",
            "Admin",
            "Remove a voter",
            "Voter",
            "Raft",
        ),
    ] {
        let key = format!("/api/v1{path}");
        let op = &mut paths[key][method];
        *op = json!({"summary":summary,"tags":[role],"security":[{(role):[]}],
                     "parameters":parameters(path),
                     "responses":{"200":{"description":"Success","content":{"application/json":{"schema":schema(output)}}},
                       "default":{"description":"Invalid request, unauthorized, conflict or unavailable"}}});
        if !input.is_empty() {
            op["requestBody"] = json!({"required":input!="Operation","content":{"application/json":{"schema":schema(input)}}});
        }
    }
    for path in ["/api/ready", "/api/v1/ready"] {
        paths[path] = json!({"get":{"tags":["Health"],"responses":{
            "200":{"description":"Ready","content":{"application/json":{"schema":{
                "type":"object","properties":{"ready":{"type":"boolean"},"leader":{"type":"integer"}}}}}},
            "503":{"description":"Unavailable"}}}});
    }
    paths["/api/v1/health"] = json!({"get":{"tags":["Health"],"summary":"Inspect local health and degraded services",
        "responses":{"200":{"description":"Read healthy for the result","content":{"application/json":{"schema":schema("Health")}}}}}});
    paths["/api/health"] = json!({"get":{"tags":["Health"],"responses":{"200":{
        "description":"Live","content":{"application/json":{"schema":{"type":"object","properties":{"ok":{"type":"boolean"}}}}}}}}});
    paths["/health"] = json!({"get":{"tags":["Health"],"responses":{"200":{
        "description":"Live","content":{"text/plain":{"schema":{"type":"string"}}}}}}});
    paths["/metrics"] = json!({"get":{"tags":["Admin"],"security":[{"Admin":[]}],
        "responses":{"200":{"description":"Prometheus metrics","content":{"text/plain":{"schema":{"type":"string"}}}}}}});
    let bearer = json!({"type":"http","scheme":"bearer"});
    json!({"openapi":"3.1.0","info":{"title":"orch","version":env!("CARGO_PKG_VERSION")},
        "paths":paths,"components":{"securitySchemes":{"Admin":bearer,"Worker":bearer,"Compute":bearer},"schemas":models()}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tower::ServiceExt;

    #[test]
    fn documented_operations_match_axum_routes() {
        // Axum does not expose its route table. Read the literal registrations,
        // including chained handlers, without starting Raft or any listeners.
        let mut registered = BTreeSet::new();
        for module in [
            include_str!("api.rs"),
            include_str!("jobs.rs"),
            include_str!("service_api.rs"),
            include_str!("../../../crates/observability/src/lib.rs"),
        ] {
            let production = module.split("#[cfg(test)]").next().unwrap();
            for registration in production.split(".route(").skip(1) {
                let (literal, mut handler) = registration.split_once(',').unwrap();
                let path = literal.trim().trim_matches('"');
                loop {
                    let (method, args) = handler.split_once('(').unwrap();
                    registered.insert((path, method.trim()));
                    let (_, suffix) = args.split_once(')').unwrap();
                    let Some(next) = suffix.trim_start().strip_prefix('.') else {
                        break;
                    };
                    handler = next;
                }
            }
        }
        let doc = spec();
        let mut documented = BTreeSet::new();
        for (path, item) in doc["paths"].as_object().unwrap() {
            for method in item.as_object().unwrap().keys() {
                documented.insert((path.as_str(), method.as_str()));
            }
        }
        assert_eq!(documented, registered);
    }

    #[test]
    fn documented_container_example_is_a_valid_service_spec() {
        let schemas = models();
        let spec = &schemas["Spec"];
        assert_eq!(spec["properties"]["container"], schema("ContainerOptions"));
        let example = &spec["examples"][0];
        let decoded: orch_drivers::Spec = serde_json::from_value(example.clone()).unwrap();
        decoded.validate().unwrap();
        assert_eq!(json!(decoded.container), example["container"]);
    }

    #[test]
    fn documented_fields_match_serialized_service_models() {
        let schemas = models();
        for (name, model) in [
            ("Workload", json!(orch_services::Workload::default())),
            ("Spec", json!(orch_drivers::Spec::default())),
            (
                "ContainerOptions",
                json!(orch_drivers::Spec::default().container),
            ),
            (
                "DriverResponse",
                json!(orch_services::DriverResponse::default()),
            ),
        ] {
            let fields = model.as_object().unwrap().keys().collect::<BTreeSet<_>>();
            let documented = schemas[name]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<BTreeSet<_>>();
            assert_eq!(fields, documented, "{name}");
        }
        let submit = &schemas["Submit"];
        assert_eq!(
            submit["properties"]["toolchains"]["items"]["type"],
            "string"
        );
        assert!(
            !submit["required"]
                .as_array()
                .unwrap()
                .contains(&json!("toolchains"))
        );
    }

    #[test]
    fn partial_tls_configuration_must_not_enable_plaintext() {
        assert!(tls_config(Some("cert".into()), None).is_err());
        assert!(tls_config(None, Some("key".into())).is_err());
        assert!(matches!(tls_config(None, None), Ok(None)));
    }

    #[tokio::test]
    async fn embedded_docs_and_openapi_are_reachable() {
        use axum::{body::Body, http::Request};
        for path in ["/swagger-ui/", "/openapi.json"] {
            let response = docs()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
        }
        let doc = spec();
        fn resolve(doc: &Value, node: &Value) {
            match node {
                Value::Object(map) => {
                    if let Some(Value::String(r)) = map.get("$ref") {
                        assert!(doc.pointer(r.trim_start_matches('#')).is_some(), "{r}");
                    }
                    map.values().for_each(|v| resolve(doc, v));
                }
                Value::Array(values) => values.iter().for_each(|v| resolve(doc, v)),
                _ => {}
            }
        }
        resolve(&doc, &doc);
    }
}
