# Telchar

Telchar is a self-hosted Nix build gateway. It routes builds to compatible local, SSH, and Nomad workers, shares duplicate work, and queues requests when capacity is busy or unavailable. Stock Nix clients connect over `ssh-ng`, without plugins or patches.

```text
stock Nix client → OpenSSH forced command → Telchar daemon
  → local Nix, static SSH, or Nomad → validated gateway outputs → Nix BuildResult
```

## Status

Releases use `YYYY.M.PATCH` versions, with optional `-alpha.N`, `-beta.N`, or `-rc.N` prerelease suffixes. Telchar supports classic input-addressed and fixed-output derivations in normal build mode, with PostgreSQL coordination, gateway substitution, per-subject queues, and exact-target restart recovery. Admitted builds can finish after the client disconnects.

Limits:

- No floating content-addressed derivations. Build failures are terminal; [Nomad infrastructure retries](docs/nomad.md) are opt-in and disabled by default.
- Authenticated clients share one trusted store domain.
- Client logs are bounded and live-only; optional archives do not provide replay.
- Deployments are single-active, not active/active.
- TLS termination and binary caches belong to the deployment.
- [Autoscaling signals](docs/metrics.md#autoscaling-signals) expose demand/capacity; external operators own scaling and draining.

SSH and Nomad backends default to gateway-supplied inputs. Operators can opt into
`input_source = "substituters"` to try the worker daemon's configured caches first,
then fetch remaining admitted paths from the gateway. The substitution attempt
has `input_substitution_timeout_seconds = 60` by default; cache policy and
credentials remain worker-owned. See [worker input sources](docs/operations.md#worker-input-sources).

See [compatibility](docs/compatibility.md) for tested combinations and the [roadmap](docs/roadmap.md) for proposals.

## Quick start

The flake includes a NixOS module:

```nix
{
  imports = [ inputs.telchar.nixosModules.default ];

  services.telchar = {
    enable = true;
    package = inputs.telchar.packages.${pkgs.system}.telchar;
    database.urlFile = "/run/secrets/telchar-database-url";
    settings = {
      local_trivial_backend = "local";
      backends.local = {
        name = "local";
        system = pkgs.system;
        maximum_concurrent_builds = 4;
      };
    };
  };
}
```

By default, compatible trivial derivations (`preferLocalBuild` or admitted Nix
builtins) are pinned to the named local backend, with four independent slots.
Set `local_trivial_backend` to that backend's name, or explicitly set
`route_trivial_local = false` to retain ordinary routing (required for remote-only
configurations). Set `[backends.local].trivial_only = true` (default `false`) to
keep ordinary builds off that local backend even when remotes are unavailable.
This requires trivial-local routing enabled and a restart. See
[trivial-local routing](docs/operations.md#trivial-local-routing).

The module manages the daemon, account, runtime/state directories, configuration, and credential inputs. This example assumes the deployment already supplies PostgreSQL, host Nix permissions, retained GC-root directories, SSH ingress, and credentials.

The flake exports `nixosModules.default` and `lib.sshForcedCommand`. See [`examples/nixos`](examples/nixos/README.md) for local PostgreSQL, OpenSSH, and AWS/Vault/Nomad compositions. Read the [operator guide](docs/operations.md) before deployment; Nomad also needs the [Nomad guide](docs/nomad.md) and optional [example jobspec](examples/nomad/README.md).

## Using a running gateway

### Configure the requesting client's SSH access

Ask the operator for the SSH hostname, port, user, credentials, and verified host key or CA. These examples use `build.example.com:2222` and user `telchar`. Ingress is a forced-command Nix endpoint, not a shell.

On multi-user Nix, SSH connections normally come from the **requesting machine's root-owned Nix daemon**. Configure that account, not just your interactive user. Single-user Nix uses the account running Nix.

Add a host entry to `/root/.ssh/config`, preserving other entries:

```sshconfig
Host build.example.com
    User telchar
    Port 2222
    IdentityFile /root/.ssh/telchar-client
    CertificateFile /root/.ssh/telchar-client-cert.pub
    IdentitiesOnly yes
    BatchMode yes
    StrictHostKeyChecking yes
    UserKnownHostsFile /root/.ssh/telchar-known-hosts
```

Use operator-supplied paths. Omit `CertificateFile` only if ingress accepts ordinary authorized keys. Protect the private key and configuration; populate known hosts from the verified key or CA. Do not disable host verification.

Connection sharing differs by client:

- Stock Nix manages its own SSH master when the store's `max-connections` exceeds one. Do not add separate `ControlMaster`, `ControlPath`, or `ControlPersist` settings for this host.
- Lix 2.93 and later use system `ssh` without adding sharing options. Add these to the daemon account's host entry:

  ```sshconfig
      ControlMaster auto
      ControlPath ~/.ssh/telchar-%C
      ControlPersist 60
  ```

  The pinned Lix client is tested with this setup. Keep the socket path short, especially on macOS. Remove a stale socket if OpenSSH cannot recover it; close persistent masters after credential or ingress-policy changes because they retain the original authentication and policy.

  Pinned Lix 2.94 accepts `max-connections` to size its protocol-session pool. An upstream change removes that pool and parameter; do not assume later releases retain them. SSH multiplexing avoids repeated authentication but does not itself create parallel protocol sessions.

Check access using the daemon's account and configuration:

```bash
sudo nix --extra-experimental-features nix-command store info \
  --store 'ssh-ng://telchar@build.example.com:2222?max-connections=5'
```

See [Nix SSH store parameters](https://nix.dev/manual/nix/stable/store/types/experimental-ssh-store).

### Submit a build

From a flake with a default package:

```bash
nix build .#default \
  --max-jobs 0 \
  --builders 'ssh-ng://telchar@build.example.com:2222?max-connections=5 x86_64-linux /root/.ssh/telchar-client 5 1' \
  --option builders-use-substitutes true
```

Replace the package and system as needed. The builder's slot count and store's `max-connections` are separate limits; size both for gateway capacity. `--max-jobs 0` prevents local builds but allows cached downloads. See [Nix remote builds](https://nix.dev/manual/nix/stable/advanced-topics/distributed-builds) for persistent configuration and builder fields.

See the [direct-store example](examples/direct-store/README.md) for a runnable wrapper, optional signed copy-back, and binary-cache publication alternative. Operators can set `post_build_hook.wait = true` to wait for publication acknowledgement before client success, with a bounded timeout and warning/failure policy; default delivery remains asynchronous. See [post-build hooks](docs/operations.md#post-build-hook).

Direct `nix build --store ssh-ng://…` accepts multiple targets in normal build mode. Ready nodes execute concurrently through Telchar's configured backends, bounded per request by `direct_store_max_concurrent_nodes` (default `8`, positive, daemon restart required) and by subject/backend capacity; dependents wait for validated prerequisite outputs. Shared cold dependencies execute once. Ready nodes favor the longest remaining unbuilt chain, then derivation path, with a bounded advisory producer-locality bonus (`producer_affinity_priority`, enabled by default). Subject round-robin is preserved; within a subject, requests with fewer running builds go first, with FIFO ties. Placement favors completed nodes of the same request, then dependency-producer bytes, without waiting for a busy preferred backend.

The gateway daemon need not execute every requested architecture. Dependency loading across the whole request is bounded to 50,000 distinct derivations visited, depth 256, and 512 MiB of exported derivation text. Iterative loading batches output validity checks and reads derivations with `stored_build_read_workers` (default `8`, range `1`–`64`). Graph limits and worker count are configurable and require restart. See [operations](docs/operations.md#stores-and-retention).

Direct-store requests default to answering the first build failure and closing the connection; already-running nodes follow disconnect policy, while independent unstarted nodes may continue in the background. Concurrent live logs use `STDERR_NEXT` with `[derivation name]` prefixes and retain bounded truncation; single-node response bytes remain unchanged. Operators can configure client-facing keep-going and background continuation separately; single-target dependency graphs follow the same rules. Stock `ssh-ng` does not forward the CLI keep-going setting. See [direct-store boundaries](docs/compatibility.md#direct-store-target-boundary).

Keep gateway and requesting-client stores separate. **Workers must not delegate assigned builds back to the same gateway**: they can join their own in-progress build and wait on themselves. Check the host daemon's builder configuration when a Nomad worker mounts its socket. [Assigned execution](docs/compatibility.md#assigned-execution) explains the connection-scoped protection and originating-store lock hazard.

## Development

Evaluate the flake and run Rust qualification:

```bash
NIXPKGS_ALLOW_UNFREE=1 nix flake check --impure --no-build
nix build -L --no-link --builders '' .#checks.x86_64-linux.format \
  .#checks.x86_64-linux.workspace-check .#checks.x86_64-linux.lint \
  .#checks.x86_64-linux.workspace-tests
```

`--builders ''` keeps qualification local rather than using host-configured remote builders. The workspace check compiles with cached Crane dependencies, then runs unit, integration, and documentation tests as a nonroot user in a NixOS VM. It needs Linux/KVM and defaults to four test threads per binary; it does not use host Cargo targets or daemon state. Live advisory checks run outside cached Nix results.

Pull requests run formatting and flake evaluation in the required Rust job; ARM and Nix jobs report skipped. Merge groups, main pushes, and manual runs execute full qualification. Main pushes also populate caches and publish images. Merge-group checks must pass before merging; queue admission alone is not qualification.

Focused tests needing a shared canonical store can use the [isolated command runner](tests/canonical-store.md) without changing host store registration. The [daemon transport benchmark](docs/benchmarks.md) compares plain Nix and Telchar in direct-store and remote-builder modes using independent VM stores and a local binary cache. `python3 scripts/benchmark.py run --label baseline --output "$HOME/.local/state/telchar-benchmark-baseline"` runs a fresh repeated concurrency matrix; its `compare` command reports differences between retained revision runs.

Build gateway and worker packages/images on `x86_64-linux`:

```bash
nix build --no-link --builders '' .#telchar .#telchar-nomad-worker
nix build --no-link --builders '' .#telchar-oci .#telchar-nix-daemon-oci \
  .#telchar-nomad-worker-oci .#telchar-ssh-ingress-oci
```

The worker also has native `aarch64-linux` packages. On an ARM host (or with configured emulation):

```bash
nix build --no-link --builders '' .#packages.aarch64-linux.telchar-nomad-worker-oci
```

See [ARM64 worker images](docs/nomad.md#arm64-worker-image) for publication and deployment details.

Images are published under `ghcr.io/techcyte/` as `telchar`, `telchar-nomad-worker`, `telchar-nix-daemon`, and `telchar-ssh-ingress`. Use an exact release tag (`YYYY.M.PATCH`, optionally suffixed with `-alpha.N`, `-beta.N`, or `-rc.N`) or `main` for an unreleased main build. See [release preparation and promotion](docs/operations.md#release-preparation-and-promotion). Gateway and worker images contain application runtimes; the daemon image supplies an isolated store sidecar, and the ingress image supplies restricted SSH access.

## Documentation

- [Architecture](docs/design.md)
- [Code tour](docs/code-tour.md)
- [Operator guide](docs/operations.md)
- [Nomad backend](docs/nomad.md)
- [Nix compatibility](docs/compatibility.md)
- [OTLP metrics](docs/metrics.md)
- [IPC and Nomad transfer messages](docs/ipc-and-transfer-messages.md)
- [Roadmap](docs/roadmap.md)

## License

[MIT](LICENSE).

Gateway and executor output fetching is configurable with `output_substitution`
(`force_on` by default, `passthru`, or `force_off`); already-valid local outputs
remain reusable. Force-off disables output-cache fetching, not input preparation
or durable reuse; benchmark with cold targets. See the
[output-substitution policy](docs/operations.md#gateway-pre-build-output-substitution).

Original `.drv` bytes are retained best-effort per admitted node for debugging
(default `retain_original_derivations = true`). PostgreSQL LZ4 support is required;
archives share the existing node lifecycle and default to a configurable 64 MiB
snapshot bound. See [original derivation diagnostics](docs/operations.md#original-derivation-diagnostics).
