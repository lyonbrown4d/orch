# orch

This repository contains a Rust workspace. The executables live in apps/cli, apps/server, apps/lsp and apps/vpn. Shared libraries live in crates. See README.md for the architecture and docs/migration.md for the Go baseline.

## Local checks

- Format with `cargo fmt --all` and inspect `cargo clippy --locked --workspace --all-targets`.
- Run `cargo test --locked --workspace` and `cargo build --locked --workspace --bins`.
- Use `pwsh -NoProfile -File scripts/rust-smoke.ps1 -BinDir target/debug -Cluster` for temporary loopback integration checks. Use `-ComputeOnly -Native` to exercise MXC on a supported host.
- Container, VPN, host DNS, package installation and live cluster checks require the corresponding authorized environment.

## Design boundaries

Keep service administration separate from job submission and worker leases. Keep Compute execution behind the native sandbox. Preserve Raft compare-and-swap checks before side effects and the local volume placement guards. Keep CLI help, OpenAPI, examples and tests aligned when changing an API or manifest field.
