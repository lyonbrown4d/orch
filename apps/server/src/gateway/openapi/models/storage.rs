use super::schema;
use serde_json::{Value, json};

pub(super) fn register(types: &mut Value) {
    let count = json!({"type":"integer","minimum":0});
    types["StoragePeer"] = json!({
        "type":"object","required":["node","online","blobs","bytes"],
        "properties":{
            "node":schema("string"),"online":schema("boolean"),"blobs":count,"bytes":count
        }
    });
    types["StorageStatus"] = json!({
        "type":"object","required":["node","replicas","peers","tracked","degraded","repaired","removed"],
        "properties":{
            "node":schema("string"),"replicas":{"type":"integer","minimum":1},
            "peers":schema("[]StoragePeer"),"tracked":count,"degraded":count,
            "repaired":count,"removed":count
        }
    });
    types["VolumeName"] = json!({
        "type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$",
        "description":"Cluster-wide snapshot volume, independent of service mounts and namespaces."
    });
    types["VolumeVersion"] = json!({"type":"integer","minimum":1,"maximum":u64::MAX});
    types["VolumeHead"] = json!({
        "type":"object","required":["name","version","versions"],
        "properties":{
            "name":schema("VolumeName"),"version":schema("VolumeVersion"),
            "versions":{"type":"array","minItems":1,"maxItems":64,"items":schema("VolumeVersion"),
                "description":"Retained versions, oldest first."}
        }
    });
    types["VolumePush"] = json!({
        "type":"object","required":["expected_version","snapshot"],"additionalProperties":false,
        "properties":{
            "expected_version":{"type":"integer","minimum":0,"maximum":u64::MAX,
                "description":"Zero creates a volume. For updates supply the current version."},
            "snapshot":schema("Snapshot"),
            "retain":{"type":"integer","minimum":1,"maximum":64,"default":5,
                "description":"Maximum versions to retain, including this one."}
        }
    });
    types["VolumeSnapshot"] = json!({
        "type":"object","required":["version","snapshot"],
        "properties":{"version":schema("VolumeVersion"),"snapshot":schema("Snapshot")}
    });
}
