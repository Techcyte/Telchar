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
captured at one endpoint only, so
summing recorded links does not count the same link twice. Cache traffic is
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

## Results

Qualification in progress. No completed four-mode measurement is published yet.
Do not infer speedups, fairness guarantees or production capacity from this draft
methodology. Populate results only from completed runs, with exact source
revision, Nix version, sample count, time/byte tables and measurement limitations.
