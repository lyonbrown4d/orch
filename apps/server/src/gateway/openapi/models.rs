mod cluster;
mod compute;
mod services;
mod storage;

use serde_json::{Value, json};

pub(super) fn schema(name: &str) -> Value {
    if let Some(item) = name.strip_prefix("[]") {
        return json!({"type":"array","items":schema(item)});
    }
    match name {
        "string" | "integer" | "boolean" | "object" => json!({"type":name}),
        "LeaseOrNull" => json!({"anyOf":[schema("Lease"), {"type":"null"}]}),
        "DeltaLeaseOrNull" => json!({"anyOf":[schema("DeltaLease"), {"type":"null"}]}),
        _ => json!({"$ref":format!("#/components/schemas/{name}")}),
    }
}

pub(super) fn models() -> Value {
    let mut types = json!({});
    compute::register(&mut types);
    cluster::register(&mut types);
    services::register(&mut types);
    storage::register(&mut types);
    types
}
