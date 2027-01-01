use std::{
    sync::{LazyLock, OnceLock},
    time::Duration,
};

use axum::http::StatusCode;
use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram, Meter},
};
use prometheus::{HistogramOpts, HistogramVec, IntCounterVec, IntGauge, Opts, Registry};

// One registry per service process. The library never uses the implicit
// Prometheus registry, which other runtime drivers may configure themselves.
pub(super) static METRICS: LazyLock<Metrics> = LazyLock::new(Metrics::new);

struct Export {
    requests: Counter<u64>,
    latency: Histogram<f64>,
    apps: Counter<u64>,
    workloads: Counter<u64>,
}

pub(super) struct Metrics {
    pub(super) registry: Registry,
    requests: IntCounterVec,
    latency: HistogramVec,
    active: IntGauge,
    apps: IntCounterVec,
    workloads: IntCounterVec,
    export: OnceLock<Export>,
}

fn result_label(ok: bool) -> &'static str {
    if ok { "success" } else { "error" }
}

impl Metrics {
    fn new() -> Self {
        let registry = Registry::new();
        let requests = IntCounterVec::new(
            Opts::new("orch_http_requests_total", "Completed HTTP requests"),
            &["method", "route", "status"],
        )
        .unwrap();
        let latency = HistogramVec::new(
            HistogramOpts::new(
                "orch_http_request_duration_seconds",
                "HTTP time to response headers",
            ),
            &["method", "route"],
        )
        .unwrap();
        let active = IntGauge::new("orch_http_in_flight", "Active HTTP handlers").unwrap();
        let apps = IntCounterVec::new(
            Opts::new("orch_task_deploy_app_total", "App deployment requests"),
            &["status"],
        )
        .unwrap();
        let workloads = IntCounterVec::new(
            Opts::new(
                "orch_task_deploy_workload_total",
                "Workload deployment attempts",
            ),
            &["runtime", "status"],
        )
        .unwrap();
        registry.register(Box::new(requests.clone())).unwrap();
        registry.register(Box::new(latency.clone())).unwrap();
        registry.register(Box::new(active.clone())).unwrap();
        registry.register(Box::new(apps.clone())).unwrap();
        registry.register(Box::new(workloads.clone())).unwrap();
        Self {
            registry,
            requests,
            latency,
            active,
            apps,
            workloads,
            export: OnceLock::new(),
        }
    }

    pub(super) fn export_to(&self, meter: Meter) {
        self.export.get_or_init(|| Export {
            requests: meter.u64_counter("orch.http.requests").build(),
            latency: meter
                .f64_histogram("orch.http.request.duration")
                .with_unit("s")
                .build(),
            apps: meter.u64_counter("orch.task.deploy_app").build(),
            workloads: meter.u64_counter("orch.task.deploy_workload").build(),
        });
    }

    pub(super) fn in_flight_guard(&self) -> InFlight<'_> {
        self.active.inc();
        InFlight(&self.active)
    }

    pub(super) fn request(
        &self,
        method: &'static str,
        route: &str,
        status: StatusCode,
        elapsed: Duration,
    ) {
        let seconds = elapsed.as_secs_f64();
        self.requests
            .with_label_values(&[method, route, status.as_str()])
            .inc();
        self.latency
            .with_label_values(&[method, route])
            .observe(seconds);
        let deploy = method == "POST"
            && matches!(
                route,
                "/api/v1/apps" | "/api/v1/deploy" | "/api/v1/deploy/source"
            );
        let outcome = result_label(status.is_success());
        if deploy {
            self.apps.with_label_values(&[outcome]).inc();
        }
        if let Some(export) = self.export.get() {
            let attributes = [
                KeyValue::new("http.request.method", method),
                KeyValue::new("http.route", route.to_owned()),
                KeyValue::new("http.response.status_code", i64::from(status.as_u16())),
            ];
            export.requests.add(1, &attributes);
            export.latency.record(seconds, &attributes);
            if deploy {
                export.apps.add(1, &[KeyValue::new("status", outcome)]);
            }
        }
    }
}

pub(super) struct InFlight<'a>(&'a IntGauge);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.dec();
    }
}

/// Record each actual driver startup once, including automatic recovery.
pub fn record_deploy(runtime: &str, succeeded: bool) {
    let outcome = result_label(succeeded);
    let runtime = match runtime {
        "docker" | "podman" | "process" | "containerd" | "systemd" | "firecracker"
        | "windows-service" | "mxc" => runtime,
        _ => "other",
    };
    METRICS
        .workloads
        .with_label_values(&[runtime, outcome])
        .inc();
    if let Some(export) = METRICS.export.get() {
        export.workloads.add(
            1,
            &[
                KeyValue::new("runtime", runtime.to_owned()),
                KeyValue::new("status", outcome),
            ],
        );
    }
}
