# Canonical-store integration commands

Some stock-client contracts instantiate `/nix/store` derivations and connect to
`/nix/var/nix/daemon-socket/socket`. Their client and gateway must share an isolated
registration domain. A private noncanonical store cannot satisfy those contracts.

CI and release qualification build the complete Nix-owned result:

```bash
nix build -L --no-link --builders '' .#checks.x86_64-linux.workspace-tests
```

Requires Linux/KVM; `--builders ''` prevents host-configured remote dispatch.
Crane caches dependencies and precompiles tests with debug assertions. The VM
restores original source/config/target paths for embedded `CARGO_BIN_EXE_*` and
`CARGO_MANIFEST_DIR`, then runs package groups offline as a nonroot NSS user.
Cargo handles doctests and target selection; every group must pass. Output goes
to the VM console and driver `workspace.log`. On failure inspect the retained
build directory or interactive driver.

For focused development, from the repository root inside the flake environment:

```bash
bash tests/canonical-store.sh \
  cargo test --locked -p telchar --test operation_dispatch -- --test-threads=1
```

For all workspace packages, use the package-partitioned runner:

```bash
cargo build --locked -p telchar --bin telchar
export TELCHAR_TEST_DAEMON_BIN="$PWD/target/debug/telchar"
bash tests/workspace.sh --locked
```

`tests/workspace.sh` arguments are Cargo options before the test separator. It
runs non-worker packages inside the canonical runner, then the worker package
outside it: worker tests create their own stores, and a third overlay exceeds
Linux stacking depth. Groups run serially without exclusions. Do not wrap the
workspace runner in `tests/canonical-store.sh`. Release-profile tests need the
test endpoint seam; production packages must not enable it.

The runner requires Linux unprivileged user/mount namespaces, overlayfs, an existing
`/nix/store` and `/nix/var/nix/daemon-socket` directory, Bash, util-linux and Nix.
Run it as a nonroot account with an NSS username. It creates private mounts, overlays
the installed store without modifying its lower directories, and mounts a fresh
socket directory over the canonical daemon endpoint. Store state, configuration,
logs and temporary files live under the printed `/tmp/telchar-store.*` directory.
The command and its private daemon run with the caller's nonzero UID/GID inside a
nested user namespace, allowing PostgreSQL fixtures to initialize normally.

Only that caller is trusted by the disposable daemon. Substituters and remote
builders are empty; local jobs and cores are limited to one. This test store uses
`sandbox = false`: it qualifies protocol/registration behavior, not production
sandbox security. Host daemon configuration and trust are unchanged.

The runner stops its daemon when the command exits and preserves the fixture on
success or failure for inspection. Resource containment belongs to the invoking
test environment; the runner does not install cgroup limits. Commands must not
leave background workloads behind. Worker callback contracts use the separate
root-mapped `tests/worker-store.sh` fixture rather than this nonroot command runner.
