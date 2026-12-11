# Nomad backend

For each admitted shared build, Telchar submits a deterministic batch job. Its `telchar-nomad-worker` opens a callback connection to the gateway.

```text
Telchar submits job
  → optional prestart task
  → worker authenticates to callback
  → worker resolves admitted inputs
  → BuildDerivation through allocation-side Nix
  → live logs and exact outputs return to Telchar
```

Operators control placement and autoscaling. Allocation state `complete` does not prove build success: every declared output must be validated, imported, and confirmed in the gateway store.

## API and callback endpoints

The Nomad API endpoint and transfer endpoint are separate settings:

- Nomad API: `http://` or `https://`;
- transfer endpoint: `ws://` directly, `ws://` through a Connect loopback upstream, or externally terminated `wss://`;
- required WebSocket subprotocol: `telchar-nomad-transfer-v1`.

Telchar's callback listener is plaintext WebSocket. Public `wss://` requires an operator-managed reverse proxy or load balancer. The proxy must preserve upgrades and the subprotocol, disable retries, and keep its idle timeout above Telchar's transfer idle timeout.

With `callback_connect`, Telchar adds bridge networking and a Consul Connect sidecar upstream to each execution group. The worker connects to the loopback `transfer_endpoint`; Envoy routes it over mTLS to the gateway callback service. Operators set `source_service`, `destination_service`, and `local_bind_port`; restrict Consul intentions to that source/destination pair. Connect protects transport but does not replace workload identity or HMAC authentication of the exact backend, job, allocation, and task.

The allocation initiates; Telchar never discovers client addresses or dials allocations. TLNW defines authentication and transfer state over WebSocket. The first binary message must be `Authenticate`; text, wrong subprotocols, invalid phases, and oversized messages fail closed.

Gateway-to-worker input transfers preserve existing Nix signatures for both Nomad and static SSH. Signatures are queried from the gateway store when preparing the transfer, not persisted with retained closure metadata. Output transfer preserves every Nix-daemon signature through gateway import; gateway path queries also return signatures added by the gateway daemon. Path metadata requires the bounded `signatures` array described in [transfer messages](ipc-and-transfer-messages.md). Run matching gateway/worker schema versions together; mismatched strict metadata fails closed. Signature retention does not enable upload-signature enforcement.

## Brief submission outages

An admitted execution tolerates transient Nomad submission failures for at most
15 seconds, capped by its remaining execution deadline and callback authentication
lifetime. Each HTTP call (including response-body reads) is capped at 2 seconds and
the remaining window. Exponential backoff starts at 100–199 ms and caps at 5 seconds.
Cancellation and singleton ownership are checked before requests and during backoff;
uncertain ownership permits no submission writes.

This applies to transport failures and HTTP 429, 500, 502, 503 and 504, not ordinary
validation or authentication failures. It does not consume `max_retries`, create a
new execution attempt, or retry a failed build. Standalone client submission helpers
remain one-shot. Exhaustion reports `Nomad submission recovery exhausted`; retained
execution obligations keep inputs and capacity accounted until exact cleanup.

After an uncertain response, Telchar queries the exact job with `stale=false`, which
routes Nomad reads to its ready leader. A matching job is adopted without another
registration, even if no allocation has appeared yet; its original evaluation ID is
unavailable in dispatch diagnostics. Matching requires the backend, namespace,
system, batch type, non-stopped state and fingerprint of the frozen submission.
Failed reads never count as absence. Only an explicit 404 permits replay, using the
same rendered payload, deterministic job ID, callback capability and attempt.
Create-only registration (`EnforceIndex=true`, `JobModifyIndex=0`) prevents an
observed existing job from being overwritten; its already-exists response triggers
reconciliation, not a new attempt.

This is not a distributed exactly-once guarantee. Nomad checks the modify index
before committing through Raft, and an earlier timed-out RPC can still be in flight.
Repeated registration can create another evaluation even when the job specification
is unchanged; delayed overlapping requests can therefore have scheduling side
effects. Telchar avoids known committed-job replays and independent job identities,
but does not promise zero extra execution during a control-plane transition. Job
GC or operator mutation during the recovery window also limits reconciliation.
Restart recovery remains exact-job adoption, not automatic resubmission.

## Submission failure diagnostics

Failed job submissions emit `nomad.operation.failed` warnings with the HTTP status,
operation, job ID, and namespace. The operator-only `response_diagnostic` field
retains up to 2 KiB of response text; `response_truncated` identifies bodies beyond
that read limit. Empty, non-UTF-8, or unreadable bodies have explicit fallback
messages. The existing request timeout also bounds diagnostic reads.

Control characters are escaped. Known API tokens, URL credential/query values,
and generated task environment, driver configuration, and template strings are
redacted, including known secrets cut by the read limit. This is best-effort
redaction, not a guarantee against unknown secrets or transformed values echoed
by Nomad or a proxy. Restrict access to these operator logs accordingly. Response
bodies are not included in propagated execution errors or client protocol replies;
Telchar does not log submission payloads or authentication headers.

## Per-NAR transfer compression

`transfer_compression = "zstd"` (default) or `"none"` can be configured on each
Nomad backend, inheriting the Nomad group setting unless overridden. The worker
receives the generated `TELCHAR_TRANSFER_COMPRESSION` policy; older workers ignore
it. Compression is fixed at zstd level 3, independently restarted for each input
and output NAR. Logs and metadata are not compressed; outputs are not batched.

The v1 WebSocket subprotocol and frame version remain unchanged. A new gateway
advertises `telchar-transfer-capabilities: nar-zstd-v1` in its HTTP upgrade response.
Only after that advertisement does a new worker include the optional
`transfer_compression` offer in `Authenticate`. The gateway selects zstd only when
both backend policy and offer permit it, and confirms the selection in the optional
`transfer_compression` field of `InputManifest`, emitted only to an offering worker.
Absent advertisement, offer, or selection means uncompressed legacy transfer. Thus
new workers interoperate with old gateways without sending unknown authentication
fields; old workers receive the original strict manifest. Either side can decline.
Proxies may strip the capability (safe uncompressed fallback), but must not synthesize
it. There is no codec downgrade/retry after a transfer failure. Identity proofs and
replay checks are unchanged; negotiation is not authentication or confidentiality.

Negotiated NAR frames retain raw offsets, exact raw sizes and SHA256 hashes and add
an independent `encoded_offset`. One zstd frame spans a NAR's bounded chunks, with
a flush at each chunk and an exact end marker on its final chunk. Both directions
limit expansion to the configured raw chunk budget (and the declared remaining
NAR size), zstd windows to 8 MiB, and encoded chunks to twice that budget plus
1024 bytes. Checked cumulative encoded accounting permits at most 1026 times the
raw size (the conservative bound for one-byte raw chunks). Corrupt, truncated,
concatenated, skippable, excessive-window, reordered and wrong-size/hash streams
fail closed. Existing raw admission totals, deadlines, rate limits, output spool
reservation, NAR/content-address validation, import verification and receipts remain
authoritative; compression does not change substitution behavior.

## Authentication

Every transfer is authenticated, including on trusted plaintext networks.

### Workload identity

Configure a JWKS URL, audience, and optional CA certificate. Telchar verifies the signature and exact audience, namespace, job, allocation, and task claims. Issuer verification is disabled by default because Nomad omits the `iss` claim unless its servers configure `oidc_issuer`. To require it, configure both `issuer` and `verify_issuer = true`. Telchar does not infer identity trust from the Nomad API endpoint.

### HMAC capability

A protected backend key signs a short-lived capability. The allocation receives that capability and an ephemeral request-signing key, never the backend key. Scope binds protocol version, backend, namespace, deterministic job, shared-build digest, expiry, and nonce. Authentication checks replay, expiry, scope, request binding, and the reported allocation against the exact job and task before transfer.

HMAC provides authentication and integrity. On `ws://`, it does not hide tokens, paths, derivation metadata, logs, or NAR data from the network.

## Allocation-side Nix store

The worker uses the configured Nix store or daemon. Common choices are:

- a mounted host Nix daemon with a persistent warm store;
- an allocation-local daemon or store with ordinary substituters.

The gateway can use a host daemon socket or a dedicated sibling Nix-daemon task. For a sibling, persist `/nix/store` and `/nix/var/nix` together across rescheduling; mount only its socket directory into Telchar, which does not manipulate the sidecar store directly.

Operators control privileged socket/directory mounts. Telchar does not create arbitrary mounts or let clients select stores.

The worker checks every path in the admitted closure manifest and requests only
invalid paths. With the default `input_source = "gateway"`, it does not substitute
between validity checks and requests. Opt-in `input_source = "substituters"` asks
its own daemon to substitute missing manifest paths, then requests only those
still invalid. `input_substitution_timeout_seconds` defaults to `60` (positive,
at most `604800`); errors and expiry fall back to gateway staging on a fresh
connection. Both options inherit from Nomad group to named backend. Telchar
renders them as reserved `TELCHAR_INPUT_SOURCE` and
`TELCHAR_INPUT_SUBSTITUTION_TIMEOUT_SECONDS` task variables.

Configure caches, trust and credentials on that daemon, using host configuration
or an operator-owned prestart task; client cache settings do not configure it.
Substitution consumes setup and callback lifetime rather than extending them;
allow room for both the attempt and gateway fallback in setup/idle/overall limits.
The attempt is capped by remaining overall connection lifetime. See
[worker input sources](operations.md#worker-input-sources) and
[source counter locations and semantics](metrics.md#worker-input-sources).
Allocation-side Nix configuration may also warm the store before callback startup.

Only manifest paths may be requested, regardless of store availability. NAR chunks carry exact paths, offsets, sizes, and final markers in non-interleaved order. Empty chunks, gaps, overlaps, interleaving, duplicates, early/late completion, and aggregate-limit violations fail closed. Memory and output spooling are bounded; small complete NARs may remain in memory before spilling to disk.

## Optional prestart task

A backend may add one `prestart` task in the build's job/group to prepare `nix.conf`, credentials, proxies, mounts, or directories. Operators configure its driver, bounded resources, and kill timeout. The timeout is termination grace, not a prestart runtime deadline.

Client data is never interpolated into the command or driver configuration. Prestart failure prevents build startup and terminates the attempt without retry.

## Optional allocation sidecars

The group or named backend may supply `environment` and an array of `sidecars`.
Both default to empty; a named backend replaces the corresponding group value,
including when it explicitly supplies an empty map or array. Worker environment
values override inherited OTLP endpoint/protocol settings. `TELCHAR_*`, `NOMAD_*`,
`TRACEPARENT`, and `TRACESTATE` are reserved on the worker.

Each sidecar has `name`, `driver`, `driver_config`, `resources`,
`kill_timeout_seconds`, optional `environment`, and optional `templates`.
Templates supply `destination` under `local/` and `data`; Nomad renders them with
0600 permissions and `change_mode = "noop"`. Configuration is operator-owned;
client build data is never interpolated into these tasks. Do not embed credentials
in environment values or template literals published in Nomad job specifications.

Sidecars use `prestart` with `sidecar = true`, share the allocation's bridge
network, and stop after the main task exits. Running does not mean application
readiness: exporters must tolerate receiver startup and flush within their kill
timeout. Sidecar failure can fail the allocation under the no-restart policy.
Optional telemetry sidecars do not add a build-protocol dependency.

At most eight sidecars are accepted. Names must be unique and cannot be `build`,
`prestart`, or start with `connect-proxy-`. Environment maps allow at most 64 entries,
4096 bytes per value, and 16 KiB total. Each sidecar allows at most 16 templates and
64 KiB total template data. Driver configuration and resources use the same bounds
as the build task. Collector images, receiver/exporter configuration, and log filters
belong to deployment configuration, not Telchar.

## Optional worker completion hook

The Nomad group or named backend may configure `completion_hook` and
`workload_identities`. A named backend replaces the corresponding group value;
`workload_identities = []` clears inherited identities. Without a hook, worker
build and output transfer behavior is unchanged.

```toml
[backends.nomad.primary.completion_hook]
command = ["/opt/helpers/complete"]
timeout_seconds = 10
failure_policy = "continue"

[[backends.nomad.primary.workload_identities]]
name = "artifact_authorization"
audiences = ["operator-selected-service"]
ttl_seconds = 3600
env = false
file = true
```

The worker executes the command directly after a successful Nix result and exact
output-set validation, before querying output metadata and exporting outputs.
Both `Built` and `AlreadyValid` invoke it; failed builds do not. The helper runs
in the allocation, not inside the build sandbox or shared Nix daemon. It may
query the configured store and attach signatures. The worker queries signatures
after the command and preserves them through callback import.

Stdin contains a bounded JSON object with `version = 1`, `derivation_path`,
`outputs` (objects with `name` and `path`), `outcome` (`built` or `already-valid`),
`store_uri`, `execution`, and `observed`. Execution fields are `backend`,
`namespace`, `job_id`, `allocation_id`, `task`, and `shared_build_digest`.
Observation fields `build_request_started_at` and `build_result_received_at`
are Unix milliseconds measured by the worker, not exact daemon execution times.
No derivation environment or authentication proof is included. A `built` result
is an observation of the daemon result, not proof this allocation independently
constructed an output when the shared daemon coalesces work. `already-valid`
must not be interpreted as construction by this allocation.

`failure_policy` is required. `continue` permits output transfer after command
failure or timeout; use it for optional signing integrations. `fail` reports a
terminal worker failure before exporting outputs, distinct from a Nix build
failure. Neither policy retries the command. Replacement allocations can observe
the same outputs again; helpers must tolerate repeated invocation. There is no
helper response protocol or receipt persistence.

Commands allow at most 64 arguments and 16 KiB total argument bytes. Timeout
(default 10 seconds) must be 1 through 300 seconds and strictly below transfer
idle timeout. Remaining worker runtime and connection lifetime further bound
execution. Timeout includes stdin delivery; the worker terminates the command's
process group and reaps the command. Stdout and stderr are discarded. Diagnostics
report only bounded failure classification and exit status, never command output.
Helpers own detailed secret-safe diagnostics.

The child environment contains `PATH`, `TMPDIR`, `LANG`, `LC_ALL`, configured
worker environment entries, and delivery variables for additional identities.
Callback credentials and capabilities are not passed. Missing optional identity
delivery variables do not prevent worker startup; helpers handle unavailable
credentials according to hook policy. File identities use `NOMAD_SECRETS_DIR`
and Nomad's `nomad_<identity-name>.jwt` file. The helper shares the allocation's
filesystem and UID, so environment filtering is not a security sandbox.

Additional identities apply to the build task only, independently of callback
authentication. At most eight identities and eight audiences per identity are
allowed. Names are unique ASCII letters, digits or underscores, at most 128
bytes; `telchar_transfer` is reserved. Audiences are nonempty, at most 256 bytes,
without control characters. TTL is 1 through 86400 seconds. At least one of
`env` or `file` must be true. Prefer file delivery; never embed tokens or private
keys in configuration, store paths, driver settings or logs. Federation, signing,
registration and external policy belong to operator-owned helpers. No daemon
post-build-hook or external signing service is required for ordinary operation.

## Logs and outputs

After the complete input closure is valid, the worker runs normal-mode `BuildDerivation` through its configured Nix daemon.

During `BuildDerivation`, the worker sends bounded `LogChunk` frames. The callback validates and publishes them in order to attached process-local leader and follower sessions before the terminal result.

Each session has a byte-bounded `live_log_queue_bytes` queue. Execution and callback threads never wait for client writes. Overflow drops oldest chunks and prepends `\n[telchar: earlier build logs truncated]\n` to retained output; slow or disconnected clients do not fail the build. Client delivery is live-only, without restart/reconnect replay. Optional [log archives](operations.md#stores-and-retention) are separate; PostgreSQL never stores log bytes.

After `BuildDerivation` succeeds, the worker returns exactly the declared outputs. The job and callback bind fixed-output method, algorithm, digest, and Nix content-address metadata to the admitted specification. Before acknowledging each output, Telchar checks metadata, references, NAR identity/structure, expected paths, content authority, and gateway registration.

Missing, extra, corrupt, duplicate, oversized, out-of-order, or rejected output data fails the build.

## Recovery and failure

Telchar persists the backend name, deterministic job ID, expected outputs, and admitted build specification. Callback replay records separately retain bounded allocation and nonce identity. It never stores secret credentials, capabilities, NAR bodies, or logs in PostgreSQL.

After restart, Telchar checks gateway outputs first, then resolves the persisted backend name through current configuration and adopts only the active attempt's deterministic job ID. Never change that name's endpoint or namespace with work in flight. Workers do not reconnect after callback failure.

`max_retries` defaults to `0` and counts infrastructure retries after the first attempt: `2` permits at most three attempts. Each has a persisted ordinal and deterministic job ID. Missing jobs, failed/lost allocations, and API transport failures may advance the identity after bounded exponential backoff with jitter. The original BuildDerivation timeout spans submission, monitoring, backoff, and all retries; it never resets.

`cleanup_timeout_seconds` defaults to 30 seconds, accepts 1–120 at group or backend level, and shares one API budget across status, allocation checks, and non-purging stops for an exact execution. It is independent of the build deadline and also bounds recovered status checks. Capacity reconciliation uses the shortest configured cleanup budget, with each request also respecting its backend budget. A cursor survives inventory reload so stalled executions cannot monopolize passes. Database connection/query bounds are separate. Timeout leaves termination unconfirmed and retains obligations, capacity, and inputs until exact cleanup.

A lost allocation is a failed attempt, not proof that its worker stopped. Telchar accepts possible duplicate execution: it requests a best-effort stop, releases the lost attempt's obligation, and allows bounded retry even if stop fails. Stopped jobs reconcile when all allocations are complete, failed, or lost; already-stopped jobs receive no further stop requests. Callbacks without active execution are logged and ignored. Attempt fences prevent stale completion from overwriting successor or terminal results.

Timeout and cancellation stop only the active deterministic job without purging it and never retry execution. Callback-recorded build failures, transfer failures, invalid configuration, persistence failures, and client log delivery failures are terminal. A retry remains on the configured backend; Telchar does not move the build to another compatible backend. Stale callbacks from a replaced attempt fail identity resolution after the active job ID rotates.

## Cache publication

An optional bounded post-success executable may invoke operator tooling such as Attic or `nix copy`. Publication failure does not change a build Telchar has already validated and completed.

Cache credentials and trust policy stay outside client requests and outside generated Nix configuration. Telchar still does not implement a binary-cache protocol.

## ARM64 worker image

Build `packages.aarch64-linux.telchar-nomad-worker-oci` on a native ARM builder:

```sh
nix build -L --no-link --builders '' .#packages.aarch64-linux.telchar-nomad-worker-oci
```

Native ARM CI scans/publishes
`ghcr.io/techcyte/telchar-nomad-worker:<version>-arm64` (`main-arm64` for main).
Unsuffixed tags are x86; no multiarch manifest is provided. Deploy a verified
immutable digest. This allocation worker image is not an EC2 boot image:
`telchar-gateway/nix/images/telchar-nomad-arm-ami.nix` owns the host AMI;
enrollment, disks, roles, Spot lifecycle and scaling belong to deployment.

## Configuration shape

Remote-only gateways must explicitly set top-level `route_trivial_local = false`.
To enable trivial-local routing instead, configure a local backend and name it in
`local_trivial_backend`; compatible trivial jobs then bypass Nomad even when its
priority or locality score is higher. See [trivial-local routing](operations.md#trivial-local-routing).

All Nomad backends share the required `[backends.nomad_callback]` listener (not a top-level `[nomad_callback]`):

```toml
[backends.nomad_callback]
bind = "0.0.0.0:7443"
public_url = "wss://telchar.example.invalid/callback"
maximum_connections = 64
maximum_header_bytes = 16384
maximum_body_bytes = 65536
authentication_request_timeout_seconds = 10
shutdown_drain_timeout_seconds = 30
maximum_jwks_bytes = 1048576
```

Each `[[backends.nomad]]` entry supplies defaults to named child backends, as in SSH configuration. Children override defaults; lists and structured tables replace rather than merge. The child key names the backend, so a `name` field is invalid.

Each backend configures endpoint, namespace, node pool, credentials, capacity, retries, constraints, resources, driver/`driver_config`, store, transfer authentication/limits, and optional prestart task. `node_pool` can be set on group or child and defaults to `default`.

```toml
[[backends.nomad]]
system = "x86_64-linux"
namespace = "telchar"
maximum_concurrent_builds = 4
max_retries = 2

[backends.nomad.primary]
endpoint = "https://nomad-primary.example:4646"
node_pool = "builders-primary"

[backends.nomad.overflow]
endpoint = "https://nomad-overflow.example:4646"
node_pool = "builders-overflow"
maximum_concurrent_builds = 2
```

`primary` and `overflow` inherit system, namespace, and retries. Required values may come from group or child; names must be unique across all defaults groups.

`maximum_concurrent_builds` limits logical builds using the backend; a retry keeps that logical build's permit while replacing its Nomad execution attempt. `max_retries` is bounded to `100` and should normally remain small.

Normal placement locality is advisory. Validated successful output completion records `NodeID` from the verified allocation. Consumers on the same named backend receive soft `${node.unique.id}` affinity, weight `50`, toward the producer with the largest sum of retained input NAR bytes from the current gateway closure. Scores saturate at `u64::MAX`; ties choose the lexicographically greatest node ID. Unknown locations omit affinity; output-only recovery and already-valid results create no producer. Missing nodes allow normal placement; a syntactically valid historical node ID may still receive the job-priority bonus, since Telchar does not probe Nomad nodes. Routing does not query node capacity, reconstruct branches, or switch backends for queued work; locality adds no hard constraint, reservation, resubmission, or deadline change.

### Shared-store speculative dependents

Each named child backend may set `shared_node_store = true` (default `false`).
Enable only when allocations on a node use the same Nix store. A per-allocation
store must leave this disabled. This setting does not provision or share a store.

With gateway `direct_store_speculative_dependents = true`, a dependent may run
while prerequisite output transfer validates. Its hard `${node.unique.id}`
constraint comes from the authenticated active producer attempt, not advisory
producer history. All unresolved prerequisites must agree on the same backend
and node; a backend permit must be immediately available.

`speculative_placement_timeout_seconds` is a named child setting, default `5`,
range `1..120`. Speculative status polling is capped at one second independently
of ordinary `poll_interval_seconds`. Pending placement withdraws on timeout or
when the last prerequisite validates. Stop and terminal allocation cleanup must
be confirmed before obligation/permit release. Normal scheduler readmission then
uses gateway-retained inputs without the hard node constraint; `max_retries`
does not authorize or count this placement fallback.

Validated child outputs stay provisional and unrooted until exact prerequisites
succeed. Failed prerequisites cancel or discard the child. Worker/gateway transfer
metadata includes a bounded complete output closure before NAR transfer; oversized
closure metadata is rejected under the configured frame limit.

A withdrawn wait is durable, including original deadline and prerequisite links.
After daemon restart it remains monitored while prerequisites wait, but fails
closed once they resolve instead of submitting an execution without a recoverable
job identity. A later client request can reconstruct missing work. Do not treat
withdrawal as a guarantee of execution continuation across restart.

Placement constraints are operator-supplied Nomad left target, operand, and right target values rendered directly into each generated job:

```toml
[[backends.nomad.primary.constraints]]
attribute = "${attr.cpu.arch}"
operator = "="
value = "amd64"

[[backends.nomad.primary.constraints]]
attribute = "${node.class}"
operator = "="
value = "general"
```

The required `[backends.nomad.<name>.resources]` table is the default resource profile. Its priority minimum/default are `50`, with implicit maximum `55`; an operator may bound it explicitly:

```toml
[backends.nomad.primary.resources]
cpu_mhz = 2000
memory_mb = 4096
memory_max_mb = 8192
disk_mb = 16384

[backends.nomad.primary.priority]
minimum = 40
default = 50
maximum = 60
```

Additional profiles map one operator-advertised Nix system feature to resources, bounded priority policy, and optional additive placement constraints:

```toml
# The selector must also be advertised by supported_features.
supported_features = ["big-parallel", "overflow-aws"]

[[backends.nomad.primary.resource_profiles]]
name = "overflow"
required_feature = "overflow-aws"
cpu_mhz = 4000
memory_mb = 8192
memory_max_mb = 16384
disk_mb = 32768
priority_minimum = 50
priority_default = 60
priority_maximum = 70

[[backends.nomad.primary.resource_profiles.constraints]]
attribute = "${node.class}"
operator = "="
value = "aws-overflow"
```

`memory_max_mb` is optional and maps to Nomad's maximum memory limit. When present it must be greater than or equal to `memory_mb`; omitting it preserves Nomad's standard hard-memory behavior. The field is accepted in default, resource-profile, and prestart resource tables.

No mapped feature selects `default`; one selects its profile; multiple mapped features fail as ambiguous. Unknown required features remain incompatible. Profile constraints append to base constraints. Features request placement, not authorization: operators must bound advertisement, mappings, resources, priority, constraints, and queue/concurrency.

Jobs start from the selected `priority_default`. With `producer_affinity_priority = true` (the service-wide default), a valid same-backend producer-node affinity adds `5` once, capped at the selected profile maximum and absolute `100`. Explicit bounds and profile base priorities are preserved. Disabling the switch removes both this bonus and the Telchar queue bonus, not the soft node affinity (weight `50`). Minimum/maximum also bound operator adjustments. Derivations cannot supply numeric priority. Nomad priority affects preemption when enabled, not pending-job order. Dependency readiness and Telchar admission remain separate gates. The Telchar queue bonus cannot reorder already-admitted permit waiters or submitted Nomad jobs; with generous subject active limits, work may leave that queue before backend capacity is available.

Profiles do not infer CPU, memory, priority, or placement from derivation/closure size, input count, or presumed cost. Constraints can select GPU nodes but cannot reserve GPUs; device reservations remain roadmap work.

Limits bound profile and constraint counts and field sizes, manifest count and bytes, individual and aggregate NAR sizes, metadata, buffers, per-frame log bytes, per-attached-session live-log queues, idle time, total runtime, connection lifetime, authentication, replay retention, and diagnostics. The callback enforces setup and output-collection phase deadlines in addition to the total connection lifetime. Reconnect limits remain strict configuration input but are not yet enforced because the current worker does not reconnect. Unknown fields or unsafe credential files fail startup.

Consult `crates/telchar/tests/service_config.rs` for complete exercised TOML examples until a generated configuration reference exists.

## Autoscaling

Telchar emits [required-demand and offered-capacity gauges](metrics.md#autoscaling-signals),
not scaling actions. Export OTLP through your collector to Prometheus/Mimir first;
there is no Telchar scrape endpoint. The following templates assume a single
active gateway selected with `service_name="telchar"` in the collector's Prometheus
translation (adjust that resource selector to your collector configuration).
They adapt the queued-minus-unplaceable pattern from Mic92's MIT-licensed
[nix-grpc-store, Autoscale builders](https://github.com/Mic92/nix-grpc-store/blob/master/docs/farm.md).

For a plain x86 pool, define this recording rule in your Prometheus-compatible
backend. All selected required label sets must actually be serviceable by the
pool you scale. Select `capacity_class="ordinary"` to exclude dedicated local
trivial demand from remote scaling. `features=""` is an explicit no-feature requirement, not a wildcard.

```yaml
groups:
  - name: telchar-autoscaling
    rules:
      - record: telchar:placeable_queued:x86_plain
        expr: |
          sum(clamp_min(
            telchar_sched_queued{service_name="telchar",system="x86_64-linux",features="",capacity_class="ordinary"}
            - telchar_sched_unplaceable{service_name="telchar",system="x86_64-linux",features="",capacity_class="ordinary"},
            0
          )) or vector(0)
```

`or vector(0)` makes a disappeared label set an empty queue. Protect the controller
with a separate gateway/collector freshness alert and pause scaling on telemetry
outage; otherwise that same fallback hides an outage. Size evaluation/cooldown for
the 60-second release maintenance interval plus maintenance work, collector
export and infrastructure startup time. Polling more often does not refresh the
gateway snapshot more often.

A **Nomad Autoscaler** policy for an operator-managed AWS ASG of Nomad clients
(using its Prometheus APM, threshold strategy and aws-asg target plugins):

```hcl
scaling "telchar-x86-clients" {
  enabled = true
  min     = 1
  max     = 10
  policy {
    evaluation_interval = "30s"
    cooldown            = "5m"
    check "placeable-queue" {
      source = "prometheus"
      query  = "telchar:placeable_queued:x86_plain"
      strategy "threshold" {
        lower_bound = 1
        upper_bound = 4
        delta       = 1
      }
    }
    target "aws-asg" {
      aws_asg_name        = "telchar-x86-clients"
      node_class          = "telchar-x86"
      node_drain_deadline  = "1h"
      node_purge          = "false"
      node_selector_strategy = "empty_ignore_system"
    }
  }
}
```

This adds/removes one client outside the queue bounds; configure plugin credentials,
region, node class, drain behavior and permissions in your Autoscaler deployment.
It scales infrastructure, **not** Telchar's deterministic per-build batch jobs or
`maximum_concurrent_builds`. Do not autoscale those generated jobs' group counts.
A configured Nomad backend can remain healthy and have logical slots even when
its cluster lacks physical capacity; also watch `telchar.nomad.pending` and
placement latency. Fixed backend slot limits may still bound throughput after
adding clients. A pool at zero can still be placeable if its Nomad backend remains
configured; removing the last compatible configured backend makes demand
unplaceable and suppresses this signal.

A **KEDA** `ScaledObject` can use the same rule for a deployment-owned Kubernetes
builder Deployment (not a Telchar Nomad job). The Prometheus trigger is:

```yaml
apiVersion: keda.sh/v1alpha1
kind: ScaledObject
metadata:
  name: telchar-x86-builders
spec:
  scaleTargetRef:
    name: telchar-x86-builders
  pollingInterval: 30
  cooldownPeriod: 300
  minReplicaCount: 1
  maxReplicaCount: 10
  triggers:
    - type: prometheus
      metadata:
        serverAddress: http://prometheus.monitoring.svc:9090
        metricName: telchar_placeable_queue_x86_plain
        query: telchar:placeable_queued:x86_plain
        threshold: "4"
        activationThreshold: "0"
```

Builder discovery/inventory refresh, authorization and termination/drain integration
must be supplied by that deployment. KEDA does not manage Nomad nodes. These are
integration templates, not a deployment qualified against live AWS/Nomad/Kubernetes.

**Do not join capacity and demand blindly on feature equality.** A builder offering
`big-parallel,kvm` may serve no-feature or `kvm` demand, unless its mandatory features
exclude those requests. Multiple pools can serve the same demand; select ownership
explicitly to avoid scaling each pool for the same queue. `builtin` requirements
are architecture-independent, not native x86/ARM capacity. Running is labelled by
requirements, unlike capacity. Queue emptiness is never proof workers are idle:
wait for running/collecting work and drain before destroying clients. Preserve
exact backend identities for in-flight recovery; autoscaling must not redirect or
resubmit active work.

Assigned builds carry the attempt-bound `output_substitution` policy in their
manifest. Inputs are prepared (including configured substituter fallback), rooted,
and rechecked before build options apply. `force_off` disables output substitution
only on the build connection; late missing inputs fail without fetching. This
requires matching worker binaries/images; gateway-only rollout is insufficient.
