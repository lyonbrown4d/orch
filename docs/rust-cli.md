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
orch jobs --json --limit 50
orch get jobs --after LAST_JOB_ID --limit 50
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
- Job lists default to 100 records, newest first. Page sizes range from 1 to 500.
  Records, artifacts, logs and idempotency keys expire 30 days after completion.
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

### Incremental uploads

By default `orch run` asks the controller which file contents it already has
using `POST /api/v1/jobs/missing`. It sends the full file manifest and only
missing content to `POST /api/v1/jobs/delta`. Files with identical bytes share
a single upload. If the controller evicts a blob between requests and returns
HTTP 412, the CLI retries the delta once with every blob and the same
idempotency key. Both attempts use the original snapshot. The CLI checks the
returned snapshot ID before reporting success.

Use `--no-cache` for a single, full upload to `POST /api/v1/jobs`. This can
help when comparing transfer sizes or submitting to an older controller.
This flag affects the CLI upload only. A worker still reuses verified blobs
and provisions private dependency copies for each attempt.

```sh
orch run --detach --json -- cargo test --offline
orch run --detach --json --no-cache -- cargo test --offline
```

Detached JSON includes these client-side measurements for the submission.

| Field | Meaning |
| --- | --- |
| `snapshot_cache_hits` | Unique file digests available at lookup time. Zero with `--no-cache`. |
| `snapshot_cache_misses` | Unique digests missing at lookup time. All unique digests with `--no-cache`. |
| `uploaded_bytes` | Raw file bytes sent across attempts, before Base64 encoding. Full uploads include repeated files. |
| `submit_body_bytes` | Combined JSON request body sizes, including the lookup and any retry. Excludes HTTP headers and responses. |

### Worker lifecycle

The first worker heartbeat authorizes a reserved job to run. A disconnected
running job becomes `unknown` and retains its allocation until the original
attempt reports back. If the Worker has been permanently lost, first verify
that execution has ended. An administrator can then use
`orch confirm-stopped JOB_ID --node NAME --reason "host retired" --confirmed`.
This records the reason and releases the reservation. The result remains unknown.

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
are available under `orch stack`. Repeat `--workload` to limit `start`, `stop`,
`restart`, `migrate`, `failover` or `rebalance` to a set of workloads.

```sh
orch stack migrate shop --workload api --workload web --to node-b
```

The server checks the entire selection and commits one plan before stopping
dependents and then their dependencies. Startup follows dependency order.
Repeated names count once. The HTTP equivalent is a POST to
`/api/v1/apps/shop/migrate` with
`{"workloads":["api","web"],"target":"node-b"}`.
Omit `workloads` for an app-wide operation. Empty arrays are rejected.
Failover accepts only failed workloads and returns an error when none failed.
Check persistent data placement before moving workloads. A runtime failure
after the plan is committed can leave some workloads pending reconciliation.
The CLI returns a nonzero exit code for degraded service views.

`watch` prints one JSON snapshot per line. Its default resource is events,
and it continues until interrupted unless you supply a positive count.
Readiness, service waits and watch intervals accept seconds or whole minutes.
Use `orch host-dns plan` to preview local resolver changes before installation.

## Replicated snapshot volumes

With [snapshot storage](storage.md) enabled, administrators can store a
directory and retrieve a retained version into a new directory. These
volumes are cluster-wide. Use `orch get volumes` to inspect service mounts.

```sh
orch storage status
orch storage reconcile
orch volume list
orch volume push demo --source ./export --expected-version 0 --retain 5
orch volume pull demo --output ./restored
```

Use zero only for creation. For an update, pass the latest version returned
by `list` or `push`. Each push keeps the newest 1–64 versions, default 5.
Use `pull --version N` to select an older one. The command
`orch volume delete demo --expected-version N` removes all retained versions
when N is current. Recreating the name continues the version sequence.

## Service namespaces

Use `--namespace qa`, `-n qa` or `ORCH_NAMESPACE=qa` to group service keys.
The flag takes precedence over the environment variable. Without either,
individual operations use the `default` namespace and lists span all namespaces.

```sh
orch -n qa parse -f examples/quick-start.orch
orch -n qa apply -f examples/quick-start.orch
orch -n qa get apps
orch -n qa watch workloads --count 2
orch -n qa logs APP --workload WORKLOAD
orch -n qa stack restart APP --workload WORKLOAD
```

Supply the original app name with the flag. HTTP clients pass the namespace
separately, for example `GET /api/v1/apps/db?namespace=qa`. The server returns
`name` and `namespace` separately and scopes ordinary named volumes to the app.
Offline parsing and Compose import preserve manifest names. Select the
namespace again when applying the resulting manifest.

Each label starts with an ASCII letter or digit and may contain letters,
digits, hyphens or underscores. The namespace has one label of up to 46
characters. The app can contain several labels separated by dots.
The combined DNS key has a 48-character limit. With the default DNS zone,
workload `pg` in app `db` in namespace `qa` uses `pg.db.qa.orch`.
In the default namespace, a single-label app uses `pg.db.orch`, while a
dotted app named `db.qa` uses `pg.db.qa.default.orch`. The two applications
remain distinct when you apply, inspect or delete them.

Namespaces provide logical grouping only. The server applies the same
authorization across namespaces. It filters apps, workloads, assignments,
volumes, events and routes by ownership, including custom ingress hosts.
Compute jobs and nodes remain cluster-wide.
