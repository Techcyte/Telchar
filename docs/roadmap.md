# Roadmap

Ranked proposals, not release promises. Telchar remains a build gateway, not a CI platform, infrastructure provisioner, cache service, or log product. Bounded [log archives](operations.md#stores-and-retention) are already available; client log replay is not.

## Near term

### Broaden Nix compatibility

Test more pinned Nix/Lix releases and extend Lix beyond local execution. Qualify each client/backend combination separately; stock Nix already has local, OCI, static SSH, and Nomad gateway coverage.

## Later

### Active/passive availability

A standby needs leadership epochs, fencing, callback routing, recovery handoff, and shared or replicated store authority. Two daemons are not HA; a durable store sidecar alone cannot provide leadership or callback failover.

### Narrow pre-execution retries

Retry only when execution provably never started. Transport failure is insufficient evidence; no blind resubmission or generic retry count.

### Durable client reattachment

Exact session resumption needs authentication-bound authority, durable cursors, bounded event storage, expiry, and restart semantics. Equivalent requests can already join or reuse shared work.

### Administrative cancellation

Extend read-only inspection only after defining owner/follower authority, collection races, audit records, backend limitations, and replacement semantics.

### Floating content-addressed derivations

Require primary Nix evidence and real fixtures for identity, realization, transfer, validation, and results. Fixed-output support is not sufficient.

### Reproducible-build provenance

Independent rebuilds and signed provenance need a trust model, policy/quorum, key custody, replay protection, retention, and disagreement handling. Output validation alone provides neither.

### Scheduler-neutral workers and Kubernetes backend

Extract a scheduler-neutral worker when adding Kubernetes, not before. Share callback transport, transfers, Nix execution, logs, and results; keep workload identity scheduler-specific. Prefer one binary/image with identity adapters, also usable by a constrained Lambda backend. The current Nomad environment/authentication contract is not portable.

Kubernetes must track exact Jobs/Pods, bind callbacks to namespace/workload/Pod/container/build identity, and validate projected tokens against issuer, JWKS, and audience policy. Preserve exact-target recovery without resubmission. Networking, TLS, daemon/store topology, resources, placement, and cleanup remain operator policy. Publish a generic image only after separate Nomad and Kubernetes identity/recovery qualification.

### Constrained AWS Lambda backend

Low priority. Admit only workloads within explicit duration, memory, and ephemeral-storage limits. Reuse the generic worker with a runtime adapter, exact invocation/build identity, no automatic invocation retries, and explicit handling of timeout or unknown execution state.

Put the immutable Nix bootstrap closure in the image/layer; execute in an invocation-private writable store. EFS/object storage can retain cache/archive data, but a layer is not writable state. A shared EFS Nix store needs primary support evidence and concurrent build, locking, GC, interruption, and corruption tests. Warm environments/daemons are optimizations, not durable authority.

Add Batch or another scheduler only for a real fleet, with persisted execution identity, operator credentials, bounded control-plane calls, and exact recovery.

### Nomad hardware device reservations

Add bounded, allowlisted device requests for a real workload. Node-class placement does not reserve hardware: require Nomad task `Devices`, telemetry, and scheduling/oversubscription tests.

### Soak and load qualification

Measure queues, duplicate fan-in, transfers, callbacks, PostgreSQL pressure, restart storms, cleanup, and multi-day execution without weakening limits. The 1,000-follower coalescing test does not qualify 1,000 unique database-backed sessions or 700 concurrent backend executions.

### High-concurrency client runtime

Revisit blocking processes/threads if deployment approaches 1,000 attached clients. Measure RSS, processes/threads, FDs, database pressure, wakeups, and shutdown before choosing async. Keep blocking store/SSH/database operations bounded and preserve authenticated ingress, durable state, permits, and recovery.

### Extract `nix-worker-protocol`

Wait for another consumer or separate release cadence. Preserve fixtures, fuzzing, bounds, protocol evidence, and independence from Telchar policy.

### Hostile multi-tenant isolation

Requires separate stores/namespaces, path authorization, cache/log/backend/recovery isolation, and side-channel review—not just database changes.

## Permanent exclusions

Unless the product boundary changes:

- No active/active scheduling or provider provisioning.
- No owned binary cache, Redis/object-storage log service, or alternative durable database.
- No generic automatic retries, interactive shells, or arbitrary jobs.
- No native TLS termination; operators own public HTTPS/WSS proxies.
