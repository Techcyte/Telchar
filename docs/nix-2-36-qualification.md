# Nix 2.36.0 client qualification

Stock Nix 2.36.0 is verified on `x86_64-linux` against pinned Nix 2.34.9 gateway
and worker daemons, using separate disposable stores. The check-only `nix-2-36`
input pins tag `2.36.0` at `88907193c54fcd5184cf59d14b693188e2875168`.
Default nixpkgs, product packages, development shell and `TELCHAR_NIX` are unchanged.

## Results

All outer builds used `--builders ''`; live output confirmed local execution.

| Check | Result |
| --- | --- |
| `nix develop -c cargo test --locked -p nix-worker-protocol` | PASS: 148 tests, including exact-byte 1.39→1.38 negotiation |
| `nixos-fixed-output-local`, `nixos-lix-local` | PASS: pinned-client regressions |
| `nixos-nix-2-36-local` | PASS: classic, structured attrs, input consumer, flat/recursive fixed outputs, wrong-hash rejection, request capture and parser replay |
| `nixos-nix-2-36-remote-build` | PASS: local-daemon offload with and without input derivations |
| `nixos-nix-2-36-direct-store` | PASS: cold dependency graph, failure, restart/reuse through static SSH |
| `cargo fmt --all -- --check` | PASS |

The direct-store check uses ARM platform labels with x86 executables; it does
not qualify native ARM execution.

## Request and derivation comparison

Each client generated six remote-builder submissions and five cached direct-store
replays. Captures retain exact fixture request bytes; comparison preserves order
within sessions and treats independent sessions as a multiset.

- Both real clients offered protocol 1.38. The scripted fixture separately proves
  that a client offering 1.39 negotiates 1.38 and can issue a request.
- Only 2.36 offered handshake features: `add-to-store-scanning`, `addTempRoots`,
  `delete-dead-specific-referrers`, `disable-set-options`,
  `realisation-with-path-not-hash` and `submit-output`. Telchar offers none.
- Remote-builder success: `QueryValidPaths` → `BuildDerivation` → `QueryPathInfo`
  → `NarFromPath`. Wrong-hash requests stop after `BuildDerivation`. Nix 2.34.9
  additionally sends an empty `AddMultipleToStore` before every build; 2.36 omits
  it. That upload has repair=false, dontCheckSigs=true and zero objects.
- Direct-store replay: `QueryMissing` → `BuildPathsWithResults` for both clients.
- Neither flow sends `SetOptions`. All other operation payloads are byte-identical,
  including all six `BuildDerivation` requests, their input closures and structured
  `__json` environment. No separate 2.36 wire form was needed.
- `.drv` bytes are identical for classic, structured, input-consumer, flat and
  recursive fixed-output fixtures. Cached direct-store replay exercises the
  production parser; the separate cold graph check proves execution.

Reproduce the comparison after building both local checks:

```bash
reference=$(nix eval --raw .#checks.x86_64-linux.nixos-fixed-output-local.outPath)
candidate=$(nix eval --raw .#checks.x86_64-linux.nixos-nix-2-36-local.outPath)
nix develop -c python3 tests/nixos/compare-worker.py \
  "$reference/requests/client-requests.json" \
  "$candidate/requests/client-requests.json"
```

The comparison script reports differences; it does not assert equality. Capture
is restricted to disposable VM fixtures, not production logging.

## Limits

Ingress always reports trusted; untrusted offload was not qualified. Gateway or
worker daemons at 2.36, the full workspace VM, Clippy and unrelated backend suites
were not run. These checks are not full release qualification and are not added
to `scripts/check-release.sh`.
