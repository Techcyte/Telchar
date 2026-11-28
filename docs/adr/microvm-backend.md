# Managed MicroVM build execution

## Status

Retired feature. This ADR records the original design and approved limits, not
current behavior or deployment approval. Support was removed in `d526a1d4464a`;
`71a98ad61fa9` is the last pre-removal revision. The [historical operator guide](../microvm.md)
records later interfaces and qualification, which differed from some proposals here.

## Scope

The proposal added one admitted ARM64 build per AWS Lambda MicroVM while preserving
stock Nix ingress, fair coalescing, gateway-store authority and single-active ownership.
Launching/terminating managed execution was a narrow exception to the
[architecture](../design.md) compute-provisioning non-goal. Images, networks, IAM,
fleets and deployment remained operator-owned. Compilation and image construction
were not evidence of recovery, capacity or snapshot cryptographic safety.

## Existing extension points

Paths are repository-root-relative; the table records the boundaries used by the design.

| Boundary | Owner | Constraint |
| --- | --- | --- |
| Compatibility/capacity | `crates/telchar/src/backend/mod.rs` | Exact system/features; existing permits, no second scheduler |
| Selection/execution/adoption | `crates/telchar/src/backend/routing.rs` | Explicit branch, no plugin registry |
| Build/attempt identity | `crates/telchar/src/persistence/shared_builds.rs` | One active execution; attempt agreement |
| Recovery | `crates/telchar/src/shared_build/recovery.rs` | Exact valid gateway outputs first |
| Ownership | `crates/telchar/src/service/singleton_ownership.rs` | Database generation fences writes, not AWS |
| Worker transfer/build | `crates/telchar-nomad-worker/src/lib.rs` | Shared mechanics without Nomad identity |
| Callback admission | `crates/telchar/src/nomad/callback.rs` | Nomad job/allocation checks cannot authenticate MicroVMs |

Local, static SSH and Nomad were the existing backend kinds; recovery distinguished
output-only from adoptable execution. A remote launch needed its own intent ledger,
not the local executor aggregate. Nomad's optional `max_retries` for infrastructure
failures was separate; this ADR neither inherited nor changed it.

## Provider contracts

The design relied on the following documented contracts, not a fresh API review:

- [RunMicrovm](https://docs.aws.amazon.com/lambda/latest/microvm-api/API_RunMicrovm.html):
  case-sensitive `clientToken`, 1–128 characters. No specified retention/recovery
  window adequate to justify arbitrary future replay.
- [ListMicrovms](https://docs.aws.amazon.com/lambda/latest/microvm-api/API_ListMicrovms.html):
  image/version filters and ID/image/version/start/state results, but no client token
  or hook payload. Image/time proximity was not launch identity.
- [GetMicrovm](https://docs.aws.amazon.com/lambda/latest/microvm-api/API_GetMicrovm.html):
  exact ID, eventually consistent state. Polling proved neither readiness nor absence.
- [Launch lifecycle](https://docs.aws.amazon.com/lambda/latest/dg/microvms-launching.html):
  maximum 16 KB runtime payload and provider-injected `microvmId` in `/run`.
  Endpoint traffic began after HTTP 200 from the hook; outbound connection could
  precede gateway receipt of the launch response. CPU activity was not endpoint
  traffic; asynchronous builds needed suspension disabled or an appropriate idle
  duration, never snapshots as build recovery.
- [TerminateMicrovm](https://docs.aws.amazon.com/lambda/latest/microvm-api/API_TerminateMicrovm.html):
  exact ID. Request acknowledgment was not observed termination; cleanup needed
  bounded polling and durable unresolved obligations.

## Decision summary

The approved first-release limits were no ambiguous launch replay and output-only
restart recovery. Admission, cleanup and fresh-process startup below describe the
original proposal. Unknown token retention/late acceptance could not justify replay
or automatic unknown-ID capacity release. Snapshot risk was later accepted under
the constraints below; deployment IAM still needed review.

## Proposed launch transaction

Create a random gateway intent ID, linked to the exact shared-build attempt under
current ownership, before any remote call. Keep provider ID separate from derivation
identity and list order. The proposed record contained:

- Intent/attempt/specification digest/backend; immutable account/region/image/version
  and deployment digest.
- Client token and exact request digest excluding secrets; phase, creator generation
  and timestamps.
- Admission cutoff, provider lifetime, nullable provider ID and independent cleanup
  status, with transitions comparing exact attempt/intent.
- Bootstrap verifier, expiry and consumption state—never bearer bytes, NARs or logs.

A digest could not reconstruct secret payload bytes. Disable SDK launch retries;
use a unique token only as defense in depth. Exact-ID reads/termination could use
bounded backoff without replacement execution.

One fenced transaction marked `dispatching` and granted one local dispatch, committing
before AWS. A crash before the call was indistinguishable from a lost response:
availability was sacrificed to avoid duplicate builds. A successful response needed
account-scoped context, expected image/version and bounded identity before atomic
binding. Conflicting IDs were incidents, not last-write-wins updates.

Launch phases `prepared`, `dispatching`, `bound`, `ambiguous`, `closed` were not shared
build states. Cleanup survived success/failure independently. New mutable tables
required append-only migrations and ownership triggers.

### Crash and ambiguity matrix

| Boundary | Proposed handling |
| --- | --- |
| Before launch-record commit | No remote call; ordinary admission/queueing |
| Prepared, not dispatching | Issuer could dispatch after cutoff/cancellation checks; restart abandoned it because bearer was not persisted |
| Dispatching, no bound ID | Ambiguous; never launch again |
| Response received, ID commit fails | No build authorization; surviving process could retain exact response for fenced reconciliation, otherwise ambiguity remained |
| Bound ID, worker not admitted | Current owner could authorize only the original bounded bootstrap |
| Admitted session, gateway dies | Outputs-first; incomplete transfer failed; cleanup remained |
| Some outputs registered | Not success until every expected output validated |
| All outputs valid, no terminal result | Outputs-first recovery recorded success; cleanup remained |
| Termination requested, unconfirmed | Bounded exact-ID retry/query; cleanup pending |
| ID unknown through cutoff | Fail as launch-ambiguous; retain capacity/cleanup quarantine |

`creation + maximum duration` could not release unknown-ID quarantine: acceptance
might be delayed and request timeout did not cancel server work. Safe automatic
release needed a provider-guaranteed start bound; otherwise explicit operator
reconciliation was required. This blocked unattended capacity reuse, not exact-ID
cleanup. Provider lifetime was defense in depth, not an invented release margin.

## Proposed early worker rendezvous

Replace the experimental opaque TCP relay with a bounded application bootstrap.
Intent, expiring capability, callback URL and trust configuration arrived through
`/run`; a fresh TLS client connected after restore. Public TLS termination remained
operator-owned, not a new native Telchar TLS service.

Authenticate before retaining a wait slot. Capability possession proved knowledge
of initialization, not independent AWS identity. Send no manifest, inputs or build
authorization until API-returned ID was durably bound and matched hook-reported ID.
Never bind solely from bearer assertion. Admission cutoff, global/per-backend pending
limits and message byte/time limits bounded waiting and unauthenticated connections.

A fenced admission transaction checked owner, exact attempt, nonterminal build,
provider ID, verifier, expiry and unused session slot, then consumed it. A crash
before manifest delivery still forbade replay. Identical `/run` was idempotent;
a different binding failed. Using callbacks to recover lost launch replies needed
stronger identity binding or explicit acceptance of trusted-image attestation,
not an implementation shortcut.

## Ownership and first-release recovery boundaries

Lease checks immediately before AWS mutations could not make them atomic. A paused
old owner might launch after losing authority, but could not authorize a build or
write through its expired generation. New owners never redispatched `dispatching`
intents. Fencing also could not undo an issued store import: validation and eventual
outputs-first reconciliation remained necessary.

Stale owners had to stop callback/store activity and could not terminate from stale
cancellation state. Cleanup belonged to current ownership and survived process death.
Known ID meant inspection/cleanup, not restoration of a dead WebSocket. After restart,
exact complete gateway outputs won; otherwise the interrupted build failed and its
known VM was terminated. Durable reconnect/transfer resume was outside the release.

## Approved first-release limits

Travis approved:

- Fail ambiguous launches without relaunch or callback-only ID binding. Retain
  quarantine until operator reconciliation; no guessed time-based release.
- Recover exact validated gateway outputs, otherwise fail/terminate interrupted
  execution. No running-build adoption or resumable-WebSocket claim.

Neither decision authorized discarding unknown execution or terminating unrelated VMs.

## Capacity quarantine and operator reconciliation

In-memory dispatch permits could not represent remote cost after process death.
Durable reservations counted all nonreleased intents across owner generations that
shared either backend name or account/region. A renamed policy could not evade them.
The requesting policy's limit applied to that combined count; differing alias limits
were not a separate account-wide quota. A short shared transaction lock serialized
admission, with provider I/O outside it. Fair scheduling remained unchanged and
followers incurred no second execution charge.

Build completion could release subject admission while remote capacity stayed reserved.
Known IDs required observed terminal state or explicit resolution; failed ambiguous
intents retained reservations. Startup reconstructed obligations before dispatch.
Exhausted quarantine made a backend unschedulable, not eligible for migration of the
same execution. Aggregate launch-rate and unresolved-intent limits bounded API traffic.

Keep inspection read-only and bounded: identity/phase/time/cleanup/failure summaries,
never capabilities, hook bodies or credential hashes. Repair went through a separate
local-administrator interface on the active daemon, fenced and compare-and-set against
the exact unresolved intent—not direct database edits. The proposed resolutions were:

1. Attach exact provider ID with audited launch-linking evidence, such as a recovered
   successful response. Verify account/region/image/version; resemblance alone was
   insufficient. Attachment enabled cleanup, never build resurrection/admission.
2. Record exact-query verified termination of a bound ID.
3. Release capacity with explicit remote-risk acceptance, intent/reason/evidence,
   actor/generation/database time. No automatic TTL or blanket reset.

Release preserved cleanup and audit. Later exact identity remained actionable even
after release; token/list matching could not discover all orphans. Operators could
instead disable dispatch. Later implementation used the [root-authenticated local interface](../microvm.md#local-administrative-resolution),
not a public mutation endpoint.

## Credential and transport proposal

Generate a fresh 256-bit capability from OS entropy after intent creation. Persist
only verifier/expiry/consumption. Carry bearer in bounded `/run` and runtime-only
`0600` file, never Nix configuration, database, arguments, telemetry or diagnostics.
Pre-dispatch process death abandoned the intent rather than changing payload under
the same token. Dispatch required the committed verifier and original in-memory payload.

Use a versioned MicroVM schema/route, not experimental headers/certificate transport.
External WSS required hostname/certificate validation, no insecure mode or URL userinfo.
A private plaintext hop behind TLS termination was deployment wiring. Proxy logs
needed redaction; frame/idle limits had to allow silent compilation within deadlines.

Extract only backend-independent transfer mechanics, preserving Nomad allocation/job
authentication and wire contract. Synthetic Nomad identities, blanket crate renames
and generic plugins were rejected. The concrete extraction needed a full read of
callback service/protocol and real-store tests first.

Validate MicroVM limits against gateway admission: path/metadata counts, per-NAR/total
bytes, chunks, live logs, disk reserve and input/build/collection/whole deadlines.
Production NAR validation and typed import remained mandatory. Independent declared
metadata, admitted outputs and fixed-output addresses were authoritative. Receipt
followed gateway registration, not worker success. No log replay or partial resume.

## Image startup and snapshot safety proposal

Snapshot only a minimal hook supervisor, not a live daemon, TLS client, gateway
connection, execution credential or initialized OpenSSL application. Bake immutable
Nix/worker closures and GC roots. `/ready` checked static prerequisites; validation
could start separate fresh processes but not leave them in the source snapshot.

`/run` atomically installed binding, started a fresh root daemon with nonroot build
users, `sandbox=true`, `sandbox-fallback=false`, then fresh-execed the worker. Socket
readiness required a protocol check, not sleep. Duplicate hooks could not duplicate
processes; conflicting hooks failed. Startup failure denied admission. Local deadlines
killed the execution process group. Active suspend/snapshot was rejected; warm suspended
builders were not proposed.

Travis accepted residual snapshot/PRNG risk as documentation-only, not a release
blocker. AWS-patched system OpenSSL did not replace Nix-linked OpenSSL. Fresh startup
avoided captured application state but did not prove cryptographic uniqueness. No
crypto replacement, inventory campaign or external sign-off was required; fresh
processes and no active-build capture remained constraints.

Pin ARM64 image ARN/exact numeric version and package provenance; require successful,
active state. No implicit x86 emulation. Deployment owned publication, privileged
capabilities and rebuilds for the [base image lifecycle](https://docs.aws.amazon.com/lambda/latest/dg/microvms-images.html)
(available/deprecated/expiring/expired/recalled). Sandbox capabilities needed qualification.

Set provider lifetime explicitly, with shorter local execution and transfer/cleanup
budgets. For outbound-only work, set idle threshold beyond maximum execution lifetime,
set required suspended-duration and disable auto-resume. `autoResumeEnabled=false`
alone did not disable suspension. [IdlePolicy](https://docs.aws.amazon.com/lambda/latest/microvm-api/API_IdlePolicy.html)
measured inbound proxy traffic, required at least 60 seconds, and could not suspend
legitimate silent builds. Defaults/omission needed verification.

## Cancellation, deadlines and cleanup lifecycle

Keep caller attachment, shared build and remote cleanup separate. Detach-and-finish
removed only the caller; other followers/execution continued. `cancel-running` used
the shared-build decision, not one follower disconnect as kill authority.

Prepared cancellation and dispatch competed on the same phase. Cancellation closed
unused intent/released reservation; stale reads could not dispatch afterward. After
dispatch, close admission and arbitrate shared terminal state: known IDs became
cleanup-pending, unknown IDs ambiguous. No relaunch. Late replies could bind only
for cleanup; late callbacks could not renew deadlines. Fenced terminal mutations
could not overwrite a recorded result.

Use separate provider/hook/rendezvous/input/build/collection/whole deadlines,
monotonic in-process time and database-time durable cutoffs. Provider lifetime did
not prove immediate local stop on disconnect. Supervision killed daemon children,
not just TLS client. Shutdown closed admission and boundedly drained; incomplete
work followed output-only recovery.

Admitted stream loss was terminal: stop transfer, fail incomplete build, queue exact
termination. No reconnect, import resume, replacement launch or attempt rotation.
Only preauthorization transport establishment could retry within the original cutoff
before session consumption. DNS/HTTP/TLS needed bounded calls, not merely a loop
checking time after blocking.

Current ownership persisted cleanup request before exact-ID termination, then boundedly
retried/polled independently of builds. Only exact successful `Get` reporting
`TERMINATED` (retaining termination time), or operator resolution, released capacity.
Acknowledgment, eventual-consistency errors and a single 404 did not prove absence;
no undocumented tombstone retention was assumed. IAM denial, throttling, unavailable
region or timeout stayed pending/alertable. Never terminate by image/list resemblance.
Original account/region cleanup context survived backend disablement.

Lease loss closed sockets and stopped new AWS/store work, though issued calls could
finish. A future authenticated handoff of a late exact response was optional, not
required for correctness; without it ambiguity remained. Stale owners could not
compensate by terminating. This was single-active fail-closed operation, not active/active.

## Transfer boundary

The proposal used `store/promotion.rs::validate_and_promote_nar` with admitted output
authority separate from worker metadata. Hashes, sizes, references, deriver and content
address had to validate before authoritative output recording and terminal success.
`WorkerSession` shared transfer/build mechanics; MicroVM connector/admission stayed
separate. Preserve TLNW Nomad callers/wire identity and bound pre-manifest waiting.

## Configuration and deployment responsibilities

Use the strict `service/config/{raw,model,validation}.rs` pattern for an optional
backend collection. These were proposed domains, **not a final TOML API**:

- Name, ARM64 system/qualified features, priority and capacity.
- Account/region, exact image/version, qualified resource class, lifetime/idle policy.
  Baseline versus elastic peak was not a hard per-build CPU/RAM guarantee; size Nix
  parallelism and disk admission for measured capacity. Clients could not select it.
- Bounded provider timeouts/polling/backoff, launch-rate/unresolved limits; no retry field.
- Callback listener/public WSS/protected hop, pending/active limits and auth deadlines.
- Transfer/staging/disk/time bounds and trust files; no bearer/shared secret in TOML.

Validate duration relationships/overflow, finite nonzero capacity, shape, URLs and
cross-backend names. No production SDK endpoint override: redirecting signed requests
was a security boundary. Test providers required isolated credentials/state. Persist
deployment fingerprint; unsafe in-place changes could not erase unresolved routing.
Keep exact cleanup context or require resolution before transition. No new SIGHUP API.

Deployment owned images/snapshots, VPC/subnets/security, DNS/TLS, IAM/credentials,
monitoring and cost alarms; Telchar only launched/terminated configured execution.
The original proposal left connector allowlists/network correspondence outside gateway
release gates; later implementation required an explicit VPC connector as recorded
in the [guide](../microvm.md#vpc-egress-policy).

Use a refreshable gateway-only credential source, attest account at startup and fail
closed. Review exact IAM action/resource support, not guessed wildcard least privilege.
The [provider security guide](https://docs.aws.amazon.com/lambda/latest/dg/microvms-security.html)
listed `lambda:RunMicrovm`, `lambda:GetMicrovm`, `lambda:TerminateMicrovm` and
`lambda:GetMicrovmImage`, illustrating image-scoped lifecycle access. Its broad
operator example was not a gateway policy: exclude image mutation, suspend/resume,
inbound/shell tokens. Outbound execution needed no endpoint token. Runtime roles
were optional (without one, no runtime CloudWatch/guest AWS access); use none unless
justified. Audit role-passing/connector permissions independently. Hook payloads
contained no gateway AWS credentials; sandbox builds could not inherit metadata
credentials or binding files.

Limit egress to callback DNS/TLS and explicit fixed-output fetch policy; ordinary
builds retained sandbox network restrictions. No inbound worker service/native gateway
TLS. Build users could not read capabilities, daemon credentials, signing keys or
host sentinels. Proxy frame/body/idle/redaction contracts needed executable coverage.
Metrics used bounded backend/reason labels for launch/auth/latency/reservations/cleanup/
bytes/deadlines. Intent/provider/path/subject identities belonged in protected events,
not labels; payloads, secrets, NARs and build-log bodies stayed out of control-plane records.

## Qualification boundaries

Local simulations tested serialization/orchestration, not AWS semantics. PostgreSQL,
TLS and isolated stores, native ARM runtime and live provider tests had separate
coverage. Production readiness still needed representative memory/disk/staging,
disk exhaustion, expiry, live failure/restart/fencing/concurrency and actual billing.
Live tests required explicit budget, account/region/resource ledger and exact-owned
cleanup authority. Residual snapshot risk remained accepted under fresh-process rules.

## Alternatives and invariant review

- **Token replay:** rejected without adequate retention/late-acceptance guarantees;
  SDK retry settings could not create them.
- **Callback or image/time binding:** rejected without stronger attestation; listings
  lacked launch identity.
- **Restart adoption:** deferred; `RUNNING` reconstructed neither socket nor staged import.
- **Snapshot a daemon with ordinary OpenSSL:** unqualified. Fresh startup avoided
  patching the full closure; remaining captured crypto consumers still needed review.
- **Synthetic Nomad identities:** rejected; reuse mechanics, not authentication fiction.
- **Generic executor framework:** rejected; explicit branch/narrow shared mechanics sufficed.

Core invariants: admitted specification and every validated gateway output decided
success; one dispatch grant/session per intent; ownership-fenced attempt/phase checks;
no automatic unknown-launch capacity release; cleanup independent of build state or
backend enablement. External calls/store imports were not database-atomic. Disconnect
never silently became a build retry.
