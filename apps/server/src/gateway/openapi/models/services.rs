use super::schema;
use serde_json::{Value, json};

pub(super) fn register(types: &mut Value) {
    let text = schema("string");
    let number = schema("integer");
    let strings = schema("[]string");
    let flag = schema("boolean");
    let nullable_text = json!({"type":["string","null"]});
    let port = json!({"type":"integer","minimum":0,"maximum":65535});
    let delay = json!({"type":"integer","minimum":0,"maximum":86400});
    let phase = json!({"anyOf":[schema("Probe"),{"type":"null"}]});
    let day_ms = json!({"type":"integer","minimum":0,"maximum":86400000});
    types["Probe"] = json!({"type":"object","additionalProperties":false,
    "description":"Choose TCP (port), HTTP (port and path), or an exec command.",
    "oneOf":[
        {"required":["port"],"properties":{"port":{"minimum":1},"exec":{"maxItems":0}}},
        {"required":["exec"],"properties":{"exec":{"minItems":1},"port":{"const":0},"path":{"const":""}}}
    ],
    "properties":{
        "port":port,"path":text,"exec":strings,
        "interval_ms":day_ms,"start_period_ms":day_ms,
        "timeout_ms":{"type":"integer","minimum":0,"maximum":60000,"description":"Zero uses 2 seconds."},
        "retries":{"type":"integer","minimum":0,"maximum":1000}
    }});
    types["WorkloadHealth"] = json!({"type":"object","additionalProperties":false,
        "description":"Phase probes replace the legacy health_* fields. Readiness controls traffic. Startup and liveness can trigger recovery.",
        "properties":{"startup":phase,"readiness":phase,"liveness":phase}});
    types["App"] = json!({"type":"object","required":["name","workloads"],"additionalProperties":false,
        "properties":{"name":text,"workloads":{"type":"array","items":schema("Workload"),"minItems":1,"maxItems":256}}});
    types["App"]["examples"] = json!([{
        "name":"shop","workloads":[{
            "name":"api","candidates":["worker-a","worker-b"],
            "spec":{"image":"example/api:1","runtime":"docker","volumes":{"data":"/data"}},
            "health":{
                "startup":{"port":8080,"retries":10},
                "readiness":{"port":8080,"path":"/ready"},
                "liveness":{"port":8080,"path":"/live","retries":3}
            }
        }]
    }]);
    types["Workload"] = json!({"type":"object","required":["name","spec"],"additionalProperties":false,
        "properties":{"name":text,"spec":schema("Spec"),"depends_on":strings,"host":text,"port":port,
            "node":text,"path":text,"health_port":port,"health":schema("WorkloadHealth"),
            "candidates":{"type":"array","uniqueItems":true,"items":text,
                "description":"Ordered eligible nodes. Include any pinned node. Empty permits all nodes."},
            "external_volumes":{"type":"array","uniqueItems":true,"default":[],"items":text,
                "description":"Named spec.volumes keys with explicit physical names. Host paths and orch-v1- names are invalid here."},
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
            "additional_networks":{"type":"array","items":text,"default":[],"uniqueItems":true,
                "description":"Additional Docker or Podman networks. All names, including network_mode, must refer to distinct user-defined networks."},
            "labels":{"type":"object","additionalProperties":text,"default":{},
                "description":"Docker or Podman labels. The orch.io/ prefix is reserved."},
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
           "image":{"type":"string",
              "description":"Container image or absolute Firecracker VM JSON path with optional @sha256:<digest>. Reserve at least the VM's CPU and memory."},
           "command":strings,"container":schema("ContainerOptions"),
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
        "container":{"network_mode":"bridge","additional_networks":[],"labels":{"owner":"network"},
            "privileged":false,"read_only":["zones"],
            "udp_ports":{"1053":53},"host_ips":{"1053":"127.0.0.1"}}
    }]);
    types["Instance"] = json!({"type":"object","properties":{
        "name":text,"node":text,"runtime":text,"healthy":flag,"address":text,"state":text,"restarts":number}});
    types["Assignment"] = json!({"allOf":[schema("Instance"),{"type":"object","properties":{
        "namespace":text,"app":text,"workload":text,"revision":number,"app_state":text}}]});
    types["Volume"] = json!({"type":"object","properties":{
        "namespace":text,"app":text,"workload":text,"node":text,"runtime":text,
        "source":{"type":"string","description":"Physical volume name or host path."},
        "target":text,"read_only":flag,"error":nullable_text,
        "state":{"enum":["pending","bound","stopping","failed","completed","released"]}}});
    types["Logs"] = json!({"type":"object","properties":{"logs":text}});
    types["Route"] = json!({"type":"array","minItems":3,"maxItems":3,
        "prefixItems":[text,text,strings],"description":"Host, path prefix, healthy addresses"});
    types["View"] = json!({"type":"object","properties":{"namespace":text,"name":text,"revision":number,
        "state":text,"workloads":schema("[]Instance"),"errors":strings}});
    types["WorkloadOperation"] =
        json!({"type":"object","additionalProperties":false,"properties":{"target":nullable_text}});
    types["Operation"] = json!({"type":"object","additionalProperties":false,"properties":{
        "target":nullable_text,
        "workloads":{"type":"array","items":{"type":"string","minLength":1},"minItems":1,"maxItems":256,
            "description":"Optional for start, stop, restart, migrate, failover and rebalance. Repeated names count once."}
    }});
    types["Source"] = json!({"type":"object","required":["filename","source"],"additionalProperties":false,
        "properties":{"filename":text,"source":text}});
    types["DriverRequest"] = json!({"type":"object","required":["node","op","app","workload","tail"],
        "properties":{"node":text,"op":text,"app":text,"workload":schema("Workload"),"tail":number,
            "controller":{"type":["integer","null"],"description":"Current leader ID. Required for mutations."}}});
    types["DriverResponse"] = json!({"type":"object","properties":{
        "cpu":number,"memory":number,"address":text,"logs":text,"runtimes":strings,
        "available_cpu":number,"available_memory":number,"compute_cpu":number,"compute_memory":number,
        "unhealthy":nullable_text,"not_ready":nullable_text,"completed":flag}});
}
