# orch-discovery

This crate maintains a **local**, advisory view of peers on a private LAN using
[Foca SWIM](https://docs.rs/foca/2.0.0/foca/). It runs independently from the
Raft RPC listener. A lost UDP packet cannot by itself remove a service, change
an assignment or evict a voter.

Configure a unique node name and UDP endpoint on every controller. A wildcard
bind needs a concrete, reachable advertised IP and port. Supply at least one
reachable seed for each joining node. Every five seconds the controller
re-announces itself to its seeds, so an unavailable seed can start later.
Use a dedicated random 32-byte UTF-8 secret shared only by this discovery
group. Keep it out of the command line and version control. Packets use
XChaCha20-Poly1305 and an authenticated timestamp. Keep host clocks aligned
within 30 seconds. The replay cache is memory-only and resets on restart.

The discovery view includes each node's name, numeric Raft ID, generation,
gossip, API and Raft endpoints, build version and local health assessment.
Numeric Raft IDs can overlap between standalone deployments. Do not mix
independent clusters in one discovery group.

## Joining voters

Automatic promotion is opt-in. The current Raft leader considers only alive
candidates whose ID and Raft address both match an approved peer. The
initial peer map supplies static approvals. Administrators can also approve
a new endpoint on the running cluster with the following command.

```sh
orch raft add-voter 4 --address 127.0.0.1:17454 --api-url http://127.0.0.1:17444 --authorize-only
```

Start the new controller without bootstrapping, with its own Raft socket and
a seed. With `--gossip-auto-join` enabled the leader checks the approved
address under the membership lock and attempts one promotion per interval.
The API origin used for forwarding comes from the administrator. Discovery
metadata cannot register a new route or change an existing one. When automatic
promotion is disabled, run `orch raft add-voter 4` after the controller starts.
Use `orch raft remove-voter 4` to revoke approval and remove any learner or
voter. Further announcements cannot restore the approval.

The group key authenticates the group, not each individual member. Keep each
group within a single trust boundary. Rotate keys by reconfiguring all peers
together. Use separate credentials and access controls for ingestion, Raft,
and administrative HTTP requests.
