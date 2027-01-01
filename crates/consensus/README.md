# orch control-plane storage

The standalone profile stores a single-voter OpenRaft state machine at
`<dir>/control.redb`. It requires no peer port or database daemon.
Use a separate, access-controlled directory per controller. A directory
cannot switch between standalone and clustered modes or between node IDs.
Old Dragonboat files are not imported.

## Three local controllers

Pass a separate JSON file to each `orch-server --raft <file>`. The following
template is for the first controller. Replace the token placeholder with
the same randomly generated, unique peer secret on all three controllers.
Keep the JSON outside any uploaded workspace.

```json
{
  "dir": "control-1",
  "id": 1,
  "bootstrap": true,
  "token": "<replace-me>",
  "peers": {
    "1": "127.0.0.1:17451",
    "2": "127.0.0.1:17452",
    "3": "127.0.0.1:17453"
  }
}
```

Give the other two controllers unique IDs, storage directories and API
addresses. Set `bootstrap` to false on both. Start those two first, then
start the designated bootstrapper. On fresh storage, the lowest ID may
initialize all peers in its address book as voters. Set bootstrap to false
on future restarts. Never bootstrap fresh storage into a running cluster.
API forwarding requires a separate mapping from controller IDs to API URLs.

The Raft listener uses authenticated HTTP and does **not** inherit HTTP API
TLS settings. Use only loopback or an isolated, encrypted network with
firewall rules restricted to controllers. Use at least 32 random printable
non-space ASCII characters for the peer token. This credential authorizes
replication of the entire control-plane state, including workload metadata.

## Operating the store

- Writes and linearizable reads go to the elected leader. A timed-out write
  might already be committed. Re-read the key before retrying an operation.
- Losing the majority blocks linearizable reads and writes. Stale routing
  data remains available through the local-only read path.
- To add a voter, configure its ID and address on all nodes first, restarting
  one at a time while preserving quorum. Start the new node with bootstrap
  off. Ask the leader to add the voter. It replicates to a learner before
  promoting it via joint consensus.
- To remove a voter, commit the membership change while quorum is available.
  Confirm the new membership before shutting down the removed node or
  trimming the peer maps. Editing a peer map alone does not change voters.
- Never copy live database files or run another process against the same
  directory. Database transactions include the applied index and membership.
  Control-plane snapshots carry no external workload volumes.
