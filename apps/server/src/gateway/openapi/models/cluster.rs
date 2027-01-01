use super::schema;
use serde_json::{Value, json};

pub(super) fn register(types: &mut Value) {
    let text = schema("string");
    let number = schema("integer");
    let strings = schema("[]string");
    let flag = schema("boolean");
    let positive = json!({"type":"integer","minimum":1});
    let nullable_number = json!({"type":["integer","null"]});
    let nullable_text = json!({"type":["string","null"]});
    types["RemoveVoter"] = json!({"type":"object","required":["id"],
        "additionalProperties":false,"properties":{"id":positive}});
    types["AddVoter"] = json!({"type":"object","required":["id"],
    "additionalProperties":false,"properties":{
        "id":positive,
        "address":{"type":["string","null"],"description":"Trusted Raft RPC socket address (IP:port)."},
        "api_url":{"type":["string","null"],"format":"uri","description":"HTTPS API base URL. Loopback also allows HTTP."},
        "authorize_only":{"type":"boolean","default":false,"description":"Register a trusted address without promoting the node."}
    }});
    types["RaftMember"] = json!({"type":"object","properties":{
        "id":positive,"role":{"enum":["voter","learner","authorized"]},
        "address":text,"api_url":nullable_text,"authorized":flag,"matched":nullable_number
    }});
    types["RaftStatus"] = json!({"type":"object","properties":{
        "id":number,"leader":nullable_number,"members":schema("[]integer"),
        "state":text,"term":number,"last_log_index":nullable_number,"last_applied":nullable_number,
        "snapshot":nullable_number,"millis_since_quorum_ack":nullable_number
    }});
    types["Raft"] = json!({"allOf":[schema("RaftStatus"),{"type":"object",
        "required":["details"],"properties":{"details":schema("[]RaftMember")}}]});
    let routes = json!({"type":"array","uniqueItems":true,
        "items":{"type":"string","description":"Private IPv4 host route, e.g. 10.1.1.2/32."}});
    types["VpnBootstrap"] = json!({"type":"object",
    "required":["backend","dns_zone","container_routes","domains"],"properties":{
        "backend":{"const":"wireguard"},"dns_zone":text,"container_routes":routes,
        "domains":{"type":"object","description":"FQDN to private workload routes.","additionalProperties":routes}
    }});
    types["Member"] = json!({"type":"object","properties":{
        "id":number,"node":text,"gossip_addr":text,"api_url":text,"raft_addr":text,
        "version":text,"generation":number,"health":{"enum":["alive","suspect","down"]}}});
    types["Runtime"] = json!({"type":"object","required":["kind","runtime","available"],
        "properties":{"kind":{"enum":["service","compute"]},"runtime":text,"available":flag,
            "policy":{"enum":["auto","required","disabled"]},"status":{"enum":["registered","disabled","missing"]},
            "detected":flag,"registered":flag,"reason":nullable_text}});
    types["Diagnostics"] = json!({"type":"object","properties":{
        "version":text,"commit":text,"date":text,"node":text,"raft":schema("RaftStatus"),"gossip":schema("[]Member"),
        "runtimes":schema("[]Runtime")}});
    types["ServiceNode"] = json!({"type":"object","properties":{
        "node":text,"address":text,"reachable":flag,"cpu_millis":number,"memory_bytes":number,
        "available_cpu_millis":number,"available_memory_bytes":number,
        "compute_cpu_millis":number,"compute_memory_bytes":number,
        "reserved_cpu_millis":number,"reserved_memory_bytes":number,
        "free_cpu_millis":number,"free_memory_bytes":number,
        "runtimes":strings}});
    types["Event"] = json!({"type":"object","properties":{
        "id":number,"timestamp_ms":number,"namespace":text,"app":text,"workload":text,"runtime":text,
        "revision":number,"state":text,"node":text}});
    types["Health"] = json!({"type":"object","properties":{
        "healthy":flag,"status":{"enum":["ok","unhealthy"]},"timestamp_ms":number,"node":number,
        "leader":nullable_number,"checked_apps":nullable_number,"degraded":strings,
        "dns":nullable_text,"dns_zone":text,"ingress":nullable_text,
        "ingress_http":strings,"ingress_https":strings}});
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
}
