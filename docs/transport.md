# Control API transport

The control API binds to `127.0.0.1:17443` by default. Without a certificate
it accepts plain HTTP only on loopback. To reach it from a second machine,
either terminate TLS at a trusted reverse proxy with a loopback upstream or
configure the API listener itself for TLS.

## Direct HTTPS

Provision a certificate matching the advertised host name. Put the leaf
certificate first, followed by intermediates, in one PEM file. Restrict
access to the separate unencrypted PEM private key to the service identity.
Set both paths in the server environment. Supplying only one or an invalid
pair fails startup.

With distinct `ORCH_TOKEN` and `ORCH_ADMIN_TOKEN` already injected by the
service manager, an example launch is

```sh
export ORCH_TLS_CERT=/etc/orch/tls/fullchain.pem
export ORCH_TLS_KEY=/etc/orch/tls/server.key
orch-server --allow-remote --bind 0.0.0.0:17443 \
  --public-url https://control.example.org:17443
```

The server supports HTTP/1.1 and HTTP/2 and reads the certificate at
startup. Restart the service after rotation. CLI and compute workers using
a private CA can set `ORCH_CA_FILE` to the trusted PEM root. Supply the
correct HTTPS URL even when server and worker share a machine.

TLS authenticates the server. Clients identify themselves with bearer
tokens. Give compute workers their dedicated `ORCH_WORKER_TOKEN` and keep
administrative credentials off those hosts. See [server settings](rust-config.md)
for the complete list. This TLS configuration covers the control API only.
Protect separate Raft, discovery, storage and service ingress listeners independently.

## API reference

The server serves an OpenAPI 3.1 document at `/openapi.json` and an embedded
Swagger UI at `/swagger-ui/`. The documentation needs no CDN or remote
validator. The Authorize dialog accepts the token value for each role.
API requests sent from the UI execute against the current server, including
service lifecycle and cluster membership changes.

| Credential | Access |
| --- | --- |
| Public | Documentation, liveness, readiness and local service health |
| Compute | Jobs, compute nodes, diagnostics and runtime discovery |
| Worker | Compute poll, heartbeat and finish only |
| Admin | Compute operations, service management, internal service dispatch, cluster administration, [snapshot storage](storage.md) and metrics |

`GET /api/v1/health` returns HTTP 200 even for degraded service health.
Inspect `healthy` and `degraded` in its JSON body. Only the leader checks
applications. Use `GET /api/ready` for readiness and `GET /api/health` for
liveness. The optional `/metrics` endpoint can be disabled with `ORCH_METRICS=off`.

For compute jobs, `POST /api/v1/jobs` accepts an optional `toolchains`
array of up to 64 labels. A worker must advertise all requested labels.
Inspect `GET /api/v1/nodes` for compute inventory. For production
services, `GET /api/v1/service-nodes` lists capacity and available runtimes,
`GET /api/v1/hostinfo` reports local resource usage, and
`GET /api/v1/runtimes` reports local provider availability.

The OpenAPI `Spec` example shows a service publishing TCP and UDP on the
same loopback address. TCP mappings use `spec.ports`. UDP mappings and
bind addresses use `spec.container.udp_ports` and `spec.container.host_ips`.
For read-only mounts, list source keys from `spec.volumes` in
`spec.container.read_only`. Only Docker and Podman accept `network_mode`
and `privileged`. Compute jobs have no container options.

Use `POST /api/v1/workloads/{app}/{workload}/{action}` to start, stop,
restart, migrate, fail over (`failover`) or rebalance one workload. The
optional JSON body accepts `target` for placement. Deletion and rollback
operate on the entire application. Filter assignment history at
`GET /api/v1/events` with `app`, `workload`, `node` and `limit`.

## Shutdown

The server stops accepting new connections on Ctrl+C or Unix SIGTERM.
Existing connections have up to 30 seconds to drain.
