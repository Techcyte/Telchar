# Gateway-to-worker transfers: bulk SSH upload, connection reuse and NAR compression

Status: qualified implementation; review pending. Substitution policy unchanged.

## Decision

Scope T-30 implementation to **stock `AddMultipleToStore` uploads, authenticated
SSH connection reuse and negotiated independent per-NAR TLNW zstd streams**. Preserve stock client `ssh-ng`, gateway validation/import
of every output, exact paths/offsets/sizes, dependency ordering and all admission,
transfer, disk, rate and lifetime limits. No scheduler, gRPC ingress or Attic work.

Both existing transports already batch input availability. SSH uses one
`QueryMissing`; TLNW uses manifest/ValidPaths/InputRequest. Do not implement or
claim savings from availability batching already present.

SSH uploads currently serialize `AddToStoreNar` completion per missing path.
Use stock `AddMultipleToStore` within the supported negotiated daemon window,
maintaining reference order and per-object/aggregate accounting. Real pinned Nix
contracts must establish metadata, framing, trust and partial-failure semantics.
No custom frame kinds or invented bulk-download opcode over SSH. TLNW retains its
v1 WebSocket subprotocol. A bounded HTTP capability response gates an optional
Authenticate compression offer; InputManifest selects zstd or none only for an
offering peer. Peers without that capability exchange exact unextended metadata.
Each NAR uses its own level-3 zstd stream and an 8 MiB maximum window; raw and
encoded offsets, raw size/hash, chunk limits and terminal stream boundaries are
validated. Per-backend `transfer_compression` defaults to `zstd`; `none` declines.

Reuse an exclusively leased SSH worker connection across sequential builds.
Key reuse by exact target, backend/inventory generation, user/port, store,
identity/known-host policy including rotation, negotiated version and trust.
Reset per-build options including empty `builders`. Bound per-host pool size with
`maximum_connections` (default 2); checkout probes idle connections under the
execution deadline. Connections remain idle until reuse, policy change or pool
generation release. Evict on policy changes or protocol/I/O uncertainty; never retry
BuildDerivation because a pooled connection broke. Recovery still uses persisted
exact target. Audit inherited OpenSSH multiplexing: a channel can inherit its
master's authentication even if a later command supplies another identity file.

Design investigation credits [Mic92/nix-grpc-store](https://github.com/Mic92/nix-grpc-store),
MIT, Copyright (c) 2026 Jörg Thalheim, specifically its
[latency analysis](https://github.com/Mic92/nix-grpc-store/blob/576c2ad06b765c62b5a7650dbc8392ca757f6985/docs/latency.md)
and [protocol](https://github.com/Mic92/nix-grpc-store/blob/576c2ad06b765c62b5a7650dbc8392ca757f6985/proto/nix_remote.proto).
The cross-NAR zstd and ordered output-batch candidates were inspired by that
design, not copied code. Stock Nix bulk import is an existing Nix capability.
Retain MIT notices if later copying protected expression.

## Measurement method

Benchmark-only VM modules force gateway/worker daemon substituters empty. A second
variant configures only reachable local HTTP cache on the stock-client VM, serving
a real `hello` closure and returning immediate 404 for fresh build outputs. No
public cache or production daemon configuration is changed. Unsigned cache imports
are allowed only in these disposable VMs. HTTP cache traffic is not latency-shaped;
gateway/worker transport alone gets 25 ms each way (50 ms added RTT).

Per backend and variant: five cold builds, five eight-build chains and five
four-output builds: **200 builds total, all outputs verified**. Cold closure has
325 inputs, 320 fresh absent sources; sources remain synthetic for the path-count
benchmark, not compression. Distinct sample/variant names prevent result reuse.
Workers persist across samples; OS caches are not flushed. SSH uses ARM platform
label with x86 executables to force remote routing, not demonstrate ARM execution.

Observation-only probes modify disposable package sources, not product source.
Actual successful SSH worker operation completions exclude local Unix sockets;
one handshake per build is counted separately. TLNW messages are counted at
WebSocket I/O, not parser validation. Data exchanges count InputRequest/input
stream and output/receipt; Authenticate/manifest is an additional setup exchange.
One-way logs, BuildStarted and BuildResult are not invented into RTTs.

IPv4 Ethernet/TCP header captures use snaplen 54, retaining lengths but no NAR or
authentication payload. Every one of **200 captures reported zero kernel drops**;
nonzero drops or empty capture fail the run. Link bytes include framing, ACKs and
retransmissions. Wall covers stock-client build through output delivery, not
transport alone. Two backend tests ran concurrently on shared KVM host. Spread
is minimum–maximum, not confidence interval. Instrumentation overhead remains.

## Cache-isolated baseline

Run 02 atop `ffc1a190`, benchmark changeset `rlmrplqn`. Five cold samples and 40
tiny builds per row; time seconds, bytes bidirectional. Values median [min–max].

| Backend / cache | Cold wall | Cold link bytes | Tiny wall | Tiny link bytes |
| --- | ---: | ---: | ---: | ---: |
| SSH / none | 31.822 [31.224–32.058] | 7,449,398 [7,326,110–7,450,448] | 2.108 [2.006–2.825] | 19,145 [18,794–19,568] |
| SSH / local HTTP | 33.975 [33.433–35.133] | 7,963,288 [7,946,464–7,985,506] | 2.128 [2.081–2.223] | 21,005 [20,690–32,016] |
| TLNW / none | 14.824 [14.581–15.195] | 7,502,291 [7,500,700–7,504,394] | 2.008 [1.959–2.091] | 11,930.5 [11,066–12,471] |
| TLNW / local HTTP | 15.149 [15.063–15.473] | 7,508,602 [7,507,140–7,513,817] | 2.072 [2.017–2.216] | 11,992 [11,171–12,531] |

Eight-build total medians: SSH none16.882s/local17.013s;
TLNW none16.079s/local16.540s. SSH measured operations remain cold325/tiny5 plus
one handshake per build; TLNW data exchanges2 plus setup1. No product optimization
is responsible for these differences: only fixture daemon cache configuration.

### Tiny-build phases

Five first-chain builds per backend/variant, median seconds. Full timestamps and
min–max spreads retained in per-build events and summary output.

| Phase | SSH none | SSH local cache | TLNW none | TLNW local cache |
| --- | ---: | ---: | ---: | ---: |
| Decode | .0051 | .0030 | .0059 | .0097 |
| Admission | .0028 | .0002 | .0077 | .0002 |
| Input closure | .0443 | .0446 | .0518 | .0514 |
| Retain inputs | .0598 | .0606 | .0578 | .0611 |
| Queue | .0479 | .0474 | .0437 | .0488 |
| Gateway substitution | .0275 | .0340 | .0331 | .0359 |
| Execute including worker lookup/build | 1.211 | 1.222 | 1.165 | 1.170 |
| Final output validation | .0391 | .0397 | .0294 | .0352 |
| Retain outputs | .0274 | .0289 | .0402 | .0381 |
| Response write | .0053 | .0057 | .0026 | .0031 |

The previous ~11s floor is gone, not all fixed overhead. Previous unreachable-cache
medians were SSH11.115s/TLNW11.422s; gateway substitution4.474s/4.529s.
SSH still pays handshake and five operations; Nomad retains one-second terminal
StatusPoll cadence. Phase sums exclude gaps and client ingress/output fetching.

## Separate finding: double substitution, not a T-30 fix

Gateway attempts EnsurePath before backend execution; worker daemon then receives
BuildDerivation and may consult its own substituter. Local-cache HTTP logs show
requests from both machines, immediate 404 for fresh outputs, 200 cache-info and
successful real NAR fetches in a separate positive-hit control.

For five first-chain builds with reachable cache, gateway substitution median
SSH34.0ms [31.6–36.4], TLNW35.9ms [28.7–37.7]. Worker daemon request windows:
SSH164.7ms [156.3–168.6] (includes SetOptions/network/build), TLNW50.5ms
[47.5–59.6] (build-start callback to output metadata). These are **upper bounds
on worker substitution**, not isolated lookup CPU: daemon-internal lookup spans
were not instrumented. Empty-cache controls: SSH158.5ms, TLNW57.2ms. Thus no
credible claim that the difference alone measures substitution cost.

Positive cache-hit control imports the real hello package via nix-store --realise:
SSH gateway267ms/worker140ms; Nomad gateway363ms/worker160ms. One positive hit per
machine, not five-sample statistics; includes HTTP/NAR import and command overhead.
The repeated build tests exercise real answering-cache misses at both stages.

Product sites: `service/session/mod.rs::substitute_build_outputs` ->
`store/substitution.rs::GatewayStoreSubstitution::ensure_path`; then
`backend/static_ssh.rs::execute_remote_build` or `WorkerSession::build`.
Unreachable-cache floor was DNS failures plus Nix filetransfer exponential jitter
(250ms base, five attempts). Changing substitution policy or deduplicating these
checks needs separate discussion/work, not a transfer optimization in T-30.

## Real closure compression and multi-output evidence

Compression corpus: pinned nixpkgs hello2.12.3, five-path closure, **37,997,568 NAR
bytes**. Export each actual NAR; zstd level3, one thread; stream 64KiB chunks and
verify decompressed SHA-256 against original concatenation. Five repetitions per
mode per backend VM; not production compression or compressed WAN qualification.

Independent streams total **11,111,822 bytes**; one cross-NAR stream
**11,140,481 bytes** (28,659 more, 0.26% worse). Both reduce raw size about70.7%,
but shared batch window provides no measured benefit here. Small corpus and one
compression level do not generalize to all closures. Independent per-NAR streams
are the approved compression scope; cross-NAR shared streams remain excluded.

Four-output workload, five samples/variant, all four gateway outputs validated:

| Backend / cache | Wall median [min–max] | Exchanges |
| --- | ---: | ---: |
| SSH none | 2.886 [2.808–3.683] | 11 plus handshake |
| SSH local | 2.854 [2.782–2.881] | 11 plus handshake |
| TLNW none | 3.291 [3.260–3.385] | 5 data plus setup |
| TLNW local | 3.364 [3.288–3.425] | 5 data plus setup |

TLNW emits four metadata/NAR pairs and waits for four receipts. Collection window
none-cache median462ms [450–483]. There is an observable receipt dependency, but
four tiny outputs show a modest potential (~150ms for three avoided50ms waits),
not a measured batch speedup; other lifecycle/validation work also contributes.
**Defer output batching** to a separate targeted experiment rather than expanding
T-30 into an output-batch redesign. No TLNW version bump is needed for the
capability-gated per-NAR compression extension.

## Verification and review gate

Both real VM checks completed run02; raw records retain zero-drop counts and
actual operations/messages. First partial run interrupted to include multi-output
and real-corpus cases; excluded. Compression is a local codec experiment, not
end-to-end compressed transport. Existing boot/Nomad warnings remain; no pristine
full-product qualification claim. Evidence under
`$HOME/.local/state/telchar-transfer-cache/`: run02.log, summary.txt and per-build
JSON in Nix check outputs. `transfer-summary.py` reproduces statistics.

```sh
nix build -L --no-link --builders '' \
  .#checks.x86_64-linux.nixos-transfer-benchmark-ssh \
  .#checks.x86_64-linux.nixos-transfer-benchmark-nomad
```

Implementation gates: failure-first bulk-import contracts, malformed/oversize
fail-closed tests, partial import behavior, bounded pool/rotation coverage, no
execution retry, owning integrations, workspace qualification and before/after
benchmarks including compression on/off at 0/50 ms added RTT.

## Bulk-upload qualification

Bulk-only SSH run: 100 successful builds with all expected gateway outputs verified
and 100 zero-drop captures. Five cold samples per cache variant. No-cache cold
wall median 15.858 s versus baseline 31.822 s; answering-cache cold median 19.235 s
versus 33.975 s. Cold worker operations fall from 325 to 6, excluding handshake:
one bulk import plus query, options, build and output operations. Tiny-build wall
medians 2.205 s / 2.230 s do not establish a warm-build improvement. Pooling was
not present in this run. Removing 319 round trips at 50 ms predicts 15.95 s saved,
matching the observed no-cache reduction. This many-small-path fixture does not
establish equivalent gains for LANs or compiler-dominated builds.

Protocol suites and four focused bulk size/duplicate/completion tests passed,
as did protocol strict Clippy. These bulk-only results are not final qualification.

## Pooled SSH qualification

The combined bulk/pool VM check completed 100 validated builds with zero capture
drops; a cached recheck also passed. Five cold and multi-output samples, 40 chain
builds per cache variant:

| Cache | Cold wall median | Tiny wall median | Four-output median | Worker handshakes |
| --- | ---: | ---: | ---: | ---: |
| None | 17.834 s | 1.556 s | 2.369 s | 1 across 50 builds |
| Local HTTP | 23.948 s | 1.602 s | 2.689 s | 2 across 50 builds |

Read-only idle liveness probes add one operation per reused checkout; absence of
repeated handshakes proves reuse through real OpenSSH. These runs overlapped
other heavy qualification on the KVM host, so cold timing differences from the
bulk-only run are not isolated pooling regressions. Compared with baseline tiny
medians 2.108/2.128 s, the observed warm medians are about 26%/25% lower.
Rotation and active-drop/no-replay tests passed against protocol children and
bounded peers. A remote-only OpenSSH VM contract also passed reuse after removal
of authorized keys, complete identity rotation, fail-closed empty known-hosts,
restored trust and reconnection after killing idle remote stdio daemons. The
fixture forces an ARM routing label with x86 executables, not ARM execution.
A cached recheck passed. Uncertain active execution is not replayed; that failure
boundary is tested with a bounded protocol peer rather than a live SSH drop.

Integrated strict workspace Clippy, formatting, owning SSH/config/Nomad suites
and real worker/callback subprocess tests for raw and zstd passed. Before integration
with the post-bind IPC readiness fixture, two workspace runs each failed two startup fixtures under
parallel load. The affected tests differed between runs; migration startup consumed
the fixture's two-second socket deadline. All 44 IPC tests passed serially in an
isolated canonical store.
The integrated workspace VM subsequently passed; ownership assertions remain intact.

## Negotiated compression qualification

The Nomad VM matrix completed 300 validated builds and 300 zero-drop captures;
a cached recheck passed. Each mode has five cold samples, five eight-build chains
and five four-output builds. Matched cold medians:

| Codec / added RTT | Wall | Bidirectional TCP payload | Gateway VM CPU | Worker VM CPU |
| --- | ---: | ---: | ---: | ---: |
| None / 0 ms | 14.849 s | 7,157,274 B | 14.94 s | 0.83 s |
| Zstd / 0 ms | 14.996 s | 394,439 B | 15.03 s | 0.87 s |
| None / 50 ms | 15.414 s | 7,157,265 B | 15.51 s | 0.92 s |
| Zstd / 50 ms | 14.928 s | 394,373 B | 14.99 s | 0.92 s |

The synthetic repetitive corpus transfers about 94.5% fewer TCP payload bytes;
this is not the real hello closure's compression ratio. At 0 ms the wall median
increased 0.147 s (1.0%); at 50 ms it decreased 0.486 s (3.2%). These differences
do not establish a general wall-time speedup. Warm-chain medians none/zstd were
2.075/2.085 s at 0 ms and 2.096/2.097 s at 50 ms: no material warm regression
observed. CPU counts are VM-wide user/nice/system/IRQ/softIRQ/steal jiffies during
the build, not isolated codec CPU; background activity and scheduling remain.

Compression-off 50 ms cold median 15.414 s versus baseline 14.824 s is 4.0% higher;
warm 2.096 s versus 2.008 s is 4.4% higher. Sequential runs on a shared host are
not a controlled regression threshold, so these observations do not prove zero
overhead. The default-on no-cache control and answering-cache control also passed.
Raw size/hash, gateway import verification and exact output sets remain required
in all variants; malformed codec streams and unoffered selection fail closed.

Three incomplete matrix attempts are excluded from final statistics. Their
observer failures exposed truncated journal JSON after accumulated `/run`
evidence approached its 242 MiB tmpfs capacity; source/host checksums established
that copying alone was not the issue. Disk-backed evidence passed all 300 builds
with `/run` usage steady near 2.9 MiB. Immediate packet capture avoids losing short
warm transactions to capture buffering. Journal copies are synced and checked
against the guest source SHA-256 before parsing; incomplete records are never
ignored. Full logs and reproducible summaries remain outside the repository.

## Integrated direct-store and signed-output qualification

Source `3c53b060` reconciles parallel direct-store scheduling, signed output
preservation and these transport changes. All-target compiler checks, strict
workspace Clippy, 72 focused gateway tests, six worker integration tests and the
real-daemon signed output import test through both raw/zstd codecs passed.
The authoritative workspace VM passed in 355 s. Real VM contracts also passed:
parallel direct-store dependencies (189 s), signed-copy example (37 s), and
SSH credential rotation/idle reconnection (55 s). Cached rechecks passed.

Both transfer benchmark VMs were rerun against this combined source: 400 validated
builds, 400 zero-drop captures. SSH no-cache/cache cold medians were 14.579/15.744 s;
warm medians 1.385/1.414 s. Matched Nomad results:

| Codec / added RTT | Cold wall | Warm wall | Cold TCP payload |
| --- | ---: | ---: | ---: |
| None / 0 ms | 14.513 s | 2.044 s | 7,162,490 B |
| Zstd / 0 ms | 15.124 s | 2.088 s | 399,655 B |
| None / 50 ms | 15.054 s | 2.092 s | 7,162,481 B |
| Zstd / 50 ms | 14.862 s | 2.082 s | 399,589 B |

Compression reduced synthetic TCP payload about 94.4%. Cold wall increased 4.2%
at 0 ms and decreased 1.3% at 50 ms; warm differences were +2.2%/-0.5%. These
observations reinforce bandwidth savings, not a general latency guarantee.
The earlier tables remain measurements of their respective source checkpoints,
not substituted results for this integration. No deployment or release is implied.
