//! HTTP latency, app and workload counters, and optional OTLP span/metric export.
//! Exporters are installed once per server. Keep the `Guard` alive for the
//! duration of the Tokio multi-thread runtime, dropping it before runtime exit.

mod metrics;
mod otlp;

use std::{env, time::Instant};

use axum::{
    Router,
    extract::{MatchedPath, Request},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use opentelemetry::{propagation::TextMapPropagator, trace::TracerProvider};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use prometheus::{Encoder, TextEncoder};
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{EnvFilter, Layer, prelude::*};

use metrics::METRICS;
pub use metrics::record_deploy;
pub use otlp::Guard;

/// Call in the server entry point before registering any instrumentation.
pub fn init() -> anyhow::Result<Guard> {
    let guard = Guard::from_environment()?;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let fmt = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    let logs = if env::var("ORCH_LOG_FORMAT").as_deref() == Ok("json") {
        fmt.json().boxed()
    } else {
        fmt.boxed()
    };
    let otel = guard
        .traces()
        .map(|provider| tracing_opentelemetry::layer().with_tracer(provider.tracer("orch-server")));
    tracing_subscriber::registry()
        .with(filter)
        .with(logs)
        .with(otel)
        .try_init()?;
    guard.activate_metrics();
    Ok(guard)
}

/// Install request instrumentation and the optional Prometheus scrape route.
/// Apply authentication to the returned router to protect the scrape endpoint.
pub fn instrument(router: Router) -> Router {
    let enabled = !matches!(
        env::var("ORCH_METRICS").as_deref(),
        Ok("0" | "false" | "off")
    );
    with_metrics(router, enabled)
}

fn with_metrics(router: Router, expose: bool) -> Router {
    let router = router.layer(middleware::from_fn(observe));
    if expose {
        router.route("/metrics", get(scrape))
    } else {
        router
    }
}

async fn scrape() -> Response {
    let mut buf = Vec::new();
    let encoder = TextEncoder::new();
    if let Err(error) = encoder.encode(&METRICS.registry.gather(), &mut buf) {
        tracing::error!(%error, "Prometheus encoding failed");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    ([(header::CONTENT_TYPE, encoder.format_type())], buf).into_response()
}

fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        _ => "OTHER",
    }
}

async fn observe(request: Request, next: Next) -> Response {
    // IDs, query strings, credentials and user-defined method names never
    // become labels. Unmatched requests share one bucket.
    let method = method_label(request.method());
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("<unmatched>", MatchedPath::as_str)
        .to_owned();
    let start = Instant::now();
    let span = tracing::info_span!(
        "http.request",
        otel.kind = "server",
        http.request.method = method,
        http.route = route.as_str(),
        http.response.status_code = tracing::field::Empty,
        otel.status_code = tracing::field::Empty
    );
    if request.headers().contains_key("traceparent") {
        let parent = TraceContextPropagator::new().extract(&HeaderExtractor(request.headers()));
        // No OTLP layer is installed on a metrics-only deployment.
        let _ = span.set_parent(parent);
    }
    let _inflight = METRICS.in_flight_guard();
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status();
    span.record("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        span.record("otel.status_code", "ERROR");
    }
    let elapsed = start.elapsed();
    METRICS.request(method, &route, status, elapsed);
    tracing::debug!(parent: &span, elapsed_ms = elapsed.as_millis() as u64, "response sent");
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;

    async fn request(app: &Router, method: &str, uri: &str) -> Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn bounded_labels_and_deploy_metrics() {
        let router = with_metrics(
            Router::new()
                .route("/api/v1/jobs/{id}", get(|| async { StatusCode::NOT_FOUND }))
                .route(
                    "/api/v1/apps",
                    axum::routing::post(|| async { StatusCode::CREATED }),
                ),
            true,
        );
        request(&router, "GET", "/api/v1/jobs/secret-id?token=hidden").await;
        request(&router, "POST", "/api/v1/apps").await;
        record_deploy("docker", false);
        let response = request(&router, "GET", "/metrics").await;
        assert_eq!(response.status(), StatusCode::OK);
        let text = String::from_utf8(
            to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(text.contains("/api/v1/jobs/{id}"));
        assert!(!text.contains("secret-id"));
        assert!(!text.contains("hidden"));
        assert!(text.contains("orch_task_deploy_app_total{status=\"success\"}"));
        assert!(
            text.contains("orch_task_deploy_workload_total{runtime=\"docker\",status=\"error\"}")
        );
        assert!(text.contains("orch_http_request_duration_seconds_bucket"));
    }

    #[tokio::test]
    async fn scrape_can_be_disabled() {
        let app = with_metrics(Router::new(), false);
        assert_eq!(
            request(&app, "GET", "/metrics").await.status(),
            StatusCode::NOT_FOUND
        );
    }
}
