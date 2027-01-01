//! A transfer keeps the full snapshot identity while referencing cached file data.
use super::schema;
use serde_json::{Value, json};

pub(super) fn register(types: &mut Value) {
    let example_digest = "b952c3d70d91d575ce0424d1b129f3e856917f14b15200cd6f123d71e8939618";
    types["BlobDigest"] = json!({
        "type":"string","pattern":"^[0-9a-f]{64}$",
        "description":"Lowercase hex SHA-256 over UTF-8 orch-blob-v1, one NUL byte, then the standard Base64 text of the file contents.",
        "examples":[example_digest]
    });
    let digests = json!({"type":"array","items":schema("BlobDigest"),"maxItems":16384});
    types["BlobQuery"] = json!({
        "type":"object","additionalProperties":false,"required":["digests"],
        "properties":{"digests":digests}
    });
    types["MissingBlobs"] = json!({
        "type":"object","required":["missing"],
        "description":"Advisory cache lookup. Cached blobs may be evicted before submission.",
        "properties":{"missing":digests}
    });
    types["TransferEntry"] = json!({
        "type":"object","additionalProperties":false,"required":["path","executable","blob"],
        "properties":{"path":schema("string"),"executable":schema("boolean"),"blob":schema("BlobDigest")}
    });
    types["Transfer"] = json!({
        "type":"object","additionalProperties":false,"required":["id","files","blobs"],
        "description":"Complete manifest in unique path order. Expanded content is limited to 24 MiB. Send data only for referenced blobs the receiver needs.",
        "properties":{
            "id":{"type":"string","pattern":"^[0-9a-f]{64}$","description":"Canonical full snapshot ID."},
            "files":{"type":"array","maxItems":16384,"items":schema("TransferEntry")},
            "blobs":{"type":"object","maxProperties":16384,
                "propertyNames":schema("BlobDigest"),
                "additionalProperties":{"type":"string","contentEncoding":"base64"}}
        },
        "examples":[{
            "id":"217a14fff1d48998a86d71f6fdbd20d9aea679c62bcf48b1a33a90d62a9ffb0d",
            "files":[{"path":"hello.txt","executable":false,"blob":example_digest}],
            "blobs":{(example_digest):"aGVsbG8K"}
        }]
    });
    // Submit<S> changes only its snapshot, preserving identical validation rules.
    types["DeltaSubmit"] = types["Submit"].clone();
    types["DeltaSubmit"]["properties"]["snapshot"] = schema("Transfer");
    types["DeltaPoll"] = json!({
        "type":"object","additionalProperties":false,"required":["poll","cached"],
        "properties":{
            "poll":schema("Poll"),
            "load":{"anyOf":[schema("HostLoad"),{"type":"null"}],
                "description":"Optional advisory host sample. Out-of-range readings are ignored."},
            "cached":{"type":"array","maxItems":orch_model::MAX_ADVERTISED_BLOBS,"items":schema("BlobDigest")}
        }
    });
}
