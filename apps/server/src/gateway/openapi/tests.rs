mod contracts;

use super::{docs, models, schema, spec};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use syn::visit::{self, Visit};
use syn::{Expr, ExprMethodCall, Lit};
use tower::ServiceExt;

// Axum does not expose its route table. Inspect the expressions in production
// functions without depending on comments, whitespace, or test module order.
#[derive(Default)]
struct Routes(BTreeSet<(String, String)>);

impl Routes {
    fn collect(&mut self, source: &str) {
        let file = syn::parse_file(source).expect("valid Rust router source");
        for item in file.items {
            if let syn::Item::Fn(function) = item {
                self.visit_item_fn(&function);
            }
        }
    }

    fn register(&mut self, path: &str, handler: &Expr) {
        let method = match handler {
            Expr::MethodCall(call) => {
                self.register(path, &call.receiver);
                &call.method
            }
            Expr::Call(call) => {
                let Expr::Path(function) = call.func.as_ref() else {
                    panic!("expected a routing function for {path}");
                };
                &function.path.segments.last().unwrap().ident
            }
            _ => panic!("unsupported route handler for {path}"),
        };
        self.0.insert((path.to_owned(), method.to_string()));
    }
}

impl<'ast> Visit<'ast> for Routes {
    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        if call.method == "route" {
            let Expr::Lit(expr) = &call.args[0] else {
                panic!("OpenAPI check requires literal route paths");
            };
            let Lit::Str(path) = &expr.lit else {
                panic!("expected a string route path");
            };
            self.register(&path.value(), &call.args[1]);
        }
        visit::visit_expr_method_call(self, call);
    }
}

#[test]
fn route_collection_ignores_fixtures_and_handles_nested_calls() {
    let mut routes = Routes::default();
    routes.collect(
        r#"
        #[cfg(test)]
        mod tests { fn fixture() { app.route("/fake", get(fake)); } }
        fn register() {
            // .route("/obsolete", post(removed))
            app.route(
                "/live", axum::routing::get(wrap(handler)).post(save)
            );
        }
    "#,
    );
    assert_eq!(
        routes.0,
        BTreeSet::from([
            ("/live".into(), "get".into()),
            ("/live".into(), "post".into())
        ])
    );
}

#[test]
fn documented_operations_match_axum_routes() {
    let mut registered = Routes::default();
    for module in [
        include_str!("../../api.rs"),
        include_str!("../../compute.rs"),
        include_str!("../../volumes.rs"),
        include_str!("../../jobs.rs"),
        include_str!("../../service_api.rs"),
        include_str!("../../../../../crates/observability/src/lib.rs"),
    ] {
        registered.collect(module);
    }
    let doc = spec();
    let mut documented = BTreeSet::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        for method in item.as_object().unwrap().keys() {
            documented.insert((path.clone(), method.clone()));
        }
    }
    assert_eq!(documented, registered.0);
}

#[test]
fn documented_container_example_is_a_valid_service_spec() {
    let schemas = models();
    let spec = &schemas["Spec"];
    assert_eq!(spec["properties"]["container"], schema("ContainerOptions"));
    let example = &spec["examples"][0];
    let decoded: orch_drivers::Spec = serde_json::from_value(example.clone()).unwrap();
    decoded.validate().unwrap();
    assert_eq!(json!(decoded.container), example["container"]);
}

#[test]
fn documented_fields_match_serialized_service_models() {
    let schemas = models();
    for (name, model) in [
        ("Workload", json!(orch_services::Workload::default())),
        ("WorkloadHealth", json!(orch_services::Health::default())),
        ("Probe", json!(orch_services::Probe::default())),
        ("Spec", json!(orch_drivers::Spec::default())),
        (
            "ContainerOptions",
            json!(orch_drivers::Spec::default().container),
        ),
        (
            "DriverResponse",
            json!(orch_services::DriverResponse::default()),
        ),
    ] {
        let fields = model.as_object().unwrap().keys().collect::<BTreeSet<_>>();
        let documented = schemas[name]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<BTreeSet<_>>();
        assert_eq!(fields, documented, "{name}");
    }
    let submit = &schemas["Submit"];
    assert_eq!(
        submit["properties"]["toolchains"]["items"]["type"],
        "string"
    );
    assert!(
        !submit["required"]
            .as_array()
            .unwrap()
            .contains(&json!("toolchains"))
    );
}

#[tokio::test]
async fn embedded_docs_and_openapi_are_reachable() {
    use axum::{body::Body, http::Request};
    for path in ["/swagger-ui/", "/openapi.json"] {
        let response = docs()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let doc = spec();
    fn resolve(doc: &Value, node: &Value) {
        match node {
            Value::Object(map) => {
                if let Some(Value::String(r)) = map.get("$ref") {
                    assert!(doc.pointer(r.trim_start_matches('#')).is_some(), "{r}");
                }
                map.values().for_each(|v| resolve(doc, v));
            }
            Value::Array(values) => values.iter().for_each(|v| resolve(doc, v)),
            _ => {}
        }
    }
    resolve(&doc, &doc);
}
