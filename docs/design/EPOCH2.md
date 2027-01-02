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

### 1.1 A Pane is a terminal session, not an agent

Replace the overloaded `RuntimeKind` choice with three independent facts. The
owning `tmated` resolves them; Desktop and CLI present them. These are domain
concepts, not three new runner protocol types.

| Fact | Examples | Lifetime |
|---|---|---|
| Execution environment | Host or a workspace's Dev Container | Selected at launch; reconnect to the same environment, never silently fall back to the host. |
| Terminal session | Interactive login shell or an explicitly requested program | One PTY and root command per Pane. |
| Observed agent | None, Copilot, Claude, another agent, or unknown | May change repeatedly within one session. An inconclusive probe is not an exit. |

The normal workspace flow is **open shell → run an agent → exit to the same shell**.
Starting a different agent does not change the Pane ID, Team membership or shell.
A split inherits the environment and launch policy, not a detected foreground agent.
Explicit direct launches (for example Self-Improve) remain possible: when the root
program exits there need not be a shell to return to. During offline conversion,
derive launch intent from the saved launch configuration, never from an agent label.

### 1.2 Keep the host stable for the lifetime of the Pane

`tmated` prepares the executable, argument vector, working directory, per-launch
environment and initial terminal size. The runner executes this generic specification
without deciding what a shell, agent or container is. It provides stable runner and
child identity for reattachment. Guard observations against PID reuse and stale
runner bindings.

| Owner | Responsibilities |
|---|---|
| `tmate-runner` on the host | Own PTY/ConPTY and the launched process, resize, exit and termination, raw I/O, byte offsets, bounded replay, minimum VT recovery state and mandatory terminal replies. Keep the authenticated per-pane loopback endpoint, transparent HTTP transport, bounded offline hook queue, cancellation and transport receipts. |
| Owning `tmated` | Prepare shell integration and agent wrappers; interpret hooks, MCP, approvals and delivery semantics. Detect agents and working directories, interpret shell OSC events, update workspace state, serve history queries and search. Use host or container observations as appropriate, not one busy polling loop per Pane. |
| Desktop | Render text and cursor, handle IME, selection and search interaction. No process discovery, container orchestration or authority over shared state. |

Keep the L2 codec and minimal terminal core independent of L1/L3 generated types,
business-domain models, agent adapters, container engines, SQLite, Mesh and GUI
dependencies. Admit new runner logic only when it requires a host-owned resource
or is necessary to preserve continuity while `tmated` is absent. No additional
resident process, hot-loaded plugin or live process-image replacement is required.
Within Epoch 2, new panes use the installed runner; existing runners keep their
original executable and reconnect to the upgraded daemon.

**A byte ring is not a screen.** On reconnect, replay from the acknowledged offset
when available. If the ring wrapped, report the gap and resume from a consistent
screen snapshot and matching byte offset, including cursor, modes and alternate
screen. Do not parse a truncated suffix as a complete session or replay terminal
side effects twice. The runner must answer necessary ConPTY queries even headless.
Keep bounded history capture in the runner until an alternative demonstrates the
same scrollback retention through daemon downtime. Moving search and pagination
policy to `tmated` is not permission to discard history or duplicate it per client.

### 1.3 Dev Containers are environments, not hosts for the runner

On the workspace's server, `tmated` uses `crates/devcontainer` to inspect configuration
and engine availability, resolve the intended running container, and coordinate
build, start, reuse and explicit rebuild. Bind the workspace by stable ID, not its
display name or directory alone. Revalidate the container instance before attaching.
Multiple panes may share one container, each with its own host-side runner and
interactive `exec` session:

```text
host runner A → docker exec -it … → container shell A → manually launched agent
host runner B → docker exec -it … → container shell B → build or test command
```

The runner holds the host-side `exec` client, not the container engine or the
in-container shell PID. Closing a pane ends its session, not the shared container.
Restarting `tmated` must not stop the container or rerun its creation hooks.
Stopping or rebuilding the container can terminate every attached session: identify
affected panes before an explicit destructive operation, report the interruption
and offer a fresh session, never claim the old processes survived.

`tmated` resolves container user, shell, path mappings, environment, read-only
aliases and pane-scoped integration files. Never modify global shell/agent settings
or mount host `~/.ssh` or the entire data directory. A host PID does not identify
the agent inside a container. Use container-aware probes or authenticated hooks.
Container loopback is not host loopback: verify a reachable, authenticated path
to the pane endpoint per engine/platform before advertising hook or MCP support.
Do not assume `host.docker.internal` alone suffices, expose the endpoint on all
interfaces, or silently weaken authentication. The transport choice and supported
Dev Container features require separate validation; this is not a claim of full
Dev Container specification support.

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

**Transient relays keep their contract.** The existing L3 capability `ssh_agent_relay`
(`SshAgentRelay` / `SshAgentRelayResult` / `SshAgentClose`, `docs/design/todo/SSH_AGENT_RELAY.md`)
is a request/response stream, not replicated state: frames are never persisted, replayed
or relayed through a third node, the provider keeps its message-type allowlist (list
identities, sign, `session-bind`/`query`), and a missing capability, closed stream or
timeout fails the agent request closed instead of falling back to another source. The
Epoch 2 schema carries the agent message as an explicit raw body and keeps these rules.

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

**Carry the Epoch 1 storage guarantees forward** (present on the `v0.5.0` baseline):

- **Todo (schema v2).** `todos` rows are keyed by stable `todo-*` IDs; deletion is a
  tombstone (`deleted = 1`) that wins by HLC regardless of arrival order; a local
  write appends its causal event and the projection in one IMMEDIATE transaction, and a
  remote `todo` event is stored and projected in one transaction so the version vector
  never advances past a failed projection (`crates/storage/src/todos.rs`). Opening a v1
  DB creates `todos` and replays logged `todo` events in the same transaction as the
  schema tag (`crates/storage/src/lib.rs`, `SCHEMA_VERSION = 2`). The converter must
  preserve tombstones, validate the replayed projection against the causal log, write
  the snapshot watermark atomically with the data it describes, and publish a change
  that touches several entities in one transaction.
- **Causal log reads.** Keep the covering indexes `idx_causal_events_type_entity_origin`
  and `idx_causal_events_type` (`crates/storage/src/causal_log.rs`) and per-origin range
  reads (`origin_node_id = ? AND origin_seq BETWEEN ? AND ?`); never scan the whole log
  to answer a version-vector diff.
- **Bounded sync chunks.** Anti-entropy sends at most `MAX_SYNC_BATCH_BYTES` (4 MiB)
  per batch, reading storage only up to that budget (`crates/mesh-sync/src/sync_batch.rs`).
  A single event is capped by `check_causal_event_size` (`MAX_CAUSAL_EVENT_WIRE_BYTES`,
  one frame) at write time, so an oversized Team Chat message or bot rule is rejected
  when sent instead of stalling replication.
- **Partial apply.** When one event of a batch fails, later events of the **same
  origin** are not stored (the vector must not cross the hole) while other origins'
  committed events are still counted and projected (`apply_causal_batch_counted`,
  `crates/mesh-sync/src/lib.rs`). A partial Reject never drops committed projections.

## 5. Schema ownership and reproducible builds

```text
crates/protocol/
  proto/teammate/{l1,l2,l3}/v1/     reviewed .proto sources
  buf.yaml, buf.lock, buf.gen.yaml   module, dependencies and generation policy
  buf-baseline.json                 accepted schemas that `buf breaking` compares against
  src/generated/teammate.l{1,2,3}.v1.rs  committed Rust, never edited by hand
  src/epoch2.rs                     hand-written `epoch2::{l1,l2,l3}` include wrappers
  src/epoch2/hello.rs               L0 JSON Hello/Ack, Foreign classification (E2-03)
  src/epoch2/frame.rs               layer-tagged frame codec and per-layer limits (E2-03)
  snapshots/epoch2/                 golden Epoch 2 Hello/Ack/rejection JSON
  src/l0.rs                         independent bootstrap codec
tools/protocol-codegen/             pinned generator driver, outside normal builds
```

Pins (E2-01): `protoc-gen-buffa` `=0.10.0` installed with its published lockfile, and
Buf CLI `1.76.0` downloaded by the driver and verified against the release SHA-256. The
workspace `buffa` runtime (E2-02) is pinned to the same exact version (`=0.10.0`,
`default-features = false`, `std`); `cargo xtask protocol check` enforces it. `buf.lock`
appears only once the module imports external schemas.

Skeleton (E2-02): each layer has one `envelope.proto` with a frame-header `Envelope`,
an open `Kind`, an `Operation` enum holding only `OPERATION_UNSPECIFIED` until its
catalog is ported (L1 in E2-04, L3 in E2-21/E2-41, L2 in E2-40), and a layer-local
`Error`/`ErrorCode`. No layer imports another, and body bytes are never a field.
`crates/protocol/tests/proto_layer_isolation.rs` reads the sources structurally
(comments and strings tokenized, never matched by line) and the Buf descriptors in
`buf-baseline.json`, and guards transitive imports on both, every file in
`src/generated/` against absolute and relative cross-layer paths, L0 and Epoch 1 L2
never using generated types, and round-trips that keep unknown fields and enum values
on all three layers. `cargo xtask protocol check` also applies the import rule to a
fresh Buf image of the current sources. **Stable-ID rule (L1/L3):** a reference field
(`id`, `*_id`, `*_ids`) names a stable entity (`node`, `workspace`, `pane`, `team`,
…; never `server_id`); `*_key`/`*_ref`, `*_index` and `*_address` are rejected; a
display label (`name`, `title`, `label`, `alias`, `slug`, `*_name`, …) only sits next
to the stable ID it describes (`workspace_name` needs `workspace_id`), never in an
`Envelope` and never as a map key (`*_by_name`).

`.proto` is the single source of truth for L1–L3. Buffa is the Rust codec, **Buf**
is the schema compiler and governance tool, and **Bytes** manages buffer ownership.
Use pinned `buf generate` with a pinned local `protoc-gen-buffa` plugin. This path
does not require a separate system `protoc`. Pin the matching Buffa runtime, plugin,
Buf CLI, imported schemas and formatting tools. Generate in stable path order with
LF endings and no timestamps or machine paths. Include any required descriptor sidecars.

Developer entry points: `cargo xtask protocol generate` and `cargo xtask protocol
check` (alias in `.cargo/config.toml`; the driver is its own Cargo workspace, excluded
from the root one). Only schema authors and the dedicated `protocol-codegen` CI job run
them.
Ordinary builds compile checked-in Rust without `build.rs` code generation, `buf`,
`protoc`, a plugin download or a warm build cache. Keep the generator out of ordinary
workspace builds. Mark generated files as generated in `.gitattributes`. Resolve
conflicts in schemas first, then regenerate, never merge generated logic by hand.

| CI gate | Failure condition |
|---|---|
| Schema lint and isolation | `buf lint` fails, L0 depends on generated business types, L2 imports L1/L3, or an import bypasses isolation transitively. |
| Compatibility | `buf breaking` against every supported **Epoch 2** baseline fails. Before the first tag, use the accepted initial schemas. Never compare Epoch 1 JSON to `.proto`. The baseline is `crates/protocol/buf-baseline.json` (WIRE rules); only `cargo xtask protocol accept-baseline` rewrites it, as a reviewed change. CI runs `cargo xtask protocol breaking --against-ref <trusted ref>` (the PR base branch, or the previous commit on push) so a candidate cannot pass by rewriting its own baseline. The checked-in baseline must equal a fresh image of the current schemas (`check` and `breaking` both enforce it, so a stale or shrunken baseline fails), and **every** commit in the range that rewrites it, breaking or not and including the introducing one, must itself carry a `Protocol-Baseline-Accepted: <approver>` trailer; an intentional break then passes against the trusted ref. The trailer only accepts Buf rule violations (exit 100 with structured JSON diagnostics); a Buf failure, a bad trusted image or unreadable input always fails. A ref with neither baseline nor schemas is the introducing change and skips only the `buf breaking` comparison. |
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
- **Host boundary:** on Windows and Linux, start headless, launch and exit two
  agents in succession in one login shell, and restart `tmated` during output
  exceeding the ring capacity. Verify shell identity, screen recovery, scrollback,
  working directory and no duplicate input. Test explicit direct launch separately.
- **Container boundary:** test two panes sharing a container, closing one, daemon
  restart, container replacement, unavailable engine and unreachable hook endpoint.
  Verify the surviving session, correct path mapping, no host fallback and no
  cross-pane delivery. Test workspaces sharing a directory but not a container.
- **SSH agent relay on Windows:** the Windows consumer shipped in `v0.5.0`
  (`a0c082f`, `apps/daemon/src/ssh_relay/win_pipe.rs`). Epoch 2 must keep its
  behaviour: a per-activation named pipe with an owner-SID DACL that rejects remote
  clients, pane-scoped injection of only the exact listening endpoint, and fail closed
  when the pipe, provider or capability is gone. Git for Windows' bundled MSYS `ssh`
  stays an explicitly deferred boundary (`docs/design/todo/SSH_AGENT_RELAY.md`
  Phase 2) rather than a guessed client.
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

---

Sections 8–11 refine §§2, 6 and 7 into implementation specifications. They do not change
the approved codec, framing or cutover decisions above.

**Code baseline.** The Epoch 1 baseline for this work is the released `v0.5.0` tag
(`876e3f7`); real-binary and cost fixtures run against that tag. Line numbers marked `af2161c`
were taken on the earlier design baseline; the named symbols are the anchors, the
numbers are starting points. Since `af2161c` the baseline gained (or already had):

| Item | Where (`v0.5.0`) | Relevance |
|---|---|---|
| `ClientResponse::Pane(Box<PaneRecord>)` | `crates/protocol/src/lib.rs` | single-record reply that §9 mutating RPCs return instead of a snapshot |
| Storage schema v2 (Todo projection) | `crates/storage/src/{lib,todos}.rs` | §4 converter input; §9.3 Todo row |
| L0 golden snapshots per path | `crates/protocol/snapshots/l0/{ipc_control,mesh,runner}_*.json` | §8 Epoch-1-readable rejection shapes |
| `pinned_bootstrap` L3 capability | `MESH_CAP_PINNED_BOOTSTRAP` (`crates/domain/src/lib.rs`), `ExecuteRemoteBootstrap.expected_node_id` | §8 same-epoch forwarding rule |
| `ssh_agent_relay` L3 capability (Phase 1 backend; Desktop source selection; Phase 2 Windows named-pipe consumer) | `apps/daemon/src/ssh_relay/` (Windows: `win_pipe.rs`) | §3 transient contract; §7 Windows consumer criteria |
| `causal_events` covering indexes, bounded `sync_batch`, partial apply | `crates/storage/src/causal_log.rs`, `crates/mesh-sync/src/sync_batch.rs` | §4 |
| Team idle wakeup | `apps/daemon/src/idle_wakeup.rs` | §9.3 signal `pane.idle_wakeup`; §1.2 continuity |
| Team Chat / causal event size limit | `check_causal_event_size` (`crates/storage/src/causal_budget.rs`), used by `apps/daemon/src/team.rs` | §2 frame limits; rejected at send, not during sync |

## 8. Cross-epoch handshake and Foreign classification

Both epochs begin a connection with a `u32be length | UTF-8 JSON` frame carrying
`epoch`. That shared first frame is the **only** point where the two epochs interact.
Neither side sniffs codecs, retries another encoding or continues after a mismatch.

**Epoch 2 Hello shape.** Keep the Epoch 1 discriminators in the first JSON object
(`plane: "l0"`, `epoch`, and the `type`/`kind` tag of the matching Epoch 1 Hello
for local IPC, Mesh and runner), so an Epoch 1 reader deserializes it and reaches its
existing epoch check instead of a generic parse failure. New Epoch 2 Hello fields are
additive. This shape is frozen for the lifetime of Epoch 2 L0 and covered by a
golden snapshot.

**Epoch 1 peer reading an Epoch 2 Hello** (existing code, no Epoch 1 release needed):

| Path | Epoch 1 behaviour (anchors at `af2161c`; e.g. `handle_l0_request` is `apps/daemon/src/lib.rs:2854`, `probe_l0_hello` is `crates/client/src/lib.rs:207` at `v0.5.0`) |
|---|---|
| Local IPC server | `handle_l0_request` answers `Unsupported` "foreign protocol epoch" (`apps/daemon/src/lib.rs:2828`). |
| Local client | `probe_l0_hello` maps epoch mismatch, parse error or EOF to `ProtocolMismatch { foreign: true }` and does not respawn (`crates/client/src/lib.rs:197–232`). |
| Mesh | `HelloAck`/`Hello` epoch mismatch marks the peer Foreign, "needs update over SSH" (`crates/mesh-sync/src/lib.rs:950, 1062, 1120, 1725`). |
| Runner | Runner rejects a foreign `Hello` (`apps/runner/src/lib.rs:1033`); daemon rejects a foreign `HelloAck` (`apps/daemon/src/lib.rs:2011`). |
| Upgrade health probe | Fails on an unexpected epoch (`apps/daemon/src/main.rs:182`). |

**Epoch 2 peer receiving the first frame.** Read at most the Hello limit (64 KiB) with
a short deadline. Then:

1. Length invalid, not JSON, or no `epoch` (parsed as `0`): Foreign.
2. `epoch != 2`, including any Epoch 1 request sent without a Hello (Epoch 1 short L1
   connections send a `ClientRequest` directly): Foreign.
3. On Foreign, reply once with an Epoch-1-readable JSON rejection (`L0Response::Unsupported`
   shape for IPC, the Mesh/runner `Unsupported` or `Error` shape otherwise), then close.
   Never send a layered frame, open business state, or mark the peer paired.

**Classification and recovery.**

- A Foreign result is terminal for the connection and distinct from transport errors.
  Local clients show the existing incompatible-daemon notice and stop. No auto-spawn loop
  when a process answered; Desktop subscription reconnect must not retry (today:
  `apps/desktop/src/app/panes.rs:994–1142` stops on `ProtocolMismatch`).
- Mesh records the peer as `ServerStatus::Foreign` with the reported version when
  available. The only offered action is **Reinstall via SSH** (§6). Mesh never tries to
  upgrade a Foreign peer.
- Released Epoch 1 nodes keep probing a paired peer they mark Foreign on their fixed 15 s
  anti-entropy tick (a few dials per tick) so they notice a reinstall. Each probe gets one
  rejection; the Epoch 2 side adds no retries of its own.
- Epoch 2 `tmated` refuses Epoch 1 runners (§6 step 2) with the same rule. It never
  kills the old runner.
- A cross-epoch probe never carries a join token and never changes pairing or trust
  material; its only outcome is Foreign plus the SSH reinstall offer.
- Same-epoch delegated bootstrap keeps the `pinned_bootstrap` rule: a node forwards
  `ExecuteRemoteBootstrap` only after the HelloAck on the same NodeId-pinned TLS stream
  proves the expected `NodeId`; otherwise it refuses and never falls back to an
  unpinned path.

**Tests** (both directions, real binaries from `.github/ci/compat-baselines.toml` for Epoch 1):

- Golden JSON for every Epoch 2 Hello/Ack and each Foreign rejection frame, pinned per
  path (IPC, Mesh, runner) next to the existing Epoch 1 snapshots, and each decoded by
  the oldest supported Epoch 1 reader.
- Epoch 1 client/Desktop → Epoch 2 daemon, and Epoch 2 client → Epoch 1 daemon: Foreign
  within one round trip, no spawn, no hang, exit code and message asserted.
- Epoch 1 ↔ Epoch 2 Mesh in both dial directions: Foreign status, no pairing change,
  no data frames exchanged.
- Epoch 1 runner ↔ Epoch 2 daemon: reject, runner stays alive.
- Fuzz the first frame: truncated length, oversized length, non-JSON, JSON without
  `epoch`, valid Epoch 1 `ClientRequest` without Hello. Each yields Foreign or a bounded
  close, never a panic, allocation above the limit, or an unbounded read.

## 9. L1 native Delta Push

### 9.1 Current behaviour (`af2161c`, unchanged in `v0.5.0`)

- The daemon has one ordered event log. `emit_event` (`apps/daemon/src/lib.rs:1599`)
  assigns a monotonic `seq` under the history lock, keeps the last 1,000 events
  (`lib.rs:626`) and broadcasts them. The revision is that `seq`.
- `Subscribe { since_revision, expected_instance_id, visible_panes }` replays retained
  events, or sends `Resync` with `daemon_restarted`, `revision_ahead_of_daemon`,
  `revision_evicted_from_buffer`, `revision_gap_detected` or `event_stream_lagged`
  (`lib.rs:3985–4091`).
- Events are untyped: `DaemonEvent { seq, timestamp, event_type: String, entity_id,
  summary, payload: serde_json::Value }` (`crates/protocol/src/lib.rs:1221`). About 50
  `event_type` strings are emitted across handlers, Team, dispatch and Mesh code.
- Desktop applies only `dispatch.updated` directly. Bootstrap progress and
  `workspace.files_changed` are handled as signals. **Every other event triggers a
  full coalesced `fetch_snapshot`** (`apps/desktop/src/app/panes.rs:1258–1326`, refresher
  `panes.rs:1167–1198`), which runs up to 12 RPCs (`apps/desktop/src/lib.rs:2537–2560`).
  In addition, 29 call sites run `refresh_async` (`panes.rs:286`) after local actions.
- There is **no periodic full-snapshot polling**. Remaining timers are a 30 s file-watch
  lease renewal (`apps/desktop/src/app/workspaces.rs:430`), upgrade-status polling
  during an upgrade (`apps/desktop/src/app/servers.rs`), and the CLI child-wait deadline
  (`apps/cli/src/main.rs:2544`). They are not snapshot polling and stay unless noted.

### 9.2 Target contract

1. **One revision stream per daemon instance.** Keep one monotonic `u64` revision and the
   `instance_id`. Each delta carries exactly one revision. The retained history is
   bounded by count **and** bytes.
2. **Snapshot then tail.** A client loads the core snapshot tagged with the revision it
   reflects, then subscribes from that revision. Deltas are idempotent, so overlap
   between the snapshot and replayed deltas is harmless.
3. **Whole-entity deltas.** `Upsert` carries the full current record keyed by stable ID;
   `Remove` carries only the ID. No field patches, no ordering across entities beyond
   revision order. Apply only if the delta revision is newer than the entity's last
   applied revision.
4. **Resync keeps its reasons.** On any of the five reasons above, the client drops its
   cursor, refetches the core snapshot, resubscribes from its revision and re-requests
   visible pane catch-up (today `panes.rs:1400–1410`). Resync is the **only** path
   that fetches a full snapshot after startup.
5. **Typed catalog.** Replace `event_type` strings and the JSON payload with a Protobuf
   `oneof` in `teammate.l1.v1`. Unknown variants from an N peer are skipped by an N−1
   client and advance the cursor. A catalog the client cannot interpret at all is a
   version negotiation failure, not a Resync loop.
6. **Remote entities use the same path.** Records replicated over L3 are persisted by
   the receiving owner or mirror and emitted as the same local deltas. `mesh.synced`
   and `mesh.mirror_reconciled` no longer mean "refetch everything": a `mesh.*` event
   re-reads only in-memory Mesh peer state (incompatible peers). Only a change to which
   servers are visible triggers a re-projection, which publishes deltas for just the
   entities whose projection changed.

### 9.3 Delta catalog

| Entity (stable ID) | Delta | Replaces `event_type` today | Core snapshot |
|---|---|---|---|
| Server (`NodeId`) | Upsert / Remove | `server.added`, `server.updated`, `server.removed`, `server.probed`, `server.ssh_probed`, `server.aliases_updated`, `server.bootstrap`, `mesh.peer_joined` | yes |
| Workspace (`ws-*`) including layout and Lead Pane | Upsert / Remove | `workspace.created`, `workspace.updated`, `workspace.renamed`, `workspace.scanned`, `workspace.layout_updated`, `workspace.checkpoint_policy`, `workspace.deleted`, `self_evolve.*` | yes |
| Pane (`pane-*`) including working state | Upsert / Remove | `pane.created`, `pane.created_remote`, `pane.updated`, `pane.hook_event`, `pane.stopped`, `pane.exited`, `pane.restored`, `pane.retired`, `runner.reattached`, `runner.conflict` | yes |
| Team (`team-*`) including members | Upsert / Remove | `team.deleted`, Team membership changes | yes |
| Team message (message ID) | Append (idempotent by message ID; clients drop a repeat) | `team.message_created` | no; applied only to loaded history |
| Team report (ID) | Upsert | `team.report_updated` | no |
| Dispatch (ID) | Upsert | `dispatch.updated` (already typed) | no; see §10 |
| Todo (`todo-*`) | Upsert / Remove (tombstone) | `todo.updated` | no; Todo panel (Desktop Phase 2, shipped in `v0.5.0`) |
| Approval (ID) | Upsert / Resolve | `approval.created`, `approval.resolved`, `team.chain_approval_requested` | yes (pending only) |
| Daemon status | Upsert | `daemon.status` | yes |
| Incompatible peer summary | Upsert | part of Mesh sync | yes (summary) |
| Environment/dotenv, credentials, shared settings, bots | **Invalidate** (ID only) | `env.dotenv_updated`, `credentials.updated`, `credential.toggled`, `bot.updated`, `bot.deleted`, `bot.run` | no; §10 |

Signals that are not entity state stay separate and are not replayed into a snapshot:
`PaneOutputAvailable` / `PaneOutput`, workspace file invalidation, bootstrap and upgrade
progress, `update.checked`, `pane.idle_wakeup`, `team.hop_guard_blocked` and user
notifications (today's banner selection in `panes.rs:1310–1320`). Notifications carry a
localizable code plus arguments, not preformatted text. `test.marker` stays test-only.

### 9.4 Client changes

- Delete the "any other event → `need_snapshot_refresh`" branch (`panes.rs:1303–1324`)
  and the snapshot fallback on malformed dispatch payloads. Keep the coalesced refresher
  (`panes.rs:1167–1198`) for Resync only.
- Remove `refresh_async` after local actions. A mutating RPC either returns the updated
  record or relies on its delta; it never triggers a snapshot.
- Stage 2 startup (`apps/desktop/src/lib.rs:2369–2390`) stops refetching the full
  snapshot. It loads only the data for the visible view (§10).
- CLI waits (`apps/cli/src/main.rs:2540–2560`) apply pane and dispatch deltas instead
  of re-listing panes and dispatches on each event. Children come from `Pane.spawn`
  (stable IDs only); dispatches are not core state, so their state before the wait, and
  after each Resync, is loaded once. Until the cutover (E2-40) this path, and the
  hidden `tmate watch`, run only when `TMATE_EPOCH2_IPC` names an Epoch 2 L1 endpoint
  (`apps/cli/src/epoch2.rs`, `crates/client/src/epoch2/tail.rs`).
- The 30 s file-watch lease is a liveness lease, not polling. It may later be tied to
  the subscription lifetime through `UpdateSubscription`; until then it stays.

### 9.5 Tests

- Daemon: each catalog entry is emitted exactly once per committed change, with the
  record read after commit; no delta for an aborted transaction.
- Snapshot/tail race: a change committed between snapshot and subscribe is applied once
  and the client converges to the owner state.
- Each Resync reason produces one snapshot fetch and no event loss; an event burst
  above the history limit ends in Resync, not a stall.
- N−1 client with an unknown delta variant advances and stays converged.
- Regression guard: a static test fails if Desktop maps a non-Resync delta to a
  full-snapshot fetch, or calls `refresh_async` from an action handler.
- Cost: compare RPC count, bytes and UI-thread time per change against the `v0.5.0`
  tag (`876e3f7`) on a trace with 20 panes and 3 servers (§7 Cost).

## 10. On-demand low-frequency panels

The core snapshot contains only data needed by always-visible chrome: status, servers,
workspaces, panes, teams, pending approvals and the incompatible peer summary.
Everything else loads on the **visible edge** of the view that owns it, is kept up to
date by deltas or invalidations only while loaded, and is not fetched again on Resync
until that view is visible.

Today `fetch_snapshot` also loads the following on every refresh
(`apps/desktop/src/lib.rs:2545–2556`):

| Data | Consumers | Target |
|---|---|---|
| Credentials | Settings (`views/settings.rs`), Environment re-probe (`app/prefs.rs:200–240`) | Load on entering Settings or Servers → Environment. `Invalidate` refetches only if visible. |
| Dotenv / environment config | Settings, Servers → Environment, server env modal (`modals.rs:1249`), `app/prefs.rs` | Same trigger as credentials; the modal loads on open. |
| Shared user settings | Settings (`views/settings.rs:12`), `app/prefs.rs:384–433` | Load on entering Settings; write paths keep returning the updated view. Values needed at startup (for example locale) move into the core snapshot explicitly. |
| Bot rules and runs | Automation (`views/automation.rs`) | Load on entering Automation. |
| Audit log (60 entries) | Debug view (`views/debug.rs`) | Load on entering the view; paging on demand. |
| Approvals | In-pane Needs You cards (`views/pane_needs_you.rs:33–57`) | **Stay in core** as pending approvals; resolved history is not loaded. Keep the fetch-generation guard and the rule that a failed fetch is an error, not an empty list (`lib.rs:2549–2552`). |
| Incompatible entities | Sidebar Foreign version (`views/workspaces.rs:359`), Servers, update modal (`modals.rs:1662`), `app/servers.rs:137` | Core keeps a per-peer summary (node ID, version, kind). Full report loads on Servers or the modal. |

Also loaded outside the snapshot today:

- Team dispatch list at startup and reconnect (`team_chat.rs:1609–1649`, called at
  `lib.rs:2367` and `panes.rs:1406`): load when Team Chat or a dispatch indicator needs
  it. Working indicators derive from pane state, not the dispatch list.
- Todo tool (`docs/design/todo/TODO_PANEL.md` Phase 2, shipped in `v0.5.0` as
  `views/todo_panel.rs`): today it seeds `ListTodos` at startup, on L1 resync and on
  opening the tool, then follows `todo.updated`. Epoch 2 drops the startup seed: load
  on opening the Todo tool, then apply Todo deltas.

Already on demand (keep, and add missing stale-result guards):

- Files and Changes (`app/workspaces.rs:282–338`), only for the open inspector tab.
- Agent diagnostics (`app/prefs.rs:176–191`, triggered from `app/shell.rs:150–157`).
  Add a generation guard.
- Team chat history, paged with a generation guard (`team_chat.rs:823–938`).
- Update check on entering Servers (`app/servers.rs:301–324`, `app/shell.rs:80–86`).

Every on-demand load runs off the UI thread, shows a loading state in that view,
discards results for a view that is no longer visible, and never blocks core deltas.
A list reply is merged by view generation and the revision watermark it reflects: it
never overwrites an entity whose applied delta (including a Remove) is newer, and it
never clears deltas or removals that arrived while the request was in flight.

**Tests:** a static guard fails if `fetch_core_snapshot` or the Resync path calls a
low-frequency RPC; per-view tests assert one load on first visibility, a refetch only on
invalidation while visible, and no load while hidden; a startup test asserts the first
paint issues only core RPCs.

## 11. Phased work items

`v0.5.0` is tagged (`876e3f7`); implementation may start. Each numbered item below lands
as one or more commits, one per lettered sub-item, each with its tests. Every commit
passes the `AGENTS.md` §4 commands on Linux **and** Windows and gets a cross-model review
when it touches protocol, storage, concurrency or upgrade. Nothing is switched on for
users before the single cutover (§6): Epoch 2 code lives behind the Epoch 2 build until
Milestone 2 completes.

**Prerequisite — E2-00: cost baseline** (Windows, no dependency). Record the §7 Cost
harness on the `v0.5.0` tag for both OSes before any Epoch 2 change, so every later item
compares against the released build. Recorded in [`EPOCH2_BASELINE.md`](EPOCH2_BASELINE.md)
(Windows done; Linux column pending).

### Milestone 1 — toolchain, frames, L1 Delta Push, cross-epoch rejection

Implement in this order. E2-04 and E2-05 both need only E2-03 and may run in parallel:
E2-03 already defines the Epoch 2 Hello, so the Delta Push work does not wait for Foreign
handling.

| ID | Scope (crates, sections) | Owner | Depends on | Acceptance |
|---|---|---|---|---|
| E2-01 | **Protobuf toolchain** (§5): pinned Buffa runtime and `protoc-gen-buffa`, Buf CLI, `buf.yaml`/`buf.lock`/`buf.gen.yaml`, `cargo xtask protocol generate`/`check`, `.gitattributes` for generated files; ordinary builds need none of these tools | Linux | E2-00 | clean-directory regeneration matches, native/offline builds pass without the generator, dedicated CI job |
| E2-02 | **`proto/` schema skeleton** (§5): `crates/protocol/proto/teammate/{l1,l2,l3}/v1/` with envelopes, open enums, reserved-number policy and committed `src/generated/`; L0 stays in `src/l0.rs` | Linux | E2-01 | `buf lint`, accepted initial schemas as the `buf breaking` baseline, L0/L2 isolation guards ported to generated code |
| E2-03 | **Frames** (§2, §8 Hello shape): (a) minimal JSON L0 Hello/Ack carrying `epoch = 2` in the frozen Epoch-1-readable shape; (b) layered frame codec where L1/L2/L3 bodies are pure Protobuf, with Hello and body limits; (c) Windows named pipe ACL and Hello limits on the new codec (Windows owner) | Linux (a, b), Windows (c) | E2-02 | golden Hello/Ack JSON, golden frame bytes, split/oversize/truncated tests and fuzz corpus, Windows IPC tests with a foreign pipe client |
| E2-04 | **L1 native Delta Push and on-demand panels** (§9, §10): (a) `teammate.l1.v1` delta catalog, revision and count- and byte-bounded history in `apps/daemon`; (b) `crates/client` typed subscription, snapshot-then-tail, Resync; (c) Desktop delta apply, removing event→snapshot and action `refresh_async`; (d) Desktop on-demand low-frequency panels (Windows owner); (e) CLI waits and `tmate watch` on typed deltas | Linux (a, b, c, e), Windows (d) | E2-03 | §9.5 and §10 tests, static no-snapshot and UI-thread guards, Computer Use on Linux (c) and Windows (d) |
| E2-05 | **Cross-epoch rejection and SSH reinstall** (§8): Epoch 2 daemon, client, Mesh and runner classify Epoch 1 peers as Foreign from the first frame, reply once with the Epoch-1-readable rejection, never auto-spawn or pair, and offer only **Reinstall via SSH** | Linux | E2-03 | §8 tests in both directions against real Epoch 1 binaries from `.github/ci/compat-baselines.toml` (the `v0.5.0` entry included), first-frame fuzzing. E2-05 ships the reusable first-frame module (`tmate_protocol::epoch2::cross_epoch`: `accept_first_frame` / `dial_first_frame`, `Refusal`, `Recovery`) with those real-binary tests; production listeners and dialers stay on Epoch 1 until the cutover, and wiring them through this module is a mandatory gate of E2-40 |

### Milestone 2 — remaining layers and cutover

| ID | Scope (crates, sections) | Owner | Depends on | Acceptance |
|---|---|---|---|---|
| E2-21 | Mesh replication emits per-entity deltas (`crates/mesh-sync`, `apps/daemon`) | Linux | E2-04 | remote-owner convergence test, no snapshot fan-out |
| E2-40 | L2 runner on Buffa with reattach and hook drain (§1.2); switches the production IPC server/client and runner attach from Epoch 1 to the E2-05 first frame (Mesh listener/dialer with E2-41) | Linux | E2-05 | §7 Continuity and Host boundary on both OSes. **Mandatory gate:** every production listener and dialer starts with `accept_first_frame` / `dial_first_frame` and follows its `Recovery`; the E2-05 real-binary tests run against the wired production entry points instead of in-test helpers |
| E2-41 | L3 Mesh data plane and opaque forwarding (§3) | Linux | E2-21 | §7 Mixed versions |
| E2-50 | Storage conversion and cutover tooling (§4, §6) | Linux | E2-40, E2-41 | failed-conversion and restore rehearsal |
| E2-51 | Cross-platform cutover rehearsal and cost comparison against E2-00 | Windows + Linux | all | §7 Recovery and Cost on both OSes |

Owners and gates not tied to a single row: L0 artifacts, activation and rollback stay
with `tmated` (E2-03 defines the Epoch 2 L0 shapes, E2-50 the cutover bundle; gate:
L0 golden snapshots, `l0-cross-version` CI and the upgrade/rollback acceptance in
`AGENTS.md` §4). Container acceptance (§7 Container boundary) is owned by E2-40 on
Linux and rehearsed in E2-51 on both OSes.

**Independent of Epoch 2 — `skills-tiered-distribution`** (scheduled after `v0.5.0`;
needs its own `DECISIONS.md` entry with user approval before implementation). Only its
compatibility boundary is recorded here:

- Three tiers: the user collaboration skill `teammate-collab` is injected per pane by
  default; the Self-Evolve skill is injected only on demand (Improve Teammate… /
  `tmate evolve`); repository-development skills stay in `.agents/skills/` and are not
  packaged.
- Materialized strictly per pane under `<data_dir>/agent-hooks/<pane_id>/` and passed
  per launch (`AGENTS.md` §1); never written to user-global agent config or shell rc.
- The skill content follows the installed daemon version; a live pane keeps what it was
  launched with until it exits.
- No L0 or L3 distribution protocol: skills are not replicated over Mesh or shipped as
  L0 artifacts beyond the normal release bundle.

Cross-platform gates for every item: `cargo fmt --all -- --check`, `cargo clippy
--workspace --all-targets -- -D warnings`, `cargo test --workspace` on Linux and
Windows; protocol items also run the compatibility matrix; user-visible items update
`crates/i18n` (`en`, `zh-CN`) and `docs/USER_GUIDE.md` in the same commit.
