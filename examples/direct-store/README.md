# Build directly into the gateway store

Evaluation stays on the client; Telchar admits and executes the dependency graph.
Requires Bash and Nix with `nix-command` and `flakes` enabled. Configure verified
SSH access as described in the [client setup](../../README.md#configure-the-requesting-clients-ssh-access).
The SSH identity must be available to the account opening the remote store.

```bash
./examples/direct-store/build ssh-ng://telchar@build.example.com:2222 .#application
./examples/direct-store/build --copy-back ssh-ng://telchar@build.example.com:2222 .#application .#tools
```

The wrapper runs `nix build --eval-store auto --store <gateway> --no-link
--print-out-paths <installables...>`. Successful stdout contains only output paths,
one per line. Without `--copy-back`, those paths exist on the gateway, not
necessarily on the client. `--copy-back` runs `nix copy --from <gateway>` for all
returned outputs and their closures before printing the paths. Build or copy
failure exits unsuccessfully. No result symlink is created. Nix options after the
store are forwarded to `nix build`; do not override the wrapper's store/output options.
Keep outputs rooted separately if needed beyond the gateway's retention period.

## Copy-back trust

SSH authenticates ingress; it does not make input-addressed outputs trusted by the
client's Nix daemon. For signature-enforced copying, the gateway operator creates
a signing key **outside the Nix store**, protects it, and configures the gateway
Nix daemon (not Telchar TOML):

```ini
secret-key-files = /var/lib/nix-signing/gateway.key
```

Configure the corresponding public key on the client's Nix daemon, preserving
other trusted keys:

```ini
trusted-public-keys = gateway.example-1:PUBLIC_KEY_BASE64
```

Restart affected daemons after configuration changes. Ensure outputs and their
closures carry signatures before copying; existing unsigned paths need explicit
signing by the operator, for example:

```bash
nix store sign --recursive --key-file /var/lib/nix-signing/gateway.key /nix/store/OUTPUT
```

Alternatively, an explicitly trusted local Nix user can choose to bypass signature
checks using Nix directly. That grants broad store authority; the wrapper never
adds `--no-check-sigs` or disables the client's signature policy. Content-addressed
paths have Nix's content-address trust rules. See [trust boundaries](../../docs/design.md#security-boundary).

## Publish to a binary cache instead

Operators can use Telchar's [post-build hook](../../docs/operations.md#post-build-hook)
to publish validated outputs. Install the following executable with Python 3 and
Nix available, replacing the cache URI with an operator-owned destination:

```python
#!/usr/bin/env python3
import json
import subprocess
import sys

paths = json.load(sys.stdin)
if not isinstance(paths, list) or not all(
    isinstance(path, str) and path.startswith("/nix/store/") for path in paths
):
    raise ValueError("expected an array of store paths")
subprocess.run(["/run/current-system/sw/bin/nix", "copy", "--to",
                "s3://operator-owned-cache", "--", *paths], check=True)
```

```toml
[post_build_hook]
executable = "/run/current-system/sw/bin/publish-validated-outputs"
arguments = []
timeout_seconds = 300
```

Credentials and cache signing belong to deployment. Clients configure that cache's
URL and trusted public key, then fetch printed output paths with `nix copy --from
https://cache.example.com <paths...>` instead of wrapper copy-back. Hook delivery
is asynchronous, bounded and at least once: build success does not mean cache
publication has finished. Retry fetching only after publication is confirmed;
hook exhaustion does not turn a successful build into failure.

## Inspect admitted graph limits

Default graph bounds: 50,000 distinct visited derivations, depth 256 and 512 MiB
unique exported derivation text. Traversal and output hashing use explicit stacks.
`stored_build_read_workers` bounds parallel gateway reads (default 8, range 1–64).
Graph limits and reader count require daemon restart; size memory and store
capacity for the admitted graph. Example-specific explicit limits still apply.

Read structured INFO event `gateway.stored_graph.admitted`: `nodes` is distinct
visited derivations, `depth` is peak active dependency depth, and
`derivation_bytes` counts unique loaded derivation text. Compare with `node_limit`,
`depth_limit` and `byte_limit`; `gateway.stored_graph.configured` records startup
bounds. Valid selected outputs prune traversal; exported dependencies can count
bytes without visited nodes. WARN `gateway.stored_graph.failed` identifies a
rejection phase and offending path. See [operations](../../docs/operations.md#stores-and-retention)
and [telemetry](../../docs/metrics.md). Never index store paths as metric labels.

Qualification: `nixos-direct-store-example` executes this wrapper against isolated
client, gateway and static-SSH builder VMs, checking multiple output paths, build
failure propagation and signed copy-back. No production gateway is required:

```bash
nix build -L --no-link --builders '' .#checks.x86_64-linux.nixos-direct-store-example
```
