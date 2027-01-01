# Configuring orch-server

`orch-server` starts the control plane on `127.0.0.1:17443`. Supply a unique,
high-entropy bearer credential in `ORCH_TOKEN`. Keep credentials in a protected
secret store or inject them through your service manager. Do not put them in
source control or command history.

With a client credential set, start a local control plane using the [sample
configuration](examples.md#serveryaml).

```sh
orch-server --config examples/server.yaml
```

## Settings and overrides

Use `--config PATH` or `ORCH_CONFIG` to select one YAML, JSON or TOML file.
Relative paths use the process working directory. File keys are flat snake_case
names. Unknown file fields fail validation. Lists and peer maps are replaced as
a whole when overridden.

The server applies defaults, the file, flat environment variables, nested
environment variables and CLI flags in that order. For example,
`--memory-mb 4096` overrides `ORCH__WORKER__MEMORY_MB`, which overrides
`ORCH_MEMORY_MB`. Boolean flags support `--local-worker=false`.

| File key | Environment | Purpose |
| --- | --- | --- |
| `bind` | `ORCH_BIND`, `ORCH__HTTP__BIND` | IP and port of the control API |
| `data_dir` | `ORCH_DATA_DIR` | Dedicated storage path, default `.orch` |
| `node` | `ORCH_NODE` | Unique ID, default machine name if available |
| `token` | `ORCH_TOKEN`, `ORCH__AUTH__TOKEN` | Client credential |
| `admin_token` | `ORCH_ADMIN_TOKEN` | Administrative credential and service peer calls |
| `worker_token` | `ORCH_WORKER_TOKEN` | Compute worker credential |
| `allow_remote` | `ORCH_ALLOW_REMOTE` | Required for non-loopback listeners |
| `controller` | `ORCH_CONTROLLER` | Worker connection URL |
| `worker_only` | `ORCH_WORKER_ONLY` | Run a compute worker without serving the control plane |
| `local_worker` | `ORCH_LOCAL_WORKER` | Also run a worker on the controller |
| `cpu` | `ORCH_CPU` | CPU budget in cores. A dedicated Worker defaults to available parallelism. A local Worker defaults to half that number, rounded down with a minimum of one |
| `memory_mb` | `ORCH_MEMORY_MB` | Budget in MiB. Defaults to 2048 on a dedicated Worker and the smaller of 2048 and half the host memory on a local Worker |
| `concurrency` | `ORCH_CONCURRENCY` | Maximum simultaneous tasks, default 1 |
| `toolchains` | `ORCH_TOOLCHAINS` | Worker toolchain labels, comma separated in the environment |
| `dns`, `ingress` | `ORCH_DNS`, `ORCH_INGRESS` | Optional service listeners, each specified as IP and port |
| `dns_zone` | `ORCH_DNS_ZONE` | Authoritative DNS suffix, default `orch`. Match the zone configured on hosts and service nodes |
| `ingress_http`, `ingress_https` | `ORCH_INGRESS_HTTP`, `ORCH_INGRESS_HTTPS` | Listener lists for simultaneous HTTP and TLS. Use arrays in a file, comma-separated IP and port pairs in the environment, or repeated CLI flags. Omit `ingress` when using these |
| `public_url` | `ORCH_PUBLIC_URL` | Advertised API URL |
| `gossip`, `gossip_advertise` | `ORCH_GOSSIP`, `ORCH_GOSSIP_ADVERTISE` | Discovery listener and advertised address |
| `seeds` | `ORCH_SEEDS` | Comma-separated IP and port pairs or repeated `--seed` flags |
| `gossip_secret` | `ORCH_GOSSIP_SECRET` | Shared discovery secret of exactly 32 bytes when gossip is enabled |
| `gossip_auto_join` | `ORCH_GOSSIP_AUTO_JOIN` | Opt in to discovery-based join |
| `storage` | `ORCH_STORAGE` | Path to a separate [snapshot storage configuration](storage.md). Equivalent to `--storage PATH`. Disabled by default |
| `raft` | `ORCH_RAFT` | Path to a separate Raft JSON document |
| `controllers` | `ORCH_CONTROLLERS` | Numeric IDs to API endpoints. Repeat `--raft-controller ID=URL` |
| `service_peers` | `ORCH_SERVICE_PEERS` | Service node names to API endpoints. Repeat `--service-peer NAME=URL` |
| `providers` | `ORCH_PROVIDERS`, `ORCH__RUNTIME__PROVIDERS` | Service runtime policies. Repeat `--provider NAME=POLICY` |

For any flat variable use `ORCH__` in place of `ORCH_` to give it higher
priority. Nested aliases group credentials under `ORCH__AUTH__`, resource
budgets, labels and controller URL under `ORCH__WORKER__`, and discovery
options under `ORCH__GOSSIP__` (`BIND`, `ADVERTISE`, `SEEDS`, `SECRET`,
`AUTO_JOIN`). Peer maps in environment variables accept comma-separated
`key=url` entries. Supply a base URL without credentials, query or fragment.
Remote endpoints require HTTPS. Only loopback accepts HTTP.

By default the loopback API trusts the authenticated client for administrative
actions unless you set a separate `ORCH_ADMIN_TOKEN`. Binding the API to a
non-loopback IP requires `--allow-remote`, a separate admin credential,
and both `ORCH_TLS_CERT` and `ORCH_TLS_KEY` pointing to a PEM certificate
chain and private key for the [API gateway](transport.md). For a private CA, configure
`ORCH_CA_FILE` on the compute worker. Keep private keys outside workspaces.

## Snapshot storage

Use the [loopback example](examples.md#storageyaml) with `--node control --storage examples/storage.yaml`.
Configure all controllers and each participating worker with the same static
peer map, replica count and dedicated `ORCH_STORAGE_SECRET`. Each member uses
its own node name, UDP listener and storage directory. A worker with the
shared secret is trusted with the entire pool. See the [setup and recovery
guide](storage.md) before enabling this experimental backend.

## Sharing capacity

With `--local-worker`, the controller reserves the entire configured Compute
budget before placing services. Set it explicitly if the host runs demanding
services. Resource requests are admission limits. A separate Worker process
on the same host needs its own reserved host allocation. See the
[placement rules](services.md) and [offline dependencies](toolchains.md).

## Service runtime policies

The host taking a service action checks its own policy. An absent policy
defaults to `auto`. Explicit `disabled` prevents dispatch even on a machine
with the runtime installed. A missing `required` runtime prevents startup.
Drain or stop existing workloads before disabling their driver. Restart the
server after changing these settings or installing a runtime.

```yaml
providers:
  docker: required
  process: disabled
  podman: auto
```

Use `--provider docker=required --provider process=disabled` or
`ORCH_PROVIDERS=docker=required,process=disabled` for the same policies.
`process` needs no extra tools. `docker` and `podman` use their CLIs.
`containerd` needs Linux, `crictl` and a socket at `CONTAINERD_ADDRESS`
(default `/run/containerd/containerd.sock`). `firecracker` needs Linux, KVM
and the Firecracker binary. `systemd` uses systemctl, systemd-run and
journalctl on a host booted with systemd. `windows-service` uses Windows
SCM. Use absolute directories in the service's PATH. Discovery checks local
prerequisites only. Check daemon connectivity and access rights separately.
MXC runs exclusively through the compute worker and has its own capability checks.

## Compute worker

Set a dedicated `ORCH_WORKER_TOKEN` on the controller and worker. Client,
admin and worker credentials must be distinct. Keep the admin token off
compute-only nodes. Use a separate unprivileged account and storage path for
each worker. Declare only toolchains actually installed on the host.

```sh
orch-server --worker-only --controller https://control.example.org \
  --node build-a --data-dir .orch-worker-a --concurrency 2 \
  --cpu 4 --memory-mb 4096 --toolchain rust
```

Worker resource values govern admission. They do not imply OS-enforced limits.
To enable a local worker, use `--local-worker` on the control plane.
It generates a temporary worker credential if none is configured.
Leave compute disabled on production
service hosts unless they have been explicitly allocated to that workload.
