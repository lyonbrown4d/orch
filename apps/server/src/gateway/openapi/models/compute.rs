use super::schema;
use serde_json::{Value, json};

mod groups;
mod pool;
mod transfer;
mod workspaces;

pub(super) fn register(types: &mut Value) {
    let text = schema("string");
    let number = schema("integer");
    let strings = schema("[]string");
    let flag = schema("boolean");
    let positive = json!({"type":"integer","minimum":1});
    let nullable_number = json!({"type":["integer","null"]});
    let platform = json!({"type":["string","null"],"pattern":"^[A-Za-z0-9_-]{1,64}$"});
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
            "key":{"type":"string","minLength":1,"maxLength":160,
                "description":"Cluster idempotency key. Completed job records and keys expire after 30 days."},
            "argv":{"type":"array","items":text,"minItems":1,"maxItems":1024,
                "description":"Executable followed by arguments, up to 65536 UTF-8 bytes in total."},
            "cpu":positive,"memory_mb":positive,"timeout_secs":{"type":"integer","minimum":1,"maximum":86400},
            "os":platform,"arch":platform,"artifacts":{"type":"array","maxItems":64,
                "items":{"type":"string","minLength":1,"maxLength":1024},
                "description":"Relative file or directory paths using forward slashes."},
            "toolchains":{"type":"array","maxItems":64,"default":[],
                "items":{"type":"string","minLength":1,"maxLength":128},
                "description":"A worker must advertise every requested label."},
            "snapshot":schema("Snapshot")
        }
    });
    types["Job"] = json!({"type":"object","properties":{
        "id":text,"snapshot_id":text,"argv":strings,"cpu":number,"memory_mb":number,
        "snapshot_bytes":{"type":"integer","minimum":0,"description":"Total unencoded file bytes."},
        "status":{"type":"string","enum":["queued","reserved","running","succeeded","failed","cancelled","timed_out","unknown"],
            "description":"A reservation permits execution only after the first successful heartbeat. An unknown attempt retains capacity until termination is confirmed."},
        "node":{"type":["string","null"]},"exit_code":{"type":["integer","null"]},
        "created_ms":number,
        "started_ms":{"type":["integer","null"],"description":"Unix milliseconds when the worker confirmed its lease, before workspace setup."},
        "finished_ms":nullable_number,
        "error":{"type":["string","null"]},"cancel_requested":flag
    }});
    types["Confirmation"] = json!({
        "type":"object","required":["node","reason","confirmed"],"additionalProperties":false,
        "description":"Only for unknown jobs. Confirm independently that the process has stopped. The command outcome remains unknown.",
        "properties":{
            "node":{"type":"string","minLength":1,"description":"Exact worker ID assigned to this job."},
            "reason":{"type":"string","minLength":1,"maxLength":1024,"pattern":"\\S",
                "description":"Nonblank single-line evidence of termination, at most 1024 UTF-8 bytes."},
            "confirmed":{"type":"boolean","const":true}
        }
    });
    types["Node"] = json!({"type":"object","required":["id","os","arch","cpu","memory_mb","sandbox","toolchains"],
        "properties":{"id":text,"os":text,"arch":text,"cpu":positive,"memory_mb":positive,
            "sandbox":flag,"reason":{"type":["string","null"]},"toolchains":strings}});
    types["Poll"] = json!({"allOf":[schema("Node"),{
    "type":"object","required":["session"],"properties":{
        "session":{"type":"string","format":"uuid","description":"A fresh UUID for each worker process."},
        "concurrency":{"type":["integer","null"],"minimum":1,"default":1,
            "description":"Maximum simultaneous jobs, including unknown attempts that still hold a reservation."}
    }}]});
    transfer::register(types);
    workspaces::register(types);
    groups::register(types);
    pool::register(types);
    for (name, submit) in [("Lease", "Submit"), ("DeltaLease", "DeltaSubmit")] {
        types[name] = json!({"type":"object","required":["id","attempt","submit"],
            "properties":{"id":text,"attempt":text,"submit":schema(submit)}});
    }
    types["Heartbeat"] = json!({"type":"object","required":["id","attempt","offset","logs"],
        "properties":{"id":text,"attempt":text,"offset":number,"logs":strings}});
    types["Finish"] = json!({"type":"object","required":["id","attempt","timed_out"],
        "description":"Report the command exit code even if artifact collection or cleanup also produced an error.",
        "properties":{"id":text,"attempt":text,"timed_out":flag,"exit_code":nullable_number,"error":{"type":["string","null"]},
                      "artifacts":{"anyOf":[schema("Snapshot"),{"type":"null"}]}}});
    types["Ack"] = json!({"type":"object","properties":{"offset":number,"cancel":flag}});
}
