# Split RustDesk containers: deployment and verification

This example is opt-in. The high-nofile profile is not a sizing recommendation
and does not preallocate file handles or fix leaks. Choose ceilings and alerting
for measured concurrency, memory and relay bandwidth. The kernel's
`fs.nr_open` caps the per-process limit, and `fs.file-max` is system-wide.
The optional [host profile](../docker/examples/99-rustdesk-high-nofile.conf)
and [split-service example](../docker/examples/split-host-high-nofile.yml)
set both layers to 16,777,216 only where the operator explicitly wants that.

Apply sysctl configuration through the host's established persistent mechanism
and check for later overrides. Per-process `prlimit` is a temporary mitigation;
existing Docker containers do not acquire a new `ulimits` setting from a
configuration edit or an ordinary restart. Recreate only the intended
container with the new limit, preserving its exact existing mounts, credentials,
entry point, network and restart policy. Preserve an exact-image rollback.
No host restart is required to apply new limits.

When bypassing the image's s6 entry point, use `RELAY_SERVERS` or the hbbs
`--relay-servers` option, not the s6-only `RELAY` wrapper variable. The
advertised native relay must be reachable on its native port (normally TCP
21117); an HTTP-only reverse proxy or CDN endpoint is not interchangeable.
Route browser signaling and browser relay to the same intended server
deployment. Keep separate native and browser addresses if their network paths
differ.

After a rolling replacement, verify each role's real local WebSocket health
check, effective per-process nofile limit, the public WebSocket Upgrade routes
and API, and the actual advertised relay address. Use an approved test device to
measure from rendezvous to relay pairing and first frame; HTTP 101 is only a
handshake. Watch per-process FD count, `CLOSE_WAIT` and `EMFILE` after
disconnects before retiring rollback containers. Do not prune or delete data
volumes as part of this rolling procedure.
