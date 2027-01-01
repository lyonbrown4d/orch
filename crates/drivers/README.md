# orch-drivers

This crate manages long-running, administrator-authorized services. A spec may
request host commands, publish ports, or mount host data. Keep these APIs
separate from the Compute token and MXC job submission endpoints.

Call `Spec::validate` before accepting a manifest. The worker also validates
host paths at launch. `Driver` is synchronous. Run it on a blocking pool and
serialize operations for each instance ID until the operation has returned,
including after client disconnection. Stop the existing instance before
applying a changed spec. When an instance is already running, start is
idempotent and does not compare specs.

| runtime | Requirements and behavior |
| --- | --- |
| docker, podman | Install the matching CLI on the worker and configure daemon access where needed. `image` is an OCI reference. An explicit `command` overrides the entrypoint. Publish TCP ports as host → guest. Volumes map persistent named volumes or absolute host paths to absolute guest paths. Stop removes the managed container and retains named volumes. |
| containerd | Linux with crictl, containerd CRI and working CNI. The default socket is `/run/containerd/containerd.sock`. Set `CONTAINERD_ADDRESS` on the worker for other sockets. Uses a labeled sandbox per service and accepts absolute host mounts only. |
| process | Command and individual arguments, explicit environment, optional working directory. Standard streams append to a local log file. Keep the main process in the foreground. Recovery matches a stored PID, executable, and start time. Windows stops the tree of a live process with taskkill /T. Unix targets the recorded process. |
| systemd | Linux with systemd-run supporting `--expand-environment=no`. Specify an absolute service executable. The worker needs permission to manage transient system units. Uses the journal for logs. |
| windows-service | Windows SCM, service creation rights and an absolute path to an SCM-aware executable that can run as LocalService. No custom cwd or env. Logs depend on an Application event provider registered under the generated service name. |
| firecracker | Linux with KVM, firecracker on PATH, prepared host networking, kernel and rootfs. `image` is the absolute path to a Firecracker VM JSON configuration and `command` stays empty. Captures host process logs. Guest address discovery unavailable. |

Host processes do not publish ports or receive container mounts. CPU and memory
values are scheduler requests for process, windows-service, and firecracker.
For Firecracker, reserve at least 1,000 millicores per vCPU and
1,048,576 bytes per MiB of guest RAM. The worker verifies the VM JSON
against those requests before launch. The OCI, CRI and systemd
drivers also pass configured resources to their runtimes. Log retrieval
is bounded to the last 1 MiB per stream. Provision log rotation for persistent
host log files. Volume data remains on the worker. Reassigning an instance
to another node does not copy storage.

## Container options

These options belong to the administrative service spec. For example, the
following publishes HTTP on loopback and DNS on both TCP and UDP.

```json
{
  "runtime": "docker",
  "image": "example/internal-service:1",
  "ports": {"8080": 80, "8053": 53},
  "volumes": {"app-config": "/etc/app", "app-state": "/data"},
  "container": {
    "network_mode": "bridge",
    "privileged": false,
    "read_only": ["app-config"],
    "udp_ports": {"8053": 53},
    "host_ips": {"8080": "127.0.0.1", "8053": "::1"}
  }
}
```

Use source keys from `volumes` for `read_only`. The worker applies the same
bind IP to TCP and UDP on a given host port. Omit the IP to use the engine's
default, which may expose a service on all interfaces. IPv6 input uses bare
addresses. CRI supports these settings with absolute host mount sources.

Docker and Podman additionally support `network_mode` and `privileged`.
Choose a network name or an engine mode. Omit published ports with `host`
or `none`. Host networking shares the worker's network namespace and uses
loopback for local probes. The default leaves networking to the engine.
Only `privileged: true` passes `--privileged` to the engine. This can grant
host-level access. Restrict these manifests to trusted operators.

## Container DNS

By default the container engine chooses the resolver. To inject orch DNS for
new Docker, Podman and CRI containers, set `ORCH_CONTAINER_DNS` on each service
worker to a reachable resolver IP, such as `10.20.0.53`. Use port 53 on TCP
and UDP. The listener must be reachable from the container network. Loopback
addresses and addresses with ports are rejected.

`ORCH_CONTAINER_DNS_SEARCH` accepts comma-separated domains and defaults to
`orch` when a resolver is configured. The service worker uses
`Driver::start_in_app` to search `<app>.orch` first. For example, in app
`site`, both `web` and `web.site` resolve as `web.site.orch` by default. Configure upstreams
and forwarding ACLs for external domains as described in the
network guide in `docs/network.md`. Recreate existing containers to apply
changed resolver settings.

## Readiness and completion

The worker passes an instance IP and a per-attempt deadline to `Driver::probe`.
Specify `health_port` on the workload for a TCP connection check. Add
`health_path` to the driver spec for an HTTP GET, for example `/ready`.
Use an encoded path beginning with a slash. HTTP 200–399 is healthy.
The request bypasses proxies and does not follow redirects.

For an exec probe, leave the port and path unset and set `health_exec` on
the spec to an argument list such as `["/app/check", "--ready"]`. Exit zero
indicates readiness. The process driver uses the service environment and
working directory. Docker, Podman and CRI execute in the labeled container.
No shell is inserted. Timeouts terminate the local command or CLI. Choose
short-lived checks with their own timeouts because child processes and remote
container commands may outlive a disconnected CLI.

Read `Driver::exit_code` before stop or replacement for process, Firecracker,
Docker, Podman and CRI instances. A process waiter stores the exit code in
the worker state directory. A missing result, including when the worker died
before observing process exit, is unknown. Signals without an exit code
are recorded as `-1`.
