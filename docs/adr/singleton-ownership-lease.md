# Singleton ownership lease

## Status

Accepted.

## Context

Each deployment database permits one daemon and one local executor to mutate durable state. PostgreSQL session advisory locks could outlive a lost process behind a service-mesh proxy, blocking replacement until manual session termination. Application TCP keepalive cannot close the proxy's separate database connection; Nomad lifecycle behavior is not portable ownership authority.

## Decision

PostgreSQL stores separate `daemon` and `local-executor` leases. Acquiring an expired lease increments its generation. Renewal defaults to every five seconds, with a twenty-second lease; configuration must allow at least three renewal intervals. Database time—not process clocks—decides authority.

Owner connections carry kind, token, and generation in session settings. Statement-level triggers require an unexpired matching lease for durable writes. Reads need no ownership settings; migrations use a separate transaction advisory lock.

Fencing takes `FOR KEY SHARE` until transaction end. Migration 39 pairs this with the non-partial unique index `singleton_ownership_identity(owner_kind, owner_token, generation)`: takeover changes key columns and conflicts with fenced writes; timestamp-only renewal does not. **The index and lock are one safety contract.** Changing either independently can let takeover cross an active write. Deletion also conflicts. Each statement still checks expiry; a transaction does not gain perpetual authority.

The migration creates the index and replaces the function atomically, potentially waiting for transactions. Apply only through authorized migration procedures; applied migrations are immutable. Binaries that do not recognize the installed schema cannot roll back through the future-schema check.

After expiry a replacement acquires a higher generation. The predecessor cannot renew or write; definite fencing triggers shutdown and socket removal.

On database transport uncertainty, both services pause admission/dispatch without cancelling running work. Renewal retries back off from 50 ms to one second; each attempt is bounded by one second and the remaining confirmed lease window. Admission reopens only after conditional renewal confirms the same kind, token, and generation before expiry. Read-only verification cannot reopen it; recovery neither reacquires ownership nor extends the configured lease duration.

Renewal/verification use a separate pool from application traffic. All owner application connections, including MicroVM session/cleanup reads, report transport failures before errors are flattened. Observations have a sequence under the health mutex: renewal begun before a newer failure cannot advance the conservative deadline or reopen admission. Confirmation must match the observation sequence.

The local stop deadline starts **before** confirmed acquisition/renewal SQL, plus the lease duration in milliseconds. It is a conservative bound, not authority. Ambiguous renewals never advance it. Reaching it, definite fencing, or nontransport renewal failure is terminal—even if an ambiguous update committed or PostgreSQL later returns. Database time and triggers still govern writes.

Failed persistence operations are not replayed or reported as durable success. Running work can finish while terminal writes fail or have unknown outcomes; restart reconciliation uses persisted identity and gateway outputs. Maintenance skips uncertain passes and reconciles later.

## Consequences

Abrupt process, node, proxy, or network loss no longer requires manual session termination. Takeover waits for lease expiry and conflicting write transactions, then scheduling/startup. Graceful shutdown expires only the matching lease and preserves its generation ledger; replacement increments it, keeping predecessor MicroVM workers distinguishable.

Shorter leases trade faster takeover for less tolerance of database latency and scheduling pauses. Never configure fewer than three renewal intervals.

Every mutable durable table needs its ownership trigger in the migration that creates it.
