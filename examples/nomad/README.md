# Nomad deployment example

Adapt [`telchar.nomad.hcl`](telchar.nomad.hcl) to your cluster before use. It leaves domains, credentials, storage, placement, and service names to the operator; its sizing is example policy, not safe production defaults.

## Topology

```text
stock Nix client
  → optional restricted OpenSSH ingress
  → Telchar IPC socket
  → Telchar gateway
      ├── PostgreSQL durable control plane
      ├── dedicated persistent gateway Nix daemon
      └── Nomad API
            → one generated batch allocation per admitted shared build
            → telchar-nomad-worker
            → allocation-side Nix daemon
            → authenticated WebSocket callback to gateway
```

The **gateway store** durably holds admitted inputs, validated outputs, retention, and client transfers. The **worker store** executes builds; it may be a warm host store or allocation-local.

Do not point Telchar at a client process's own Nix store. Recursive store locking can deadlock builds.

## Images

Build the four OCI archives from this repository:

```bash
nix build .#telchar-oci
nix build .#telchar-nix-daemon-oci
nix build .#telchar-nomad-worker-oci
nix build .#telchar-ssh-ingress-oci # optional
```

Load/publish the archives with your container tooling and set jobspec variables to immutable digests. Mutable tags cannot identify the qualified artifact.

## Required external resources

Before registering the job, provide:

1. An existing Nomad namespace, default `telchar`.
2. PostgreSQL reachable from the gateway allocation.
3. A Nomad ACL token that can submit, inspect, and stop generated jobs in that namespace (Telchar does not purge them).
4. A stable callback URL reachable from worker allocations.
5. Persistent gateway storage for both `/nix/store` and `/nix/var/nix`.
6. Nix execution access on every eligible worker node.
7. Nomad workload identity configured with audience `telchar-transfer`.

The example reads `database_url` and `nomad_token` from a Nomad Variable:

```bash
nomad var put -namespace=telchar nomad/jobs/telchar/gateway \
  database_url='postgresql://telchar:replace-me@postgres.example.invalid:5432/telchar' \
  nomad_token='replace-me'
```

Prefer dynamic Vault credentials or another workload-identity-aware broker over long-lived Nomad Variables. Telchar reads files, so changing secret delivery need not change its configuration.

The PostgreSQL database must initially be empty or contain a Telchar schema compatible with the deployed image. Telchar applies its embedded migrations while holding singleton ownership.

## Gateway Nix storage

The sibling `telchar-nix-daemon` uses two persistent host bind mounts:

```text
/srv/telchar/nix/store → /nix/store
/srv/telchar/nix/var   → /nix/var/nix
```

Provision those paths wherever the gateway may reschedule. Persist and restore them together: `/nix/var/nix` holds the store database.

Alternatives:

- Nomad host volumes;
- CSI volumes that preserve the required Unix ownership and filesystem semantics;
- a node-pinned gateway with operator-managed local storage;
- a host Nix daemon socket, provided its trust and UID policy is explicitly configured for Telchar.

The jobspec uses UID/GID `995:995`, matching the packaged images. If you rebuild images with another identity, change the gateway command's `--frontend-uid`, task users, directory ownership, and SSH ingress identity together.

## Worker Nix store alternatives

The example mounts a host Nix daemon socket into every generated worker allocation:

```text
/nix/var/nix/daemon-socket/socket
```

The worker uses paths already valid there, then requests missing inputs from Telchar without an intervening substitution attempt. Outside the callback session, ordinary Nix configuration controls substituters, signatures, credentials, and registration. Every eligible node needs the socket at this path, with Docker bind-mount permission.

Other topologies:

- add a backend `prestart` task that prepares allocation-local Nix configuration and directories;
- run an allocation-local daemon supplied through operator driver configuration;
- use another operator-managed daemon URI available inside the allocation.

Telchar does not create arbitrary host mounts. Clients cannot choose worker store policy.

## Callback networking

The listener is plaintext WebSocket. On a trusted private network, use `ws://` directly on port `7443`. Otherwise terminate TLS in an operator-managed proxy or load balancer:

```hcl
callback_public_url = "wss://telchar.example.invalid/callback"
```

The proxy must:

- preserve WebSocket upgrades;
- preserve `Sec-WebSocket-Protocol: telchar-nomad-transfer-v1`;
- disable request retries;
- use an idle timeout greater than Telchar's configured transfer idle timeout;
- forward one callback connection to the singleton gateway.

Workload identity is still required on private networks; TLS does not replace allocation authentication.

Because Nomad often omits JWT `iss`, the example sets `verify_issuer = false`. RS256 signature, audience, time validity, namespace, job, allocation, and task checks still apply. If servers set `oidc_issuer` and tokens contain it, enable `verify_issuer` with an exact `issuer`.

## Placement and resources

`[[backends.nomad]]` supplies defaults to named children. This example uses `[backends.nomad.nomad-linux-amd64]`; scope nested tables beneath that name. Child values override defaults; lists and structured tables replace rather than merge.

The backend's constraints select eligible execution nodes. The example selects Linux AMD64 nodes because its backend declares `x86_64-linux`:

```toml
[[backends.nomad.nomad-linux-amd64.constraints]]
attribute = "${attr.cpu.arch}"
operator = "="
value = "amd64"
```

Add storage/socket constraints, such as a node metadata flag asserting worker Nix availability. Replace any cluster-specific node class.

`[backends.nomad.nomad-linux-amd64.resources]` is the required default profile. Optional profiles map advertised Nix features to CPU, memory, disk, bounded priority, and additive constraints. For example, `overflow-aws` can select an approved overflow class without removing base constraints.

Features request placement, not authorization. Explicitly bound advertisement, mappings, resources, priority, queue, concurrency, and placement. No mapped feature selects default; one selects its profile; multiple mapped features fail as ambiguous. Unknown required features remain incompatible.

Derivation/closure bytes bound transfer and storage, not compilation demand; never infer CPU, memory, priority, or placement from them. Nomad priority affects preemption when enabled, not pending-job order. Dependency readiness and Telchar admission are separate gates.

Profile constraints may select GPU-capable nodes but do not reserve GPU hardware. Nomad device reservations remain future work in the project roadmap.

Generated jobs disable task restart and group rescheduling. `max_retries` enables bounded infrastructure retries with distinct job IDs under the original timeout and backend permit. Builder/transfer failures, cancellation, and timeout never retry, nor do retries switch backends.

## Optional SSH ingress

SSH ingress is optional for Nomad execution, but required for stock `ssh-ng` clients. Choose packaged or operator-managed OpenSSH:

### Packaged ingress image

`telchar-ssh-ingress-oci` runs restricted OpenSSH using mounted identity/authentication files. It does not contact credential providers.

The simplest mode uses a static host key and `authorized_keys`:

```text
TELCHAR_SSH_HOST_IDENTITY_MODE=key
TELCHAR_SSH_CLIENT_AUTHENTICATION_MODE=authorized-keys
TELCHAR_SSH_HOST_KEY_FILE=/alloc/data/ssh/ssh_host_ed25519_key
TELCHAR_SSH_AUTHORIZED_KEYS_FILE=/alloc/data/ssh/authorized_keys
```

Certificate mode uses a host key, host certificate, trusted client CA, and explicit principal authorization:

```text
TELCHAR_SSH_HOST_IDENTITY_MODE=certificate
TELCHAR_SSH_CLIENT_AUTHENTICATION_MODE=certificate
TELCHAR_SSH_HOST_KEY_FILE=/alloc/data/ssh/ssh_host_ed25519_key
TELCHAR_SSH_HOST_CERTIFICATE_FILE=/alloc/data/ssh/ssh_host_ed25519_key-cert.pub
TELCHAR_SSH_CLIENT_CA_FILE=/alloc/data/ssh/client-ca.pub
TELCHAR_SSH_AUTHORIZED_PRINCIPAL=nix-builder
```

Set exactly one of `TELCHAR_SSH_AUTHORIZED_PRINCIPAL` or `TELCHAR_SSH_AUTHORIZED_PRINCIPALS_FILE`. It authorizes certificates for the packaged `telchar` account, not a different Unix account or an `authorized_keys` entry. Principal files must satisfy OpenSSH `StrictModes`.

`TELCHAR_SSH_IDENTITY_DIRECTORY` sets default paths; individual `*_FILE` settings override them. Polling follows `TELCHAR_SSH_CREDENTIAL_POLL_SECONDS`; ingress hashes required files and reloads on content changes. Replace related files atomically enough for `sshd -t` to see a coherent set.

A separate Vault sidecar can atomically populate/rotate files in a shared volume; ingress detects changes and reloads OpenSSH. Nomad templates, Smallstep, Kubernetes sidecars, systemd credentials, or scripts can supply the same files.

The jobspec includes a commented sidecar sketch. Ingress starts as root for sshd privilege separation; sessions run as `telchar`. Images default to UID/GID `995:995`; `nix/packages.nix` accepts `uid`/`gid` for the three identity-sharing images. Keep these aligned with `--frontend-uid`, task users, mounted directories, and credential ownership.

Operators manage key persistence, authorized keys, CA policy, issuance, rotation, ownership, and backups. Certificate-mode host keys may be ephemeral/allocation-local if the host CA provides acceptable identity continuity.

### Operator-managed OpenSSH

Use your own hardened OpenSSH task or external host. Its accepted keys or CA principals must force:

```text
telchar-ssh-forced-command
```

Disable forwarding, PTY, tunnels, user environment, user commands, and agent forwarding. Set `TELCHAR_IPC_SOCKET` to the gateway socket. If ingress is outside the allocation, expose the IPC boundary through a deliberately designed local transport; do not turn the Unix socket into an unauthenticated network service.

Keep host keys, certificates, client CAs, and authorized keys in operator-owned files, not PostgreSQL or backend configuration.

## Validate and register

Set variables in a `.vars.hcl` file that is not committed:

```hcl
namespace           = "telchar"
datacenters         = ["dc1"]
gateway_image       = "registry.example.invalid/telchar@sha256:replace-me"
nix_daemon_image    = "registry.example.invalid/telchar-nix-daemon@sha256:replace-me"
worker_image        = "registry.example.invalid/telchar-nomad-worker@sha256:replace-me"
nomad_api_endpoint  = "https://nomad.example.invalid:4646"
callback_public_url = "wss://telchar.example.invalid/callback"
gateway_store_path  = "/srv/telchar/nix/store"
gateway_state_path  = "/srv/telchar/nix/var"
worker_daemon_socket = "/nix/var/nix/daemon-socket/socket"
```

Then use Nomad's parser and planner directly:

```bash
nomad job validate -var-file=deployment.vars.hcl examples/nomad/telchar.nomad.hcl
nomad job plan     -var-file=deployment.vars.hcl examples/nomad/telchar.nomad.hcl
nomad job run      -var-file=deployment.vars.hcl examples/nomad/telchar.nomad.hcl
```

Review the plan. In particular, verify bind mounts, namespace, callback routing, ACL scope, workload-identity audience, placement constraints, and immutable image digests.

## Client smoke test

After adding ingress, test with temporary SSH options rather than client-wide configuration:

```bash
export NIX_SSHOPTS='-F /path/to/temporary/ssh_config'

nix --extra-experimental-features nix-command \
  store info --store ssh-ng://telchar@telchar.example.invalid
```

Persistent distributed-builder configuration is client policy, not a qualification requirement.

See [`docs/nomad.md`](../../docs/nomad.md), [`docs/operations.md`](../../docs/operations.md), and [`docs/ipc-and-transfer-messages.md`](../../docs/ipc-and-transfer-messages.md) for protocol, operational, and trust-boundary details.
