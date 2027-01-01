# Service manifests

Use one file to describe a group of trusted services and one-off jobs. The CLI
normalizes each input to an App, checks runtime options and rejects missing or
cyclic dependencies before submission. Compute jobs use a separate API.

## Try it

From the repository root, choose one of the equivalent [TOML](examples.md#quick-startorch),
[YAML](examples.md#quick-startyaml), [JSON](examples.md#quick-startjson) or
[Compose](examples.md#composeyaml) examples. Validate and inspect the result
locally, without connecting to a server.

```sh
orch validate -f examples/quick-start.orch
orch --json parse -f examples/quick-start.orch
```

The rendered App can include environment values and commands. Keep sensitive
values out of the manifest and diagnostic output. When ready, configure
`ORCH_SERVER` and `ORCH_ADMIN_TOKEN` for a server with an authorized Docker service
worker. The example publishes TCP port 8080 on that worker. Check its firewall
and port availability before applying.

```sh
orch apply -f examples/quick-start.orch
```

## Short form

An `.orch` file uses TOML. Each `[service.NAME]` table becomes one workload.
Names containing a dot must be quoted in the table header. A dependency name
references another table in the same App.

An optional `[defaults]` table sets `runtime`, `node` and `env` for the App.
A service overrides a default runtime or node and replaces individual inherited
environment keys. Short form also accepts `resources = "500m/256Mi"` instead
of separate integer fields. CPU quantities use millicores or decimal cores
with up to three fractional digits. Memory accepts raw bytes, binary Ki/Mi/Gi
or decimal KB/MB/GB.

```toml
name = "shop"

[service.cache]
kind = "stateful"
image = "redis:7-alpine"
command = ["redis-server", "--appendonly", "yes"]
volumes = { shop-cache = "/data" }
health_port = 6379
health_timeout_secs = 30
cpu_millis = 500
memory_bytes = 268435456

[service.web]
image = "nginx:alpine"
depends_on = ["cache"]
health_port = 80
health_path = "/"
rollout_deadline_secs = 120
restart_policy = "on-failure"
max_restarts = 3
host = "shop.example.test"
port = 80
path = "/"
ports = ["8080:80"]
```

Network probes and ingress target the service IP, so the worker or proxy must
be able to reach it. A host port mapping publishes a separate entry point.
Dependency ordering alone provides no application-level connectivity.

## Stateful services and placement

The [stateful example](examples.md#statefulorch) pins Redis and RedisInsight
to the same service worker using a default node. Redis starts with append-only
persistence and stores data on the named volume `cache-stack-data`. The console
starts after the Redis readiness command `redis-cli ping` succeeds. For a local evaluation, keep
the console ingress on loopback. Provide the cache address in RedisInsight
using a reachable IP or a working [service DNS](network.md) configuration.
Choose pinned image tags before deployment.

The [placement example](examples.md#placementyaml) places two independent
web workloads on named nodes behind the same route. The controller rolls out
`web-a` first, checking HTTP readiness at `/` before `web-b`. Use reachable service IPs
and an enabled ingress listener. Do not assume that separate hosts' default
container bridges are mutually routable.

```sh
orch validate -f examples/stateful.orch --var NODE=local
orch parse -f examples/placement.yaml --var NODE_A=local --var NODE_B=server-b
```

All four formats support explicit string variables. A required `${NAME}`
fails if not provided. `${NAME:-default}` selects its default when missing or
empty. Use `$$` for a literal dollar sign. Compose also accepts `$NAME`.
Supply repeated `--var NAME=VALUE` options to parse, validate, import or apply.
These values appear in process arguments. Never supply secrets through this flag.
Substitution happens once on parsed string values, never on keys or numeric
fields. No shell, host environment or .env file is consulted.

## Canonical App

YAML and JSON use `name` and a `workloads` array. Each workload contains
`name` and a nested `spec`. A service name or App name can use up to 48 ASCII
letters, digits, dots, hyphens and underscores. The first character must be
alphanumeric. Workload names are unique within an App, ignoring ASCII case.

| Field on the workload | Meaning |
| --- | --- |
| `kind` | `service` by default. Also `stateful`, `worker` or `job`. Jobs here run under the service controller |
| `depends_on` | Names of prerequisites |
| `node` | Target node name |
| `host` | DNS host name |
| `path`, `port` | HTTP route prefix and upstream TCP port. A nonempty path requires a host and a nonzero port |
| `health_port`, `health_timeout_secs` | TCP or HTTP readiness port and probe timeout in seconds. The maximum timeout is 300 seconds. Omit the port for exec probes |
| `rollout_order` | Deploy ready workloads in ascending order, then by name. Defaults to zero. Dependencies take precedence |
| `rollout_deadline_secs` | Rollout deadline up to 86400 seconds. Zero disables the deadline |
| `auto_rollback` | Restore the prior App revision on a failed update of this workload |
| `restart_policy` | `always`, `on-failure` or `never`. Jobs default to `never`. All other kinds default to `always` |
| `restart_delay_secs`, `max_restarts` | Delay between retries up to 86400 seconds and restart count limit. A count of zero allows unlimited retries |

| Field inside spec | Meaning |
| --- | --- |
| `runtime` | `docker` by default. Also `podman`, `containerd`, `process`, `firecracker`, `systemd` or `windows-service` |
| `image` | Container image or the absolute path to a Firecracker VM JSON configuration |
| `command` | An argument array. Host process and service drivers require an executable as the first element |
| `health_path` | HTTP readiness path beginning with a slash. Requires workload `health_port`. Omit the path to use a plain TCP probe |
| `health_exec` | Readiness command as an argument array for Docker, Podman, containerd or process. Incompatible with `health_port` and `health_path` |
| `env`, `cwd` | String environment map and working directory, subject to runtime support |
| `ports` | Map of host to guest TCP ports. Use integer keys in YAML and string keys in JSON. The short form accepts publications as strings |
| `container` | Container network, publication, mount and privilege options described below |
| `volumes` | Source-to-target map. Docker and Podman accept named volumes or absolute host paths. Containerd needs an absolute host path. Targets are absolute container paths |
| `cpu_millis`, `memory_bytes` | Resource requests expressed as integers. Enforcement depends on the selected runtime |

Short-form service tables place workload and spec fields at the same level.

## Container options

Docker and Podman accept the following fields under `spec.container`. The
containerd driver supports `read_only`, `udp_ports` and `host_ips` with absolute
host paths for mounts.

| Field | Meaning |
| --- | --- |
| `network_mode` | Runtime network name or mode. The network must already exist. Modes `host` and `none` forbid published ports |
| `privileged` | Defaults to false. Enabling this grants broad host access. Use only for trusted services on appropriate workers |
| `read_only` | List of volume **source** keys to mount read-only |
| `udp_ports` | Map of host UDP ports to guest UDP ports |
| `host_ips` | Map of published host ports to IPv4 or IPv6 addresses without brackets. TCP and UDP on the same port share an address |

In short form, put `network_mode`, `privileged` and `read_only` directly
in the service table. Encode the address and protocol in each port string.
TCP is the default. Include brackets around IPv6 addresses in these strings.
Bind to loopback if only local clients need access. An omitted address may
expose the port on all host interfaces.

```toml
name = "resolver"

[service.dns]
image = "coredns/coredns:1.11.3"
network_mode = "bridge"
ports = ["127.0.0.1:5353:53", "127.0.0.1:5353:53/udp", "[::1]:8053:53/udp"]
volumes = { "/srv/dns/Corefile" = "/Corefile" }
read_only = ["/srv/dns/Corefile"]
```

This example requires a prepared Corefile on the worker and IPv6 support.
An equivalent canonical spec uses the following port and mount fields.

```yaml
ports: {5353: 53}
volumes: {"/srv/dns/Corefile": "/Corefile"}
container:
  network_mode: bridge
  read_only: ["/srv/dns/Corefile"]
  udp_ports: {5353: 53, 8053: 53}
  host_ips: {5353: "127.0.0.1", 8053: "::1"}
```

## Compose import

A YAML document with top-level `services` uses the Compose importer. Specify
a project `name` and an `image` for every service. Supported optional service
keys are `command` (list), `working_dir`, `depends_on` (list), `environment`
(string map or list of KEY=VALUE), quoted `cpus` and `mem_limit` values,
`restart`, `network_mode`, `privileged`, `ports` (same syntax as short form)
and `volumes` (SOURCE:/target with optional `:ro` or `:rw`).

The importer maps `restart: "no"` to `never`, preserves `always` and
`on-failure`, and maps `on-failure:N` to a positive retry limit. Omitting
`restart` uses the orch service default of `always`. Set `restart: "no"`
explicitly to disable restarts.

Declare named volumes at the top level. By default, the imported volume name
is PROJECT_NAME, where PROJECT is the App name and NAME is the volume key.
Set its explicit `name` to use a different volume name. Bind mount sources
must be absolute paths on the worker. The importer rejects relative paths,
other mount options, environment inheritance, nested variable expansion, build
steps, network definitions and unsupported options. It does not create a Compose
project network or resolve service names through Compose.

## Editor integration

Launch `orch-lsp` over standard input and output. Associate it only with orch
documents. The server advertises full document synchronization, diagnostics
and field completion. Hover over a field name for its units or constraints.
The server validates the current buffer with the CLI parser, including unsaved
edits. Variables without defaults require a value at the CLI and appear as
missing in the editor. Closing a document clears diagnostics. Whole-App
errors without a line number point to the first line.
