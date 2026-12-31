# Epoch 2 — One wire cutover, transparent forwarding

**Design direction approved 2026-12-31; not implemented.** This changes the design in
[AGENTS.md §§0–2](../../AGENTS.md) and [Epoch 1 §§2–3](EPOCH1.md). Epoch 1 remains the
running contract until the cutover. The framing and rollout below are the proposed
implementation contract, not instructions to upgrade a live installation.

**Decision:** use Protobuf with Buffa for L1–L3, Buf for schema governance, `bytes::Bytes`
for shared buffers, and checked-in generated Rust. Keep a small, independently readable
JSON L0 control plane. Replace all internal business codecs in one release. No Epoch 1
decoder, dual writes, JSON business fallback, or per-peer migration mode.

## 1. What changes and what stays

Layers describe responsibilities and compatibility lifetimes, not a stack of nested
RPCs. A frame belongs to one layer. SSH is an independent recovery path, not a fifth
business protocol.

| Boundary | Epoch 2 representation | Responsibility |
|---|---|---|
| Out-of-band SSH / local repair | Stable commands, paths, exit codes and build probe | Install, start or repair a host even if its daemon cannot run. No business RPCs. |
| L0: bootstrap and lifecycle | Length-prefixed UTF-8 JSON control records; raw artifact chunks | Identify, negotiate, diagnose, transfer verified artifacts, stage, activate, restart and roll back. No business types. |
| L1: Desktop/CLI ↔ local daemon | Protobuf requests, responses and subscription events; raw stream bodies | Local control through `crates/client`, including snapshot, `since_revision` and resync. |
| L2: daemon ↔ runner | Protobuf control and stream metadata; raw PTY/HTTP bodies | Attach, offsets, resize, exit, hook queue and delivery receipts. Runner owns PTYs, not business state. |
| L3: daemon ↔ daemon | Protobuf routing envelopes and typed records; opaque bodies in transit | Mesh replication, owner forwarding, Team Chat and presence. |

`tmated` remains authoritative for its own state, upgrades and recovery. Desktop and CLI
do not access SQLite or Mesh directly. Keep native IPC endpoints, pipe ACLs, Unix socket
permissions, Mesh mTLS, pairing and authorization. No gRPC, second RPC runtime,
FlatBuffers, new relay service or new routing topology. External MCP/HTTP, agent hooks,
CLI `--json`, manifests and user configuration keep their own contracts; they are not
internal JSON fallbacks.

## 2. Connection and frame contract

Authenticate the transport before trusting a peer identity. The first exchange is L0
Hello/Ack with `plane: "l0"`, `epoch: 2`, build identity, supported layer ranges,
capabilities and limits. Select the highest common version per required layer and
intersect capabilities. Bind the result to the connection. Local clients must fail fast
on mismatch, not respawn a daemon that already answered.

- Missing or different epoch: no business traffic, no probing alternative encodings.
  Offer SSH reinstall or local repair. Never classify an unauthenticated peer as paired.
- Common L0 but no common business version: control-only session. Unknown L0 operations
  return `Unsupported`. No common L0: use out-of-band recovery.
- After Hello, all frames use the layout below, including control-only sessions.
  The initial Hello/Ack alone use `u32be length | JSON` so no generated code is needed
  to identify the epoch. No payload sniffing or codec negotiation.

```text
u32be frame_len | u8 layer | u32be header_len | header | body
                  <--------------- frame_len ---------------->
```

`layer` is 0–3. The header is L0 JSON or the negotiated layer's Protobuf envelope.
The remainder is exactly one body; empty is legal only for kinds that allow it.
The body kind is fixed by the operation, not by an arbitrary sender-selected codec.
Use checked arithmetic: `5 <= frame_len <= 16 MiB`, `header_len <= frame_len - 5`.
Start with a 64 KiB header/Hello limit. Apply the smaller negotiated limits before
allocation, plus per-stream, per-peer and aggregate queue budgets. Reject truncated
or malformed frames; never treat them as empty requests. Chunk larger streams with
bounded in-flight bytes, stream IDs, offsets, end markers and cancellation. Preserve
ordering within a stream; control and cancellation must not starve behind bulk output.

Headers carry only the metadata required for the layer. For example, the following
is a **sketch**, not an assigned field registry:

```proto
syntax = "proto3";
package teammate.l3.v1;

message Envelope {
  string message_id = 1;
  string origin_node_id = 2;
  string destination_node_id = 3;
  uint32 kind = 4;
  optional string correlation_id = 5;
}
```

The body is outside this message, not a second copy inside `bytes payload`. Broadcast
replication and directed requests use distinct validated kinds. Bind the immediate
sender to the authenticated connection; a claimed origin is not proof of authority.
Use stable `NodeId`, `ws-*`, `pane-*`, `team-*` and message IDs. Display names, server
aliases and reusable `wN/tN/pN` addresses never identify persisted or routed objects.

## 3. One message, three ways to handle it

Consider a large Team report addressed to a remote pane. The sender resolves the
recipient and encodes the report once. The envelope identifies the operation and
destination; the body holds the report, not a JSON string embedded in Protobuf.

1. **Forward:** validate the envelope, negotiated capability, permissions, size and
   destination. For an already permitted opaque relay, forward the same body bytes.
   If authorization requires body inspection, decode the required data or reject.
   Unknown operations are not implicitly relayable. Never turn a report into PTY input.
2. **Read:** use a Buffa borrowed view for fields needed locally. Use an owned view
   backed by `Bytes` across async boundaries where appropriate. Enable lazy views only
   for measured wins on nested messages. A borrowed string still incurs validation.
3. **Modify:** only the owner applies business rules. Modify the decoded owned message
   in place, retain unknown fields including nested ones, then encode a new revision.
   Do not rebuild from known fields alone. An unknown action or enum must not silently
   become a known default action.

Use `BytesMut` for bounded receive buffers and freeze/slice into `Bytes`. Queue cheap
references, not per-hop `String` copies. Avoid retaining a large backing allocation
for a tiny long-lived slice. Write header and body separately or with vectored I/O
where supported. TLS, kernel I/O, persistence and decoding may still copy data.
Only an untouched body is byte-identical; Protobuf re-encoding is not canonical.

For PTY output the body is raw bytes, including invalid UTF-8, escape sequences and
NULs. Resume by byte offset, not text length. For forwarded agent HTTP, the runner
does not interpret MCP JSON. Keep hook replay, cancellation and delivery confirmation
separate from framing. A successful local write is not proof that an agent read or
acted on the reply. No timeout, retry or unsupported capability permits PTY injection.

## 4. Persistence and replication

Replacing `write_frame` alone would leave `CausalEvent.payload_json` and the JSON
round trip through `crates/mesh-sync` and `crates/storage` as lossy boundaries.
For replicated Epoch 2 entities, persist the original Protobuf body as a SQLite BLOB
alongside indexed identity, kind, owner and causal metadata. The BLOB is authoritative
for re-forwarding; human-readable projections are not a second source of truth.

- Commit the owner revision, causal event and required delivery state atomically.
  Keep origin/sequence ordering, tombstones, deduplication and pending deliveries.
  Do not derive freshness or uniqueness from wall-clock timestamps.
- An old **Epoch 2** relay may retain an authorized opaque event without interpreting
  it. Do not advance a materialized-state cursor as if an unsupported operation had
  been applied. Persist deferred work and bound retries without dropping pending data.
- A read/modify/write through domain types must carry the original message or its
  unknown fields at every affected level. Never use ProtoJSON as an intermediate.
  Keep unrelated settings and non-replicated data out of this conversion.

**No old wire support does not mean deleting user data.** Before activation, use an
offline, one-shot converter on a consistent SQLite backup, not a legacy codec in the
running daemon. Preserve IDs, owner relationships, sequences, pending reports, team
history and pairing material. Validate counts, references and replay against the
source. Unmapped records or unknown legacy extensions block conversion with a diagnostic;
never silently discard them. Switch databases only after validation. Storage schema
versions advance independently of the wire epoch.

## 5. Schema ownership and reproducible builds

```text
crates/protocol/
  proto/teammate/{l1,l2,l3}/v1/     reviewed .proto sources
  buf.yaml, buf.lock, buf.gen.yaml   module, dependencies and generation policy
  src/generated/{l1,l2,l3}/          committed Rust, never edited by hand
  src/l0.rs                         independent bootstrap codec
tools/protocol-codegen/             pinned generator driver, outside normal builds
```

`.proto` is the single source of truth for L1–L3. Buffa is the Rust codec, **Buf**
is the schema compiler and governance tool, and **Bytes** manages buffer ownership.
Use pinned `buf generate` with a pinned local `protoc-gen-buffa` plugin. This path
does not require a separate system `protoc`. Pin the matching Buffa runtime, plugin,
Buf CLI, imported schemas and formatting tools. Generate in stable path order with
LF endings and no timestamps or machine paths. Include any required descriptor sidecars.

Proposed developer entry points: `cargo xtask protocol generate` and
`cargo xtask protocol check`. Only schema authors and the dedicated CI job run them.
Ordinary builds compile checked-in Rust without `build.rs` code generation, `buf`,
`protoc`, a plugin download or a warm build cache. Keep the generator out of ordinary
workspace builds. Mark generated files as generated in `.gitattributes`. Resolve
conflicts in schemas first, then regenerate, never merge generated logic by hand.

| CI gate | Failure condition |
|---|---|
| Schema lint and isolation | `buf lint` fails, L0 depends on generated business types, L2 imports L1/L3, or an import bypasses isolation transitively. |
| Compatibility | `buf breaking` against every supported **Epoch 2** baseline fails. Before the first tag, use the accepted initial schemas. Never compare Epoch 1 JSON to `.proto`. |
| Reproducibility | Regenerate in a clean directory and compare the entire tree, including missing, extra and untracked files. Run on schema, runtime, generator, config or generated-file changes. |
| Native builds | Windows, Linux, macOS and release cross-builds cannot build without generator tools. Test the offline release build after locked dependency fetch. |
| Behavioral compatibility | Golden frames, real binary pairs, three-node relay, lifecycle and rollback tests below fail. Schema compatibility alone is insufficient. |

Never reuse field or enum numbers. Reserve deleted numbers and names. Use explicit
presence when absent differs from zero, and an inert zero enum value. Keep unknown
field preservation enabled. Do not move released fields into a `oneof` without
compatibility review. Negotiate new behavior independently of wire readability.
Buf cannot verify authorization, confirmation semantics or failure recovery.

## 6. Cutover and future upgrades

This is **one coordinated maintenance boundary**, not a rolling Epoch 1 upgrade.
Do not ship an intermediate mixed-codec release. Before starting, stage a complete
matching bundle per target platform, including the old rollback bundle, and verify
the recovery path without relying on a working target daemon or a compatible peer.

1. Inventory every node, client and live runner. Verify SSH or local console access,
   artifact integrity, disk space, and recoverable backups. Unreachable nodes must
   remain isolated until converted. Do not depend on Mesh to repair a broken Mesh.
2. Quiesce writes and reconcile outstanding work. **Epoch 2 cannot attach to an
   Epoch 1 runner.** Require users to finish/save sessions and explicitly close old
   panes. Abort if old runners remain. Never kill a PTY during upgrade or promise
   to reconstruct a running shell from a database backup.
3. Stop old components, snapshot the quiescent database including WAL state and
   configuration, convert and validate offline, then install the matching daemon,
   runner, CLI and Desktop. No old process may open the new store.
4. Verify L0 health, storage, fresh runner launch/reattach, client subscriptions,
   Mesh identity, replication and inbox continuity before reopening writes.
   On failure, keep writes fenced and restore the matching old binaries **and**
   pre-cutover database/configuration on affected nodes. After writes resume, a
   blind restore would lose data: stop and reconcile explicitly instead.

Only this boundary drops old compatibility. Within Epoch 2 start independent layer
versions at 1; keep application SemVer monotonic. L0 retains the longer of 12 months
or two minor releases, L1/L3 support N and N−1, and L2 supports every still-live
Epoch 2 runner. Subsequent daemon upgrades must preserve live PTYs. Keep matching
historical fixtures and retire compatibility code only at the documented sunset.

## 7. Acceptance before switching the default

- **Coverage:** inventory every existing request, event, subscription, runner frame,
  Mesh entity and artifact operation. Map each to a schema or explicit raw body.
  No JSON business escape hatch. Update repository rules, snapshots, compatibility
  baselines and user upgrade instructions together at implementation time.
- **Mixed versions:** exercise N → N−1 → N forwarding with unknown fields, nested
  messages and open enums. Include SQLite close/reopen and an owner update to a
  known field. Assert exact bytes for untouched bodies and semantic preservation
  for modified ones. Unknown operations fail safely. Test both directions.
- **Continuity:** verify split reads, frame limits, backpressure, cancellation,
  reconnect/resync, byte-exact PTY replay, old Epoch 2 runner reattach, queued hook
  drain, abandoned inbox waits and Team reports with an unsubmitted IME draft.
- **Recovery:** rehearse a foreign epoch, unavailable daemon, failed conversion,
  failed first activation and SSH/local restore in isolated sandboxes. Verify no
  auto-spawn loop, no silently closed runner and no lost pending record.
- **Cost:** compare the same release builds and sanitized traces on Windows and
  Linux: small control RPCs, 4 KiB PTY bursts, large UTF-8 reports, snapshot fan-out
  and three-node forwarding. Record bytes, allocations, CPU, peak/idle RSS, p50/p99
  latency, startup, binary size and clean/cached build time. Compare JSON baseline,
  Buffa owned, borrowed view and opaque forwarding. Reject unexplained regressions;
  do not infer end-to-end savings from codec microbenchmarks.

References: [Buffa build and view guide](https://github.com/anthropics/buffa/blob/v0.10.0/docs/guide.md),
[Buf breaking checks](https://buf.build/docs/breaking/),
[Protobuf evolution](https://protobuf.dev/programming-guides/proto3/#updating).
