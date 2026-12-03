# Architecture

Telchar connects stock Nix clients to a fleet of executors. It handles admission, queueing, backend selection, recovery, and output validation behind Nix's remote-builder interface.

```text
stock Nix client
  │ ssh-ng / worker protocol
  ▼
OpenSSH forced-command frontend
  │ authenticated Unix socket
  ▼
Telchar daemon
  ├─ PostgreSQL coordination
  ├─ gateway Nix store
  └─ local Nix / static SSH / Nomad allocation worker
```

## Responsibilities

Nix evaluates expressions and submits build operations. Telchar does not evaluate flakes or act as a CI scheduler. Direct-store requests can require a bounded dependency graph; ordinary remote-builder requests arrive as individual builds.

The [direct-store example](../examples/direct-store/README.md) keeps evaluation on the client and outputs in the gateway store. Copy-back is a separate Nix trust boundary: clients need trusted output signatures or explicit local trusted-user authority. Optional cache-hook publication defaults to asynchronous delivery. Operators can require a bounded publication acknowledgement before client success; gateway output validation remains authoritative.

Telchar owns requester identity, quotas, fair queues, coalescing, backend execution, transfers, output validation, durable results, recovery, and bounded live logs. OpenSSH authenticates connections; PostgreSQL stores coordination state; Nix stores hold content. Infrastructure placement and autoscaling remain external. The daemon periodically snapshots durable shared-execution demand and current backend permits/readiness into [system/features gauges](metrics.md#autoscaling-signals); instrumentation does not change queueing, placement, or recovery policy.

## Process model

OpenSSH starts `telchar serve-stdio` for each connection. The frontend sends authenticated identity and relays worker-protocol bytes over a private Unix socket. It has no database or scheduling authority.

One `telchar daemon` owns scheduling, store access, backends, callbacks, and maintenance. Before becoming ready, it acquires a PostgreSQL ownership lease with an opaque token and increasing fencing generation. Database time decides expiry; a second daemon cannot acquire a current lease.

Database transport failure pauses admission and dispatch, not running work. Bounded renewal retries can reopen admission only by confirming the same token and generation before database expiry and the conservative local stop deadline. Read-only verification cannot reopen it. Ownership loss closes admission, removes IPC, joins bounded service work, and exits unsuccessfully. PostgreSQL triggers fence writes from expired generations.

This is single-active exclusion, not high availability. A standby also needs callback routing and shared or replicated store authority. See the [ownership ADR](adr/singleton-ownership-lease.md).

## Build lifecycle

1. Authenticate ingress, negotiate the protocol, and validate the request.
2. Check system, features, quotas, transfer limits, and disk reserve; make inputs valid in the gateway store.
3. Join or lead an equivalent durable shared build.
4. Admit leaders round-robin across subjects; within a subject prefer the request with the fewest running builds, FIFO on ties, then its highest-priority ready node.
5. Acquire compatible backend capacity: pin compatible trivial requests to dedicated local slots when enabled; otherwise use ordinary priority/locality selection.
6. Execute independently of requester attachment.
7. Return, validate, import, and confirm every declared output in the gateway store.
8. Record the terminal result and reply through the Nix worker protocol.

Equivalent requests share at most one active execution, identified by derivation path and admitted-specification digest. Shared states are `claimed`, `running`, `collecting`, `provisional`, `succeeded`, and `failed`; not every completion visits each intermediate state.

The first requester owns quota until completion. Followers consume no extra execution slot or backend permit. Subject admission and backend capacity are separate gates: an admitted build may wait for a permit, and a permit timeout fails it rather than rerouting it. Static SSH readiness affects fresh selection, not execution identity after dispatch.

Scheduling examines at most 256 entries per pass and retains its cursor across quota-saturated pages. Waiters share a 250 ms recheck bound. Enqueue and completion notifications wake scheduling; periodic checks cover missed notifications. Subject fairness does not promise backend FIFO order or locality.

Within a priority tier, locality first favors the backend that completed the most nodes of the same direct-store request, then ranks retained input NAR bytes attributed to their producers. Same-request completion history is process-local; it does not create new durable state or override available capacity. Scores saturate at `u64::MAX`; missing records contribute nothing and ties keep configuration order. Sizes come from the current input closure, without additional durable producer state. Backend hints remain advisory: Nomad uses soft node affinity; SSH prefers a matching ready builder with capacity. Neither can migrate accepted execution.

Producer locality adds one saturating chain-priority point below subject/request fairness. Three locality-driven bypasses force the oldest eligible work in the same request tier next; unregistered FIFO work has one-place lookahead. Hints are scoped to queued execution and rechecked against compatibility and SSH health/inventory without reserving capacity. The restart-only `producer_affinity_priority` switch defaults to enabled and controls queue and Nomad priority bonuses, not soft placement affinity or recovery identity.

### Direct-store graph execution

The session admits a bounded graph before execution and owns its readiness state
and client connection. `std::thread::scope` runs at most
`direct_store_max_concurrent_nodes` node threads per request (default `8`,
positive, restart-required); outcomes arrive over a channel and only the session
thread writes protocol responses. Node transactions retain the normal durable
shared-build, lease, retention, disk-reserve and validation lifecycle. They do not
hold a parent backend slot while waiting for prerequisites.

At graph admission, priority is the longest path from an unbuilt node to any
requested root, counting unbuilt nodes; valid outputs contribute zero. Dispatch
ready nodes by descending chain length, then derivation path. Coalesced nodes use
the highest priority of any needing request. Normal readiness requires validated prerequisite outputs. With
`direct_store_speculative_dependents = true` (default, restart-required), a
collecting or provisional producer can authorize early execution on its exact SSH
host with a free slot, or its authenticated Nomad node with an explicitly shared
node store. Complete worker closure metadata preserves admitted build identity;
worker-local input authority is separate from gateway retention. Failed prerequisites
give dependents dependency-failure results rather than executing them. An exact
ready cohort finishes cache, follower or durable-queue preparation before any of
its queued nodes are admitted, so preparation timing cannot invert chain priority.
Unrelated requests remain admissible during preparation. Cohort guards release on
all exits; unready dependencies never participate in this barrier.

An early dependent validates and imports outputs without result roots, producer
registration, hook delivery or successful client/follower completion. Its
`provisional` state persists exact prerequisite attempt links and an original
database-time deadline. Promotion requires every linked attempt to succeed;
failed prerequisites discard descendants. Path queries, NAR export, EnsurePath,
cache admission and missing-build plans fence provisional outputs. Imported
unrooted objects may be garbage-collected before promotion; backend success alone
never establishes gateway success.

Pending speculative Nomad placement is withdrawn after its placement timeout or
when prerequisites validate first. Exact-job cleanup must be confirmed before
releasing execution obligations and permits. The dependent waits for normal
readiness and scheduler readmission without the hard node constraint. This is a
placement fallback, not an infrastructure retry.

Concurrent logs use bounded `STDERR_NEXT` relay messages with
`[<derivation name>]` prefixes. Single-target, single-node protocol bytes remain
unchanged. Keep-going off returns on the first failure without waiting for running
siblings; running nodes obey disconnect policy, and independent unstarted nodes
continue only when `direct_store_continue_after_failure` and `detach-and-finish`
allow it. Exactly one response is sent; an early reply closes the connection.

The longest-chain and per-request slot-sharing ideas are adapted from
[Mic92's nix-grpc-store](https://github.com/Mic92/nix-grpc-store),
[`docs/farm.md`](https://github.com/Mic92/nix-grpc-store/blob/main/docs/farm.md)
(MIT). Telchar retains its own subject fairness, bounded protocol, durable node
lifecycle and exact-target recovery; this is not a farm scheduler transplant.

Disconnect policy is operator-owned:

- `detach-and-finish` (default): admitted work continues.
- `cancel-running`: cancel and reap the owned execution. Queued node admission
  observes cancellation without waiting for subject capacity. Backend permit
  acquisition remains bounded by its configured timeout; cancellation is checked
  before and after acquisition, before dispatch.

A later equivalent request can join work or reuse outputs, but cannot resume the disconnected byte stream or replay logs. Optional [attempt-log archives](operations.md#stores-and-retention) are separate from live client delivery; PostgreSQL holds only their metadata and references.

Ordinary build failures retain the bounded Nix status and message, not logs. Attached requesters receive failed `BuildResult` responses and can keep using the connection. Transport, callback, validation, and infrastructure faults remain execution errors. Failed shared builds are terminal; a later request may create replacement work after checking outputs. Nomad separately supports [opt-in infrastructure retries](nomad.md), disabled by default.

## Durable state and recovery

PostgreSQL holds bounded request identity, attachments, build specifications, attempts, backend identity, transfer progress, and results—not NAR bodies, credentials, capabilities, signatures, or logs.

Recovery resolves exact prerequisite attempts and original speculative deadlines
before inspecting dependent outputs. Unresolved prerequisites keep dependents
nonterminal; failed or expired prerequisites prevent promotion. Otherwise recovery
checks exact expected gateway outputs first. Valid outputs win regardless of the prior transient state. Otherwise it follows persisted execution identity:

- **Local:** output-only recovery; missing outputs fail.
- **Static SSH:** reconnect only to the exact target; import and validate every expected output.
- **Nomad:** adopt only the persisted backend name and deterministic job identity. Do not change that name's endpoint or namespace while work is in flight.

Backends are interchangeable only before dispatch. Recovery never migrates active work or blindly resubmits it. Direct-store graph readiness, priorities, and unstarted nodes are process-local: restart recovers running nodes through the same durable identities but drops unstarted nodes. Resubmission reconstructs the graph and priorities and joins or reuses existing work; no migration or retry mechanism is added.

## Gateway store

The gateway store is authoritative for inputs, outputs, retention, and recovery. Production I/O uses typed worker-protocol operations, not the Nix C++ ABI or shell import commands.

Import validation:

1. Parse a bounded NAR and compute its hash and size.
2. Compare with independently declared metadata.
3. Validate path, references, deriver, and supported content address.
4. Require non-self references to exist in the gateway store.
5. Stream normalized metadata and NAR through `AddToStoreNar`.
6. Query registration and compare metadata. The deriver is exempt: Nix keeps the first registration's deriver, and several derivations can produce one path, including cross-platform fixed outputs.

Malformed data, mismatches, missing references, interruption, or daemon failure fail the import. Transfers use bounded memory. Leases and GC roots protect paths needed by requests, executions, transfers, or output retention; Nix GC deletes eligible paths.

Input-addressed validation establishes transport/store consistency with a trusted executor, not proof of honest execution. Fixed-output validation also checks the admitted content-address method, algorithm, and digest.

After leadership and subject admission, gateway `EnsurePath` substitution can satisfy expected outputs without backend capacity. Hits use the same validation and retention path; misses execute normally.

With a post-build hook configured, each durable success records an attempt-scoped delivery obligation and immutable output set. A bounded worker claims delivery across restarts, retries with capped backoff, and protects pending outputs with dedicated roots. Delivery is at least once. Optional `post_build_hook.wait` gates client-facing success on that same outbox acknowledgement, shared by followers; it does not reverse durable execution success or gateway output validation. Timeout and publication failure use operator-selected warning or failed response policy. The acknowledged-publication design references Mic92's [nix-grpc-store](https://github.com/Mic92/nix-grpc-store/blob/master/src/daemon/push.hh) (MIT).

## Trivial-local dispatch

The admitted `BuildRequest` carries the validated builder and environment from
either stored derivations or worker requests. Classification recognizes a
`builtin:` builder (reason `builtin`), otherwise `preferLocalBuild = "1"` or JSON
boolean `preferLocalBuild: true` in Nix’s `__json` environment field for
`__structuredAttrs` derivations (reason `preferLocalBuild`). Required features in
that field are validated with the same bounds as ordinary environment features. Builtin admission remains unchanged: only fixed-output
`builtin:fetchurl` is supported. Classification never changes the semantic build
identity or grants new builder compatibility.

`backends.local.trivial_only = true` excludes that local target from every ordinary
selector and reservation, including fallback when remote capacity is busy or
unready. The full target inventory remains available to admission and exact
recovery capability lookup. This restart-required option defaults to false and
requires trivial-local routing enabled.

With `route_trivial_local` enabled (default), configuration must name the local
backend explicitly. A compatible trivial build reserves from a separate pool of
`local_trivial_slots` (default four), using that same backend identity. This bypasses
remote priority and locality and never spills when full. Ordinary local occupancy
does not consume trivial slots, nor vice versa. Incompatible trivial requests and
nontrivial requests retain ordinary routing; explicit opt-out preserves the prior
policy. System/feature compatibility is the same predicate used by ordinary
routing. Runtime reload retains both pools' occupancy; these settings themselves
are restart-required.

Provisional selection is request-aware too, so a compatible trivial build never
passes through remote resource-profile selection. The final permit's target is
persisted before backend dispatch. Subject quotas, coalescing, output validation and exact local
output-only recovery are unchanged; followers do not reserve another slot.

## Backends

### Worker input source policy

Static SSH and Nomad default to `input_source = "gateway"`: only invalid worker
inputs are uploaded. Opt-in `substituters` changes byte source, not admitted-path
authority. Query worker validity, request substitution of missing admitted paths
through its configured daemon, recheck validity without substitution, and supply
all remaining paths from the gateway. The substitution attempt defaults to a
60-second deadline; errors/expiry discard the uncertain connection and fall back,
not fail for an input already available at the gateway. No execution retry,
scheduler change, client protocol change or migration is involved.

The gateway retains its full admitted closure. Cache contents never expand the
manifest or change hashes, references, transfer bounds, or output validation.
Preexisting valid paths are excluded from source counters; supplied paths count
admitted uncompressed NAR sizes. SSH counts in the gateway, Nomad in its worker.
Worker substitution is distinct from gateway expected-output `EnsurePath`.
See [operations](operations.md#worker-input-sources) for inheritance, timeout and
worker-daemon setup and [compatibility](compatibility.md#worker-input-sources)
for supported boundaries. This uses stock Nix's builder-substitution mechanism.

Bulk SSH uploads, authenticated connection reuse and independent per-NAR Nomad
compression preserve existing validation and transfer limits; see
[SSH operations](operations.md#static-ssh-readiness) and
[Nomad compression](nomad.md#per-nar-transfer-compression).
Transfer design investigation was informed by Mic92's MIT-licensed
[nix-grpc-store latency analysis](https://github.com/Mic92/nix-grpc-store/blob/576c2ad06b765c62b5a7650dbc8392ca757f6985/docs/latency.md)
and [protocol](https://github.com/Mic92/nix-grpc-store/blob/576c2ad06b765c62b5a7650dbc8392ca757f6985/proto/nix_remote.proto),
Copyright (c) 2026 Jörg Thalheim; no code was copied.

### Local

Sends `BuildDerivation` to the configured gateway-side Nix daemon, with connection-bound cancellation.

### Static SSH

Uses an operator-configured destination, identity, and pinned host-key file. Recovery remains bound to that target.

### Nomad

Persists a deterministic batch-job identity before monitoring. The allocation worker authenticates its callback, resolves inputs, builds through its Nix store, streams logs, and returns exact outputs.

Callbacks use WebSocket subprotocol `telchar-nomad-transfer-v1` and typed TLNW messages, authenticated by workload identity or HMAC capability. Telchar listens in plaintext; public `wss://` needs operator-owned TLS termination. See [Nomad](nomad.md).

## Security boundary

Clients, executors, their Nix daemons, PostgreSQL, and the gateway host share one trusted organizational store domain. Knowing a store path can allow querying it; path secrecy is not authorization.

Authenticated clients are trusted to upload inputs, including input-addressed paths built locally. Telchar checks NAR hashes, sizes, references, and registration, but those checks do not prove that an uploaded input-addressed path was built from its claimed derivation. Another client can reuse it from the shared store.

Upload signatures are carried through to Nix, but the production importer explicitly disables signature checking (`store/promotion.rs`, `GatewayStorePromotionBackend::promote`). There is no upload-signature enforcement setting today; enabling the daemon's normal signature policy does not override this import flag. A signature gate could restrict uploads to approved signing keys, but would require implementation and qualification. Trusting developer keys would establish attribution, not proof of an honest build; trusting a cache key also trusts everyone who can publish under it. Do not assume rejecting an upload would make stock Nix rebuild it automatically.

Build payloads still require Nix sandboxing. Client bytes cannot choose infrastructure, credentials, stores, quotas, cache policy, or deployment settings. SSH ingress exposes no shell, PTY, forwarding, or arbitrary commands. Secrets belong in protected files or deployment secret delivery, never inline generated Nix configuration.

Hostile multi-tenancy requires a separate design for stores, authorization, caches, logs, backends, and recovery.

## Protocol boundary

`nix-worker-protocol` owns bounded wire I/O, negotiation, typed operations, activities/errors, results, fixtures, property tests, and fuzzing. It may emit `tracing`, but owns no Telchar identity, scheduling, persistence, backend, configuration, or exporter policy. Telchar depends on it, never the reverse.

Unsupported operations fail closed: Nix's protocol has no generic envelope for safely skipping arbitrary messages. A matching version number is not compatibility evidence; typed coverage and real-Nix fixtures are required.

## Synchronous output processing

The optional `output_hook` is an operator-owned, bounded command gate, separate
from asynchronous `post_build_hook` publication. Newly completed owned attempts,
including substitution and restart recovery, invoke it after authoritative
gateway validation/import and prerequisite success, but before durable success
or shared/client completion. Command failure fails the attempt and prevents
publication. Followers and already durable cached successes do not invoke it.
Recovery can replay a successful command after a crash before the success
transaction: hooks must be idempotent, not exactly-once. Enabling a signing
script is not retroactive signing or client-upload verification. See
[output-hook configuration and limits](operations.md#synchronous-output-hook).

## Non-goals

Telchar does not replace client daemons, run CI pipelines or arbitrary jobs, provision compute, autoscale, provide a binary cache or log service, expose interactive shells, migrate active builds, offer generic retries, schedule active/active, isolate hostile tenants, or terminate TLS.

See the [roadmap](roadmap.md) for proposals.

### Gateway output-substitution policy

Before dispatching an admitted build, the gateway reuses locally valid outputs.
For missing outputs, `output_substitution` selects force-on (default), recipe
`allowSubstitutes` passthrough or force-off for gateway and executor output
substitution. Execution policy is persisted once per exact attempt, outside recipe
identity. Executors prepare and retain inputs before applying build-connection
options; force-off never implicitly fetches late missing inputs. Worker input
sources and cache trust remain unchanged. Normal output validation and completion gates
apply regardless of the source. During stored-graph loading, selected missing dependency outputs are checked in bounded native cache batches before expanding their producers. Cache hits prune build-only ancestors only after rooting and fresh registration, provisional-state and content checks; misses retain the branch. See [operations](operations.md#gateway-pre-build-output-substitution).

### Optional original derivation history

Admitted nodes retain genuine original bytes independently of the serialized
BuildRequest: transient stored-graph capture is passed to the node, not equality
or identity hashing. Worker requests may use a bounded local read; no ATerm is
reconstructed. Best-effort write-once metadata is a nullable LZ4 bytea on the
existing shared-build row, keyed by path and exact request digest. Failed auxiliary
capture does not weaken primary database ownership or build fences. The existing
node archive/discard lifecycle owns deletion; no submission/global blob store or
cache-pruned dependency history is added. Snapshots use the configurable
`history_retention.maximum_snapshot_bytes` bound (64 MiB default) before deletion.
