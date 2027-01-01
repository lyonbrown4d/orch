# orch CLI

The `orch` binary submits work and inspects the cluster. Run `orch --help` or
`orch run --help` for the full set of flags. The [server configuration](rust-config.md)
controls which workers, credentials and network listeners are available.

## Connecting

Set `ORCH_SERVER` or pass `--server`. The default is
`http://127.0.0.1:17443`. The client appends `/api/v1` if needed. Use HTTPS on
remote networks. To trust a private CA, set `ORCH_CA_FILE` to its PEM bundle.
`--allow-http` permits cleartext credentials on a trusted test network.

The client reads `ORCH_TOKEN` for jobs, nodes, diagnostics and runtimes.
For administration it prefers `ORCH_ADMIN_TOKEN` when configured and otherwise
uses `ORCH_TOKEN`. The server decides whether to authorize each request.
Inject tokens from your secret manager. Keep them outside the submitted workspace.

Check cluster health, then wait for leadership. Both checks are public.
`orch health` reads `/api/v1/health` and exits with code 1 when the response
does not report `healthy: true`. It checks the whole cluster regardless of
the namespace setting.

```sh
orch health
orch ready --wait --timeout 30s
orch diagnostics
orch nodes
orch runtimes
```

## Compute

An attached run captures the specified working tree (default `.`), submits
its snapshot and reports the remote exit code. Use `--` before the executable
to preserve flags intended for the remote program. Check that a worker has
the right toolchain, dependencies and sandbox capability first.

```sh
orch run --os linux --arch amd64 --toolchain rust --cpu 2 --memory 4Gi --timeout 600 -- cargo test --offline
orch run --detach --artifact coverage.out -- go test -coverprofile=coverage.out ./...
orch jobs --json
orch get job JOB_ID
orch logs JOB_ID --offset 0
orch wait JOB_ID
orch artifacts JOB_ID --output ./reports/JOB_ID
orch cancel OTHER_JOB_ID
```

- `--toolchain` selects workers by their advertised labels. Repeat it to require
  every specified label, for example `--toolchain rust --toolchain go`.
- `--cpu` and `--memory` request scheduling capacity. The worker's operating
  system and isolation backend determine enforcement. Plain memory values use
  MiB. Runtime timeout is in seconds (1–86400) and excludes queue time.
- `--key` sets an idempotency key. Retry with the same key only for identical
  inputs. Keep the returned job ID to resume inspection after disconnecting.
- `--artifact` accepts a relative path using forward slashes and can be repeated.
  Download to a new output directory. Existing directories are never overwritten.
- Ctrl+C during an attached run requests cancellation. Ctrl+C during `wait`
  detaches the observer. A cancellation request may take time to reach a worker.
- A detached submission prints its job ID. Use `--json` to obtain the full job
  record. Attached `--json` prints the final record and suppresses streamed logs.
  An attached run captures the workspace again when the job ends and warns on
  stderr if it changed or could no longer be read. The remote exit code stays
  intact. For detached jobs, inspect `snapshot_id` before relying on a result.
- Run and wait use the job exit code when reported. Timeouts return 124,
  cancelled jobs 130, and unknown outcomes or client errors 125. An error
  without a nonzero workload exit code returns 1. Inspect the status field to
  distinguish a workload returning one of these numbers from a control error.

## Services and operations

`validate`, `parse` and `compose import` work offline. Parsed [manifests](manifests.md)
can contain configured environment values. Avoid recording sensitive output.
Replace APP, WORKLOAD and NODE with names from the target environment.

```sh
orch validate -f examples/quick-start.orch
orch compose import -f examples/compose.yaml
orch apply -f examples/quick-start.orch
orch get apps
orch wait-app APP --for running --timeout 2m
orch describe app APP
orch describe workload WORKLOAD --app APP
orch logs APP --workload WORKLOAD --tail 100
orch stack history APP
orch get routes
orch get service-nodes
orch get assignments
orch get volumes
orch events
orch watch apps --interval 2s --count 5
orch hostinfo
orch describe node NODE
orch gossip members
orch raft status
orch raft members
```

Use `orch start APP`, `stop`, `restart`, `rollback`, `migrate APP --to NODE`,
`failover`, `rebalance` and `delete` to change a service. The same operations
are available under `orch stack`. Add `--workload WORKLOAD` to limit `start`,
`stop`, `restart`, `migrate`, `failover` or `rebalance` to a single workload.
For example, `orch stack migrate APP --workload WORKLOAD --to NODE` moves the
selected workload. Check persistent data placement before moving workloads.
The CLI returns a nonzero exit code for degraded service views.

`watch` prints one JSON snapshot per line. Its default resource is events,
and it continues until interrupted unless you supply a positive count.
Readiness, service waits and watch intervals accept seconds or whole minutes.
Use `orch host-dns plan` to preview local resolver changes before installation.

## Service namespaces

Use `--namespace qa`, `-n qa` or `ORCH_NAMESPACE=qa` to group service keys.
The flag takes precedence over the environment variable. Without either,
the CLI keeps original names and lists services across all namespaces.

```sh
orch -n qa parse -f examples/quick-start.orch
orch -n qa apply -f examples/quick-start.orch
orch -n qa get apps
orch -n qa watch workloads --count 2
orch -n qa logs APP --workload WORKLOAD
orch -n qa stack restart APP --workload WORKLOAD
```

Supply the original app name with the flag. For example, `db` becomes
`db.qa`, and the named volume `data` becomes `qa.data`. Host paths, mount
targets and workload names stay unchanged. Use ASCII letters, digits, hyphens
or underscores, starting with a letter or digit. An app may have multiple
dot-separated components. The namespace has one component. The complete
`APP.NAMESPACE` key can use up to 48 characters. Offline parsing and Compose
import print the qualified manifest. Omit the namespace when applying an
already qualified manifest to avoid adding it twice.

Namespaces provide logical grouping only. The server applies the same
authorization across namespaces. The CLI filters app, workload, assignment,
volume and event lists locally. Namespaced route lists display hosts ending in
`.NAMESPACE.orch` because route records omit the owning app. Omit the namespace
to see custom ingress hosts. Compute jobs and nodes remain cluster-wide.
