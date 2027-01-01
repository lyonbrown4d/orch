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

fn parameters(path: &str) -> Vec<Value> {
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
    if path == "/events" {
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
                     "parameters":parameters(path),
                     "responses":{"200":{"description":"Success","content":{"application/json":{"schema":schema(output)}}},
                       "default":{"description":"Invalid request, unauthorized, conflict or unavailable"}}});
        if !input.is_empty() {
            op["requestBody"] = json!({"required":input!="Operation","content":{"application/json":{"schema":schema(input)}}});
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
    json!({"openapi":"3.1.0","info":{"title":"orch","version":env!("CARGO_PKG_VERSION")},
        "paths":paths,"components":{"securitySchemes":{"Admin":bearer,"Worker":bearer,"Compute":bearer},"schemas":models()}})
}
