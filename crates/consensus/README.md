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
Use `--raft-controller ID=URL` for the initial API routes. New controller
origins can be recorded at admission time.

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
- To add a voter online, start the new controller without bootstrapping and
  authorize its ID and endpoint on the leader. See the procedure below.
- To remove a voter, commit the membership change while quorum is available.
  Confirm the new membership before shutting down the removed node or
  trimming the peer maps. Editing a peer map alone does not change voters.
- Never copy live database files or run another process against the same
  directory. Database transactions include the applied index and membership.
  Control-plane snapshots carry no external workload volumes.

## Grow a live cluster

Start the first controller with a Raft listener, even if its only initial
peer is itself. A standalone store has no Raft listener and cannot be
converted in place. Start each new controller with a unique ID, a fresh
directory, the same cluster token, `bootstrap: false` and at least its own
ID and reachable socket in `peers`. Existing controllers keep running.
Provide a public API origin for the initial leader via `--public-url` or
`--raft-controller`. Use `--allow-remote` on all controllers for non-loopback
Raft addresses and keep the replication network private and encrypted.

Run the following commands with an administrator credential, adjusting
addresses to the endpoints you have verified. Each controller's API and
Raft listener have different ports.

```sh
orch raft add-voter 2 --address 127.0.0.1:17452 --api-url http://127.0.0.1:17442
orch raft members
orch raft add-voter 3 --address 127.0.0.1:17453 --api-url http://127.0.0.1:17443
orch raft status
```

The leader commits the trusted directory before adding a learner. OpenRaft
replicates the log to that learner and promotes it through joint consensus.
Use `--authorize-only` to register a candidate for a later `orch raft add-voter
ID` or a matching discovery announcement. An ID and its Raft socket are
pinned together. Use a fresh ID and socket when replacing a controller.
Configured API routes take precedence over replicated routes. Supply an
API URL when the new ID has no static route so that followers can forward
requests if that controller wins an election.

Inspect the `details` array after a timeout. A role of `authorized` indicates
an approved candidate, `learner` indicates replication is in progress and
`voter` indicates participation in elections. A leader reports the last
matched index when known. The top-level `members` list contains voter IDs.
The term, last log index, applied index, snapshot and time since quorum
acknowledgement describe local state. Use `orch ready` for a quorum check.

Retry promotion by ID after restoring connectivity. To cancel a pending
approval or retire a member, use `orch raft remove-voter ID`. Removal first
revokes automatic admission, then removes the learner or voter. If interrupted,
retry removal while the cluster still has quorum. Two voters require both
controllers to be available, so complete the third admission promptly.
