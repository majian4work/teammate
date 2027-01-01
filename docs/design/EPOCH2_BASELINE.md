# Epoch 2 cost baseline — E2-00 (`v0.5.0`, Epoch 1 JSON)

Prerequisite **E2-00** of [`EPOCH2.md`](EPOCH2.md) §11: the §7 Cost harness recorded on the
released `v0.5.0` build, before any Epoch 2 change. E2-51 compares the Buffa build against
these numbers with the same harness, on the same machines.

- **Code measured**: product source of tag `v0.5.0` (`876e3f7`) in every table.
  - Binary size and build time: built at `a49e704`, whose diff from `v0.5.0` only touches
    `ci/compat-baselines.toml`, `docs/design/DECISIONS.md` and `docs/design/EPOCH2.md`.
  - Runtime and codec (re-measured 2027-01-02 after review): harness from this change,
    `tmated` / `tmate-runner` built with the seven product files that differ between
    `v0.5.0` and `a03245a` checked out at `876e3f7` (`git checkout 876e3f7 -- $(git diff
    --name-only 876e3f7 a03245a -- apps crates)`), so product source is exactly `v0.5.0`.
  - The harness files below are examples and a script only; they are not linked into any
    product binary.
- **Codec numbers are in-memory microbenchmarks.** Do not infer end-to-end savings from them
  (§7). Byte and allocation counts are deterministic; CPU times are per-operation wall times
  on a shared laptop and are recorded as the range of two runs.

## Harness

| File | Measures |
|---|---|
| `crates/protocol/examples/e2_00_codec_cost.rs` | In-memory codec microbenchmark: wire bytes, allocations (count + bytes) and encode/decode p50/p99 of the §7 scenarios, using the real `v0.5.0` wire types and calling the real framing functions `tmate_protocol::write_frame` / `read_frame` (into a reused `Vec<u8>`, from a byte slice; no socket or syscall cost), with a counting global allocator. Portable. |
| `crates/client/examples/e2_00_runtime_cost.rs` | Cold start to first L1 reply, small control RPC p50/p99, Login Shell pane creation and 4 KiB PTY burst round trip, through the real `crates/client` path. Before any request, every mode refuses a data dir that is not a fresh `<temp>/tmate-e2-00-*` dir (or whose endpoint equals a live/default one) and a daemon that does not report `sandbox_mode` on exactly that endpoint. Each burst round prints its own markers and the clock stops only when that round's 4,096 `x` arrive intact between them (command echo and prompts never count); pane creation plus first output share one 30 s deadline, each burst has 10 s, and a miss fails the run. Portable. |
| `scripts/e2-00-baseline.ps1` | Windows driver: builds release binaries and both examples (each `cargo build` checked; `-SkipDesktop` skips `tmate-desktop`), runs the modes above, samples CPU and memory of the sandbox `tmated`, its `tmate-runner` and the shell (processes matched by the throwaway data dir only), records sizes only of binaries built by that run, writes one JSON file, cleans up. |

Memory columns use Windows process counters: **working set** and **private bytes** are read
once at the end of the window, **peak working set** is the process-lifetime maximum
(`PeakWorkingSet64`). The Linux column should use RSS at the end of the window and `VmHWM`.

Reproduce (Windows):

```powershell
pwsh scripts/e2-00-baseline.ps1 -IdleSeconds 60 -OutFile e2-00-windows.json
cargo run --release -p tmate-protocol --example e2_00_codec_cost      # codec table only
```

Build times (fresh `CARGO_TARGET_DIR`, dependencies already downloaded):

```powershell
$env:CARGO_TARGET_DIR = "<empty dir>"
cargo build --release -p tmated -p tmate-runner -p tmate -p tmate-desktop    # clean
cargo build --release -p tmated -p tmate-runner -p tmate -p tmate-desktop    # no-op
# touch crates/protocol/src/lib.rs, rebuild the same four packages          # protocol edit
# touch apps/desktop/src/main.rs, cargo build --release -p tmate-desktop    # leaf edit
```

Linux: run both examples unchanged; sample `tmated`/`tmate-runner` with `ps -o rss,time`
over the same 60 s windows. The Linux column is **pending** (Linux owner).

## Environment

| | Windows | Linux |
|---|---|---|
| Machine | Intel i7-1185G7 (4C/8T), 15.7 GiB RAM, laptop, other agent sessions running | pending |
| OS | Windows 11 Enterprise 10.0.26200 | pending |
| Toolchain | rustc 1.101.0 (4fe83d837 2026-12-22), release profile (`strip = true`) | pending |
| Date | 2027-01-01 (size, build time); 2027-01-02 (runtime, codec) | pending |

## Binary size (release)

| Binary | Windows bytes | Linux bytes |
|---|---:|---:|
| `tmated` | 28,486,144 | pending |
| `tmate-runner` | 3,811,840 | pending |
| `tmate` | 6,252,544 | pending |
| `tmate-desktop` | 41,524,224 | pending |

## Build time (release, four product packages)

| Build | Windows | Linux |
|---|---:|---:|
| Clean | 1,446 s | pending |
| Cached, no change | 7.8 s | pending |
| Cached, `crates/protocol/src/lib.rs` touched | 447 s | pending |
| Cached, `apps/desktop/src/main.rs` touched (`tmate-desktop` only) | 477 s | pending |

## Runtime (sandbox `tmated`, two runs)

| Metric | Windows run 1 / run 2 | Linux |
|---|---:|---:|
| Cold start: client auto-spawn to first `GetStatus` reply | 271 / 285 ms | pending |
| `tmated` idle, 0 panes, 60 s: CPU | 0 / 15.6 ms (≤ 0.03 % of one core; timer resolution 15.6 ms) | pending |
| `tmated` idle, 0 panes: working set / private bytes (end of window) | 16.5 / 3.6 MiB; 16.5 / 3.5 MiB | pending |
| `tmated` idle, 1 Login Shell pane, 60 s: CPU | 0 / 15.6 ms (≤ 0.03 % of one core) | pending |
| `tmated` idle, 1 pane: working set / private bytes (end of window) | 18.5 / 4.5 MiB; 18.2 / 4.2 MiB | pending |
| `tmate-runner` idle (1 pane): working set / private bytes (end of window) | 23.7 / 14.9 MiB; 23.6 / 14.6 MiB | pending |
| Peak working set since process start, after RPC load: `tmated` / `tmate-runner` | 19.8 / 24.8 MiB; 19.7 / 24.8 MiB | pending |
| `CreatePane` (Login Shell) RPC | 471 / 462 ms | pending |
| `CreatePane` to first PTY output | 530 / 517 ms | pending |
| 4 KiB PTY burst (command in over L1 → runner → shell → 64 × 64 `x` out over L1, verified per round), n = 30, p50 / p99 | 90.9 / 243 ms; 94.6 / 308 ms | pending |
| `GetStatus` p50 / p99 (n = 500, new IPC connection per request) | 1.27 / 2.65 ms; 1.48 / 2.86 ms | pending |
| `ListWorkspaces` p50 / p99 (1 workspace) | 0.99 / 1.94 ms; 1.01 / 1.52 ms | pending |
| `ListPanes` p50 / p99 (1 live pane) | 39.2 / 55.8 ms; 39.5 / 57.5 ms | pending |
| Payload bytes: `Status` / `ListPanes` (1 pane) / `ListWorkspaces` (1) | 697 / 920 / 476 (±3 B across runs: pid and timestamps) | pending |

The Login Shell itself (`pwsh`, ~120 MiB working set) is not Teammate memory and is excluded.
The 4 KiB burst is dominated by `pwsh` producing 64 pipeline rows, not by Teammate; the first
(review-rejected) harness stopped the clock on any 4 KiB of PTY output, including the
command echo, and reported ~22 ms. Compare E2-51 against this verified number only.
`ListPanes` is ~27× slower than `GetStatus` because the owner probes every live local runner
with an L2 `GetInfo` on each call (`handle_list_panes`, `apps/daemon/src/handlers/panes.rs`);
§9 Delta Push removes this call from the steady state, so E2-51 must compare it explicitly.

Not measured here: Desktop time-to-first-paint and three real Mesh nodes. The codec table
covers the three-node forwarding cost; real Mesh latency needs peers and belongs to E2-51.

## Codec (JSON, release, Windows, in-memory microbenchmark)

Every encode is `write_frame` into a reused `Vec<u8>`; every decode is `read_frame` from the
frame bytes (which allocates the payload buffer, as on a socket). Wire bytes include the
4-byte length prefix. Allocations are for one warm operation. CPU is p50 / p99 per
operation, range of two runs; no I/O or scheduling cost is included.

| Scenario | Step | Logical B | Wire B | Allocs | Alloc B | p50 µs | p99 µs |
|---|---|---:|---:|---:|---:|---:|---:|
| Small RPC request (`GetStatus` envelope) | encode | – | 117 | 1 | 128 | 0.3–0.4 | 0.8 |
| | decode | – | 117 | 2 | 133 | 0.4–0.5 | 0.9–1.2 |
| Small RPC reply (`Pane`, 1 record) | encode | – | 858 | 4 | 1,920 | 1.7–2.5 | 3.8–5.0 |
| | decode | – | 858 | 18 | 1,678 | 4.5–6.2 | 10.6–15.0 |
| 4 KiB PTY: L1 `WriteTerminal` | encode | 4,096 | 14,803 | 8 | 32,640 | 25–31 | 47–58 |
| | decode | 4,096 | 14,803 | 16 | 281,196 | 145–182 | 403–419 |
| 4 KiB PTY: L2 runner `Output` | encode | 4,096 | 14,744 | 8 | 32,640 | 23–26 | 41–53 |
| | decode | 4,096 | 14,744 | 11 | 22,924 | 65–67 | 153–156 |
| 4 KiB PTY: L1 `PaneOutput` push | encode | 4,096 | 14,771 | 8 | 32,640 | 22–26 | 38–45 |
| | decode | 4,096 | 14,771 | 12 | 22,960 | 72–90 | 172–273 |
| 64 KiB UTF-8 report (`SendTeamMessage`, CJK + Markdown) | encode | 65,575 | 69,182 | 11 | 262,016 | 68–107 | 161–190 |
| | decode | 65,575 | 69,182 | 21 | 356,736 | 112–155 | 397–499 |
| Snapshot `Panes` (64 records) | encode | – | 53,413 | 10 | 130,944 | 78–101 | 184–229 |
| | decode | – | 53,413 | 778 | 127,493 | 326–359 | 651–700 |
| Snapshot `Workspaces` (16 records) | encode | – | 5,893 | 7 | 16,256 | 16–18 | 29–30 |
| | decode | – | 5,893 | 151 | 16,501 | 45–55 | 76–164 |
| Event fan-out (`pane.updated`), 1 subscriber | encode all | – | 1,003 | 4 | 1,920 | 2.7–2.9 | 4.6–6.1 |
| 4 subscribers | encode all | – | 4,012 | 16 | 7,680 | 7.2–11.1 | 18–34 |
| 8 subscribers | encode all | – | 8,024 | 32 | 15,360 | 15.5–19.4 | 33–36 |
| 3-node forward, 4 KiB `ForwardRequest` (A→B→C, decode + re-encode at B) | 2 hops | 4,096 | 29,578 | 54 | 629,086 | 398–435 | 788–999 |
| 3-node forward, 4 KiB `ForwardResponse` (C→B→A) | 2 hops | 4,096 | 29,614 | 54 | 630,328 | 367–421 | 731–790 |

Observations for E2-51 (facts, not targets):

- Terminal bytes are `Vec<u8>` serialized as JSON number arrays: 4 KiB of PTY data costs
  ~14.8 KB on every L1/L2 hop (3.6×) and ~29.6 KB across a two-hop Mesh forward.
  L1 `WriteTerminal` decode allocates ~281 KB for 4 KiB of input.
- Fan-out cost is linear: every subscriber task re-serializes the same event
  (`write_frame` per subscriber, `apps/daemon/src/lib.rs` Subscribe loop).
- Snapshot decode is allocation-heavy (~12 allocations per `PaneRecord`).
- Large UTF-8 text is cheap in JSON (5.5 % overhead), so Protobuf savings there should be small.