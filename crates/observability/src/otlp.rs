use std::env;

use anyhow::{Context, Result, bail};
use opentelemetry::metrics::MeterProvider;
use opentelemetry_otlp::{MetricExporter, SpanExporter};
use opentelemetry_sdk::{Resource, metrics::SdkMeterProvider, trace::SdkTracerProvider};

use crate::metrics::METRICS;

/// Owns asynchronous exporters until the server has drained requests.
#[must_use = "dropping the telemetry guard shuts down OTLP exporters"]
pub struct Guard(Option<(SdkTracerProvider, SdkMeterProvider)>);

impl Guard {
    pub(crate) fn from_environment() -> Result<Self> {
        let Ok(endpoint) = env::var("OTEL_EXPORTER_OTLP_ENDPOINT") else {
            return Ok(Self(None));
        };
        let uri = endpoint
            .parse::<axum::http::Uri>()
            .context("invalid OTLP endpoint")?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
            bail!("OTEL_EXPORTER_OTLP_ENDPOINT requires an http:// or https:// URL");
        }

        // Leave endpoints and headers to the SDK. In particular, the OTLP HTTP
        // exporter appends /v1/traces and /v1/metrics to the shared base URL.
        let protocol = env::var("OTEL_EXPORTER_OTLP_PROTOCOL").unwrap_or_else(|_| "grpc".into());
        let (spans, metrics) = match protocol.as_str() {
            "grpc" => (
                SpanExporter::builder().with_tonic().build()?,
                MetricExporter::builder().with_tonic().build()?,
            ),
            "http/protobuf" => (
                SpanExporter::builder().with_http().build()?,
                MetricExporter::builder().with_http().build()?,
            ),
            _ => bail!("OTEL_EXPORTER_OTLP_PROTOCOL must be grpc or http/protobuf"),
        };
        let service = env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "orch-server".to_owned());
        let resource = Resource::builder().with_service_name(service).build();
        let traces = SdkTracerProvider::builder()
            .with_resource(resource.clone())
            .with_batch_exporter(spans)
            .build();
        let meters = SdkMeterProvider::builder()
            .with_resource(resource)
            .with_periodic_exporter(metrics)
            .build();
        Ok(Self(Some((traces, meters))))
    }

    pub(crate) fn traces(&self) -> Option<&SdkTracerProvider> {
        self.0.as_ref().map(|(provider, _)| provider)
    }

    pub(crate) fn activate_metrics(&self) {
        if let Some((_, provider)) = &self.0 {
            METRICS.export_to(provider.meter("orch-server"));
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some((traces, meters)) = self.0.take() {
            if let Err(error) = meters.shutdown() {
                eprintln!("OTLP metric shutdown failed: {error}");
            }
            if let Err(error) = traces.shutdown() {
                eprintln!("OTLP trace shutdown failed: {error}");
            }
        }
    }
}
