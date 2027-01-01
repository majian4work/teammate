//! E2-00 codec cost baseline (`docs/design/EPOCH2.md` §7, §11).
//!
//! Measures the Epoch 1 JSON wire cost of the §7 scenarios using the real `v0.5.0` wire
//! types and the real framing functions (`tmate_protocol::write_frame` / `read_frame`):
//! encoded bytes, heap allocations (count + bytes) per encode/decode, and per-operation CPU
//! time p50/p99.
//!
//! Run: `cargo run --release -p tmate-protocol --example e2_00_codec_cost [-- --json]`
//!
//! This is an **in-memory codec microbenchmark**: frames are written to a reused `Vec<u8>`
//! (whose capacity is kept, so the sink itself allocates nothing) and read from a byte slice,
//! driven to completion without a runtime. No socket, pipe, syscall or scheduler cost is
//! included, so it must never be used to infer end-to-end savings.

use std::alloc::{GlobalAlloc, Layout, System};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tmate_domain::{PaneRecord, WorkspaceRecord};
use tmate_protocol::{
    ClientEnvelope, ClientRequest, ClientResponse, DaemonEvent, MeshFrame, PROTOCOL_VERSION,
    RunnerResponse, TerminalChunk, read_frame, write_frame,
};

struct CountingAlloc;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn alloc_snapshot() -> (u64, u64) {
    (
        ALLOCS.load(Ordering::Relaxed),
        ALLOC_BYTES.load(Ordering::Relaxed),
    )
}

/// Drive an in-memory framing future; a `Vec` sink and a slice source never return `Pending`.
fn ready<F: Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    match fut.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(v) => v,
        Poll::Pending => unreachable!("in-memory framing never blocks"),
    }
}

/// Real `write_frame` into `buf`, reusing its capacity.
fn encode_into<T: Serialize>(buf: &mut Vec<u8>, value: &T) {
    buf.clear();
    ready(write_frame(buf, value)).expect("encode");
}

fn encode_frame<T: Serialize>(value: &T) -> Vec<u8> {
    let mut buf = Vec::new();
    encode_into(&mut buf, value);
    buf
}

/// Real `read_frame` (length prefix, payload buffer, JSON decode) from the frame bytes.
fn decode_frame<T: DeserializeOwned>(frame: &[u8]) -> T {
    let mut src = frame;
    ready(read_frame(&mut src)).expect("decode")
}

struct Row {
    scenario: &'static str,
    step: &'static str,
    logical_bytes: usize,
    wire_bytes: usize,
    allocs: u64,
    alloc_bytes: u64,
    p50_us: f64,
    p99_us: f64,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx]
}

/// Measure one operation: allocations of a single warm run, then timing over `iters` runs.
fn measure(iters: usize, mut op: impl FnMut()) -> (u64, u64, f64, f64) {
    for _ in 0..iters.min(50) {
        op();
    }
    let (a0, b0) = alloc_snapshot();
    op();
    let (a1, b1) = alloc_snapshot();
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        op();
        samples.push(t.elapsed().as_secs_f64() * 1e6);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (
        a1 - a0,
        b1 - b0,
        percentile(&samples, 0.50),
        percentile(&samples, 0.99),
    )
}

fn encode_decode_rows<T: Serialize + DeserializeOwned>(
    rows: &mut Vec<Row>,
    scenario: &'static str,
    logical_bytes: usize,
    value: &T,
    iters: usize,
) -> Vec<u8> {
    let frame = encode_frame(value);
    let mut buf = Vec::new();
    let (allocs, alloc_bytes, p50, p99) = measure(iters, || {
        encode_into(&mut buf, std::hint::black_box(value));
        std::hint::black_box(&buf);
    });
    rows.push(Row {
        scenario,
        step: "encode",
        logical_bytes,
        wire_bytes: frame.len(),
        allocs,
        alloc_bytes,
        p50_us: p50,
        p99_us: p99,
    });
    let (allocs, alloc_bytes, p50, p99) = measure(iters, || {
        std::hint::black_box(decode_frame::<T>(std::hint::black_box(&frame)));
    });
    rows.push(Row {
        scenario,
        step: "decode",
        logical_bytes,
        wire_bytes: frame.len(),
        allocs,
        alloc_bytes,
        p50_us: p50,
        p99_us: p99,
    });
    frame
}

/// Deterministic PTY-like bytes: ANSI SGR colour runs, ASCII text, CJK and box drawing.
fn pty_burst(len: usize) -> Vec<u8> {
    let pieces: [&str; 6] = [
        "\x1b[32m+\x1b[0m src/lib.rs | 12 ++++--\r\n",
        "\x1b[1;34mCompiling\x1b[0m tmate-protocol v0.5.0\r\n",
        "中文输出与 emoji 混排：构建完成 ✓\r\n",
        "\u{2500}\u{2500}\u{2500}\u{2502} status \u{2502}\u{2500}\u{2500}\r\n",
        "    Finished `release` profile [optimized] target(s)\r\n",
        "\x1b[2K\x1b[1G\x1b[38;5;245m> \x1b[0m",
    ];
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    while out.len() < len {
        out.extend_from_slice(pieces[i % pieces.len()].as_bytes());
        i += 1;
    }
    out.truncate(len);
    out
}

/// Deterministic ~`len`-byte Markdown report mixing English, CJK and code blocks.
fn utf8_report(len: usize) -> String {
    let pieces: [&str; 4] = [
        "## 结论\n- 真机验证通过，所有用例全绿。\n",
        "- `cargo test -p tmated --lib` passed: 407 tests, 0 failed.\n",
        "```rust\nfn main() { println!(\"hello, 世界\"); }\n```\n",
        "| 指标 | 数值 |\n|---|---|\n| p99 | 1.2 ms |\n",
    ];
    let mut out = String::with_capacity(len + 64);
    let mut i = 0;
    while out.len() < len {
        out.push_str(pieces[i % pieces.len()]);
        i += 1;
    }
    out
}

fn sample_pane(i: usize) -> PaneRecord {
    serde_json::from_value(serde_json::json!({
        "id": format!("pane-{i:032x}"),
        "title": format!("copilot · feature {i}"),
        "workspace_id": format!("ws-{:032x}", i / 4),
        "workspace_name": "teammate",
        "workspace_num": i / 4 + 1,
        "tab_num": i % 4 + 1,
        "pane_num": 1,
        "server_id": "local",
        "working_dir": format!("C:\\Users\\dev\\code\\teammate-{i}"),
        "runtime": "copilot_cli",
        "agent_label": "Copilot",
        "status": "running",
        "runner_id": format!("runner-{i:016x}"),
        "runner_socket": format!("\\\\.\\pipe\\tmate-runner-{i:016x}"),
        "created_at": "2027-01-01T00:00:00Z",
        "updated_at": "2027-01-01T00:00:00Z",
        "version": 42,
        "detected_agent": "Copilot",
        "runner_version": "0.5.0",
        "runner_pid": 12345,
    }))
    .expect("pane")
}

fn sample_workspace(i: usize) -> WorkspaceRecord {
    serde_json::from_value(serde_json::json!({
        "id": format!("ws-{i:032x}"),
        "workspace_num": i + 1,
        "name": format!("teammate-{i}"),
        "primary_server_id": "local",
        "root_path": format!("C:\\Users\\dev\\code\\teammate-{i}"),
        "lead_pane_id": format!("pane-{:032x}", i * 4),
        "root_files": ["Cargo.toml", "README.md", "AGENTS.md"],
        "updated_at": "2027-01-01T00:00:00Z",
    }))
    .expect("workspace")
}

fn main() {
    let json_out = std::env::args().any(|a| a == "--json");
    let mut rows = Vec::new();

    // 1. Small control RPC: GetStatus request and a single-pane reply.
    let req = ClientEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request_id: "req-0000000000000001".into(),
        idempotency_key: None,
        request: ClientRequest::GetStatus,
    };
    encode_decode_rows(&mut rows, "small_rpc_request", 0, &req, 20_000);
    let resp = ClientResponse::Pane(Box::new(sample_pane(1)));
    encode_decode_rows(&mut rows, "small_rpc_response", 0, &resp, 20_000);

    // 2. 4 KiB PTY burst: L1 WriteTerminal in, L2 runner Output, L1 PaneOutput push.
    let burst = pty_burst(4096);
    let write = ClientEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request_id: "req-0000000000000002".into(),
        idempotency_key: None,
        request: ClientRequest::WriteTerminal {
            pane_id: "pane-0001".into(),
            data: burst.clone(),
        },
    };
    encode_decode_rows(&mut rows, "pty4k_l1_write_terminal", 4096, &write, 5_000);
    let l2 = RunnerResponse::Output {
        next_offset: 1 << 20,
        data: burst.clone(),
        exited: false,
        exit_code: None,
        working_dir: None,
        detected_agent: None,
        detected_agent_checked: false,
        last_command_exit_code: None,
        total_history_lines: None,
        history_oldest_seq: None,
        history_generation: None,
    };
    encode_decode_rows(&mut rows, "pty4k_l2_runner_output", 4096, &l2, 5_000);
    let chunk = TerminalChunk {
        pane_id: "pane-0001".into(),
        next_offset: 1 << 20,
        data: burst.clone(),
        exited: false,
        exit_code: None,
        last_command_exit_code: None,
        total_history_lines: None,
        history_oldest_seq: None,
        history_generation: None,
    };
    let push = ClientResponse::PaneOutput(chunk.clone());
    encode_decode_rows(&mut rows, "pty4k_l1_pane_output", 4096, &push, 5_000);

    // 3. Large UTF-8 report: 64 KiB Team post.
    let report = utf8_report(64 * 1024);
    let report_len = report.len();
    let post = ClientEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request_id: "req-0000000000000003".into(),
        idempotency_key: Some("idem-0000000000000003".into()),
        request: ClientRequest::SendTeamMessage {
            team_id: "team-3065f20cfb4a".into(),
            body: report,
            mentions: Vec::new(),
            author: None,
            reply_to_message_id: None,
            hop_depth: 0,
            intent: None,
            reply_to_dispatch_id: None,
        },
    };
    encode_decode_rows(&mut rows, "utf8_64k_team_post", report_len, &post, 2_000);

    // 4. Snapshot fan-out: core snapshot (64 panes, 16 workspaces), plus one event
    //    serialized once per subscriber (v0.5.0 `write_frame` per subscriber task).
    let panes = ClientResponse::Panes((0..64).map(sample_pane).collect());
    encode_decode_rows(&mut rows, "snapshot_panes_64", 0, &panes, 2_000);
    let workspaces = ClientResponse::Workspaces((0..16).map(sample_workspace).collect());
    encode_decode_rows(&mut rows, "snapshot_workspaces_16", 0, &workspaces, 2_000);
    let event = ClientResponse::Event(DaemonEvent {
        seq: 123_456,
        timestamp: chrono::DateTime::parse_from_rfc3339("2027-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
        event_type: "pane.updated".into(),
        entity_id: "pane-0001".into(),
        summary: "pane status changed".into(),
        payload: serde_json::to_value(sample_pane(1)).unwrap(),
    });
    for subscribers in [1usize, 4, 8] {
        let name: &'static str = match subscribers {
            1 => "event_fanout_x1",
            4 => "event_fanout_x4",
            _ => "event_fanout_x8",
        };
        let frame = encode_frame(&event);
        let mut bufs = vec![Vec::new(); subscribers];
        let (allocs, alloc_bytes, p50, p99) = measure(5_000, || {
            for buf in bufs.iter_mut() {
                encode_into(buf, std::hint::black_box(&event));
                std::hint::black_box(&buf);
            }
        });
        rows.push(Row {
            scenario: name,
            step: "encode_all",
            logical_bytes: 0,
            wire_bytes: frame.len() * subscribers,
            allocs,
            alloc_bytes,
            p50_us: p50,
            p99_us: p99,
        });
    }

    // 5. Three-node forwarding: A -> B -> C for a 4 KiB WriteTerminal, and the 4 KiB
    //    PaneOutput reply C -> B -> A. Each relay hop decodes and re-encodes.
    let fwd_req = MeshFrame::ForwardRequest {
        origin_node_id: "node-aaaaaaaaaaaaaaaa".into(),
        request: Box::new(write.request.clone()),
    };
    let fwd_resp = MeshFrame::ForwardResponse {
        response: Box::new(ClientResponse::Terminal(chunk)),
    };
    for (name, value) in [
        ("mesh3_forward_request_4k", &fwd_req),
        ("mesh3_forward_response_4k", &fwd_resp),
    ] {
        let frame = encode_frame(value);
        let (mut f0, mut f1) = (Vec::new(), Vec::new());
        let (allocs, alloc_bytes, p50, p99) = measure(5_000, || {
            encode_into(&mut f0, std::hint::black_box(value));
            let at_b: MeshFrame = decode_frame(&f0);
            encode_into(&mut f1, &at_b);
            std::hint::black_box(decode_frame::<MeshFrame>(&f1));
        });
        rows.push(Row {
            scenario: name,
            step: "end_to_end_2_hops",
            logical_bytes: 4096,
            wire_bytes: frame.len() * 2,
            allocs,
            alloc_bytes,
            p50_us: p50,
            p99_us: p99,
        });
    }

    if json_out {
        let arr: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "scenario": r.scenario, "step": r.step,
                    "logical_bytes": r.logical_bytes, "wire_bytes": r.wire_bytes,
                    "allocs": r.allocs, "alloc_bytes": r.alloc_bytes,
                    "p50_us": r.p50_us, "p99_us": r.p99_us,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&arr).unwrap());
    } else {
        println!("| Scenario | Step | Logical B | Wire B | Allocs | Alloc B | p50 µs | p99 µs |");
        println!("|---|---|---:|---:|---:|---:|---:|---:|");
        for r in &rows {
            println!(
                "| {} | {} | {} | {} | {} | {} | {:.2} | {:.2} |",
                r.scenario,
                r.step,
                r.logical_bytes,
                r.wire_bytes,
                r.allocs,
                r.alloc_bytes,
                r.p50_us,
                r.p99_us
            );
        }
    }
}
