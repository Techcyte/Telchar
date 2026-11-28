# Connected cold/warm reuse measurement

> Historical evidence for retired MicroVM support. Commands and source paths
> below describe that qualification revision, not current executable interfaces.

The normal `microvm_reuse::sequential_jobs_reuse_one_supervised_worker` test and
ignored `microvm_reuse::cold_warm_connected_benchmark` shared `connected_jobs`.
It exercised production ExecutionState, separate Rust workers, TLS/WebSocket,
retained imports, checkpointed metadata, private overlay/daemon, gateway registration
and durable assignment/reset. Each job hashed the full incompressible input,
returned a distinct suffix and checked other jobs' outputs were absent. Warm jobs
retained helper PID, root, owner generation and provider ID, and omitted shared
input requests. Isolation and scans remained enabled.

Source reference: `crates/telchar-nomad-worker/tests/microvm_build/reuse.rs` at
`caa85e03`. Support and the harness were later removed in `d526a1d4464a`.

## Run

Historical reproduction required a pre-removal checkout, flake environment,
unprivileged user/mount/PID namespaces, overlayfs and subordinate UID/GID mappings.
PostgreSQL and stores were private fixtures run as nonroot.

```sh
mkdir -p "$HOME/.local/state/microvm-connected-reuse"
set -o pipefail
CARGO_BUILD_JOBS=2 MICROVM_BENCH_SAMPLES=3 MICROVM_BENCH_INPUT_MIB=32 \
  nix develop -c cargo test --locked -p telchar-nomad-worker \
    --test microvm_build microvm_reuse::cold_warm_connected_benchmark \
    -- --exact --ignored --nocapture --test-threads=1 \
  2>&1 | tee "$HOME/.local/state/microvm-connected-reuse/benchmark.log"
# With Bash, inspect both statuses immediately: statuses=("${PIPESTATUS[@]}")
python3 tests/microvm/summarize-reuse.py \
  "$HOME/.local/state/microvm-connected-reuse/benchmark.log"
```

Defaults were three jobs per mode and 32 MiB input; bounds were 1–10 samples,
1–64 MiB within the unchanged 30-second job/session deadline. Each independent
fixture generated input from `/dev/urandom`; warm jobs shared its exact closure.
Cold samples used fresh database/helper/root and epoch 1. Warm measurement followed
one excluded cold seed, with distinct derivations/outputs per epoch. There were no
timing assertions; measurements were valid only with a passing Rust test summary.

## Measurement boundaries

Each `MICROVM_BENCH` JSON record contains milliseconds and NAR payload bytes:

- `job_reset_ms`: before helper spawn (cold/seed) or next job claim (warm), through
  verified production teardown and durable reset. Includes cold helper bootstrap
  and copying the builder closure. Excludes fixture PostgreSQL startup, schema
  migration, gateway startup, input generation and request construction (common
  test setup), and excludes final helper termination.
- `hook_start_ms`: synchronous provider-hook command/acceptance, including waiting
  for initial helper setup on a new worker.
- `connect_auth_ms`: wait for worker TLS connection and authenticated assignment.
- `input_transfer_ms`: input request handling through last NAR forwarded. Measures
  gateway export/validation/relay/backpressure, not final worker import completion.
- `after_input_through_result_ms`: last input forwarded through worker build result;
  includes remaining import, capacity checks, checkpoint, overlay/daemon preparation,
  actual build/hash, output validation/receipt, and protocol completion. These are
  intentionally not mislabeled as separately measured daemon or scan times.
- `reset_ms`: after build-result relay through gateway outcome checks, durable
  completion, joining ExecutionState, clean private-state checks and durable reset.
- `input_nar_bytes` / `output_nar_bytes`: NAR payload only, excludes framing/TLS and
  authentication metadata. Cold includes missing dependency closures, warm should
  be zero for this unchanged shared closure.

Benchmark runs also emit one `MICROVM_RELAY_PROFILE` JSON record per requested
path, in transfer order (`path_index`). `timing` contains payload `bytes`, `frames`,
`maximum_payload_bytes`, and `read`, `decode`, `tls_send` operation summaries
(`total_us`, `maximum_us`, `over_20ms`). Read is the upstream WebSocket read wait;
decode includes copying/parsing the transfer frame and NAR metadata; TLS send is
the downstream WebSocket send/flush call, **not** peer receipt or import completion.
The 20 ms counter is a diagnostic threshold, not proof of delayed ACKs.
These synchronous relay intervals partition only the relay loop; gateway export,
authority checks, network transfer and worker import are pipelined and overlap.

`MICROVM_BENCH_RELAY_NODELAY=1` enables TCP_NODELAY only on the fixture relay's
accepted worker-side socket and gateway-side socket. The default is off. It does
not change either production peer, TLS trust, NAR validation, or import behavior;
it is a bounded diagnostic control, not a recommended deployment tuning.
See [cold-transfer profiling](cold-transfer-profile.md) for measured evidence and
limitations, including temporary instrumentation that is not kept in production.

Intervals were coarse, overlapping and not a complete additive partition. Summaries
reported median/observed maximum, not meaningful p95/p99. Cold preceded warm; host
caches were not flushed. This measured fresh **worker state**, not cold host caches.
Local provider/hook/TLS-termination simulation excluded AWS boot/network/snapshot/ARM
behavior. Aggregate phases alone could not identify scans or daemon startup as a
production bottleneck.
