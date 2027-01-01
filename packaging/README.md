# Installing orch

Unpack the native archive for your OS and CPU, verify its SHA256SUMS entry, and put the binaries on PATH. The four executables are orch, orch-server, orch-lsp and orch-vpn. The latter uses the operating system's WireGuard tools. Run `orch --help` and `orch-server --help` to see the installed options.

Set ORCH_TOKEN to a unique randomly generated secret with at least 32 characters in both client and server environments. Keep the API bound to loopback unless a trusted transport is configured. Run `orch-server --bind 127.0.0.1:17443 --data-dir ./orch-state` in a new directory. In another terminal use `orch --json diagnostics`. Keep the previous Go data directory separate.

On Linux, install the package matching the distro and architecture with the system package manager. Debian and RPM builds use glibc and OpenSSL 3. APK builds use Alpine's musl toolchain. Package installation does not start a service or change DNS settings. For systemd, set ORCH_TOKEN in the root-only /etc/orch/env file before running `systemctl enable --now orch-server`. The unit binds to loopback, runs with a dynamic user and stores state in /var/lib/orch-rs. It intentionally has no access to a host container socket. Run a separate, appropriately authorized service worker for such operations. Configure your own supervisor on non-systemd hosts. Use a separate data backup before upgrading.

## Native execution requirements

The control plane and submitting CLI can run without local sandbox support. Workers need a compatible host, a suitable toolchain and prepared inputs. For Linux MXC, check unprivileged user namespaces and Bubblewrap. Network-enabled policies can require additional host tools. Windows requires enabled PSEC on supported Windows 11 builds. macOS uses Seatbelt on macOS 15+. Windows release builds in these workflows set MXC_TELEMETRY_COMPONENT_PATH to an empty value to disable MXC diagnostic routing at compile time. See the [MXC policy](https://github.com/microsoft/mxc/blob/v1.3.0/docs/telemetry.md) when building with custom settings.

## Release engineering

Use a clean checkout with Git, rustup, the pinned Rust toolchain, Python 3 and an optional Task runner. Keep Cargo.lock under version control. The local archive commands are `cargo build --locked --workspace --bins --release`, `python packaging/smoke.py target/release` and `python packaging/archive.py snapshot`. On Linux, use `bash packaging/package.sh 0.1.0` for DEB and RPM. The APK command is `bash packaging/package.sh 0.1.0 apk`. It builds a separate native musl executable set in Docker and verifies the CLI and server load before creating the package. Both package paths require Docker on the builder.

The Dockerfile builds a non-root control-plane image. Set distinct ORCH_TOKEN and ORCH_ADMIN_TOKEN secrets. Its non-loopback listener requires ORCH_TLS_CERT and ORCH_TLS_KEY pointing to mounted, readable PEM files. Mount persistent storage at /var/lib/orch writable by UID 10001 and publish the API to a trusted interface only. The image excludes container sockets and privileged sandbox setup.

The release workflow sets ORCH_BUILD_VERSION (tag without the initial v), ORCH_BUILD_COMMIT (full Git SHA) and ORCH_BUILD_DATE (UTC timestamp) once for all targets. It verifies the CLI and diagnostics against those values after extracting the archive and after installing each Linux package in a disposable container. To reproduce the metadata checks, set all three variables before compiling, leave them set and run `python packaging/smoke.py target/release --release`. For an archive with the book, use Python 3.13 and `python packaging/smoke.py --archive dist --release` with one matching archive in dist.

The draft contains only six native archives, six Linux packages and SHA256SUMS. Other CI outputs, including the separate handbook and benchmark report, stay attached to the workflow run. Validate signatures and any additional platform distribution requirements before publication.
