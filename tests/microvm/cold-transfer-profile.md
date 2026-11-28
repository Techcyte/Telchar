# Bounded connected cold-transfer profile

> Historical evidence for retired MicroVM support. Commands and source paths
> below describe that qualification revision, not current executable interfaces.

Initial diagnosis: 2026-11-05, local x86_64 Linux, debug Rust, starting at
`1e2c8602` (clean empty child `0d176ae1`), with no production optimization in that
run. A later comparison below measured a bounded optimization. Gateway session,
Rust worker, TLS, Nix, ExecutionState, checkpoint/private daemon/overlay and reset
were real; provider delivery/TLS termination were simulated. Host caches were
**not** flushed: cold meant fresh workers. Support/harness removal followed in
`d526a1d4464a`; commands require the named historical checkouts.

## Commands and evidence

Recorded commands ran with `HERDR_ENV=1`, `CARGO_BUILD_JOBS=2`, as a nonroot user:

```sh
MICROVM_BENCH_SAMPLES=3 MICROVM_BENCH_INPUT_MIB=32 \
MICROVM_TRANSFER_PROFILE="$HOME/.local/state/microvm-cold-profile/worker.jsonl" \
  nix develop -c cargo test --locked -p telchar-nomad-worker \
  --test microvm_build microvm_reuse::cold_warm_connected_benchmark \
  -- --exact --ignored --nocapture --test-threads=1

# One separately bounded control, not an automatic retry:
MICROVM_BENCH_SAMPLES=2 MICROVM_BENCH_INPUT_MIB=32 \
MICROVM_BENCH_RELAY_NODELAY=1 \
MICROVM_TRANSFER_PROFILE="$HOME/.local/state/microvm-cold-profile/worker-nodelay.jsonl" \
  nix develop -c cargo test --locked -p telchar-nomad-worker \
  --test microvm_build microvm_reuse::cold_warm_connected_benchmark \
  -- --exact --ignored --nocapture --test-threads=1
```

Both passed with no failed/skipped fixtures or execution retries. Baseline: three
cold, one excluded seed, three warm; control: two cold, one seed, two warm. Each
cold/seed transferred 46,884,656 NAR bytes in seven paths; warm transferred zero.
Every distinct output registered with correct full-input SHA-256 and isolation/reset
assertions passed.

External sanitized evidence directory: `$HOME/.local/state/microvm-cold-profile/`:

- `baseline.txt`: starting revision/time.
- `profile-baseline.log`, `profile-relay-nodelay.log`: complete command/test output.
- `worker.jsonl`, `worker-nodelay.jsonl`: per-path worker timing/counters, no secrets.
- `summary.json`: per-job sums joined in sequential fixture/path order.
- `instrumentation-final.patch`, `session.rs.instrumented`,
  `worker-lib.rs.instrumented`: exact temporary probes/source for independent review.
- `session.rs.original`, `worker-lib.rs.original`: pre-probe source; restored
  byte-for-byte before final validation. `MICROVM_TRANSFER_PROFILE` is **not** a
  retained production API; those two commands need the external probes to reproduce
  gateway/worker breakdowns. Relay counters/control remain in the benchmark.

## Boundaries

Temporary gateway probes timed per-frame authority `verify`, frame preparation,
`TransferSession::accept` and WebSocket `send` in `InputSink`; the outer timer covered
`GatewayStoreConnection::nar_from_path`. Residual meant export reads/loop overhead,
not pure CPU. `accept` checked metadata/order/length, **not payload hashing**. Gateway
export did not separately hash here; worker Nix import validated NAR/hash.

Worker probes covered `add_to_store_nar` plus `source.finish`, accumulating WebSocket
receive and `InputNarReader` decode/validation/copy. Residual included socket writes,
Nix completion/validation waits and overhead, not isolated hash CPU or disk time.
Relay probes timed read/decode/TLS send/flush and counted bytes/frames/maxima/stalls.
No per-frame logs, packet captures, secrets, input contents or insecure transport
were recorded.

**Do not add gateway + relay + worker times:** import/export/relay overlap. Operations
within each gateway or relay loop were serial. Microsecond sums truncated durations
and included probe overhead.

## Baseline results

Seconds, rounded; rows are measured cold samples in execution order. The seed is
excluded. Payload frame count was 5,727 / 5,727 / 5,728, maximum 8,192 bytes despite
the configured 256 KiB transfer upper bound.

| Boundary | Cold 1 | Cold 2 | Cold 3 |
| --- | ---: | ---: | ---: |
| Job through verified reset | 18.549 | 13.683 | 13.228 |
| Relay input phase | 17.056 | 12.472 | 12.099 |
| Gateway export outer wall | 16.949 | 12.414 | 12.076 |
| Gateway authority verification | 16.026 | 11.880 | 11.560 |
| Gateway frame preparation | 0.147 | 0.119 | 0.115 |
| Gateway transfer accept | 0.225 | 0.172 | 0.168 |
| Gateway send/flush | 0.476 | 0.189 | 0.182 |
| Gateway export residual | 0.074 | 0.053 | 0.051 |
| Relay upstream read/wait | 16.495 | 12.216 | 11.874 |
| Relay decode | 0.126 | 0.071 | 0.066 |
| Relay TLS send/flush | 0.415 | 0.172 | 0.145 |
| Worker import outer wall | 17.051 | 12.510 | 12.136 |
| Worker WebSocket receive | 16.610 | 12.348 | 11.971 |
| Worker decode/validate/copy | 0.226 | 0.110 | 0.112 |
| Worker import residual | 0.215 | 0.052 | 0.053 |
| Last relayed input through result | 0.299 | 0.295 | 0.289 |

Baseline cold median job/reset 13.683s; warm median 0.570s (observed maximum
0.620s). This is a tiny sequential sample, not tail-latency evidence. Cold input
transfer median 12.472s, maximum 17.056s. The first cold sample was slower in both
commands; neither run was randomized and host contention was uncontrolled.

## Diagnosis and bounded TCP control

**Strong evidence for this local connected fixture:** per-8-KiB authority checking
is the dominant cold input cost, occupying 94.6–95.7% of gateway export wall time
(about 2.0–2.8ms/frame). `Session::run_admitted` supplies a verifier that calls `load`:
`verify_available` performs ownership verification; `microvm_session_request` reads
and decodes/revalidates the active persisted request, which is compared with the
admitted request. These include PostgreSQL pool/connection validation and queries.
The measurement identifies the whole verifier, **not** a particular SQL query or
connection checkout as independently dominant. The source of the frame granularity
is `nix-worker-protocol::client::nar_from_path`'s 8,192-byte read buffer, forwarded
immediately by `InputSink`; a larger configured maximum does not coalesce it.

Worker import is primarily waiting for incoming frames (97.4–98.7% of import wall),
not demonstrated to be hash/disk throughput bound. Gateway send and relay TLS-send
wall times are small compared with verification. Baseline relay TLS-send maximum
was 16.914ms; no call reached 20ms. Thus receiver backpressure/TLS write stalls
are not the dominant measured synchronous cost. Socket buffering can hide receipt
and import lag; these figures do not prove the network is universally fast.

The fixture-only TCP_NODELAY control produced cold transfer 15.953 / 10.520s,
gateway verification 15.004 / 10.032s of 15.892 / 10.466s export wall (94.4–95.8%).
Relay TLS sends totaled 0.413 / 0.148s, maximum 7.281ms, no calls at least 20ms.
The verifier remains dominant. This is **not** a causal tuning speedup: unpaired
samples, run-order/host variation, and production peers' socket options unchanged.
Read waits of roughly 20–40ms still occur in both conditions and are not sufficient
to attribute them to Nagle/delayed ACKs. No TCP_INFO/packet-level attribution was
performed. Evidence rejects a dominant relay-write stall explanation here, not all
possible buffering effects on a real deployment.

## Final retained-code validation

After removing both production probes, the focused connected two-job correctness
test passed, as did `cargo clippy --locked -p telchar-nomad-worker --test microvm_build
-- -D warnings`. `cargo fmt --all -- --check` initially reported a single line-wrap
difference in the fixture's TCP_NODELAY declaration; it was corrected and the check
passed. Both the failing and corrected formatter outputs are retained externally.
No production execution was retried due to failure.

A final bounded benchmark with `MICROVM_BENCH_SAMPLES=1`,
`MICROVM_BENCH_INPUT_MIB=32`, `CARGO_BUILD_JOBS=2`, and neither temporary profiling
nor NODELAY environment variable passed after probe removal. Its cold input phase
was 11.173s, cold job/reset 12.454s, warm job/reset 0.566s. The cold seed (excluded)
was 10.477s input / 11.669s job/reset. The final source still emits relay profiles
but no gateway/worker probe output. See `final-no-production-probes.log`,
`final-connected.log`, `final-clippy.log`, `final-fmt.log`, and
`final-fmt-corrected.log`. All tee capture statuses were zero. A terminal wait
expired during compilation/file-lock waiting; observation continued without
restarting the command, which completed successfully.

Full workspace, VM, deployment, ARM and AWS gates were not run. LSP diagnostics were
unavailable; focused compiler/Clippy supplied type checks.

## Bounded input transfer comparison

At optimized revision `caa85e03`, `crates/telchar/src/microvm/session.rs` coalesced
frames to min(64 KiB, configured chunk limit). Each write/frame checked ownership;
input durable reads were amortized over 100 ms, with an independent 100 ms monitor
interrupting changed authority. Control/output boundaries read fresh durable state.
NAR hash/size/offset/output checks remained. The pending buffer was at most 64 KiB,
plus bounded serialization/validation frame copies. This is historical behavior,
not a current input-streaming API.

A local debug comparison used `3174b9c3` and `caa85e03`, separate Cargo target
directories, three fresh-worker cold jobs, one excluded seed and three warm jobs
per revision. Both commands passed. Every cold/seed job transferred 46,888,392 NAR
bytes in seven paths; warm jobs transferred zero. Each job verified its distinct
output and production reset. The 32 MiB path used 4,097 frames with an 8 KiB maximum
at the comparison revision and 513 frames with a 64 KiB maximum at the optimized
revision.

| Measurement | Comparison | Optimized |
| --- | --- | --- |
| Cold input transfer, ms | 4626.842, 4658.152, 4706.235 | 707.145, 595.146, 689.210 |
| Cold input transfer median, ms | 4658.152 | 689.210 |
| Cold job/reset, ms | 5425.047, 5351.346, 5415.835 | 1549.760, 1344.740, 1341.183 |
| Cold transfer-side durable loads | 5752, 5751, 5752 | 28, 27, 28 |
| Warm input NAR bytes, each job | 0 | 0 |

The cold-transfer median decreased about 85.2% in these samples. This is not a
provider-network benchmark or a throughput guarantee: host caches were not
flushed, path order varied, compilation and a workspace VM overlapped some runs,
and provider delivery/TLS termination used the local simulated relay. Rust worker,
Nix, PostgreSQL, TLS, output verification and reset were real. Three samples do not
establish a stable latency distribution. Profiling timers overlap and their sums
are not independent critical-path contributions.

Rerun from each checkout using the same command, with separate `CARGO_TARGET_DIR`
and `MICROVM_TRANSFER_PROFILE` paths:

```sh
CARGO_BUILD_JOBS=2 MICROVM_BENCH_SAMPLES=3 MICROVM_BENCH_INPUT_MIB=32 \
  nix --option eval-cache false develop -c cargo test --locked \
  -p telchar-nomad-worker --test microvm_build \
  microvm_reuse::cold_warm_connected_benchmark \
  -- --exact --ignored --nocapture --test-threads=1
```

Recorded evidence location: `$HOME/.local/state/telchar-reviewfixes/`, containing
`microvm-before-repeated.jsonl`, `microvm-after-repeated.jsonl`, the
`microvm-transfer-comparison` checkout and `microvm-comparison-target` artifacts.
Recorded terminals held verifier timings, frame counts and full output. Connected
interruption cases cancelled, expired ownership or changed the assignment after the
first nonfinal shared-input chunk, before either relay connection dropped. Execution
failed, no output registered and unresolved capacity stayed held. These focused
measurements did not replace the full workspace gate.
