# IPC and transfer messages

Wire formats and transfer rules. **Executable authority** describes code/test contracts; **Observed authority** records qualification, not general guarantees; **Inference** explains the design.

## Local frontend IPC

### Purpose

The authenticated SSH frontend sends one identity envelope, then relays worker-protocol bytes over a Unix socket without reinterpreting them.

### Executable authority

The daemon accepts a Unix stream only when Linux `SO_PEERCRED` reports the configured UID. PID and GID are not authorization inputs. On non-Linux platforms peer authorization fails as unsupported.

The frontend sends:

```text
u32 little-endian envelope length
TIPC envelope bytes
Nix worker-protocol byte stream
```

The envelope length may not exceed `16 KiB`. The envelope is:

```text
4 bytes   magic: "TIPC"
u16 LE    version: 2 (audit disabled) or 3 (audit enabled)
string    credential_id
string    audit_subject
string    quota_subject
string    session_id
u8        traceparent-present flag; optional string traceparent
u8        tracestate-present flag; optional string tracestate
u8        error-present flag
[if 1]
  string  error code
  string  error message
[version 3]
  string  strict JSON authentication identity details
```

Each string is encoded as:

```text
u16 LE byte length
UTF-8 bytes
```

Bounds:

| Field | Maximum bytes |
| --- | ---: |
| envelope | 16,384 |
| `credential_id` | 1,024 |
| `audit_subject` | 256 |
| `quota_subject` | 1,024 |
| `session_id` | 256 |
| error code | 256 |
| error message | 4,096 |

Audit JSON allows 8 KiB within the envelope, 256 bytes per public identity string, and 64 certificate principals; control characters are rejected. It contains authentication method, public key/certificate details, and sshd source address/port. Audit-disabled sessions use version 2; version 1 without trace context remains decodable. External Nix protocol bytes are unaffected.

Strings must be non-empty. Wrong magic, unsupported version, invalid error flag, trailing bytes, truncation, invalid UTF-8, and bound violations fail closed. The daemon applies a five-second default envelope-read timeout, then removes that timeout before handing the stream to the Nix session.

After acceptance, relay uses a fixed `16 KiB` buffer, flushes each read, and half-closes the destination write side at EOF. No complete Nix request, response, NAR, or session stream is retained in memory by this relay.

### Observed authority

The deployed SSH ingress and gateway run as UID `995`, allowing exact UID authorization across Nomad tasks sharing the allocation Unix socket. Production qualification showed stock Nix reaching the daemon through this attachment.

### Inference

`credential_id`, `audit_subject`, and `quota_subject` separate credential provenance, audit attribution, and quota identity. Their policy meaning belongs to the authenticated frontend and daemon identity model; the wire encoding itself does not establish that trust.

## Nomad allocation transfer

### Transport and framing

The allocation worker opens a WebSocket connection to the gateway callback endpoint using subprotocol `telchar-nomad-transfer-v1`. Every application message is binary and contains one TLNW frame.

Executable frame encoding:

```text
4 bytes   magic: "TLNW"
u16 BE    protocol version: 1
u16 BE    frame kind
u32 BE    metadata byte length
u32 BE    payload byte length
bytes     JSON metadata
bytes     binary payload
```

Metadata and payload bounds are phase-specific. JSON metadata uses strict structures with unknown fields rejected. Wrong magic, version, kind, lengths, direction, or phase fails closed.

### Message sequence

```text
worker  → gateway  Authenticate

gateway → worker   InputManifest
worker  → gateway  ValidPaths
worker  → gateway  InputRequest
gateway → worker   InputNar ...

worker  → gateway  BuildStarted
worker  → gateway  LogChunk ...
worker  → gateway  OutputMetadata
worker  → gateway  OutputNar ...
gateway → worker   OutputReceipt
worker  → gateway  BuildResult
```

`LogChunk` and output pairs repeat as permitted by session state. Invalid reordering or direction is rejected by the transfer state machine.

Path metadata requires a `signatures` array (empty when unsigned), bounded to 256 entries of at most 4096 bytes each, with no NUL bytes. Worker output metadata carries every signature returned by its Nix daemon; the gateway preserves these during import. Gateway `QueryPathInfo` returns all authoritative stored signatures, including gateway-daemon signatures, without selecting a preferred signer. Signatures do not replace output validation or enable upload-signature enforcement. Gateway and allocation workers must use the same transfer schema; deploy matching versions together.

### Nomad callback authentication

This section is specific to callbacks from `telchar-nomad-worker` running inside a Nomad allocation. `Authenticate` metadata contains:

- backend name;
- namespace;
- deterministic job ID;
- allocation ID;
- task name;
- shared-build digest;
- either a workload-identity JWT or HMAC capability proof.

**Nomad workload identity** uses the JWT that Nomad issues to the allocation task. Telchar validates its RS256 signature against the configured Nomad JWKS, plus exact audience, timing, namespace, job, allocation, and task claims. Issuer verification is optional configuration.

The alternative HMAC mode is a Telchar callback capability scoped to the same execution identity. Authentication secrets, JWTs, and capabilities are not stored in PostgreSQL and must not be logged.

### Input authority

`InputManifest` binds:

- derivation path;
- exact build specification;
- complete admitted input closure metadata;
- exact expected outputs.

Each path entry contains path, NAR hash, NAR size, references, optional deriver, and optional content address. The build specification contains exact outputs and fixed-output authority, input sources, system, required features, builder, arguments, and environment.

The worker reports `ValidPaths` from its allocation-side store, then sends `InputRequest` containing exactly the unresolved admitted set. The gateway rejects missing, duplicate, extra, or foreign request membership. Ordinary allocation-side Nix daemon configuration may make paths valid before the callback starts, but the current transfer session does not invoke substitution or realization between `ValidPaths` and `InputRequest`.

Each `InputNar` carries `NarMetadata` plus raw NAR payload:

- path;
- NAR hash;
- total NAR size;
- byte offset;
- final-chunk marker.

Chunks are ordered and non-interleaved. Empty chunks, gaps, overlap, incorrect completion, identity changes, and exceeded individual/aggregate limits fail closed. Diagnostics record manifest/requested/transferred counts, requested/transferred NAR bytes, and phase duration—not contents.

### Build, logs, and outputs

`BuildStarted` identifies the derivation. `LogChunk` contains a monotonic sequence number and bounded log bytes. The gateway checks phase, sequence, and size, then publishes to clients attached to that shared build. Independent bounded queues drop oldest chunks with a truncation marker; slow clients cannot block callbacks or fail execution. Logs are neither persisted in PostgreSQL nor replayed.

For each expected output, the worker sends `OutputMetadata` followed by ordered `OutputNar` chunks. The gateway validates declared identity and authority, NAR structure and hash, references, exact path set, transfer bounds, and gateway registration. The current gateway sends an accepted `OutputReceipt` only after successful import; rejection terminates the callback. The protocol model reserves rejected receipts, but production does not emit them.

`BuildResult` is terminal. `Built` and `AlreadyValid` require every expected output to have an accepted receipt and no diagnostic. The worker preserves the Nix result: only `Built` records a successful output producer; `AlreadyValid` returns validated outputs without fabricating execution locality. `Failed` carries either a bounded infrastructure `diagnostic`, or a typed `nix_failure` containing the original Nix status and a UTF-8 message bounded to 16 KiB (and the Nomad configured diagnostic limit). These are mutually exclusive. `nix_failure` is terminal metadata, never a log stream; ordinary builder failures skip output transfer and remain normal failed Nix results. Allocation completion alone is not build success.

### Observed authority

Production qualification exercised a `2,960`-path manifest where only two unresolved paths were transferred, followed by one target `BuildDerivation`, exact output return, gateway validation, retention, and successful stock-Nix result handling. Nomad task restarts and group rescheduling were both disabled and observed at zero.

### Inference

The manifest authorizes inputs for one attempt, not a general cache service. Gateway validation determines the returned result.

## Durable control-plane boundary

PostgreSQL stores build identity, backend selection, deterministic backend execution ID, expected outputs, admitted build specification, recovery state, and terminal result metadata. Callback replay records separately store bounded allocation and nonce identity. It does not store NAR bodies, secret credential material, capabilities, JWTs, signatures, or log streams.

The current worker does not reconnect a failed callback. A callback or transfer failure terminates the attempt; Telchar must not submit another job, migrate an in-flight build, or repeat `BuildDerivation` automatically.

## Executable references

- `crates/telchar/src/service/ipc.rs`
- `crates/telchar/src/service/session/mod.rs`
- `crates/telchar/src/nomad/protocol.rs`
- `crates/telchar/src/nomad/callback_service.rs`
- `crates/telchar-nomad-worker/src/lib.rs`
- `crates/telchar/tests/ipc_schema.rs`
- `crates/telchar/tests/ipc_auth.rs`
- `crates/telchar/tests/ipc_buffer.rs`
- `crates/telchar/tests/nomad_transfer_protocol.rs`
- `crates/telchar/tests/nomad_transfer_session.rs`
- `crates/telchar/tests/nomad_input_session.rs`
- `crates/telchar/tests/nomad_output_session.rs`

### Assigned execution policy

The Nomad manifest's `build.output_substitution` is required and has exactly the
values `force_on`, `passthru`, and `force_off`. It is copied from the selected
exact durable attempt, not reconstructed from recipe environment or current
configuration. Gateway and worker binaries must agree on this contract; there
is no silent legacy fallback. See [operations](operations.md#gateway-pre-build-output-substitution)
for phase separation and cold-target benchmark semantics.
