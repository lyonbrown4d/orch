# orch

This repository contains a Rust workspace. The executables live in apps/cli, apps/server, apps/lsp and apps/vpn. Shared libraries live in crates. See README.md for the architecture and docs/migration.md for the Go baseline.

## Rust implementation rules

- Keep every Rust source file at **300 physical lines or fewer after rustfmt**. Count comments, blank lines, tests, examples, build scripts and platform-specific code. A final line without a newline still counts.
- When a file grows beyond the limit, separate responsibilities into named modules. Keep the public entry point small, give each module a coherent job, and expose only the items that callers need. Split long functions around domain operations and keep related tests with the owning module.
- Do not squeeze code onto fewer lines, remove useful comments, skip formatting, use numbered fragments or concatenate source with `include!` to pass the limit.
- Before implementing general-purpose functionality, check the existing workspace dependencies and the standard library. Prefer reusing a maintained, compatible third-party crate to writing a custom implementation. Check license, platform support, dependency weight and relevant security or maintenance concerns. Use minimal features and update Cargo.lock. Keep test-only tools in dev-dependencies.
- Explain significant new dependencies or the reason for custom infrastructure in the change description. Keep orch-specific scheduling and safety policies explicit.

## Local checks

- Format with `cargo fmt --all` and inspect `cargo clippy --locked --workspace --all-targets`.
- Check the file limit with `cargo test --locked -p orch-quality` or `task lint:rust-size`. The workspace test suite and `task lint` include this check.
- Run `cargo test --locked --workspace` and `cargo build --locked --workspace --bins`.
- Use `pwsh -NoProfile -File scripts/rust-smoke.ps1 -BinDir target/debug -Cluster` for temporary loopback integration checks. Use `-ComputeOnly -Native` to exercise MXC on a supported host.
- Container, VPN, host DNS, package installation and live cluster checks require the corresponding authorized environment.

## Design boundaries

Keep service administration separate from job submission and worker leases. Keep Compute execution behind the native sandbox. Preserve Raft compare-and-swap checks before side effects and the local volume placement guards. Keep CLI help, OpenAPI, examples and tests aligned when changing an API or manifest field.
