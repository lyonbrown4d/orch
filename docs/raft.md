{{#include ../crates/consensus/README.md}}

When [replicated snapshot storage](storage.md) is enabled, back up its data
alongside the control plane. Raft holds references to the external blobs.
Restoring Raft alone cannot recover their contents.

See [Discovery](discovery.md) for seed-based admission of approved candidates.
