use super::schema;
use serde_json::{Value, json};

pub(super) fn register(types: &mut Value) {
    let count = json!({"type":"integer","minimum":0});
    let age = json!({"type":["integer","null"],"minimum":0});
    types["HostLoad"] = json!({
        "type":"object","additionalProperties":false,
        "required":["cpu_percent","memory_total_mb","memory_used_mb"],
        "properties":{
            "cpu_percent":{"type":"number","format":"float","minimum":0,"maximum":100},
            "memory_total_mb":{"type":"integer","minimum":1},
            "memory_used_mb":{"type":"integer","minimum":0,"description":"Cannot exceed memory_total_mb."}
        }
    });
    types["Capacity"] = json!({
        "type":"object","required":["cpu","memory_mb","slots"],
        "properties":{"cpu":count,"memory_mb":count,"slots":count}
    });
    let capacity = schema("Capacity");
    types["PoolWorker"] = json!({
        "type":"object","required":["node","state","age_ms","load","load_age_ms","total","reserved","free"],
        "properties":{
            "node":schema("Node"),"state":{"enum":["ready","unavailable","offline"]},
            "age_ms":{"type":"integer","minimum":0,"description":"Milliseconds since the last worker contact."},
            "load":{"anyOf":[schema("HostLoad"),{"type":"null"}]},
            "load_age_ms":{"type":["integer","null"],"minimum":0,
                "description":"Milliseconds since the controller received this load sample."},
            "total":capacity,"reserved":capacity,"free":capacity
        }
    });
    types["PoolTotals"] = json!({
        "type":"object","required":["ready","unavailable","offline","total","reserved","free"],
        "description":"Total includes offline workers. Reservations include unknown attempts. Only ready workers contribute free capacity.",
        "properties":{
            "ready":count,"unavailable":count,"offline":count,
            "total":capacity,"reserved":capacity,"free":capacity
        }
    });
    types["QueueDemand"] = json!({
        "type":"object","required":["pending","reserved","running","unknown","oldest_wait_ms"],
        "properties":{"pending":count,"reserved":count,"running":count,"unknown":count,"oldest_wait_ms":age}
    });
    types["Pool"] = json!({
        "type":"object","required":["time_ms","workers","totals","queue"],
        "properties":{
            "time_ms":count,"workers":schema("[]PoolWorker"),
            "totals":schema("PoolTotals"),"queue":schema("QueueDemand")
        }
    });
}
