# OTLP metrics

Telchar exports metrics through OTLP/gRPC or OTLP/HTTP protobuf, not a Prometheus endpoint. Select transport with OpenTelemetry environment variables:

```bash
# Default
OTEL_EXPORTER_OTLP_PROTOCOL=grpc
OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4317

# OTLP/HTTP protobuf
OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318
```

HTTP appends `/v1/traces`, `/v1/logs`, and `/v1/metrics` to the base endpoint. Without an endpoint, gRPC uses `http://127.0.0.1:4317` and HTTP uses `http://127.0.0.1:4318`. Unsupported protocols fail startup.

Duration histograms (`s`) have explicit buckets from 10 microseconds to two hours,
including submillisecond/subsecond boundaries, then overflow. Percentiles are bucket
estimates; use traces for individual timings. Byte/count histograms use SDK defaults.

Event `worker.direct_store.continued` records early response followed by detached graph continuation, with request ID, failed derivation, and remaining node count. It reports a continuation decision, not successful completion of every remaining node; already-running nodes may outlive the response. IDs and paths belong in structured event fields, never metric labels.

For direct-store graph sizing, INFO `gateway.stored_graph.admitted` records distinct `nodes`, peak `depth`, unique loaded `derivation_bytes`, and `node_limit`/`depth_limit`/`byte_limit`. Compare admission fields with startup event `gateway.stored_graph.configured`; WARN `gateway.stored_graph.failed` carries the rejection phase. Admission also reports `load_time_ms`, `derivations_visited`, `derivations_pruned`, and `peak_memory_estimate_bytes`. `telchar.stored_graph.load.duration` is a seconds histogram without path labels; it covers successful traversal/dependency loading and selected dependency output substitution, excluding realization hashing and execution. INFO `gateway.stored_graph.substitution_completed` reports attempted paths, hits, misses, error paths and elapsed milliseconds once per graph load, including failed loads. Misses are normal control flow, not warnings; faults retain a bounded warning with a secret-free failure class. Existing store operation counters and duration histograms distinguish `query_missing`, `build_paths_with_results` and `query_valid_paths` without path labels. Memory is an estimate, not RSS; see [operations](operations.md#stores-and-retention) for its accounting and limitations. DEBUG graph events distinguish frontier validity batches, read workers, cache hits, connection reuse and realization hashing; `database.provisional_output.checked` separates checkout and query time. These are structured events, not per-path metric series. The [direct-store example](../examples/direct-store/README.md#inspect-admitted-graph-limits) explains pruning and explicit graph caps.

Except for the exact configuration/admission-derived autoscaling dimensions below, attributes are bounded: configured backend name/kind, operation, outcome, failure class, direction, cache result, build mode, and fixed-output presence. Never label requester/quota identity, request/trace IDs, derivation/store paths, shared-build keys, execution/allocation IDs, credentials, endpoints, namespaces, or arbitrary errors.

## Terminology

- **Session**: one authenticated frontend connection carrying a Nix worker-protocol conversation. A session can issue multiple operations serially.
- **Request**: an admitted build request. A direct-store `BuildPaths` or `BuildPathsWithResults` operation can own a graph of node requests; its concurrency cap is per graph operation, not per session or backend.
- **Shared build**: one equivalence group for requests with the same semantic build identity.
- **Leader**: the request that owns durable execution for a shared build.
- **Follower**: an equivalent request waiting for its leader instead of executing again.
- **In flight**: a process-local shared build whose leader has not yet published a terminal result.
- **Queue admission**: permission for a durable leader to proceed under its quota subject's active-build limit.
- **Backend**: one independently named local, static SSH, or Nomad execution target.
- **Permit**: one backend execution slot. `maximum_concurrent_builds = 4` gives four permits. Permit wait means admitted work lacks backend capacity.
- **Selection**: choosing the exact compatible backend identity that is then persisted and used for permit acquisition and execution.
- **Transfer**: one bounded NAR movement between gateway store and execution environment.
- **Recovery monitor**: process-local observation of durable work adopted after startup.

## Service and build metrics

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.service.sessions` | gauge | `{session}` | Active daemon sessions. |
| `telchar.service.session.limit` | gauge | `{session}` | Configured daemon session capacity. |
| `telchar.service.session.rejections` | counter | `{session}` | Frontend sessions rejected by bounded reason, currently capacity. |
| `telchar.build.requests` | counter | `{request}` | Admitted build requests. |
| `telchar.direct_store.failure_responses` | counter | `{request}` | Early failure replies; `continuation=continued` or `stopped`. |
| `telchar.build.request.duration` | histogram | `s` | Request service time from admission to terminal client result. |
| `telchar.build.executions` | counter | `{execution}` | Shared-build leader executions by terminal outcome. |
| `telchar.build.execution.duration` | histogram | `s` | Shared-build leader time from execution ownership to terminal result. |
| `telchar.build.output.count` | histogram | `{output}` | Expected output count per admitted build. |

`telchar.build.requests` and `telchar.build.output.count` carry the bounded `build_mode` and `fixed_output` attributes. Request and execution terminal instruments carry `outcome` and optional `failure_class`; they do not carry build-mode attributes. Request duration currently also records successful already-valid `BuildPathsWithResults` handling, so it is broader than pure backend execution latency.

## Speculative execution

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.speculative.starts` | counter | `{build}` | First committed exact prerequisite links for an early attempt. |
| `telchar.speculative.promotions` | counter | `{build}` | Linked attempts committed as successful after prerequisite validation. |
| `telchar.speculative.discards` | counter | `{build}` | Linked attempts committed as failed, including timeout and cancellation. |
| `telchar.speculative.readiness_overlap` | histogram | `s` | Successful attempt start to last exact prerequisite completion, clamped to zero. |

These instruments have no path or attempt labels. Readiness overlap measures the
head start against normal dependency readiness, not end-to-end latency reduction.
Failed attempts do not contribute overlap samples. Live completion and recovery
use the same durable transition instrumentation. Process loss between database
commit and metric export can lose observations; metrics are not a durable ledger.
`shared_build.provisional.discarded` records derivation, failure classification
and `failed_prerequisite` when available; paths belong in events, not labels.

## Shared-build scheduling

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.shared_build.leaders` | counter | `{build}` | Requests that own durable shared execution. |
| `telchar.shared_build.followers` | counter | `{build}` | Requests attached to existing shared work. |
| `telchar.shared_build.reused_results` | counter | `{build}` | Requests served from a durable terminal result. |
| `telchar.shared_build.in_flight` | gauge | `{build}` | Distinct equivalent-build groups currently coordinated in this daemon process. |
| `telchar.shared_build.waiting_followers` | gauge | `{request}` | Attached requests currently waiting for an in-process equivalent build to complete. |
| `telchar.shared_build.follower.wait.duration` | histogram | `s` | Follower wait time by bounded terminal outcome. |
| `telchar.shared_build.queue.depth` | gauge | `{build}` | Durable builds waiting for subject admission. |
| `telchar.shared_build.active` | gauge | `{build}` | Durable builds in running state. |
| `telchar.shared_build.collecting` | gauge | `{build}` | Durable builds collecting or validating outputs. |
| `telchar.shared_build.queue.wait.duration` | histogram | `s` | Time a leader waits for subject admission. |
| `telchar.shared_build.queue.admissions` | counter | `{build}` | Durable queue admissions. |
| `telchar.shared_build.live_log.truncations` | counter | `{truncation}` | Attached-session log queues that dropped one or more oldest chunks while accepting a callback chunk. |
| `telchar.shared_build.live_log.dropped_bytes` | counter | `By` | Log bytes dropped from or rejected by bounded attached-session queues. |

Use queue depth/wait for subject-admission pressure and `in_flight`/`waiting_followers` for process-local coalescing. Subject round-robin is retained; within a subject, requests with fewer running builds are favored (FIFO ties), then their highest-priority ready node (including the default-enabled bounded producer-locality bonus). After three locality bypasses the oldest eligible work in that tier runs next; unregistered FIFO lookahead is one place. No new labels or placement guarantee are introduced. The graph cap (`direct_store_max_concurrent_nodes`, default `8`) bounds in-flight node threads per operation; queue admission and backend permits can further reduce actual execution concurrency. Durable `active`/`running` counts alone do not prove simultaneous executor builds. Corroborate with backend execution spans or builder-side gates in tests.

Truncation counters show slow readers without client/build labels. Concurrent direct-store logs use `STDERR_NEXT` with `[<derivation name>]` prefixes, not derivation metric labels; single-node response bytes remain unchanged. Shared-build metrics carry no requester, quota subject, derivation, path, request, or trace attributes.

## Backends

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.backend.permits.active` | gauge | `{permit}` | Active execution permits per configured backend and capacity class. |
| `telchar.backend.permits.limit` | gauge | `{permit}` | Configured permit limit per backend and capacity class. |
| `telchar.backend.permits.waiting` | gauge | `{request}` | Admitted executions currently waiting for a permit on each configured backend. |
| `telchar.backend.permit.wait.duration` | histogram | `s` | Time waiting for backend capacity. |
| `telchar.backend.selections` | counter | `{selection}` | Backend selections and selection failures. |
| `telchar.backend.executions` | counter | `{execution}` | Backend executions by outcome. |
| `telchar.backend.execution.duration` | histogram | `s` | Backend execution duration. |
| `telchar.static_ssh.hosts.available` | gauge | `{host}` | Configured static SSH hosts that completed the SSH and Nix worker-protocol readiness check. |
| `telchar.static_ssh.hosts.unavailable` | gauge | `{host}` | Configured static SSH hosts that did not complete the readiness check. |
| `telchar.static_ssh.health.checks` | counter | `{check}` | SSH and Nix readiness checks by ready or unavailable outcome. |
| `telchar.static_ssh.health.check.duration` | histogram | `s` | Complete readiness-check duration by outcome. |

Attributes are operator-bounded `backend.name`, `backend.kind`, and bounded `outcome`/`failure_class`. Permit active/limit/waiting gauges and permit-wait histograms also carry `capacity_class=ordinary|trivial`; use each class separately or sum both for total local occupancy. Dedicated trivial capacity does not overwrite ordinary limits. Use permit utilization/wait for capacity pressure. Same-request completion counts precede producer-byte locality within a configured priority tier, but only compatible available capacity is preferred; a busy preferred backend permits spreading. Request history is process-local, not a metric label or durable affinity promise. `failure_class=no_compatible_backend` means missing compatible capacity, not saturation; `backend_unavailable` means configured compatible SSH capacity is not ready. SSH health gauges have no host labels.

### Worker input sources

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.backend.input.paths` | counter | `{path}` | Successfully supplied missing worker input paths by source. |
| `telchar.backend.input.nar_bytes` | counter | `By` | Admitted uncompressed NAR sizes of those paths. |

Attributes are `backend_kind` (`static_ssh` or `nomad`), operator-bounded
`backend_name`, and `source` (`gateway` or `substituters`). These spellings differ
from the older dotted backend attributes above. SSH emits in `service.name=telchar`;
Nomad emits in `service.name=telchar-nomad-worker`, with the configured backend name,
not an allocation ID. Aggregate both services to compare sources.

Already-valid worker paths are not counted. Substituter counts use post-attempt
validity, including partial success before an error; gateway counts require
successful upload/import. Retransfer after later eviction counts again. Bytes are
metadata NAR sizes, not downloaded HTTP bytes, compression savings or transport
framing. Counts may exist for staging followed by a failed build; they are not
build-success counters. A cache miss has no substituter bytes and does not prevent
gateway fallback. No path, cache URL, credential, or build identity is a label.

## Allocation worker

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.worker.phase.duration` | histogram | `s` | Completed worker phase duration, including failed phases. |

`telchar-nomad-worker` records `phase` (`configuration`, `manifest`,
`resolve-inputs`, `import-inputs`, `build`, `return-outputs`, `report-failure`) and
`outcome` (`success`, `failure`). Phase success means the operation returned normally;
a successful daemon call need not mean a successful derivation. No attributes
identify individual builds.

## Configuration reload

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.configuration.reloads` | counter | `{reload}` | SIGHUP reload attempts by bounded `outcome` and optional `failure_class`. |
| `telchar.configuration.reload.duration` | histogram | `s` | Complete parse, validation, probe, assembly, and publication time. |
| `telchar.configuration.reload.static_ssh.added` | histogram | `{host}` | Static SSH hosts added by successful reload. |
| `telchar.configuration.reload.static_ssh.removed` | histogram | `{host}` | Static SSH hosts removed by successful reload. |

Reload metrics never contain configuration paths, backend names, destinations, credentials, or parser text.

## Cache and gateway store

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.cache.substitutions` | counter | `{attempt}` | Gateway substitution attempts by `hit` or `miss`; the current implementation classifies `EnsurePath` errors as misses. |
| `telchar.cache.substitution.duration` | histogram | `s` | Complete substitution attempt duration. |
| `telchar.post_build_hook.wait_failures` | counter | `{request}` | Publication waits ending in warning or failed response, by bounded `outcome` (`warn`, `fail`); includes timeout and unavailable status. |
| `telchar.post_build_hook.runs` | counter | `{attempt}` | Post-build hook attempts by outcome. |
| `telchar.post_build_hook.duration` | histogram | `s` | Post-build hook runtime. |
| `telchar.post_build_hook.pending` | gauge | `{hook}` | Durable pending hook delivery rows, including claimed work and delayed retries. |
| `telchar.post_build_hook.oldest_age` | gauge | `s` | Age of oldest pending hook delivery, zero when backlog is empty. |
| `telchar.post_build_hook.abandoned` | counter | `{hook}` | Hook delivery abandoned by bounded `failure_class`, including `retry-exhausted`, `missing-path`, `backlog-full`, and `hook-disabled`. |
| `telchar.store.validations` | counter | `{validation}` | Output validation attempts by outcome and authority kind. |
| `telchar.store.validation.duration` | histogram | `s` | Output validation duration. |

Cache policy, substituter names, URLs, keys, and credentials are never attributes.

### Operation attribution

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.store.operations` | counter | `{operation}` | Completed store boundary calls by `operation` and `outcome` (`success` or `failure`). |
| `telchar.store.operation.duration` | histogram | `s` | Wall time of each store boundary call, including failed calls. |
| `telchar.store.operations.active` | up/down sum | `{operation}` | Current calls by `operation`; balanced on unwinding. |
| `telchar.database.operations` | counter | `{operation}` | Database checkout attempts, validation attempts and query-method calls by outcome. |
| `telchar.database.operation.duration` | histogram | `s` | Database boundary duration by `operation` and outcome. |
| `telchar.database.lifecycle.duration` | histogram | `s` | Durable lifecycle function duration by bounded source-defined `operation`, including no-op maintenance calls. |
| `telchar.build.phase.duration` | histogram | `s` | Gateway phase duration by bounded `phase` and outcome. |
| `telchar.build.cached_output.phase.duration` | histogram | `s` | Cached-output lookup, validity, retention, integrity, request and lease work by phase/outcome. |

Operations include `connect` (Unix socket), `handshake` (protocol negotiation),
`is_valid_path`, `query_valid_paths`, `query_path_info`, `query_missing`, `ensure_path`,
`set_options`, `build_derivation`, and `build_paths_with_results`. `nar_from_path`
and `add_to_store_nar` include streaming I/O and backpressure. `stage_nar` covers
reading, parsing, hashing, and staging writes; `promote_nar` calls the promotion
backend; `verify_registration` queries authoritative metadata. Boundaries can nest.
Daemon-call success does not imply derivation success.

Database `checkout` measures each pool acquisition attempt, including connection
establishment waits. Request acquisition can retry in bounded slices; inspect summed
attempt durations as well as percentiles. `validation` separately measures connection
validation and nests `simple_query`. Query labels are only `query`, `query_one`,
`query_opt`, `execute`, `batch_execute`, and `simple_query`, never SQL, parameters,
or connection strings. Lifecycle timing includes pool/query costs without an
outcome label: scope exit does not prove transaction success.

Store operation spans are available at `info`; database query spans require
`debug` to avoid default per-query trace volume. Metrics do not require verbose
logging. Gateway `server.phase` spans accompany phase duration metrics.

## Transfer and Nomad metrics

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.transfer.active` | gauge | `{transfer}` | Active NAR transfers by direction, purpose, and transport. |
| `telchar.transfer.objects` | counter | `{object}` | Completed transfer objects by direction, purpose, and transport. |
| `telchar.transfer.bytes` | counter | `By` | Completed transfer bytes by direction, purpose, and transport. |
| `telchar.transfer.object.size` | histogram | `By` | Completed object size. |
| `telchar.transfer.duration` | histogram | `s` | Successful and failed transfer duration. |
| `telchar.transfer.failures` | counter | `{failure}` | Terminal transfer failures by bounded failure class. |
| `telchar.transfer.rejections` | counter | `{rejection}` | Transfer admission or protocol rejections by bounded reason. |
| `telchar.recovery.attempts` | counter | `{attempt}` | Startup and monitor reconciliation attempts. |
| `telchar.recovery.duration` | histogram | `s` | Reconciliation attempt duration. |
| `telchar.recovery.outcomes` | counter | `{build}` | Reconciled builds by terminal or monitoring outcome. |
| `telchar.recovery.monitoring` | gauge | `{build}` | Adopted builds currently monitored after startup recovery. |
| `telchar.nomad.submissions` | counter | `{submission}` | Nomad submissions by outcome and backend. |
| `telchar.nomad.submission.duration` | histogram | `s` | Nomad submission request duration. |
| `telchar.nomad.pending` | gauge | `{allocation}` | Submitted jobs not yet observed complete or failed. |
| `telchar.nomad.placement.duration` | histogram | `s` | Time from submission until the first allocation is observed. |
| `telchar.nomad.executions` | counter | `{execution}` | Nomad execution outcomes: `succeeded`, `failed`, or confirmed speculative placement `withdrawn`. |
| `telchar.nomad.execution.duration` | histogram | `s` | Nomad job lifetime observed by Telchar, including withdrawn placement attempts. |
| `telchar.nomad.callback.connections` | gauge | `{connection}` | Active callback connections. |
| `telchar.nomad.callback.outcomes` | counter | `{connection}` | Callback connection terminal outcomes. |

Transfer labels are bounded `direction`, `purpose`, `transport`, and optional `failure_class`. Transports cover gateway-store protocol, SSH protocol, and Nomad callbacks. Object bytes count only successful transfers with known exact NAR sizes.

Recovery labels are bounded `operation`, `outcome`, and optional `failure_class`. Startup counts durable builds reconciled as succeeded, failed, or monitoring. Monitor demand balances terminal completion, monitor failure, and shutdown.

Nomad submission attributes are `backend.name`, `resource.profile`, bounded integer `nomad.priority` (the submitted value, including any capped producer bonus), and `outcome`. Pending and placement instruments carry `backend.name`; execution instruments carry `backend.name` and `outcome`.

External autoscalers can use pending demand, placement duration, permit utilization, and permit wait. Telchar supplies signals, not scaling policy.

`telchar.worker.input.validated_bytes` counts requested NAR bytes with only
`outcome=validated`, after Nix accepts import and the reader confirms completion.
It excludes already-present inputs and failed/incomplete imports.

`telchar.worker.output.accepted_bytes` counts NAR bytes with only `outcome=accepted`,
after a matching gateway receipt. It excludes rejected, incomplete, and unacknowledged
transfers. Receipt acceptance is not the durable terminal build result.

## Streaming I/O attribution

`telchar.transfer.io.duration` is a seconds histogram; `telchar.transfer.io.calls`
and `telchar.transfer.io.bytes` are counters. Labels are only `side` (`source`,
`destination`) and `outcome` (`success`, `failure`). Each stream emits one scope-exit
summary, not per-buffer updates. Bytes include partial data preceding failure,
**not** just completed objects. Outcome describes I/O errors, not validated transfer
or build success. Destination measurements include flush time/calls.

Gateway/worker import measures source-reader time; export measures destination-writer
time. SSH staging uses the same boundaries; frontend NAR responses measure client
writes. Source time includes receive, decoding, or file reads; destination time
includes send, file writes, or backpressure. Neither is pure network/CPU time.
Summaries overlap RPC/transfer duration: do not add them to build time or subtract
concurrent percentiles. Debug summaries retain local correlation without build labels.

## Interpretation

Useful service-level views include:

- request rate, terminal outcome rate, and p50/p95/p99 request service time;
- queue depth and queue wait percentiles;
- backend permit utilization, permit wait, execution rate, failure rate, and execution latency by backend;
- leader-to-follower ratio and durable result reuse;
- cache hit ratio and substitution latency;
- transfer concurrency, throughput, object-size distribution, failure rate, and rejection rate;
- recovery throughput, failures, duration, and current monitoring demand;
- Nomad pending demand and placement latency;
- fixed-output versus input-addressed validation outcomes.

Counter totals and histogram counts accumulate within a process lifetime; gauges generally show current process state. Queue/running/collecting gauges start from PostgreSQL after recovery and follow committed transitions. Backend/session limits are set at composition; active session, permit, Nomad, and callback gauges track runtime operations.

`telchar.transfer.bytes` counts successful NAR bodies, not Ethernet/TCP traffic.
Packet captures include control traffic and retransmissions; do not compare those
totals as the same byte quantity.

## Stress-test workflow

Before sending load, configure a collector reachable from gateway and workers.
Generated Nomad tasks inherit the gateway's OTLP endpoint/protocol unless worker
environment overrides them; `127.0.0.1` means the allocation, not the gateway.
Verify exports from both `service.name=telchar` and
`service.name=telchar-nomad-worker` and inspect a connected trace.

Start with `RUST_LOG=info`. Briefly enable database debug with
`RUST_LOG=info,telchar::persistence=debug` or application trace with
`RUST_LOG=info,telchar=trace`. Avoid global `trace`: HTTP/2/OTLP diagnostics can
flood export queues. Store RPC and worker operation spans are available at info.
Queues are bounded and best-effort; collector failures can lose events. Missing
spans do not prove a phase never ran. Monitor collector receive/export/drop counts,
host CPU, memory, disk latency, bandwidth, and PostgreSQL alongside Telchar, which
does not instrument kernel, compiler, or remote Nix internals.

Increase CI concurrency in steps; record offered load, builds/sec, errors, and
request p50/p95/p99 per interval. Separate unique builds from coalescing/reuse and
cold inputs/outputs from warm stores. Change one dimension at a time (concurrency,
input/output size, backend capacity), allowing long builds to finish. Keep telemetry
settings identical: tracing adds overhead.

| Symptom | Corroborating signal / next boundary |
| --- | --- |
| Queue wait grows, backend permits spare | Subject admission limits, fair queue demand; not automatically executor shortage. |
| Backend permit wait grows with full utilization | Execution capacity saturated; inspect backend build versus transfer phases. |
| Nomad pending/placement grows | Scheduler placement or allocation startup; worker build duration alone misses this. |
| Store RPC latency grows with connect/handshake counts | Connection churn or daemon pressure; compare metadata RPCs, staging, promotion and host disk activity. |
| Checkout duration grows | Pool demand or connection establishment; compare validation/query/lifecycle durations and PostgreSQL activity. |
| Transfer duration grows with source I/O time | Slow producer/read path, potentially network receive or source storage. |
| Transfer duration grows with destination I/O time | Slow consumer/write path, potentially network send, client backpressure or destination storage. |
| Staging grows while network throughput stays low | Parsing/hash/local staging I/O candidate; confirm host CPU/disk rather than calling it network time. |
| Backend execution stable, request latency grows | Input/load/admission, result validation/retention, durable completion or response path. |

Compute throughput from completed-byte rates with size/concurrency context, never
mixed with partial-byte counters. Do not subtract unrelated p99s or sum nested
phases. Inspect one build's parent/child intervals and overlap. SSH spans show only
gateway-visible boundaries, not remote Nix internals. Measure stock-client work
before ingress separately in CI for total job latency.

## Connected build traces

Gateway `backend.execution` parents Nomad `worker.execution`, with child
`worker.phase` spans (`phase`, `outcome`) and duration histograms. Configuration
before carrier parsing stays in a local startup trace. The manifest phase parents
the authenticated gateway `nomad.callback.execution` round trip; input export,
build-and-collect, and output collection have separate spans. Wall-clock timestamps
do not establish cross-host ordering.


## Autoscaling signals

The daemon exports six OTLP gauges with **exact** `system` and `features`
attributes plus bounded `capacity_class=ordinary|trivial`. Features are sorted, comma-joined (`big-parallel,kvm`); no features
is the empty string. Labels come only from configured backends and admitted
shared builds. There is no additional application cardinality cap or `other`
aggregation; existing OpenTelemetry SDK defaults remain unchanged. Operators
may drop or coalesce series downstream to control monitoring cost.

| Instrument (OTLP and Prometheus name) | Meaning |
| --- | --- |
| `telchar_sched_queued` | Queued shared executions, by derivation requirements. |
| `telchar_sched_unplaceable` | Subset of queued executions no currently configured backend could support, ignoring temporary health and occupied permits. |
| `telchar_sched_running` | Durable running shared executions, by derivation requirements; excludes collecting/terminal work. |
| `telchar_backend_slots` | Configured execution slots, by backend offers, including unhealthy backends. |
| `telchar_backend_free_slots` | Unoccupied slots on healthy, schedulable backends, by offers. |
| `telchar_backends_healthy` | Healthy, schedulable backend count, by offers, not slot count. |

Capacity classes are independent permit pools, not duplicate capacity: `trivial`
contains dedicated local slots; `ordinary` excludes a `trivial_only` local target.
A compatible trivial request uses the trivial class even when those slots are
busy. Disabled routing or incompatible local requirements fall back to ordinary
classification. Unplaceable demand is tested only against that class, so a
strict-only local target cannot make ordinary work placeable. Healthy backend
counts are per class; summing them counts pools, not distinct machines.

Demand counts shared executions once, never equivalent followers or graph roots
again. A claimed build not yet enqueued is not queued. Running includes permit
wait, input transfer and Nomad placement, not just time executing Nix. These are
not counts of Nomad client nodes, allocations, or available physical CPU/RAM.
Local and Nomad backends are considered healthy when configured (there is no
active infrastructure health probe); SSH uses its readiness and scheduling gates.
Mandatory backend features and the `builtin` system use ordinary compatibility
rules for unplaceable classification; health/busy backends do not make work
unplaceable.

The startup snapshot follows recovery, before admission opens. Maintenance
refreshes it on the existing 60-second maintenance interval in release builds,
using one streaming PostgreSQL query over active leaders and the current inventory/permit snapshot.
Each persisted admitted specification is decoded and discarded after classification;
collection cost therefore grows with active leader count and specification size.
No NARs, followers, or logs are read. Missing or corrupt active specifications
fail the refresh rather than inventing placement authority.
Debug builds default to the same interval; tests may override it with
`TELCHAR_TEST_MAINTENANCE_INTERVAL_MS`. Maintenance work and collector export add
latency, so 60 seconds is not a maximum observation delay.
Reload, completion, and health changes appear at the next successful refresh.
All six values are emitted, including zeroes, for each label set in a snapshot;
removed label sets cease observation on the next refresh/export rather than
retaining their last nonzero value. Gauges are sampled, not an atomic transaction
with scheduling; changes between database and permit reads can briefly disagree.
Failed refreshes follow the existing maintenance failure path rather than
publishing a partial snapshot: an unrecoverable demand-read failure stops the
maintenance worker and shuts down the daemon when its service check observes it.
Ownership uncertainty retains the existing maintenance deferral behavior.
Treat missing/stale gateway telemetry as unknown, not proof of an empty queue.

Scale on `telchar_sched_queued - telchar_sched_unplaceable` for explicitly chosen
**required** label sets. Offered features can be a superset of required features;
mandatory features further restrict compatibility. Never blindly join demand
and capacity on identical feature strings, sum overlapping pools twice, or
assume `builtin` demand belongs to a particular native system. Fleet mapping,
cooldowns, minimum capacity and safe drain belong to the operator. See
[Nomad autoscaling examples](nomad.md#autoscaling).

The required/offered label design and queued-minus-unplaceable signal are adapted
from Mic92's MIT-licensed [nix-grpc-store, Autoscale builders](https://github.com/Mic92/nix-grpc-store/blob/master/docs/farm.md).
Unlike that reference, Telchar labels **running demand by requirements** and tests
placeability against configured backends, not connected builders.

## Trivial-local dispatch

| Instrument | Kind | Unit | Meaning |
| --- | --- | --- | --- |
| `telchar.build.trivial_local.dispatches` | counter | `{build}` | Trivial shared executions dispatched through the dedicated local pool. |
| `telchar.build.trivial_local.duration` | histogram | `s` | Wall time of dispatched local backend execution, including failed executions; excludes queue/permit wait and gateway output validation. |

Both instruments carry only bounded `reason=preferLocalBuild|builtin`. Builtin
wins if both signals are present, so one dispatch increments once. Followers,
reused results, gateway substitutions, disabled routing and incompatible fallbacks
do not increment these instruments. No derivation paths or requester identities
are labels.
