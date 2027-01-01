use serde_json::{Value, json};

pub(super) fn schema(name: &str) -> Value {
    if let Some(item) = name.strip_prefix("[]") {
        return json!({"type":"array","items":schema(item)});
    }
    match name {
        "string" | "integer" | "boolean" | "object" => json!({"type":name}),
        "LeaseOrNull" => json!({"anyOf":[schema("Lease"), {"type":"null"}]}),
        _ => json!({"$ref":format!("#/components/schemas/{name}")}),
    }
}

pub(super) fn models() -> Value {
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
