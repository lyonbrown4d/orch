{{#include ../crates/drivers/README.md}}

## Docker image selection

When creating a container, the Docker driver first pulls the requested
reference. If the pull fails, the driver logs a warning and uses a cached
image only when Docker can inspect that same reference. A missing cache
entry fails the deployment. The driver starts the inspected image by its
local image ID with `--pull=never`. The container label `orch.io/image-id`
and startup log record this ID. It identifies the local image configuration
and can differ from a registry manifest digest.

Pin a registry digest in `image` when all workers must deploy the same
artifact. A mutable tag can point to different cached images on offline
workers. Calling start on an already running instance leaves it untouched.
Podman keeps its own pull policy.

## Unix stop behavior

The process and Firecracker drivers send SIGTERM to the recorded process.
After ten seconds they recheck its PID, executable and start time before
sending SIGKILL. They wait up to five more seconds for exit. If termination
cannot be confirmed, stop returns an error and retains the process record
for a retry. Run the service in the foreground so the recorded PID represents
the service throughout its lifetime.

## Firecracker deployment

Provide a regular JSON file up to 1 MiB on each eligible Linux worker.
Include `boot-source.kernel_image_path`, `machine-config.vcpu_count` and
`machine-config.mem_size_mib`. The following service spec reserves enough
resources for two vCPUs and 512 MiB of guest memory.

```json
{
  "runtime": "firecracker",
  "image": "/srv/orch/vm.json",
  "cpu_millis": 2000,
  "memory_bytes": 536870912
}
```

The scheduler requires explicit CPU and memory requests. Increase them to
allow for VMM overhead. Before launching the VMM, the worker rejects any
configuration that exceeds the reservation and records the configuration
SHA-256 in its log. It passes a private copy of the validated JSON to
Firecracker so a concurrent edit cannot change the selected VM settings.

To pin the file across workers, append `@sha256:` and the 64 hexadecimal
digits from `sha256sum /srv/orch/vm.json` to the image path. A mismatch
prevents launch. The digest covers the exact JSON bytes. Provision and
verify the referenced kernel, disks and network devices separately.
