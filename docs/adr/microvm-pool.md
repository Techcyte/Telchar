# Demand-driven MicroVM workers and per-build stores

> Retired feature: historical design and evidence, not a supported backend.
> This was a design target, not an implementation report. The later implementation
> had no nonzero warm floor or implemented GC policy; see the [historical guide](../microvm.md#demand-driven-retention).

## Outcome

Reuse local inputs across sequential derivations, one active job per worker.
Drain idle workers according to retention policy when demand ends. No EFS dependency.

## Policy

- Maximum workers counted starting, ready, busy, draining and unresolved launches.
- Zero idle timeout retired immediately after clean reset. A proposed configurable
  warm floor defaulted to zero and could not exceed capacity.
- Lifetime included idle time. Admission required full execution/cleanup budget
  before expiry; maximum jobs optionally bounded reuse.
- Disk admission preceded imports. Retained-store GC was proposed only between
  jobs, with no mounted overlay.

Capacity and quota belonged to the worker lifetime, not each assignment. Pool policy
could not silently extend provider lifetime or bypass monthly reservations.

## Durable authority

Separate provider worker from build assignment. Persist backend/deployment/owner,
launch obligation, expiry, state and current assignment. Bind provider ID only from
a successful reply; quarantine ambiguous launches without replacement under the
same reservation.

Assignment and idle retirement competed in one fenced transaction. Only idle workers
could become assigned or irreversibly draining. Starting/draining workers retained
capacity until exact termination. Ownership loss closed admission and required known
worker termination. Restart used output-only recovery, drained predecessor idle
workers and never adopted/replayed interrupted execution.

## Protocol and runtime

Use an authenticated provider-worker control channel with per-assignment identity,
bounded deadline and capability separate from launch credentials. Reject stale,
duplicate and foreign messages.

Each job started a fresh PID/mount namespace, daemon, private metadata and disposable
writable overlay over retained read-only inputs. Existing bounded transfer and gateway
verification remained authoritative. Idle required process teardown, connection closure,
unmount and credential reset—not a build result alone. Cancellation, disconnect,
malformed protocol or uncertain reset drained the worker, without build retry.

## Retained inputs

Import missing verified inputs before mounting the overlay; freeze the lower during
execution. Preserve canonical `/nix/store` paths and lower metadata through Nix
local-overlay, never shared writable SQLite state.

After verified gateway collection and clean teardown, promotion had to use trusted
store import, not arbitrary upper-directory copies. Failed/unverified outputs were
discarded. GC, additions and promotion required no assignment using the lower.
Reuse was sequential per worker; independent workers supplied concurrency.

## Optional cross-worker input tier

Local retained inputs were the starting point. A future Telchar-populated second tier
could avoid repeated whole-closure downloads, but was not a dependency of warm reuse.
Candidate layers were image-baked inputs, shared immutable inputs, worker-local retained
inputs and per-job upper. Filesystem and Nix metadata had to agree on paths/references.
Keep assignment transport independent of population; add no generic storage interface
before a qualified implementation needed one.

EFS was measured, not selected. Other candidates were immutable SquashFS/EROFS
generations fetched/demand-mounted over object storage, a Nix-aware lazy filesystem
such as Snix with chunk cache, or binary-cache replication/prewarming. Replication
still copied closures per worker; lazy mounts traded fewer reads for metadata,
availability and trust concerns.

OverlayFS lowers must remain unchanged. Publication needed immutable generations and
reader lifetime protection, or a separately qualified consistency model. Metadata
integrity, reference retention and GC required a joint design. Selection needed
representative closure/access data, cold/warm compiles, concurrent readers, failure
behavior, sandbox compatibility, credentials and total cost. No shared-tier implementation
or production EFS rollout was approved.

## Acceptance and verification

A1. Two sequential derivations used one provider instance, omitted retained valid
inputs from the second transfer and verified both outputs in the gateway.

A2. Fresh sandbox/namespace/daemon/upper/credentials prevented cross-job state leaks;
lower inputs stayed valid, immutable during execution and reusable.

A3. Demand, idle timeout, proposed warm floor, job/lifetime/disk bounds controlled
actual dispatch/retirement. Claim-versus-retirement could not double assign or dispatch
to a draining worker.

A4. Cancellation, callback loss, restart, fencing, failed reset, ambiguous launch and
expiry preserved exact cleanup/capacity obligations. Quota reserved lifetime once.

A5. Configuration, inspection, packaging and docs matched connected behavior, with
no backward compatibility layer implied.

The proposed gate required failure-first tests, isolated PostgreSQL/Nix lifecycle tests,
workspace checks and packaged MicroVM VM tests. Live AWS qualification was separate
and had to identify the exact image and simulated dependencies. These criteria were
not evidence that every gate passed.

## Experimental evidence

Local nested Nix overlays and two concurrent MicroVM readers of an immutable EFS
lower passed sandboxed builds. Larger synthetic C++ tests showed approximately 26%
warm EFS compile overhead within each worker. This supported starting with local
retention, not production pooling or cross-job isolation qualification.
