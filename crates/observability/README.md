# orch telemetry

The server installs one tracing subscriber. Set `RUST_LOG` to an EnvFilter directive
such as `info,orch_server=debug` and `ORCH_LOG_FORMAT=json` for JSON logs on
stderr. The default is text at info level.

## Prometheus

Scrape `GET /metrics` via the same trusted control plane as the API. Set
`ORCH_METRICS=false` to remove the scrape endpoint. The endpoint reports
completed requests by HTTP method, route template and response status,
request latency up to response headers, active handlers, app deployment
requests and driver startup outcomes. IDs, URL query strings and unknown HTTP
method names are excluded from labels.

## OpenTelemetry

Export is disabled unless `OTEL_EXPORTER_OTLP_ENDPOINT` is set. The default
transport is gRPC. The following example configures an OTLP HTTP collector.

```sh
export OTEL_SERVICE_NAME=orch-server
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_METRIC_EXPORT_INTERVAL=10000
```

Use the collector base URL without a signal path. For gRPC, use `grpc`
and the collector's gRPC listener, usually port 4317. Keep any collector
authentication headers in the service environment. Inbound W3C trace context
is attached to request spans. Server shutdown flushes both exporters.
