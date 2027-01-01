//! OpenAPI specification and embedded Swagger UI for the control API.
mod models;
mod operations;
#[cfg(test)]
mod tests;

use axum::Router;
use models::{models, schema};
use operations::operations;
use serde_json::{Value, json};
use utoipa_swagger_ui::{Config, SwaggerUi};

pub fn docs() -> Router {
    SwaggerUi::new("/swagger-ui")
        .external_url_unchecked("/openapi.json", spec())
        .config(Config::new(["/openapi.json"]).validator_url("none".to_owned()))
        .into()
}

fn parameters(method: &str, path: &str) -> Vec<Value> {
    let mut params = vec![];
    for name in path
        .split('/')
        .filter_map(|s| s.strip_prefix('{')?.strip_suffix('}'))
    {
        let values = if name == "action" && path.starts_with("/workloads/") {
            json!({"type":"string","enum":["start","stop","restart","migrate","failover","rebalance"]})
        } else if name == "action" {
            json!({"type":"string","enum":["start","stop","restart","delete","rollback","migrate","failover","rebalance"]})
        } else {
            schema("string")
        };
        params.push(json!({"name":name,"in":"path","required":true,"schema":values}));
    }
    if matches!(
        path.split('/').nth(1),
        Some("apps" | "deploy" | "workloads" | "assignments" | "events" | "routes" | "volumes")
    ) {
        params.push(json!({
            "name":"namespace","in":"query",
            "description":"Service namespace. Omit for all namespaces on lists, or the default namespace on individual operations. The complete app key is limited to 48 characters.",
            "schema":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_-]*$","maxLength":46}
        }));
    }
    if matches!(path, "/worker/poll" | "/worker/poll-delta") {
        params.push(json!({
            "name":"wait_ms","in":"query",
            "description":"Maximum time to wait for work in milliseconds. Zero returns immediately. If no matching task is available, the response is null.",
            "schema":{"type":"integer","minimum":0,"maximum":10000,"default":0}
        }));
    } else if path == "/jobs" && method == "get" {
        params.push(json!({
            "name":"after","in":"query","schema":{"type":"string","pattern":"^[a-f0-9]{48}$"},
            "description":"Use the last job ID from the previous page to continue in reverse creation order."
        }));
        params.push(json!({"name":"limit","in":"query","schema":{
            "type":"integer","minimum":1,"maximum":500,"default":100
        }}));
    } else if path == "/events" {
        for name in ["app", "workload", "node"] {
            params.push(json!({"name":name,"in":"query","schema":schema("string")}));
        }
        params.push(json!({"name":"limit","in":"query","schema":{"type":"integer","minimum":0}}));
    } else if path == "/jobs/{id}/logs" {
        params.push(json!({"name":"offset","in":"query","schema":{"type":"integer","minimum":0,"default":0}}));
    } else if path.ends_with("/logs") {
        params.push(json!({"name":"tail","in":"query","schema":{"type":"integer","minimum":1,"maximum":10000,"default":100}}));
        if path.starts_with("/apps/") {
            params.push(json!({"name":"workload","in":"query","schema":schema("string")}));
        }
    }
    params
}

fn spec() -> Value {
    let mut paths = json!({});
    for (method, path, role, summary, input, output) in operations() {
        let key = format!("/api/v1{path}");
        let op = &mut paths[key][method];
        *op = json!({"summary":summary,"tags":[role],"security":[{(role):[]}],
                     "parameters":parameters(method,path),
                     "responses":{"200":{"description":"Success","content":{"application/json":{"schema":schema(output)}}},
                       "default":{"description":"Invalid request, unauthorized, conflict or unavailable"}}});
        if !input.is_empty() {
            let required = !matches!(input, "Operation" | "WorkloadOperation");
            op["requestBody"] = json!({"required":required,"content":{"application/json":{"schema":schema(input)}}});
        }
        if matches!(path, "/worker/poll" | "/worker/poll-delta") {
            op["responses"]["400"] = json!({
                "description":"Invalid worker request or wait_ms outside 0 through 10000."
            });
        }
        if path == "/jobs/delta" {
            op["responses"]["412"] = json!({
                "description":"A referenced blob was evicted. Retry with the same idempotency key and include all referenced blobs.",
                "content":{"application/json":{
                    "schema":{"type":"object","required":["error"],"properties":{"error":schema("string")}},
                    "example":{"error":"snapshot blob evicted"}
                }}
            });
        }
    }
    for path in ["/api/ready", "/api/v1/ready"] {
        paths[path] = json!({"get":{"tags":["Health"],"responses":{
            "200":{"description":"Ready","content":{"application/json":{"schema":{
                "type":"object","properties":{"ready":{"type":"boolean"},"leader":{"type":"integer"}}}}}},
            "503":{"description":"Unavailable"}}}});
    }
    paths["/api/v1/health"] = json!({"get":{"tags":["Health"],"summary":"Inspect local health and degraded services",
        "responses":{"200":{"description":"Read healthy for the result","content":{"application/json":{"schema":schema("Health")}}}}}});
    paths["/api/health"] = json!({"get":{"tags":["Health"],"responses":{"200":{
        "description":"Live","content":{"application/json":{"schema":{"type":"object","properties":{"ok":{"type":"boolean"}}}}}}}}});
    paths["/health"] = json!({"get":{"tags":["Health"],"responses":{"200":{
        "description":"Live","content":{"text/plain":{"schema":{"type":"string"}}}}}}});
    paths["/metrics"] = json!({"get":{"tags":["Admin"],"security":[{"Admin":[]}],
        "responses":{"200":{"description":"Prometheus metrics","content":{"text/plain":{"schema":{"type":"string"}}}}}}});
    let bearer = json!({"type":"http","scheme":"bearer"});
    let version = option_env!("ORCH_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
    json!({"openapi":"3.1.0","info":{"title":"orch","version":version},
        "paths":paths,"components":{"securitySchemes":{"Admin":bearer,"Worker":bearer,"Compute":bearer},"schemas":models()}})
}
