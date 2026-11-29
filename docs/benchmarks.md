# Benchmarking

Use `scripts/benchmark.py` to compare checked-out revisions in isolated NixOS
VMs. Requires x86-64 Linux with KVM, Nix, Python 3 and Jujutsu. No production
infrastructure participates. Five VMs need about 10 GiB RAM; a matrix sample
can take several minutes.

## Run and compare

Run from each revision, sequentially on the same otherwise-idle host. Evidence
directories must be outside the repository and must not already exist:

```sh
python3 scripts/benchmark.py run --label baseline --samples 3 \
  --output "$HOME/.local/state/telchar-benchmarks/baseline"
# Check out the candidate revision.
python3 scripts/benchmark.py run --label candidate --samples 3 \
  --output "$HOME/.local/state/telchar-benchmarks/candidate"
python3 scripts/benchmark.py compare \
  "$HOME/.local/state/telchar-benchmarks/baseline" \
  "$HOME/.local/state/telchar-benchmarks/candidate"
```

The default matrix measures remote-builder client slots **2/8** and direct-store
in-flight graph nodes **2/8/16**, with executor/backend capacity fixed at two.
`--suite contract` instead checks four transport modes with single-client,
overlapping-client and file-gated dedup/progress scenarios.

Every sample forces fresh VM execution, even when source is unchanged. Outer
builds explicitly disable remote builders. Runs retain source revision, patch,
lockfile, host details, raw JSON, driver logs, client/cache diagnostics and packet
captures. Reports show median/min/max largest-client duration and median
SSH/cache frame bytes. Largest-client duration is not synchronized pair makespan;
gated witness durations are not performance measurements. Comparison rejects
mismatched cells, but cannot establish equivalent host conditions or workload
semantics across different revisions.

For cached correctness checks rather than fresh timing samples:

```sh
nix build -L --no-link --builders '' \
  .#checks.x86_64-linux.nixos-daemon-benchmark-matrix
nix build -L --no-link --builders '' \
  .#checks.x86_64-linux.nixos-daemon-benchmark
```

## What it measures

The synthetic graph has one cached dependency, 64 shared leaves, 64 private
leaves per client and one root per client: 130 nodes single-client, 195 in the
overlapping union. Graph outputs start absent from clients, gateway and executor;
the shell/runtime closure is preinstalled. A reachable local HTTP cache supplies
the cached dependency. This tests coordination of tiny builds, not compiler
throughput or a NixOS rebuild.

| Mode | Graph scheduler | Output destination |
| --- | --- | --- |
| `daemon-store` | Remote Nix daemon | Executor store |
| `daemon-builders` | Client Nix daemon | Client store |
| `telchar-builders` | Client Nix daemon | Gateway, then client store |
| `telchar-store` | Telchar | Gateway store |

Telchar adds a gateway/executor hop and validates/imports outputs. Direct-store
measurements include derivation staging but no copy-back. Evaluation and fixture
setup are excluded. These topologies deliberately do not have identical costs.

Database snapshots verify Telchar placement and attempt sets; builder-written
markers corroborate single execution. Gated witnesses require both clients'
private progress while common work is blocked. Both keys map to one quota subject,
so this is not cross-subject fairness qualification. Attempt intervals include
substitution/collection, not just executor activity; cached substitution can
create an attempt without invoking a builder.

Packet totals count original Ethernet frame lengths and TCP payload in both
directions, including control/retransmission traffic. IPv4 endpoint filters avoid
mirrored traffic and each link is captured once; cache bytes are separate.
Captures retain 54-byte headers, not SSH payloads. Zero kernel drops and nonzero
payload are required. Frame bytes are not logical NAR sizes. VM scheduling and
network offload limit precision. Signature checks are disabled only in disposable
trusted fixture stores; product output validation remains active.

## Interpreting results

Initial single-sample diagnostics found client slot starvation, not executor
saturation: advertising eight client slots reduced Telchar remote-builder time
from roughly 350s to 50s with executor capacity unchanged at two. Nix holds these
slots across input transfer, execution and output copy; its five-second
`build-poll-interval` amplifies gaps between short jobs.

Direct-store graph concurrency 2/8/16 stayed around 36–37s. A query/closure-only
connection-reuse experiment reduced connection counts and direct-store times by
roughly 4–9%; no pooling implementation or tuning-default changes are shipped.
These are workload-specific observations, not universal settings or production
capacity claims. Repeat promising cells before choosing defaults. Keep raw
measurements with each run rather than adding run diaries to this guide.
