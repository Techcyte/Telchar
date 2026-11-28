# Lambda MicroVM backend

> Retired implementation and qualification record, not a deployment guide for
> current Telchar. MicroVM support was removed in `d526a1d4464a`; the last
> pre-removal revision is `71a98ad61fa9`. Commands, configuration and source paths
> below refer to that implementation unless a measurement names another revision.
> Current `crates/telchar/src/backend/mod.rs`, `crates/telchar/src/service/config/raw.rs`,
> `crates/telchar/src/operator.rs` and `flake.nix` expose no MicroVM backend,
> commands or images.

The experimental backend assigned one ARM64 derivation at a time to an AWS Lambda
MicroVM, validated outputs in the gateway store and retained durable cleanup
obligations. Recovery was output-only: no adoption or relaunch of interrupted
execution. AWS Lambda MicroVMs are distinct from ordinary Lambda functions.

## Performance warning and recommended use

Cold startup and input population made MicroVMs a poor default for sustained Nix
builds, despite working warm reuse. The design recommendation was host-local
reusable stores with per-build overlays on Nomad/EC2 workers, potentially Spot.
That was architectural judgment, **not a measured cost or throughput comparison**.
Spot scaling and interruption policy were separate work. Automatic MicroVM
advertisement or enrollment through worker discovery was not part of the design.

Potential uses were bursty demand and independently bounded VM isolation without
operating a worker fleet. Validated inputs survived only within a guest's lifetime;
termination lost that cache. No shared storage or EBS was required, and the
reviewed Lambda MicroVM APIs exposed no customer-managed EBS attachment interface.

An isolated ARM64 AWS qualification in `us-west-2` completed two sequential jobs
on one guest with fresh credentials, increasing epochs, distinct verified outputs
and validated reset after both jobs. A 32 MiB incompressible shared-input pair
measured **12.693 s cold and 2.110 s warm** through client submission/copy,
execution, output retrieval and reset (about 6.02×). These were **one sample each,
not medians, an SLO or an economics comparison**. Cold requested 7 of 14 input
paths; warm requested none. Worker input time fell from 5.721 s to 1.141 ms;
build time was approximately 155 ms for both. Distributed traces connected
gateway parents to guest worker phases.

This used a benchmark-only pinned-CA bootstrap and diagnostic instrumentation,
not an unmodified deployment image. No `eu-north-1` qualification was run.
Representative workloads and production readiness remained unqualified.

## Demand-driven retention

The retired implementation used these bounds:

- `idle_retention_seconds = 0` by default: clean reset drained immediately.
  Positive retention kept clean workers until their persisted idle deadline,
  capped by provider expiry. There was no launch without demand or nonzero warm floor.
- `maximum_concurrent_builds` counted reserved workers, including idle and
  ambiguous ones, not just active builds.
- `maximum_duration_seconds` bounded the whole VM lifetime, including idle time;
  quota reserved that lifetime once.
- `maximum_jobs_per_worker` defaulted to `100` (range 1–1,000,000). The final
  clean job atomically drained the worker.

Reuse required matching deployment fingerprint, current daemon ownership, an
unexpired idle deadline and enough remaining lifetime. Assignments had fresh
capabilities and increasing epochs. Idle reset required successful gateway
collection and authenticated teardown acknowledgment; failures drained. Neither
execution nor assignment delivery was retried. Restart drained predecessor
workers. Capacity remained reserved until exact termination observation or
explicit audited risk release.

With retention enabled, an authenticated exact-epoch report of `running` with
incomplete reset could keep a completed attempt busy for at most 30 seconds.
The PostgreSQL-time cutoff did not restart on maintenance passes; the worker
could not accept another assignment. Malformed, foreign, failed or expired reports
granted no grace. Reset observation ran every second, or at the cleanup interval
if shorter. Provider termination work kept the configured cleanup cadence. Batch
limits and provider request duration could delay observation beyond one second.

Both image entrypoints accepted `TELCHAR_MICROVM_MAXIMUM_STORE_BYTES` (default
8 GiB) and `TELCHAR_MICROVM_MINIMUM_FREE_BYTES` (default 1 GiB). Scans counted
allocated retained-store files and retained Nix metadata before import and before
freezing the lower store. These were admission checks, **not disk quotas**: an
import could overshoot before rejection, and private upper/metadata usage was
not capped. No GC ran against an active lower.

Local connected Rust fixtures exercised two builds in one supervised runtime,
retained inputs and omitted warm transfer. Control-plane fixtures simulated
provider boundaries for maintenance, authenticated delivery and later-epoch
admission. The AWS pair above established reuse on one real VM, not hard storage
quotas or performance across workload classes. A low-water ramp followed by a
15-second reuse-preference window before expansion remained a proposal.

## Read-only obligation inspection

The former `telchar operator microvm [--limit N]` read persisted capacity and
known-instance cleanup obligations without AWS calls or ownership acquisition.
It required an existing migrated database. Limits were 64 by default, range
1–256; rows were oldest-first by creation time and intent ID. This was a bounded
snapshot, not a complete inventory or total database/network deadline.

Rows included intent/backend/account/region/provider identity, phase,
`capacity_reserved`, `cleanup_pending`, and nullable worker fields `worker_state`,
`assignment_epoch`, `completed_jobs`. Counts advanced after validated reset, not
build-result receipt. Launch intents could outlive their initial attempts, so
worker epochs—not launch phase alone—identified retained assignments. Risk-released
known instances stayed visible until observed termination; unknown-identity
risk releases were absent from this view. Tokens, credential verifiers, digests
and operator evidence were excluded. The command granted no mutation authority.

The former `telchar operator microvm-audit [--limit N]` used the same limits for
immutable resolution summaries. Descending resolution IDs reflected sequence
allocation, not necessarily commit order. Summaries included resolution/intent/
provider identity, action, kernel-authenticated actor UID, owner generation and
Unix recording time. They survived cleanup, including releases without provider
identity. Sensitive free-form reasons/evidence were omitted; this was not a full
forensic export or a total deadline guarantee.

## Execution and qualification boundaries

The [backend ADR](adr/microvm-backend.md) records the launch and recovery rationale.
The retired implementation required:

- No launch retry. Ambiguity quarantined capacity until operator reconciliation;
  elapsed time did not prove remote absence. Ordinary cleanup required exact
  observed `TERMINATED`; risk release did not erase known-instance cleanup.
- Outbound WSS to `/microvm`, with operator-owned TLS termination and authentication
  separate from Nomad. Every expected gateway output had to register before success.
- Strict `[[backends.microvm]]` policies with bounded account/region admission and
  cleanup. Changes required restart; retained obligations needed configured
  account/region authority across backend aliases.
- Startup account attestation and exact image/version verification. Changed
  operation credentials required re-attestation.
- A protected binding and fresh daemon/worker in an execution PID namespace.
  Missing namespace capability rejected execution before commands started.

Local PostgreSQL/TLS/Nix fixtures simulated provider responses. Default transport
fixtures disabled sandboxing; the [native packaged-runtime contract](../tests/microvm/runtime-exchange.md)
separately exercised production sandbox policy. Neither established live AWS
qualification. Live failure/restart/fencing/concurrency, representative sizing,
deliberate disk exhaustion, provider expiry and billing remained unqualified.
Snapshot/PRNG risk was accepted without a cryptographic-uniqueness claim; fresh
process startup and production sandbox policy remained required.

## Unattended AWS credentials

The retired gateway used the AWS Rust SDK credential chain within
`provider_timeout_seconds`. It supported environment credentials and named profiles
with `aws_access_key_id`, `aws_secret_access_key` and optional `aws_session_token`.
The compiled SDK did not enable SSO, interactive login or `credential_process`.
Deployment supplied and rotated credentials; Telchar did not acquire them.

The documented protected-file wiring was:

```nix
services.telchar = {
  credentials = [{
    name = "aws-credentials";
    source = "/run/secrets/telchar-aws-credentials";
  }];
  environment = {
    AWS_SHARED_CREDENTIALS_FILE = "%d/aws-credentials";
    AWS_CONFIG_FILE = "/dev/null";
    AWS_PROFILE = "gateway";
    AWS_EC2_METADATA_DISABLED = "true";
  };
};
```

`%d` was the service's systemd credential directory. The source file belonged
outside the Nix store, readable by the credential loader, with this profile shape:

```ini
[gateway]
aws_access_key_id = OPERATOR_SUPPLIED_ACCESS_KEY
aws_secret_access_key = OPERATOR_SUPPLIED_SECRET_KEY
aws_session_token = OPERATOR_SUPPLIED_SESSION_TOKEN
```

Omit the token only when credentials do not require it. Never put secrets in Nix
expressions, generated TOML, environment values, images or logs. Inherited
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` took precedence
over the file and had to be removed. Disabling metadata prevented unintended
instance-role fallback. This example selected no production principal and did
not recommend long-lived keys.

Systemd copied credentials at startup. Rotation required refreshing the protected
source and a planned drain/restart before expiry; replacement and SIGHUP promised
no live rotation. Cleanup authority had to remain until all obligations resolved.
Signed STS attestation, image verification and changed-identity re-attestation
failed closed on missing, expired or wrong-account credentials, without mutation
retries.

## Same-source ARM worker and image context

Before removal, the flake exported the same-source, coordinated-version ARM worker
(including `bin/telchar-microvm-worker`) and execution OCI archive:

```sh
# Historical commands; require a pre-removal checkout and ARM64 Linux builder.
nix build --no-link .#packages.aarch64-linux.telchar-nomad-worker
nix build --no-link .#packages.aarch64-linux.telchar-microvm-execution-oci

nix build --impure --no-link --print-out-paths --expr '
  let flake = builtins.getFlake "git+file:///absolute/path/to/telchar-checkout";
  in flake.lib.microvmAwsContext'
```

The OCI image was published as `ghcr.io/techcyte/telchar-microvm-execution` at the
coordinated release version. `lib.microvmAwsContext` assembled the worker and
pinned Nix closure. Both compositions selected the pinned public CA bundle through
`SSL_CERT_FILE`; publicly trusted callbacks needed the full certificate chain
and matching hostname. Verification was mandatory, with no insecure mode. Image
rebuilds refreshed the bundle.

For private PKI, listener `--trust PATH` or `TELCHAR_MICROVM_TRUST_FILE=PATH`
**replaced**, rather than augmented, `SSL_CERT_FILE`. PEM bundles or a single DER
certificate were accepted. Explicit missing, empty, malformed or over-1-MiB trust
failed without fallback. Readiness checked availability/size; the worker parsed
certificates before connecting. Trust came from the PKI administrator, never an
unauthenticated endpoint or a private key.

The former ordinary-container wiring example was:

```sh
docker run --rm \
  --mount type=bind,src=/absolute/path/callback-ca.pem,dst=/run/telchar-microvm/ca.pem,readonly \
  -e TELCHAR_MICROVM_TRUST_FILE=/run/telchar-microvm/ca.pem \
  ghcr.io/techcyte/telchar-microvm-execution:YYYY.M.PATCH
```

This showed trust wiring, not sandbox or AWS qualification. The root-only
`/run/telchar-microvm` also held the binding: mount the file, not a directory hiding
it. Trust rotation required a fresh execution. The context contained no callback
server or private key; the OCI image was not the AWS base or a snapshot. Deployment
owned private-trust provisioning, AWS image construction, exact versions and
rollback artifacts. Evaluation proved neither ARM compilation nor runtime safety;
construction, selected-artifact sandbox tests and AWS lifecycle tests were separate
gates. The flake provisioned no AWS image, connector or deployment.

## AWS runtime configuration boundary

The reviewed [RunMicrovm API](https://docs.aws.amazon.com/lambda/latest/microvm-api/API_RunMicrovm.html)
exposed `runHookPayload`, execution role and connectors, not host-file bind mounts.
[Launch documentation](https://docs.aws.amazon.com/lambda/latest/dg/microvms-launching.html)
delivered the payload to `/run` after restore;
[image environment variables](https://docs.aws.amazon.com/lambda/latest/dg/microvms-images.html#microvms-images-env-vars)
were build-time, not per-launch. The Docker example was therefore not an AWS recipe.

The shipped AWS path used public roots and a publicly trusted callback certificate.
Its strict payload carried identity/capability, not certificate fields or private
keys. Private-CA retrieval during `/run` needed a deployment bootstrap integration
that the context did not supply. A trust-file path alone did not provision a file.
This API review was not live provisioning qualification.

## Image version policy

`image_version` selected an exact numeric version such as `"1"` or `"1.0"`:
positive major, optional nonnegative minor, canonical decimal without leading
zeroes, at most 128 bytes. Aliases such as `"latest"` were rejected. AWS verification
had to return the unchanged string in `SUCCESSFUL` and `ACTIVE` state.

## Optional monthly quotas

The retired backend accepted exactly one positive integer allowance:

```toml
[[backends.microvm]]
# Other required backend fields omitted.
[backends.microvm.quota]
monthly_vm_hours = 100
# Alternatively: monthly_usd = 50
```

Without `quota`, there was no monthly limit. Account/region aliases needed identical
policies, including absence of quota. Changes required restart. Accounting was local
to one gateway database, not shared with other gateways or AWS consumers.

Reservations covered the full provider lifetime, not build time or execution timeout:

- VM-hours meant elapsed instance-hours, independent of size.
- USD meant estimated maximum compute cost at supported image peak resources,
  from public regional `AWSLambda` ARM CPU/memory prices. Retrieval needed neither
  credentials nor paid Cost Explorer. Checked integer picodollars rounded upward,
  without discounts/free tier. Quotes lasted one hour; expired, unavailable,
  malformed, ambiguous or unsupported prices/sizes blocked dispatch.
- UTC calendar months and PostgreSQL serialized aliases. Prepared cancellation
  returned allowance; dispatched reservations were not refunded for early finish,
  failure or risk release. Unresolved launches and lifetimes overlapping the current
  month retained their full debit. Prior-month prepared reservations could not
  dispatch; restart did not reset accounting.
- Enabling quota over unaccounted current-month/unresolved execution, or changing
  units/allowance with relevant debits, failed closed. Cleanup and exact termination
  verification remained available despite exhaustion or unavailable prices.

`operator microvm` showed configured policies and bounded `quota_debits` with units,
amounts and price provenance. These were reservations, not a bill; `--limit` could
truncate them. **Neither quota guaranteed an invoice ceiling.** USD excluded
snapshot I/O, image storage/minimum retention, VPC/NAT/data transfer, CloudWatch,
image builds and other consumers. Traffic and infrastructure costs were not bounded;
AWS could change rates after quotation. Deployment controls and billing alerts were
still needed. Conservative peak reservations left allowance unused, without retries
or quota-triggered migration.

## VPC egress policy

Every former policy required a same-account/region operator-owned connector:

```toml
vpc_egress_connector_arn = "arn:aws:lambda:us-west-2:123456789012:network-connector:builder"
```

It was sent explicitly in `RunMicrovm.egressNetworkConnectors`; missing/empty/foreign
ARNs failed configuration. There was no implicit public-internet mode. The ARN
participated in deployment fingerprint and launch digest; changes required restart
and could not alter a reserved request. A version-qualified ARN (for example
`network-connector:builder:12`) pinned configuration. An unqualified ARN followed
AWS updates; its digest did not freeze routes or security groups.

Deployment owned connector/IAM/subnets/security groups/routes. NAT could still allow
internet access. The connector exposed neither SSH nor a replacement for AWS-managed
authenticated HTTPS ingress. Callbacks had to be reachable with valid WSS trust.
Validation checked ARN syntax/identity, not routing or readiness; provider rejection
was fail-closed and non-retried.

`callback_host` selected the port-free transport hostname. Each launch resolved
IPv4 within provider/execution deadlines, without cached fallback on failure/no
answer. Port came from `callback_url`; its hostname remained TLS identity/SNI,
even with an internal load-balancer transport host. The resolved address was fixed
in payload/digest, preventing a reserved request from changing coordinates.

## Local administrative resolution

The retired `TELCHAR_ADMIN_SOCKET` enabled a dedicated daemon Unix socket in a
private directory: mode `0600`, kernel peer UID 0 checked before decoding. Frontend
envelopes and supplied actor fields granted no authority. It served one bounded
request at a time independently of admission, with 4096-byte frames and a five-second
absolute receive deadline. The former NixOS option was:

```nix
services.telchar.adminSocketPath = "/run/telchar/admin.sock";
```

It defaulted to `null`, required a separate socket directly under service-owned
`/run/telchar` (`0700`), and set `TELCHAR_ADMIN_SOCKET`; duplicate environment
configuration was forbidden. Daemon path ownership did not authorize its nonroot UID.
No TCP listener, firewall rule or infrastructure was created.

```sh
telchar admin microvm risk-release \
  --socket /run/telchar/admin.sock --intent INTENT \
  --provider-id EXACT_PROVIDER_ID \
  --reason 'Incident decision: remote execution risk accepted' \
  --evidence 'incident:123' --accept-remote-execution-risk
```

`--provider-id` could be omitted only for an intent without persisted identity.
Exact identity, current ownership and unresolved state were checked transactionally.
Success appended immutable audit, not termination proof or deletion of known cleanup;
`released: false` meant no eligible intent changed.

Transactions used 250 ms lock and one-second statement timeouts. Each checkout had
a five-second client budget covering pool wait, validation, queries and rollback;
failed/expired connections were discarded, without mutation retries. One five-second
administrative budget covered decoding through lookup, ownership/health lock,
provider verification, mutation and response; scoped handles reused existing pools.
Shutdown signaled cancellation before joining; database/provider waits observed it,
and socket closure interrupted I/O. CLI response timeout alone did not cancel work.

Ownership release on shutdown was best effort with a separate 250 ms exact-token/
generation budget. Server locks could outlive client closure, leaving the lease
until expiry. Bounded teardown did not prove rollback or lease removal. Normal
daemon operation failed on admin-listener failure; `--once` did not poll that check.

**Timeout or rejection did not prove rollback.** COMMIT could succeed before its
response was lost. Request-write/response failures and generic rejection reported
unknown mutation outcome; argument/connection failures remained pre-request errors.
Operators had to inspect the exact intent and immutable audit before another action.
Absence from either limited report was not proof of no mutation. Uncertain mutations
were not safe to retry automatically.

```sh
telchar admin microvm attach-identity \
  --socket /run/telchar/admin.sock --intent INTENT \
  --provider-id EXACT_PROVIDER_ID \
  --reason 'Recovered exact launch response' \
  --evidence 'incident:123/launch-response'
```

Attachment required launch-linking evidence, even after risk release. Provider metadata
exposed ID/image/version, not launch token/digest; image/version/time resemblance was
insufficient. The first configured account/region authority checked persisted image/
version and exact provider metadata outside transactions, without credential failover
or discovery. Credential resolution, re-attestation and lookup shared at most two
seconds and the remaining request budget. Timeout prevented mutation. Reads,
ownership checks and final mutation shared the original deadline/cancellation flag.
After lookup, fenced mutation rechecked ownership, closed admission, attached identity
and audited atomically. `attached: true` permitted cleanup only—not capacity release,
admission, adoption or relaunch. Evidence was an operator assertion, not fetched or
independently verified; prior release stayed intact. Ordinary launch binding was not
a repair API.

```sh
telchar admin microvm verify-termination \
  --socket /run/telchar/admin.sock --intent INTENT \
  --provider-id EXACT_PROVIDER_ID \
  --reason 'Confirm provider terminal state' --evidence 'incident:123'
```

Verification required attested exact-ID `TERMINATED`, using persisted account/region,
configured authority, the same provider budget and post-lookup ownership check.
Observation, release and audit committed together, preserving prior risk-release time.
`terminated: true` meant this transition, not a DELETE acknowledgment. Missing,
mismatched or already observed identities rejected; the command neither terminated
nor relaunched execution. Cleanup winning during lookup yielded `terminated: false`
without a fabricated audit. Lost-COMMIT-response integration, health-lock faults and
live AWS correspondence remained unqualified.

## Local validation

The former checkpoint was:

```sh
bash tests/microvm/verify-implementation.sh
```

It ran formatting, workspace all-target compilation, focused PostgreSQL/HTTP/TLS/
worker tests and Python runtime tests with a private Nix daemon. It required a unified-cgroup limit over the command and descendants: at most 8 GiB
memory, no swap, 256 tasks and 200% CPU. Serial tests or `CARGO_BUILD_JOBS=1`
were not memory limits. Nonroot Linux, isolated process/socket permissions, user
namespaces, Python `os.unshare`, util-linux `unshare`/`setpriv`, pinned flake dependencies
and test TLS fixtures were prerequisites. No AWS resources/credentials were needed.

Private Nix and dedicated-worker fixtures disabled sandboxing and did not qualify
production containment or ARM execution. Routing used authenticated IPC, not stock
OpenSSH. Full workspace tests, Clippy, stock-client VM contracts and live AWS were
outside this checkpoint. The script is no longer present.

## Runtime packaging and snapshot limits

`deploy/microvm/Dockerfile` used the pinned
`public.ecr.aws/lambda/microvms:al2023-minimal` base, Amazon Python for lifecycle hooks,
a build-time namespace-API check and dedicated build accounts preserving AWS accounts.
It included unmodified Nix/worker closures and mandatory sandbox policy. Daemon/worker
started only after accepted `/run`; no custom OpenSSL patch was used. Context
construction was not OCI or AWS runtime qualification.

`nix/microvm-execution.nix` provided the ARM-only dedicated image with public trust,
explicit trust override, coordinated version and root-only binding directory.
`ready`, `validate`, `suspend` and `resume` accepted only idle state; completed/failed
execution could not become a reusable snapshot through those hooks. This neither
erased memory secrets nor established provider snapshot behavior. Registry publication
was not runtime/snapshot qualification.

`nix/microvm-worker.nix` and `nix/microvm-probe.nix` instead composed an example/probe
worker with a daemon started before snapshot. They were not the fresh-process runtime
or substitutes for configured gateway/packaged-worker tests.

AWS's [snapshot guidance](https://docs.aws.amazon.com/lambda/latest/dg/microvms-images-snapshots.html)
said snapshots included memory, disk, connections and descriptors, and required
AWS-patched OpenSSL for OpenSSL applications. The AWS base did not replace Nix-store
libraries. Residual snapshot/PRNG risk was accepted without custom packaging or
external sign-off—not proof of compliance or cryptographic uniqueness. Fresh
daemon/worker startup and no active-build snapshots remained constraints.

## Sources

These links record the provider contracts consulted, not a fresh API qualification.

- [Images, capabilities, sizing](https://docs.aws.amazon.com/lambda/latest/dg/microvms-images.html)
- [Lifecycle](https://docs.aws.amazon.com/lambda/latest/dg/microvms-launching.html)
- [Networking](https://docs.aws.amazon.com/lambda/latest/dg/microvms-networking.html)
- [Snapshots](https://docs.aws.amazon.com/lambda/latest/dg/microvms-images-snapshots.html)
- [Run API and idempotency](https://docs.aws.amazon.com/lambda/latest/microvm-api/API_RunMicrovm.html)
- [Pricing](https://aws.amazon.com/lambda/pricing/)
