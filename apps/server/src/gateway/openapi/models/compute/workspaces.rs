use super::schema;
use serde_json::{Value, json};

pub(super) fn register(types: &mut Value) {
    types["WorkspaceName"] = json!({
        "type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$",
        "description":"Case-sensitive workspace name."
    });
    types["WorkspaceRevision"] = json!({
        "type":"string","pattern":"^[0-9a-f]{64}$",
        "description":"Canonical snapshot ID returned when saving the workspace."
    });
    types["Workspace"] = json!({
        "type":"object","required":["name","revision","files","bytes","updated_ms"],
        "properties":{
            "name":schema("WorkspaceName"),
            "revision":schema("WorkspaceRevision"),
            "files":{"type":"integer","minimum":0,"maximum":16384},
            "bytes":{"type":"integer","minimum":0,"maximum":25165824,
                "description":"Total unencoded file bytes."},
            "updated_ms":{"type":"integer","minimum":0,"description":"Unix milliseconds."}
        }
    });
    types["WorkspaceSave"] = json!({
        "type":"object","required":["snapshot","base"],"additionalProperties":false,
        "properties":{
            "snapshot":schema("Transfer"),
            "base":{"anyOf":[schema("WorkspaceRevision"),{"type":"null"}],
                "description":"Explicit null creates a new workspace. Replacing an existing workspace requires its current revision."}
        }
    });
    types["WorkspaceRun"] = types["Submit"].clone();
    types["WorkspaceRun"]["properties"]["snapshot"] = schema("WorkspaceRevision");
    types["WorkspaceRef"] = json!({
        "type":"object","required":["name","revision"],"additionalProperties":false,
        "properties":{"name":schema("WorkspaceName"),"revision":schema("WorkspaceRevision")}
    });
}
