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
candidates whose ID and Raft address both match the configured peer map. It
attempts one promotion per reconciliation interval. Raft performs the actual
membership change. This setting does not bootstrap a new cluster. Before
manually removing a live voter, disable automatic promotion or take that
candidate offline, or it may be promoted again.

The group key authenticates the group, not each individual member. Keep each
group within a single trust boundary. Rotate keys by reconfiguring all peers
together. Use separate credentials and access controls for ingestion, Raft,
and administrative HTTP requests.
