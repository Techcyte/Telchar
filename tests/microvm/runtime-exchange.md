# Native packaged runtime exchange

> Historical evidence for retired MicroVM support. Commands and source paths
> describe the pre-removal implementation (`71a98ad61fa9`), not current APIs.
> Support and the harness were removed in `d526a1d4464a`.

`runtime-exchange.py` exercised a prepared ARM64 AWS root with packaged Nix/worker.
The gateway used real PostgreSQL, authenticated Unix IPC, TLS/WebSocket and isolated
canonical stores; provider HTTP was simulated. This was not OpenSSH ingress, live
AWS, OCI-builder equivalence or restored-snapshot qualification.

## Prerequisites

- Native ARM64 Linux, subordinate mappings covering image build users, private
  mount/PID namespaces and overlayfs.
- Prepared root matching `deploy/microvm/Dockerfile`, standard device mount points
  and `/dev/ptmx -> pts/ptmx`.
- Built `microvm-aws-context` with repository test certificate, unchanged worker/Nix
  closure and packaged Bash.
- Compiled `microvm_build` test and check-only daemon with loopback provider seam.
  The daemon was never to be installed into the image.
- Gateway command using the realized development environment, with working directory
  matching compiled source and `TELCHAR_TEST_DAEMON_BIN` set. It ran as namespace
  UID 1000/GID 100, preserving harness `MICROVM_*` variables.

The harness required a disposable private mount/PID namespace with mapped build users.
It mounted inside the supplied root, preserved evidence/overlay writes and did not
remove that root. Worker store/database/temp/binding and gateway store were isolated.
The recorded resource envelope was 8 GiB memory, no swap, 256 tasks, 200% CPU,
`CARGO_BUILD_JOBS=1`, `PYTHONDONTWRITEBYTECODE=1`:

```sh
python3 tests/microvm/runtime-exchange.py \
  --root "$PREPARED_ROOT" \
  --context "$AWS_CONTEXT" \
  --evidence "$EVIDENCE_DIRECTORY" \
  --builder "$PACKAGED_BASH/bin/bash" \
  bash "$GATEWAY_COMMAND"
```

The script needed executable permission: the Rust fixture invoked it with a binding
file to bridge provider payload into `/run`. Port 8080 had to be free in the test
network namespace.

Success required an input request, sandbox-builder marker and exact content through
gateway validation/registration. The builder asserted nonroot execution and absence
of protected binding/runtime paths. Daemon assertions covered durable successful
MicroVM identity, consumed session, detached request, retained reservation, replay
rejection and clean shutdown. The harness required successful runtime status and
empty captured gateway/runtime error streams.

`--compiler "$PACKAGED_GCC/bin/gcc"` added a generated 512-function C program,
compile/link/execute, arithmetic validation and expected text returned through stock
Nix. GCC was an explicit derivation dependency with closure available in the gateway
prerequisite store. This was a bounded workload, not a general project benchmark;
nonroot/protected-path checks remained enabled.

| Mode | Per-NAR budget | Total budget | Other bounds |
| --- | ---: | ---: | --- |
| Compiler | 320 MiB | 512 MiB | 64 paths, 64 KiB metadata |
| Runtime without compiler (Bash) | 64 MiB | 128 MiB | |
| Default shell fixture | 1 MiB | 2 MiB | |

Compiler budgets accommodated the retained GCC 15.2 closure: 27 paths, 387,914,600
NAR bytes, largest 259,200,608 bytes. These were transfer budgets, not resource
measurements. Readiness/execution deadlines were unchanged. Missing prerequisites
or excess budgets failed the test; disabling production sandboxing was not a remedy.
