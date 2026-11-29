# Daemon transport benchmark

## Scope

`scripts/daemon-benchmark.py` runs through the NixOS test driver. The
`nixos-daemon-benchmark` check provisions two independent originating client
stores, one Telchar gateway with PostgreSQL, one SSH Nix executor, and one local
HTTP binary cache. No production infrastructure participates.

Four modes use the same executor and capacity of two builds:

| Mode | Graph scheduler | Output destination |
| --- | --- | --- |
| `daemon-store` | Remote stock Nix daemon | Executor store |
| `daemon-builders` | Originating stock Nix daemon | Originating store |
| `telchar-builders` | Originating stock Nix daemon | Gateway, then originating store |
| `telchar-store` | Telchar stored-graph coordinator | Gateway store |

Telchar has an additional gateway/executor SSH hop and validates/promotes outputs
through its own store. These are product topology costs, not equivalent network
paths. Direct-store results stay remote; no copy-back is included. Evaluation and
fixture/cache preparation are excluded; direct-store derivation staging is
included in measured time and bytes.

## Workload and controls

The pinned flake provides Nix, the runtime shell, and all VM software. The fixture
in `scripts/daemon-benchmark-workload.nix` constructs classic input-addressed
derivations: one cached dependency, 64 common leaves, 64 private leaves per root,
and one root per client. Single-client graph has 130 derivations; two-client
union has 195. Both clients instantiate identical common derivations in separate
stores. Each run uses a distinct namespace with equivalent graph shape. Every
graph output must be absent on clients, gateway and executor before measurement.
The runtime shell closure is preinstalled; this measures cold graph results, not
cold VM operating-system/tool bootstrap. This is a synthetic path-count and
coordination workload, **not a NixOS rebuild or representative compiler load**.

The cached dependency is built only on the cache VM, exported to its local file
cache and served over HTTP. Clients, gateway and executor use that reachable
cache. Cache request logs must contain its narinfo request. Signature checking is
disabled only inside these disposable trusted stores. Build outputs remain
validated through normal product paths.

Each mode has three scenarios:

- `single`: ungated large graph, one client.
- `overlap`: ungated large graph, two clients with common leaves.
- `witness`: small graph with one common and one private leaf per client. Common
  leaf blocks on a sandbox-visible release file. Both private leaves must start
  before release. Telchar must also persist both requests for the blocked common
  derivation, and exactly one successful SSH attempt per uncached node. Direct-store
  admission also creates an attempt for the cached node: gateway substitution can
  complete it without executor dispatch. Attempt rows are not alone proof of a
  Nix builder invocation.
  Builder entry markers independently check single execution. Witness times
  include controller/gate delays and **must not be used as performance results**.

The ingress fixture maps both clients to one subject. Witness measures overlapping
requests and both-client progress, not round-robin fairness between different
quota subjects. Durable build, request and attempt snapshots retain placement,
queue positions and timestamps; timestamps alone are not an exact execution
order oracle. Ungated overlap measures completion, while the gated witness
establishes actual simultaneous demand independently of scheduling speed.

## Measurement format

`daemon-benchmark.json` in the VM check output contains per-client monotonic wall
time, graph size, scenario, Nix version, benchmark-source digest, link byte counts
and Telchar database evidence. Raw client diagnostics, cache access logs and
header-only packet captures accompany it.

Packet accounting reports original Ethernet frame lengths and TCP payload lengths
in both directions, including handshake/control/retransmission traffic. Captures
retain only 54 bytes per IPv4 frame: no SSH payloads or NAR bodies. Each client
link is filtered by both endpoint IPv4 addresses to exclude mirrored traffic
from the other client. Each client link, Telchar executor link and cache link is
captured at one endpoint only, so summing recorded links does not count the same
link twice. Cache traffic is
reported separately. Zero kernel packet drops are required. These counts are not
logical NAR sizes and should not be compared directly with product NAR-byte
metrics. Host virtual networking/offload and VM scheduling limit precision.

## Rerun

```sh
python3 scripts/test-daemon-benchmark.py
nix build -L --no-link --builders '' \
  .#checks.x86_64-linux.nixos-daemon-benchmark
nix path-info .#checks.x86_64-linux.nixos-daemon-benchmark
```

Retain the source revision (`jj log -r @`), `flake.lock`, machine resources and
check output together. The JSON revision field is a digest of benchmark script
and workload, not the repository revision. A cached Nix check result is retained
evidence, not a fresh timing sample; use a fresh fixture namespace/source variant
when collecting independent runs. Workload pin variations belong only to fixtures,
not product version authorities.

### Repeatable improvement comparisons

Use the runner from each checkout being measured (Linux x86-64 with KVM, Nix,
Python 3 and Jujutsu). Evidence directories must be outside the repository and
must not already exist:

```sh
python3 scripts/benchmark.py run --label baseline --samples 3 \
  --output "$HOME/.local/state/telchar-benchmarks/baseline"
# Check out the improvement, then run the same command with a distinct label/path.
python3 scripts/benchmark.py run --label candidate --samples 3 \
  --output "$HOME/.local/state/telchar-benchmarks/candidate"
python3 scripts/benchmark.py compare \
  "$HOME/.local/state/telchar-benchmarks/baseline" \
  "$HOME/.local/state/telchar-benchmarks/candidate"
```

The default matrix runs remote-builder slots 2/8 and direct-store graph
concurrency 2/8/16, with executor capacity two. `--suite contract` instead runs
all four modes with single, overlapping and gated-witness scenarios. The runner
uses a unique test-derivation attribute per sample to force fresh VM execution,
including when source is unchanged; it never treats a cached timing result as a
fresh sample. Every outer build disables remote builders explicitly. Five VMs
use 2 GiB RAM each; the two-slot remote-builder cell can take several minutes.
Run competing revisions sequentially and avoid other host activity when possible.

Each run retains source commit, working-copy patch, lockfile, host details, raw
JSON, driver log, packet captures and client/cache diagnostics. Summary reports
per-cell median/min/max largest-client duration, median SSH/cache frame bytes and
sample count. Largest-client duration is **not synchronized pair makespan**;
gated witnesses include gate delays. Comparison rejects mismatched cells/workload
sizes and reports median timing changes, not confidence intervals. Keep workload,
Nix pin, machine resources and host conditions comparable; cell equality alone
does not prove equivalent environments.

For a single cached correctness contract without the runner:

```sh
nix build -L --no-link --builders '' \
  .#checks.x86_64-linux.nixos-daemon-benchmark-matrix
```

No pooling implementation is required: run against whatever product revision is
checked out. Query-reuse prototype below remains only historical experimental
evidence. Runner/report behavioral tests: `python3 scripts/test-benchmark.py`.

## Results

Run 09 completed all 12 scenarios on 2026-11-29, source `ad062a88`
(parent `774043fd`, product base `dcabfe03`), unchanged `flake.lock`, pinned Nix
2.34.9. Benchmark/workload SHA-256:
`5871c544c1dfecd6c4ea1af9bb4f7832a87ca97a55eab67608083b8eff8f7ea2`.
Host: AMD Ryzen AI MAX+ 395, 32 logical CPUs; five KVM VMs, each 2 GiB RAM and
8 GiB writable disk, executor Nix capacity two, Telchar graph cap eight. One
sample per mode/scenario, sequential mode order, no confidence intervals or
production-throughput claim. Other host activity was not controlled.

| Mode | Single wall seconds | Overlap client A / B seconds | Single SSH bytes | Overlap SSH bytes | Single / overlap cache bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Plain daemon `--store` | 4.620 | 11.389 / 9.664 | 2,386,418 | 4,554,038 | 192,113 / 295,493 |
| Plain daemon `--builders` | 29.286 | 35.932 / 36.040 | 2,740,012 | 5,304,638 | 370,784 / 655,992 |
| Telchar `--builders` | 346.565 | 257.799 / 257.662 | 3,803,906 | 7,026,938 | 553,746 / 932,730 |
| Telchar `--store` | 40.572 | 65.906 / 65.979 | 3,122,854 | 5,734,340 | 374,708 / 576,768 |

Bytes are original Ethernet frame bytes summed over non-overlapping SSH links;
Telchar totals include ingress and executor links. Cache bytes are separate.
Per-client wall time comes from the subprocess running staging/build, not driver
polling or output verification. Clients launch sequentially through the driver,
so these are per-client durations, not synchronized pair makespan measurements.
Gated witness timings are excluded.

Telchar was slower than plain Nix for these tiny synthetic builds, especially in
client-scheduled remote-builder mode. Direct-store Telchar reduced overhead
relative to Telchar remote-builder mode but did not beat plain-daemon direct
store. This run does not isolate causes: SSH connection setup, PostgreSQL
coordination, validation, substitution misses and logging all participate. It
provides a baseline, not justification to change any one product policy.

Both Telchar witnesses persisted two requests for the blocked common derivation,
with exactly one builder entry per leaf and one attempt per uncached node. Their
pre-release database snapshots show private A and B nodes `succeeded` while the
shared node is `running`. Large overlap has 194 uncached executions for the
195-node union, not two independent 129-node executions. Direct-store additionally
records its cached-node substitution attempt. Both clients complete; no
cross-subject round-robin or statistical fairness guarantee is established.

Raw JSON, header captures, client diagnostics and cache logs are in Nix output
`/nix/store/37d9ag2s62j5vaw0xa0965hhcbbx05xr-vm-test-run-telchar-daemon-benchmark`.
Retain that output externally before garbage collection. All 38 captures reported
zero kernel drops and nonzero TCP payload bytes. VM boot emitted regulatory.db
firmware diagnostics, PostgreSQL fixture trust-auth warning, and tshark's root-user
warning; command success is not a pristine-log qualification claim.

Validation: three packet-accounting tests, Python Ruff formatting/lint, Nixfmt,
Rust formatting, strict workspace/all-targets/all-features Clippy, and full
`workspace-tests` VM passed. The benchmark VM passed after correcting fixture
transport/placement/accounting defects; preliminary runs are excluded. No Rust
product behavior, migrations, release versions or deployment settings changed.
Other product VM checks and live production qualification were not run.

### Remote-builder slot sensitivity

Follow-up isolated VM experiments kept the 130-node single-client graph,
executor Nix `max-jobs = 2`, and Telchar backend capacity two. Only client
remote-builder settings varied; these are diagnostic samples, not replacement
baseline measurements:

| Client advertised slots | Client `build-poll-interval` | Plain daemon seconds | Telchar seconds |
| ---: | ---: | ---: | ---: |
| 2 | 5 (default, Run 09) | 29.286 | 346.565 |
| 2 | 1 | 32.286 | 106.674 |
| 8 | 5 (default) | 29.500 | 47.143 |

The first variation adds `--option build-poll-interval 1` to `build_nix` in the
harness. The second leaves polling unchanged and changes the builder entry
`- 2 1` to `- 8 1`, running only the two remote-builder modes' single scenario.
Neither changes executor capacity. Fixture stores were fresh on each run.

Run 09's Telchar attempt timestamps span 344.523 seconds: no attempt active for
318.681 seconds, one active for 25.315 seconds, two for 0.527 seconds. Median
attempt duration is 197ms; median durable queue wait is 12ms, maximum 39ms.
Gateway logs show requests arriving in pairs separated by approximately 5.5s.
Header captures show the corresponding SSH sessions closing after roughly
0.6s, before the next pair connects. Thus these gaps are not executor work or
Telchar backend/subject queue saturation. With one-second client polling,
no-attempt time falls to 77.224s; eight client slots reduces it to 10.431s.
Attempt intervals include substitution and collection, so their concurrency is
not a count of simultaneous executor Nix builds.

Pinned Nix 2.34.9's `src/nix/build-remote/build-remote.cc` holds its advertised
slot lock through input transfer, build and output copy. If no slot is free,
it replies `postpone`. `src/libstore/build/derivation-building-goal.cc` sends
postponed goals through `waitForAWhile`; `src/libstore/build/worker.cc` retries
those on `build-poll-interval`, default five seconds. The two controlled
variations establish that client slot availability/polling amplifies Telchar's
per-request turnaround. Advertising only two in-flight client requests does not
keep a two-slot executor occupied through gateway coordination and transfers.
The precise client event/lock-release ordering would require client debug or
syscall tracing; these measurements do not identify that ordering.

There is also real per-node overhead after avoiding most starvation. In Run 09,
Telchar direct-store mode has only 0.978s with no attempt active across a 35.783s
attempt span, unlike remote-builder mode. Summed phase times across its concurrent
nodes include retain-derivation 16.256s, input-closure 15.860s, retain-inputs
16.936s, substitution 16.543s, execution/collection 53.893s, and retain-outputs
13.666s. These overlap and **must not be added as wall time**. Gateway logs record
1,428 local Nix connections during this scenario. This locates remaining work
in repeated per-node coordination/store/validation plus the extra transport hop;
it does not isolate database, connection setup, logging or validation costs.
Increasing executor jobs alone is not an evidence-backed fix for the idle gaps.

Both diagnostic checks passed their selected scenarios. The polling variation
passed all 12 contracts; the slots variation passed the two selected single-client
contracts. One mistaken `poll-interval` option was rejected as unknown and that
run was interrupted/excluded. No product changes or benchmark-default changes
were retained. Diagnostic outputs:

- Polling one second, digest `d04f4664a267d40b53050127df8ba3d30b29d4bb2010196f741390271b1d73ad`:
  `/nix/store/9mnk1p3877mkswn79kz5l5s1nxrfvvx6-vm-test-run-telchar-daemon-benchmark`.
- Eight client slots, digest `068e59b91eff0604f4bc1ed8fb4bd4f3b77a4092feda3b56d3f82e2ba932f016`:
  `/nix/store/6azliawqmjiyfzcv3whbl4q7xh2bz688-vm-test-run-telchar-daemon-benchmark`.

Single samples, uncontrolled host scheduling, and synthetic tiny jobs remain
limitations. These are workload-specific tuning evidence, not a universal slot
recommendation or permission to bypass gateway validation/durability.

### Concurrency and query-connection reuse matrix

A ten-cell diagnostic compared current connections with a bounded query/closure
connection-reuse prototype. Executor and backend capacity stayed two; client
polling stayed at its default five seconds. The 130-node single-client graph was
cold in each cell, using distinct cell namespaces. Graph concurrency is relevant
only to direct-store mode; advertised client builder slots only to remote-builder
mode. No meaningless cross-product between those mode-specific knobs was run.

| Mode | Client slots | Graph nodes in flight | Current seconds | Reuse seconds | Current / reuse gateway Nix connections |
| --- | ---: | ---: | ---: | ---: | ---: |
| Remote builder | 2 | — | 353.342 | 234.462 | 1,291 / 1,034 |
| Remote builder | 8 | — | 54.394 | 47.874 | 1,291 / 1,034 |
| Direct store | — | 2 | 36.334 | 33.155 | 1,428 / 1,296 |
| Direct store | — | 8 | 35.885 | 34.506 | 1,428 / 1,296 |
| Direct store | — | 16 | 37.328 | 36.006 | 1,428 / 1,296 |

Connection counts come from gateway Nix daemon accepted-connection events,
partitioned at each cell result. They count all observed local daemon connections,
not only pooled operations. The prototype caches at most 16 idle query/closure
connections, keyed by endpoint, with 30-second lazy idle expiry. Checkout is
exclusive; any operation error discards the connection without retry. It does not
pool temporary-root, build, import or export connections, change metadata
validation, or cache query results. This scope avoids extending GC-root lifetimes
or sharing mutable build options; it is not a production-ready general store pool.

Interpretation:

- Eight client slots remains the clear remote-builder win: 85% lower wall time
  without reuse. Reuse improves that cell by another 12%, but one sample does not
  establish a stable percentage. At two slots, modest turnaround changes interact
  with five-second polling; the 34% reduction is not pure handshake time saved.
- Direct-store concurrency 8 versus 2 changes current wall time by only 1.2%; 16
  is slower. With reuse, two nodes is fastest. Increasing graph concurrency is
  not a demonstrated win at executor capacity two on this workload.
- Reuse eliminates 257 remote-builder or 132 direct-store connections. Direct-store
  improvements range from 3.5% to 8.8%, not an order-of-magnitude gain. Other
  coordination, store I/O, validation and transport work still dominates.
- Median durable queue wait for direct-store nodes 2/8/16 is 35/127/160ms with
  current connections and 35/141/267ms with reuse. More in-flight work increases
  queue pressure without more executor slots. Attempt intervals include work
  outside executor dispatch; they must not be interpreted as executor occupancy.

Both five-cell VM runs passed output, attempt-set, cache, cold-store and packet
capture checks. The prototype's repeated-query handshake test was confirmed red
(two handshakes), then green (reuse); failure-eviction test passed. Six focused
query/relay telemetry tests passed together after making the reuse assertion
independent of an already-warm pool. Initial test setup used a noncanonical private
store and failed handshake; that setup was corrected, not counted as the intended
red test. Full workspace/restart/GC-root qualification of the prototype was not
performed, and no reuse implementation or default tuning remains in product code.

Experiment source/checkpoints:

- Harness digest in both outputs:
  `20a9fb5c1412b2b26aa068b154f4925fa5525d5a8612526f7b134a0b198be9ef`.
  This digest excludes Rust; it cannot distinguish the two transport variants.
- Current output:
  `/nix/store/18zjhw5x9lc4yhbdh092lzjgc9bvy66d-vm-test-run-telchar-daemon-benchmark`.
- Reuse output:
  `/nix/store/jlwa8n6ahsalxksqjhvppipdpik44zcb-vm-test-run-telchar-daemon-benchmark`.
- Prototype and rerunnable harness retained in Jujutsu change `3f24a9ea`; parent
  `4780538a` is product baseline. Its child restores product behavior. For baseline
  reruns at that experiment revision, restore the three `src/store` files from
  `4780538a`; for prototype reruns, leave them unchanged. Enable `matrix=True` in
  the check's `run_benchmark` call; default remains the four-mode contract.

Single samples, fixed cell order, host activity including other VM qualification,
and no confidence intervals limit attribution. Reduced accepted-connection counts
confirm reuse operated; they do not prove all wall-time differences were caused
by handshake savings. Repeat promising cells before choosing production settings.
