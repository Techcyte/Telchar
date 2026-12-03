# Nix compatibility

A matching worker-protocol version is not enough. Support requires executable coverage of the complete client or daemon build flow.

## Verified client

The release suite uses stock Nix and Lix from pinned nixpkgs (`flake.lock`) on `x86_64-linux`. Both exercise `ssh-ng` ingress and local builds: classic input-addressed, flat and recursive SHA-256 fixed-output, and wrong-hash failure. The Nix fixture asserts its package version; the Lix fixture identifies Lix without asserting a version.

Nix **2.36.0** is also verified on `x86_64-linux` against pinned 2.34.9 gateway and worker daemons. Its check-only package leaves product packages and the development shell unchanged. Both clients use protocol 1.38; captured build requests and fixture derivations match, while 2.36 omits empty uploads and advertises additional handshake features Telchar does not offer. Qualification is trusted-client, x86-only; ARM labels in routing fixtures do not prove native ARM execution. This does not qualify 2.36 gateway/worker daemons or untrusted offload.

Supported:

- Pinned Nix and Lix `ssh-ng` ingress, negotiating through protocol 1.38.
- Normal build mode (`0`), classic input-addressed and fixed-output derivations.
- Stock-client `QueryMissing` / `BuildPathsWithResults` and typed executor-facing `BuildDerivation`.
- Fixed-output authority through local, static SSH, and Nomad paths.
- Validated gateway import and normal Nix `BuildResult` delivery.

Not supported: repair/check modes, floating content-addressed derivations, untested Lix releases or backend combinations, and flows without typed and real-client coverage.

## Executable evidence

| Claim | Focused authority | End-to-end authority |
| --- | --- | --- |
| Production worker-operation dispatch | `crates/telchar/src/service/session/mod.rs`; `crates/telchar/tests/operation_dispatch/` | stock-client VM checks below |
| Stock Nix local and fixed-output builds | local executor, operation-dispatch, store-transfer, and promotion tests | `nixos-fixed-output-local` |
| Lix local builds | typed protocol and local executor tests | `nixos-lix-local` |
| Nix 2.36.0 client: local, daemon offload and direct store | exact-byte newer-client negotiation; captured real-client requests and `.drv` comparisons | `nixos-nix-2-36-local`; `nixos-nix-2-36-remote-build`; `nixos-nix-2-36-direct-store` |
| Stock Nix OCI gateway | gateway store, transfer, authentication, and session tests | `nixos-oci-gateway`; `nixos-oci-runtime` |
| OCI archive metadata and loadability | package and entrypoint contracts | `oci-images`; `nixos-oci-runtime` |
| Stock Nix static SSH | static SSH backend and worker-protocol tests | `nixos-static-ssh-gateway` |
| Bounded parallel direct-store graph (qualification pending) | graph readiness, per-node execution and request-aware scheduling contracts | `nixos-direct-store-dependencies` gated wide-graph extension; VM run pending |
| Two independent Telchar gateways (VM verified; full regression qualification pending) | typed executor requests, static SSH backend, ingress and output promotion | `nixos-cascading` |
| Stock Nix Nomad | Nomad callback, persistence, transfer, and worker tests | `nixos-nomad-gateway` |

`scripts/check-release.sh` selects release checks. Ignored tests explain their limitations beside the test.

## Direct-store target boundary

Direct `ssh-ng` store requests support multiple `BuildPaths` or
`BuildPathsWithResults` targets in normal build mode. Dependency-ready nodes run
concurrently, bounded by `direct_store_max_concurrent_nodes` (default `8`, positive,
restart-required), subject admission and backend capacity. Normal dependents wait
for validated prerequisite outputs; optional early execution uses only the exact
producing SSH host or an authenticated shared-store Nomad node. Shared dependencies
and duplicate targets execute once. `direct_store_speculative_dependents` defaults
to `true`; `false` disables early execution. Early results remain provisional and
invisible to successful clients, followers, hooks and cache queries until every
exact prerequisite attempt validates. Failure discards descendants.

`nixos-speculative-dependents` qualifies SSH overlap, disabled mode, saturated
producer capacity, three-node promotion, waiting followers, publication fences,
expiry, daemon-restart promotion and corrupt-parent restart discard.
`nixos-nomad-speculative` qualifies shared-store overlap, default nonshared waiting,
hard node placement, timeout withdrawal and validation-first withdrawal followed
by normal placement. Both use real stock clients and independent stores with
explicit disposable transfer gates. These contracts do not qualify every failure
policy or continued waiting through a Nomad daemon restart.

`nixos-speculative-benchmark` compares three cold eight-node chains per setting
through real SSH/Nix stores. Its disposable package adds one second after each
worker collection announcement to model validation latency; production code has
no such delay. JSON rows in the check output record wall time and exact
prerequisite-link counts. Builds must finish all eight nodes, with links present
only when enabled; no machine-dependent speed threshold is asserted. Disabled
samples run first, so transport/process warmup can bias timings. These are
controlled overlap measurements, not production latency guarantees. Rerun locally:

```sh
nix build -L --no-link --builders '' .#checks.x86_64-linux.nixos-speculative-benchmark
```

Ready order is descending longest unbuilt chain to a requested root, then
derivation path; a coalesced node uses the highest priority of its needing requests.
Quota subjects remain round-robin. Within a subject, choose the request with the
fewest running builds, FIFO on ties, then its highest-priority ready node. Usable producer locality adds one bounded chain-priority point, with oldest-work service after three locality bypasses in that request tier. Unregistered FIFO work has at most one-place lookahead. `producer_affinity_priority = false` disables queue and Nomad priority bonuses without changing compatibility or soft placement affinity.
Backend placement prefers the most completed nodes of the same request, then
retained dependency-producer bytes; a busy preferred backend does not prevent
spreading onto compatible free capacity. Telchar
loads all roots before admission, applying the default 50,000-distinct-derivation, depth-256 and 512 MiB
exported-derivation limits across the whole request. Missing prerequisites use the
same admission, coalescing, backend routing and durable recovery path as individual
builds. No parent execution slot is held while prerequisites run, and the gateway
daemon is not asked to build the graph. Operators can configure all three limits.
Traversal and output-identity hashing use explicit stacks. Dependency-frontier validity checks are batched; gateway derivation reads use bounded workers (`stored_build_read_workers`, default `8`). Valid selected outputs prune execution dependencies, but derivation text can still be required to compute exact output identities.
See [operations](operations.md#stores-and-retention).

Client-facing keep-going uses explicit connection `SetOptions`, otherwise
`direct_store_keep_going` (default `false`). Pinned Nix 2.34.9's `ssh-ng` transport
sends no `SetOptions`; its CLI `--keep-going` flag does not select this policy.
`direct_store_continue_after_failure` defaults to `true` but applies only with
`running_disconnect_policy = "detach-and-finish"`.

| Client keep-going | Background continuation | Behavior |
| --- | --- | --- |
| true | either | Wait for all targets; return results at completion. |
| false | true, detach-and-finish | Answer first failure, close protocol, let running nodes finish and continue independent unstarted nodes detached. |
| false | false, or cancel-running | Answer first failure, close protocol, start no more nodes; already-running nodes follow disconnect policy. |

These rules also apply to independent sibling dependencies of single targets.
Failure-response framing is preserved. Early keyed replies omit unstarted targets,
as pinned stock Nix does; failed requested dependents receive status 10. Stock
Nix and Telchar may finish different unrelated goals before a failed prerequisite;
the early-result subset is scheduling-dependent. Results preserve request order
and duplicates. `BuildPaths` returns an aggregate error, not keyed results.

Concurrent node logs are relayed as `STDERR_NEXT` messages prefixed
`[<derivation name>]`; bounded queues and truncation remain in force. No ordering
between independent nodes is promised. Single-target, single-node response bytes
are unchanged, including unprefixed log delivery.

After an early reply the connection closes and accepts no further operations.
Background walks retain graph roots and use normal quota, coalescing, routing and
recovery; resubmissions join in-flight work or reuse completed outputs. Failed
builds are not retried automatically. Running executions recover normally after
restart, but unstarted graph nodes are process-local and are lost on daemon restart.
Unsupported modes, invalid output-path targets and infrastructure failures remain
fail-closed.

Telchar deliberately treats plain `.drv` targets as build requests, whereas stock
Nix treats them as opaque store paths. Output selection retains split-on-`!`
parsing; this does not add dynamic derivation support. Failure-response framing
is preserved. Successful derivation results include output realizations so flake
installables evaluated with `--eval-store auto` can return output paths. `direct_store_reference` records pinned daemon behavior;
`operation_dispatch::stored_dependencies` covers execution and connection reuse.
This does not qualify macOS clients or Lix 2.96. Only classic input-addressed and
fixed-output derivations are supported. The `nixos-direct-store-dependencies` contract uses
separate x86 gateway/builder stores and ARM platform labels with x86 executables;
it qualifies routing, not native ARM execution. The wide-graph contract verifies
actual builder concurrency stays within the graph cap and dependents wait for
prerequisites. Database `running` counts alone do not prove concurrent Nix builds.
Scheduler/routing tests cover request fairness, coalesced priority and placement.

The [direct-store example](../examples/direct-store/README.md) uses client-side
evaluation and optional signature-enforced copy-back. Its dedicated
`nixos-direct-store-example` VM contract exercises the actual wrapper with
independent stores; it does not qualify additional client versions or platforms.

## Publication response policy

`post_build_hook.wait = true` defers successful node responses until the existing durable hook delivery is acknowledged or its configured wait ends. Coalesced followers share the obligation. Warning policy sends `STDERR_NEXT` then ordinary success; failure policy sends a failed build result without invalidating gateway outputs. Default `wait = false` preserves asynchronous delivery. `operation_dispatch::build_completion` covers gated leader/follower responses and timeout/failure policy with real frontend/daemon IPC and PostgreSQL, but simulated build/store boundaries; this is not additional stock-client VM qualification. See [operations](operations.md#post-build-hook).

## Gateway Nix daemon

The Rust store client advertises protocol 1.38. It requires major version 1, daemon protocol 1.35 or later, and Telchar's bounded operations and trust result. The implemented window is 1.35–1.38: scripted fixtures cover 1.35, 1.37, and 1.38; real-daemon tests use pinned nixpkgs. Older daemons, another major version, malformed negotiation, or unsupported semantics fail closed.

## Assigned execution

Local, static SSH, and allocation-worker submissions send connection-scoped `SetOptions` before `BuildDerivation`, clearing `builders`. Setup failure aborts submission. Execution gets one local slot, automatic core count, and substitution enabled; sandbox and signature settings are not overridden. Nix may start a build hook, which must decline with no builders configured. Query/transfer connections keep ordinary daemon policy.

This prevents recursive Nix delegation of assigned builds. Worker hosts can still use Telchar for ordinary requests, but **never route execution into its originating store**: the waiting request may hold locks execution needs. Use separate stores.

`crates/telchar-nomad-worker/tests/execution_locality.rs` uses isolated real Nix daemons and an observable declining hook. It covers local execution, static SSH with simulated transport and real `nix-daemon --stdio`, and worker logic with a fixture callback. Ordinary connections retain their builders. This is not live Nomad or AWS qualification.

## Worker input sources

Per-backend `input_source = "gateway"` (default) preserves existing staging.
Opt-in `substituters` uses the worker daemon's caches for missing exact admitted
paths before gateway fallback. The attempt deadline defaults to 60 seconds;
operator configuration, daemon trust and the output-validation boundary are
unchanged. See [operations](operations.md#worker-input-sources).

Cache misses, errors and attempt expiry fall back to gateway staging. The timeout
bounds the substitution connection, not the whole build or all daemon-side work;
setup and transfer lifetime budgets still apply. Source counters report admitted
uncompressed NAR sizes, not wire bytes or a general latency improvement. Native
ARM, Lix and WAN behavior are not established by the local Nix fixtures.

## Builtin fetch derivations

Telchar accepts `system = "builtin"` only with `builder = "builtin:fetchurl"` and one fixed-output `out` with an expected hash. This is a derivation builder, not a `builtins.*` function. `builtin:buildenv` and `builtin:unpack-channel` are unsupported.

The original system, builder, environment, output paths, and hash authority remain in build identity, persistence, and transfer. `builtin` is architecture-independent for routing, but each backend retains its execution platform and placement constraints. Features, priority, readiness, and capacity still apply. Recovery records the backend platform. The worker's Nix daemon downloads and checks the content; Telchar validates the returned output.

Pinned nixpkgs resolves Nix 2.34.9 and Lix 2.94.3. Upstream dispatchers register all three builtin builders; Telchar supports only fetchurl. Sources: [Nix dispatcher](https://github.com/NixOS/nix/blob/5fb7eb7d64ba7b78819aa3ac6a7fdd21354910fc/src/libstore/unix/build/derivation-builder.cc), [Nix registrations](https://github.com/NixOS/nix/tree/5fb7eb7d64ba7b78819aa3ac6a7fdd21354910fc/src/libstore/builtins), [Lix dispatcher](https://git.lix.systems/lix-project/lix/src/commit/1320212ec32098ceb5eb99c5a062f5b50c1424ca/lix/libstore/build/local-derivation-goal.cc). Source inspection is not runtime qualification of Lix builtins or downstream patches.

`build_request` and `build_backend` cover admission, identity, and cross-platform selection. The `execution_locality` fetch case uses deterministic local HTTP, an isolated canonical store, real sessions/daemon execution, and a fixture callback—not a live Nomad scheduler. ARM selection does not prove native ARM execution. Live Nomad qualification requires operator approval.

An approved AMD64 cluster qualification used isolated PostgreSQL, container-private stores, and deterministic HTTP. It verified admission, job submission, callback authentication, returned-output validation/import, and terminal success. Wrong-hash and HTTP 404 cases failed without valid expected gateway outputs. That worker used Nix 2.34.8; the local fixture covers 2.34.9. Callback transport used an SSH reverse tunnel; ingress used a typed client over local authenticated IPC, not stock-client SSH. This does not qualify ARM, Lix builtins, production callback transport, or the live deployment.

## Cascading gateways

`nixos-cascading` verifies two gateways; it is not qualification of every backend or recovery topology.

A static SSH backend can target another gateway's restricted `serve-stdio` ingress:

```text
stock Nix client/store → Telchar A/store A → Telchar B/store B → local execution
```

The VM tests pinned stock Nix on x86, classic input-addressed builds, and independent mutable stores. Configure A's SSH destination, user, identity, and pinned host key for B; give B a local backend. Each needs its own daemon, database, lease, roots, and spool. B authenticates A's credential—not the original client—so quotas and auditing are independent.

Ingress reports trusted-caller status for its build/import authority, not authority to override server policy. Executor responses include validated outputs and Nix realization IDs; `crates/telchar/tests/output_realizations.rs` compares these against real Nix for input-addressed, structured, and fixed-output requests.

The VM checks cold outputs, pre-registered derivations, downstream execution, contents and validity at all three stores, and one successful durable attempt per gateway. A failing downstream build must preserve its diagnostic, fail both gateways, and register no output. Untested: Lix/fixed-output cascading, longer chains, broken-connection recovery, and Nomad cascades.

Keep routing **acyclic**:

- Never route B back to A, including through other gateways or workers.
- Never execute in the originating store or alias mutable store/database/socket state through mounts, containers, or SSH. Different hostnames do not prove independence; Nix locks can still deadlock.
- Select B as A's Telchar static SSH backend. Do not configure A's local Nix daemon to delegate: assigned execution clears `builders`.
- Do not share databases across independently active gateways. The singleton lease is not federation.

There is no cross-gateway loop detection or hop limit. Nix delegation protection cannot detect explicit backend cycles. Keep hops in one trusted store domain with compatible systems/features. Credentials, capacity, and timeouts remain operator policy; independent stores do not isolate hostile tenants.

## Autoscaling boundary

[Autoscaling gauges](metrics.md#autoscaling-signals) observe existing scheduling; they add no client protocol, backend, or infrastructure provisioning support. [Nomad Autoscaler and KEDA examples](nomad.md#autoscaling) are operator integration templates, not live deployment qualification. Demand uses admitted requirements (including `builtin`); capacity uses native backend systems/offers. Feature equality is not backend compatibility.

## Expanding support

Require an exact version, primary serializer/protocol evidence, typed request/response/upload/result coverage, malformed/oversized cases, a complete real-client/daemon fixture, and named executable qualification checks before widening support. Release-script additions require operator approval.

Lix and floating content-addressed support cannot be inferred from Nix protocol numbers. Lix coverage is local-only. Static SSH and Nomad fixed-output propagation have focused tests; stock-Nix fixed-output end-to-end evidence remains local-only.

## Trivial-local routing qualification

Trivial-local routing applies to admitted stored derivations and worker
`BuildDerivation` requests. `preferLocalBuild = "1"`, structured JSON boolean
`preferLocalBuild: true`, and admitted `builtin:` builders classify; builtin
compatibility is **not** expanded beyond fixed-output `builtin:fetchurl`.
Compatible trivial requests pin to explicitly named local capacity; disabling or
incompatible system/features retain ordinary routing. See
[configuration](operations.md#trivial-local-routing).

`nixos-trivial-local` qualifies the pinned stock Nix client in fresh direct-store
and `--builders --max-jobs 0` runs against separate client, gateway and static SSH
stores. It executes actual pinned nixpkgs `writeText` and `runCommandLocal`, real
`__structuredAttrs` (serialized as `__json`), and fixed-output `builtin:fetchurl`
over disposable VM HTTP. Every case asserts durable backend placement and gateway
output validity; local-only outputs remain absent on SSH. Ordinary, local-feature
incompatible (including structured features), and disabled-policy builds select
higher-priority SSH. File-gated builders prove independent normal/trivial capacity
and the one-slot bound; `running` database rows alone do not prove builder starts.
Two direct-store clients prove gateway coalescing (two attachments, one attempt).
The standalone OCI shell ingress/forced-command adapters carry these sessions,
including their frontend-only configuration; this is not an OCI image boot test.

The contract also exercises `[backends.local].trivial_only = true` in both direct
and builders modes: with local capacity free and higher priority than SSH,
nontrivial work executes remotely and compatible trivial work executes locally.
The heavy-normal-capacity phase retains the default `false` behavior.

The check also emits descriptive on/off graph timings. These are single samples
without performance thresholds or statistical speedup claims; they do not qualify
Nomad, cold toolchains, or production latency. Run the local-only contract with:

```bash
nix build -L --no-link --builders '' .#checks.x86_64-linux.nixos-trivial-local
```

### Assigned output substitution

`output_substitution` is an execution policy, not a recipe mutation. Local and SSH
build connections, and Nomad workers consuming the required manifest policy,
set pinned Nix `substitute` and `always-allow-substitutes` explicitly after input
preparation. Deploy matching gateway/worker versions together; existing worker
images do not implement this contract. No worker image is published automatically.
Migration 43 leaves existing attempts' policy NULL (unknown); callbacks fail closed
when no exact policy was recorded. Upgrade only after draining active attempts.
New attempts bind their configured policy before submission. The deployment drain
is an operator gate, not destructive startup cleanup or inferred historical mapping.

### Original derivation storage

Migration 44 requires PostgreSQL 14 or newer compiled with LZ4 support; there is
no encoding/compression fallback. A local PostgreSQL 17.12 fixture verifies real
TOAST `pg_column_compression = 'lz4'` and exact binary roundtrip. Retention is
optional for future captures, but the schema capability is mandatory. No
production migration or worker-image rollout is performed by this change.
