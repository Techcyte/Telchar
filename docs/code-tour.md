# Code tour

Source map. Read [Architecture](design.md) for lifecycle and trust boundaries. Paths below are repository-relative unless a crate-local prefix is clear.

## Fast orientation

Telchar has four product Rust crates:

- `crates/nix-worker-protocol` provides bounded, typed Nix worker-protocol I/O without Telchar policy.
- `crates/telchar` provides ingress, daemon composition, durable coordination, store access, and backend execution.
- `crates/telchar-nomad-worker` provides the allocation-side Nomad worker.
- `crates/telchar-telemetry` provides shared local tracing, bounded OTLP exporters, and phase progress reporting.

`crates/telchar-test-support` is a private dev-dependency crate providing isolated PostgreSQL integration fixtures.

PostgreSQL migrations live in `crates/telchar/migrations/`. Nix packaging and executable system tests live under `nix/` and `tests/nixos/`.

## Follow a build

### 1. Ingress and daemon composition

`nix/nixos-module.nix` configures restricted `telchar serve-stdio` ingress. `main.rs` dispatches commands; `runtime.rs` composes processes. `service::identity` normalizes identity and `service::ipc` encodes the bounded local envelope.

`store/runtime.rs` captures gateway-store configuration once and constructs query, transfer, retention, and build dependencies. Lower-level environment constructors are convenience APIs, not production composition.

Start with:

- `crates/telchar/src/main.rs`
- `crates/telchar/src/runtime.rs`
- `crates/telchar/src/service/identity.rs`
- `crates/telchar/src/service/ipc.rs`
- `crates/telchar/tests/openssh_ingress.rs`
- `crates/telchar/tests/ipc_frontend.rs`

### 2. Worker-protocol session

`service::session::SessionBuilder` assembles one authenticated session. `service/session/mod.rs` preserves the ordered transaction: negotiate, decode, validate, persist, retain, admit, execute or follow, validate outputs, release resources, and write a normal Nix response. `builder.rs` assembles dependencies; `input.rs` owns bounded input timing.

Worker-wire implementation is split across:

- `crates/nix-worker-protocol/src/lib.rs`: server-side decoding and intentional public re-exports;
- `protocol.rs`: versions, operations, limits, and allocation budgets;
- `requests.rs`: transfer and derivation request models;
- `stderr.rs`: structured worker stderr and activity frames;
- `client.rs`: typed daemon-client operations;
- `fixture.rs`: reusable protocol fixtures;
- `tests.rs` and `tests/*_contract.rs`: unit and exact byte contracts.

For operation behavior, see `crates/telchar/tests/operation_dispatch.rs` and its behavior modules under `tests/operation_dispatch/`. Direct-store requests load multiple roots through `BuildRequest::load_stored_builds_many`, sharing graph deduplication and limits. The session executes serially, collects requested-target outcomes, and honors connection keep-going without changing backend options. `tests/direct_store_reference.rs` characterises the pinned daemon's result ordering and failure framing.

### 3. Validation, configuration, and backend selection

Public API domains:

- `telchar::backend`: backend contracts plus local, static SSH, and routing APIs;
- `telchar::build`: admitted build requests;
- `telchar::service`: configuration, ingress, sessions, limits, lifecycle services, and deployment policy;
- `telchar::store`: typed daemon access, transfer, validation, retention, and composition;
- `telchar::shared_build`: in-process coalescing, durable scheduling, and recovery;
- `telchar::nomad`: Nomad execution, authentication, callback, and transfer protocol;
- `telchar::fixture`: real-Nix and trace test infrastructure;
- `telchar::persistence`: durable domain operations.

| Boundary | Source |
| --- | --- |
| Request validation, fixed-output authority, semantic identity | `build/mod.rs` |
| Bounded stored derivations | `build/derivation.rs` |
| Config model, TOML, validation | `service/config/` |
| Transactional SSH inventory and Nomad token reload | `service/config_reload.rs` |
| Backend/resource-profile selection | `backend/routing.rs` |
| Metrics and phase boundaries | `service/metrics.rs`, `service/metrics/autoscaling.rs` (required-demand/offered-capacity snapshots), `service/activity.rs`; startup/maintenance wiring in `runtime.rs` |
| Tracing/exporters | `crates/telchar-telemetry/src/lib.rs` |
| Post-success hooks and durable delivery | `service/post_build_hook.rs`, `service/hook_delivery.rs` |

Exporter tests live in `crates/telchar-telemetry/tests/`; gateway and worker `tests/telemetry.rs` use `tests/telemetry/collector.rs`. `tests/operation_dispatch/protocol.rs` covers frontend `SetOptions` export.

### 4. Gateway store

`store/daemon.rs` is the typed Nix daemon connection. Production store operations do not use the Nix C++ ABI.

Key modules:

- `store/query.rs`: exact path validity;
- `store/closure.rs`: bounded transitive input closure;
- `store/nar.rs`: NAR staging and validation;
- `store/promotion.rs`: metadata validation and typed import;
- `store/import.rs`, `store/export.rs`: transfer adapters;
- `store/retention.rs`: GC roots and output retention;
- `store/substitution.rs`: cache-only `EnsurePath` requests;
- `store/runtime.rs`: composition-time store dependencies;
- `service/disk_reserve.rs`, `service/transfer_limits.rs`: resource admission.

Backend success is insufficient. Every expected output must be transferred, validated, registered in the gateway store, and durably recorded.

### 5. Shared-build durability

`shared_build/mod.rs` coalesces equivalent requests inside one daemon and owns independent bounded live-log queues for attached leader and follower sessions. Callback publication is nonblocking; slow sessions drop their oldest queued chunks and receive an explicit truncation marker. `shared_build/scheduler.rs` applies round-robin admission across quota subjects and FIFO order within a subject. Queue admission and backend capacity remain separate gates.

`persistence/` is split by durable aggregate:

- `migrations.rs`;
- `shared_builds.rs`;
- `build_requests.rs`;
- `executor.rs`;
- `attachments.rs`;
- `sessions.rs`;
- `leases.rs`;
- `callback_nonces.rs`.

`shared_build/recovery.rs` first trusts exact valid gateway outputs; otherwise it follows only the persisted backend name and execution identity.

Persistence integration authority is split into:

- `persistence_shared_builds.rs`;
- `persistence_sessions.rs`;
- `persistence_migrations.rs`;
- `persistence_leases.rs`.

### 6. Backend execution

- `backend/local.rs`: gateway-daemon or helper-driven local execution, bounded logs, cancellation, and output trust.
- `backend/static_ssh.rs`: configured SSH identity, transfer, execution, and exact-target recovery;
- `backend/static_ssh/health.rs`: SSH plus Nix worker-protocol readiness and schedulability;
- `nomad/backend.rs`: deterministic jobs, bounded resource-profile rendering, submission, monitoring, adoption, and exact cancellation.

`telchar executor` is a separate service, not the daemon's local backend. `runtime.rs` composes it; `service/executor_service.rs` owns IPC and `persistence/executor.rs` owns records. Tests: `executor_service.rs`, `executor_execution.rs`.

### 7. Nomad callback

Nomad security and transfer boundaries are separate:

- `nomad/callback_http.rs`: bounded WebSocket transport;
- `nomad/callback.rs`: exact execution resolution and replay admission;
- `nomad/authentication.rs`: workload JWT or scoped HMAC verification;
- `nomad/protocol.rs`: bounded TLNW frames and phases;
- `nomad/callback_service.rs`: listener lifecycle, input transfer, live-log publication to attached shared-build sessions, outputs, receipts, and durable completion;
- `crates/telchar-nomad-worker/src/lib.rs`: allocation-side session.

See [Nomad](nomad.md) for deployment and protocol detail.

### 8. Ownership and maintenance

`service/singleton_ownership.rs` acquires and renews PostgreSQL ownership leases. Each takeover increments a fencing generation, and PostgreSQL triggers reject durable mutations from expired generations. `service/daemon_services.rs` owns cancellable maintenance and recovery threads. `runtime.rs` owns top-level composition; `runtime/daemon.rs` owns daemon socket, accepted-connection, and session lifecycle. Services start only after configuration, migration, reconciliation, and ownership succeed. See [Singleton ownership lease](adr/singleton-ownership-lease.md) and `tests/singleton_ownership.rs`.

`operator.rs` and `operator/report.rs` implement bounded read-only inspection through `telchar operator`; `tests/operator_cli.rs` is the command contract.

Never edit an applied migration. Add the next numbered migration and tests.

## Test and release authority

Integration tests are organized by behavior. Larger suites use a small root fixture module plus focused files:

- `operation_dispatch.rs` and `operation_dispatch/`: protocol/store, validation, admission, cleanup, completion, logs, queues, coalescing, request state, cancellation, disconnect, and backpressure;
- the four `persistence_*.rs` suites listed above;
- `service_config.rs` with `service_config/{core,environment,nomad,static_ssh}.rs`;
- `nomad_backend.rs` with `nomad_backend/{client,execution,identity,rendering}.rs`;
- `ipc_frontend.rs` with `ipc_frontend/{handshake,ownership,readiness,sessions,socket}.rs`.

Shared PostgreSQL fixtures live in `crates/telchar-test-support/`. Admitted-request helpers live under the gateway crate's `tests/support/`.

Release-relevant files:

- `scripts/check-release.sh`: curated release verification across Rust, packages, and selected VM contracts;
- `flake.nix`: output composition;
- `nix/packages.nix`: packages and OCI archives;
- `nix/checks/rust.nix`: cached Rust compilation, formatting and lint checks;
- `nix/checks/workspace.nix`: precompiled full workspace qualification in a nonroot NixOS VM;
- `nix/checks/release-tooling.nix`: sandboxed release preparation and release-note contracts;
- `nix/checks/nixos.nix`: VM integration derivations;
- `nix/tests/oci-images.nix`: OCI metadata and loadability contract;
- `tests/nixos/lib.nix`: reusable VM topology.

Full process and PostgreSQL qualification (including worker stores and doctests):

```text
nix build -L --no-link --builders '' .#checks.x86_64-linux.workspace-tests
```

Flake evaluation authority remains:

```text
NIXPKGS_ALLOW_UNFREE=1 nix flake check --impure --no-build
```

## Finding common behavior

| Question | Start with |
| --- | --- |
| Why did a client request fail? | `service/session/`, then the matching worker-protocol operation |
| Why was a backend incompatible? | `build/mod.rs`, `build/derivation.rs`, `backend/mod.rs`, `backend/routing.rs` |
| Why is a build queued? | `shared_build/scheduler.rs`, shared-build persistence, scheduling tests |
| Why did duplicate requests execute once or twice? | `shared_build/mod.rs`, shared-build claims in `persistence/shared_builds.rs` |
| Why did restart mark work failed? | `shared_build/recovery.rs`, persisted backend and attempt fields |
| Why is an output rejected? | `store/export.rs`, `store/promotion.rs`, `store/nar.rs` |
| Why is a path retained? | `store/retention.rs`, `persistence/leases.rs` |
| Why did SSH ingress reject a client? | NixOS module, `service/identity.rs`, `service/ipc.rs` |
| Why did a Nomad callback fail? | callback HTTP → callback/authentication → callback service |
| Why did Nomad choose these resources? | `service/config/model.rs`, `service/config/validation.rs`, `backend/routing.rs`, `nomad/backend.rs` |
| Why did a configuration reload fail? | `service/config_reload.rs`, static SSH health, `tests/config_reload.rs` |
| Where does operator status come from? | `operator.rs`, `operator/report.rs`, persistence read APIs |
| Where is a configuration key defined? | `service/config/model.rs`, `raw.rs`, and `validation.rs` |
| Where is a database column used? | introducing migration, matching `persistence/` domain, integration suite |

## Safe change workflow

Read the owning implementation and closest test, reproduce the failure, make the smallest fix, then run focused and relevant workspace/Nix checks. Protocol changes need byte contracts and real-Nix fixtures; schema changes need append-only migrations and failure/restart coverage. Preserve exact backend identity and fail-closed recovery. See [AGENTS.md](../AGENTS.md) for development rules.
