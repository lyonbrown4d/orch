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
        let values = if name == "name" && path.starts_with("/workspaces/") {
            schema("WorkspaceName")
        } else if name == "name" && path.starts_with("/storage/volumes/") {
            schema("VolumeName")
        } else if name == "id" && path.starts_with("/groups/") {
            schema("GroupId")
        } else if name == "action" && path.starts_with("/workloads/") {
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
    } else if method == "get" && matches!(path, "/jobs" | "/workspaces" | "/groups") {
        let (after, maximum, default, description) = match path {
            "/workspaces" => (
                schema("WorkspaceName"),
                500,
                100,
                "Continue after the last workspace name in lexical order.",
            ),
            "/groups" => (
                schema("GroupId"),
                20,
                10,
                "Continue after the last group ID on the previous page.",
            ),
            _ => (
                json!({"type":"string","pattern":"^[a-f0-9]{48}$"}),
                500,
                100,
                "Use the last job ID from the previous page to continue in reverse creation order.",
            ),
        };
        params.push(json!({
            "name":"after","in":"query","schema":after,"description":description
        }));
        params.push(json!({"name":"limit","in":"query","schema":{
            "type":"integer","minimum":1,"maximum":maximum,"default":default
        }}));
    } else if matches!(
        (method, path),
        ("delete", "/workspaces/{name}") | ("get", "/workspaces/{name}/snapshot")
    ) {
        params.push(json!({
            "name":"revision","in":"query","required":true,
            "description":"Must match the current revision of this workspace.",
            "schema":schema("WorkspaceRevision")
        }));
    } else if path == "/storage/volumes/{name}" && matches!(method, "get" | "delete") {
        let delete = method == "delete";
        params.push(json!({
            "name":if delete { "expected_version" } else { "version" },
            "in":"query","required":delete,"schema":schema("VolumeVersion"),
            "description":if delete { "Must match the current volume version." }
                else { "Omit for the latest version." }
        }));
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
        if path == "/storage" || path.starts_with("/storage/") {
            op["responses"]["503"] = json!({"description":"Storage is disabled or unavailable."});
        }
        if path == "/storage/volumes/{name}" {
            if method != "post" {
                op["responses"]["404"] = json!({"description":"Volume or version not found."});
            }
            op["responses"]["409"] = json!({"description":"Volume version changed or conflict."});
        }
        if matches!(path, "/worker/poll" | "/worker/poll-delta") {
            op["responses"]["400"] = json!({
                "description":"Invalid worker request or wait_ms outside 0 through 10000."
            });
        }
        if path.starts_with("/workspaces/")
            || path.starts_with("/groups/")
            || input == "GroupSubmit"
        {
            op["responses"]["404"] = json!({"description":"Workspace or group not found."});
        }
        if path.starts_with("/workspaces/") && (method != "get" || path.ends_with("/snapshot"))
            || input == "GroupSubmit"
        {
            op["responses"]["409"] = json!({
                "description":"Workspace already exists, revision changed, or an idempotency key is in use for different input."
            });
        }
        if matches!(input, "DeltaSubmit" | "GroupSubmit" | "WorkspaceSave") {
            let description = if input == "WorkspaceSave" {
                "A referenced blob was evicted. Retry with the same base revision and include all referenced blobs."
            } else {
                "A referenced blob was evicted. Retry with the same idempotency key and include all referenced blobs."
            };
            op["responses"]["412"] = json!({
                "description":description,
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
