//! A group shares one immutable input. Each child inherits job command limits.
use super::schema;
use serde_json::{Value, json};

pub(super) fn register(types: &mut Value) {
    let name = json!({"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$"});
    let mut task = types["Submit"]["properties"].clone();
    let fields = task.as_object_mut().expect("job submission properties");
    fields.remove("snapshot");
    fields.remove("key");
    task["name"] = name.clone();
    task["cpu"]["default"] = json!(1);
    task["memory_mb"]["default"] = json!(512);
    task["timeout_secs"]["default"] = json!(600);
    types["GroupTask"] = json!({
        "type":"object","required":["name","argv"],"additionalProperties":false,"properties":task
    });
    types["GroupSubmit"] = json!({
        "type":"object","required":["key","tasks"],"additionalProperties":false,
        "description":"Provide exactly one input, either a transfer or a pinned workspace revision.",
        "properties":{
            "key":{"type":"string","minLength":1,"maxLength":160,"pattern":"\\S",
                "description":"Group idempotency key, up to 160 UTF-8 bytes."},
            "tasks":{"type":"array","minItems":1,"maxItems":64,"items":schema("GroupTask"),
                "description":"Names must be unique. The serialized tasks are limited to 1 MiB after applying defaults."},
            "snapshot":{"anyOf":[schema("Transfer"),{"type":"null"}]},
            "workspace":{"anyOf":[schema("WorkspaceRef"),{"type":"null"}]}
        },
        "oneOf":[
            {"required":["snapshot"],"properties":{"snapshot":schema("Transfer")}},
            {"required":["workspace"],"properties":{"workspace":schema("WorkspaceRef")}}
        ]
    });
    types["GroupId"] = json!({"type":"string","pattern":"^[0-9a-fA-F]{48}$"});
    types["GroupMember"] = json!({
        "type":"object","required":["name","job"],"properties":{"name":name,"job":schema("Job")}
    });
    types["Group"] = json!({
        "type":"object","required":["id","status","exit_code","snapshot_id","created_ms","tasks"],
        "properties":{
            "id":schema("GroupId"),
            "status":{"type":"string","enum":["pending","running","unknown","failed","cancelled","succeeded"],
                "description":"Pending while all tasks queue. Once all finish, unknown takes precedence over failed, cancelled and succeeded."},
            "exit_code":{"type":["integer","null"],
                "description":"Null while active. Unknown returns 125, failure uses the first failing task in declaration order (124 on timeout, 1 without an exit code), cancellation returns 130, success returns 0."},
            "snapshot_id":{"type":"string","pattern":"^[0-9a-f]{64}$"},
            "created_ms":{"type":"integer","minimum":0},
            "tasks":{"type":"array","minItems":1,"maxItems":64,"items":schema("GroupMember")}
        }
    });
}
