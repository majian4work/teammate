//! Cross-epoch first frame on a live stream (`docs/design/EPOCH2.md` §8, §11 E2-05).
//!
//! The accepting side answers a Foreign or invalid first frame exactly once with the
//! Epoch-1-readable rejection and closes; the dialing side sends its Hello once and turns
//! an Epoch 1 reply into a terminal refusal with the only allowed recovery. Both stay
//! bounded in time and bytes for any input. Real Epoch 1 binaries are exercised in
//! `apps/daemon/tests/cross_epoch.rs`.

use std::path::Path;
use std::time::{Duration, Instant};

use tmate_protocol::epoch2::cross_epoch::{
    self, FIRST_FRAME_DEADLINE, FirstFrameError, Recovery, Role,
};
use tmate_protocol::epoch2::frame::Layer;
use tmate_protocol::epoch2::hello::{
    self, ForeignReason, HELLO_MAX_LEN, HelloError, HelloMessage, HelloPath, IpcHello, IpcHelloAck,
    MeshHello, MeshHelloAck, Offer, RunnerHello, RunnerHelloAck,
};
use tmate_protocol::l0::L0Response;
use tmate_protocol::{ClientRequest, MeshFrame, RunnerResponse};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

const VERSION: &str = "0.6.0";
const SHORT: Duration = Duration::from_millis(200);

fn l0_snapshot(name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("snapshots/l0")
            .join(name),
    )
    .unwrap()
}

fn framed(payload: &[u8]) -> Vec<u8> {
    let mut out = (payload.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(payload);
    out
}

fn offer(business: Layer) -> Offer {
    Offer::first(VERSION, &[Layer::L0, business])
}

/// Everything the acceptor wrote until it closed, or until the test timed out.
async fn drain(peer: &mut DuplexStream) -> Vec<u8> {
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), peer.read_to_end(&mut out))
        .await
        .expect("acceptor must close the stream")
        .unwrap();
    out
}

/// Runs the acceptor for `T` against a peer that sent `input` and then stopped writing.
async fn accept<T: HelloMessage + std::fmt::Debug + Send + 'static>(
    input: Vec<u8>,
    close_after: bool,
) -> (Result<T, FirstFrameError>, Vec<u8>) {
    let (mut ours, mut peer) = duplex(256 * 1024);
    peer.write_all(&input).await.unwrap();
    if close_after {
        peer.shutdown().await.unwrap();
    }
    let acceptor = tokio::spawn(async move {
        cross_epoch::accept_first_frame::<T, _>(&mut ours, VERSION, SHORT).await
    });
    let reply = drain(&mut peer).await;
    (acceptor.await.unwrap(), reply)
}

/// The reply is exactly one rejection frame, readable by the Epoch 1 reader for `path`.
fn assert_one_epoch1_rejection(path: HelloPath, reply: &[u8], expect_message: &str) {
    let payload = hello::read_hello(&mut &reply[..]).expect("one length-prefixed frame");
    assert_eq!(
        reply.len(),
        4 + payload.len(),
        "exactly one frame, then close"
    );
    let json = std::str::from_utf8(&payload).unwrap();
    let message = match path {
        HelloPath::Ipc => match serde_json::from_str::<L0Response>(json).unwrap() {
            L0Response::Unsupported { message } => message,
            other => panic!("Epoch 1 read {other:?}"),
        },
        HelloPath::Mesh => match serde_json::from_str::<MeshFrame>(json).unwrap() {
            MeshFrame::Unsupported { message } => message,
            other => panic!("Epoch 1 read {other:?}"),
        },
        HelloPath::Runner => match serde_json::from_str::<RunnerResponse>(json).unwrap() {
            RunnerResponse::Unsupported { message } => message,
            other => panic!("Epoch 1 read {other:?}"),
        },
    };
    assert_eq!(message, expect_message);
}

fn refusal(err: &FirstFrameError) -> &cross_epoch::Refusal {
    err.refusal()
        .unwrap_or_else(|| panic!("expected a Foreign refusal, got {err:?}"))
}

// ---------------------------------------------------------------------------------------
// Accepting side
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn epoch1_first_frames_are_refused_once_per_path() {
    let request = serde_json::to_vec(&ClientRequest::GetStatus).unwrap();
    let cases: Vec<(HelloPath, Vec<u8>, u32, ForeignReason, Recovery)> = vec![
        (
            HelloPath::Ipc,
            l0_snapshot("ipc_control_hello.json"),
            1,
            ForeignReason::EpochMismatch,
            Recovery::RejectedDialer,
        ),
        (
            HelloPath::Ipc,
            request,
            0,
            ForeignReason::MissingEpoch,
            Recovery::RejectedDialer,
        ),
        (
            HelloPath::Mesh,
            l0_snapshot("mesh_hello.json"),
            1,
            ForeignReason::EpochMismatch,
            Recovery::ReinstallViaSsh,
        ),
        (
            HelloPath::Runner,
            l0_snapshot("runner_hello.json"),
            1,
            ForeignReason::EpochMismatch,
            Recovery::RejectedDialer,
        ),
    ];
    for (path, payload, epoch, reason, recovery) in cases {
        let input = framed(&payload);
        let (err, reply) = match path {
            HelloPath::Ipc => {
                let (r, reply) = accept::<IpcHello>(input, false).await;
                (r.unwrap_err(), reply)
            }
            HelloPath::Mesh => {
                let (r, reply) = accept::<MeshHello>(input, false).await;
                (r.unwrap_err(), reply)
            }
            HelloPath::Runner => {
                let (r, reply) = accept::<RunnerHello>(input, false).await;
                (r.unwrap_err(), reply)
            }
        };
        let refused = refusal(&err);
        assert_eq!(
            (
                refused.path,
                refused.role,
                refused.peer.epoch,
                refused.peer.reason,
                refused.recovery
            ),
            (path, Role::Acceptor, epoch, reason, recovery),
            "{path:?}"
        );
        assert!(!err.is_retryable());
        assert_one_epoch1_rejection(path, &reply, &hello::foreign_message(VERSION));
    }
}

#[tokio::test]
async fn a_valid_epoch2_hello_is_accepted_without_writing() {
    let hello_msg = IpcHello::new(7, offer(Layer::L1));
    let (ours, mut peer) = duplex(64 * 1024);
    peer.write_all(&hello::encode_hello(&hello_msg).unwrap())
        .await
        .unwrap();
    let mut ours = ours;
    let got = cross_epoch::accept_first_frame::<IpcHello, _>(&mut ours, VERSION, SHORT)
        .await
        .unwrap();
    assert_eq!(got, hello_msg);
    drop(ours);
    assert!(
        drain(&mut peer).await.is_empty(),
        "nothing written on success"
    );
}

#[tokio::test]
async fn an_invalid_epoch2_hello_is_rejected_once_but_is_not_foreign() {
    let mut value = serde_json::to_value(IpcHello::new(7, offer(Layer::L1))).unwrap();
    value["plane"] = "l9".into();
    let (result, reply) =
        accept::<IpcHello>(framed(&serde_json::to_vec(&value).unwrap()), false).await;
    let err = result.unwrap_err();
    assert!(
        matches!(err, FirstFrameError::Hello(HelloError::Invalid { .. })),
        "{err:?}"
    );
    assert!(err.refusal().is_none());
    let payload = hello::read_hello(&mut &reply[..]).unwrap();
    assert_eq!(reply.len(), 4 + payload.len());
    assert!(matches!(
        serde_json::from_slice::<L0Response>(&payload).unwrap(),
        L0Response::Unsupported { .. }
    ));
}

#[tokio::test]
async fn malformed_first_frames_are_foreign_or_a_silent_bounded_close() {
    let huge = (HELLO_MAX_LEN + 1).to_be_bytes().to_vec();
    let cases: Vec<(&str, Vec<u8>, Option<ForeignReason>)> = vec![
        ("empty", vec![], None),
        ("truncated length", vec![0, 0], None),
        ("truncated payload", vec![0, 0, 0, 9, b'{'], None),
        (
            "zero length",
            vec![0, 0, 0, 0],
            Some(ForeignReason::InvalidLength),
        ),
        ("oversized length", huge, Some(ForeignReason::InvalidLength)),
        (
            "max u32 length",
            u32::MAX.to_be_bytes().to_vec(),
            Some(ForeignReason::InvalidLength),
        ),
        (
            "non-JSON",
            framed(b"\xff\xfe not json"),
            Some(ForeignReason::NotJson),
        ),
        (
            "HTTP probe",
            b"GET / HTTP/1.1\r\n\r\n".to_vec(),
            Some(ForeignReason::InvalidLength),
        ),
        (
            "JSON without epoch",
            framed(br#"{"plane":"l0","request":{"type":"control_hello"}}"#),
            Some(ForeignReason::MissingEpoch),
        ),
    ];
    for (name, input, expect) in cases {
        let started = Instant::now();
        let (result, reply) = accept::<IpcHello>(input, true).await;
        let err = result.unwrap_err();
        match expect {
            Some(reason) => {
                assert_eq!(refusal(&err).peer.reason, reason, "{name}");
                assert_one_epoch1_rejection(
                    HelloPath::Ipc,
                    &reply,
                    &hello::foreign_message(VERSION),
                );
            }
            None => {
                assert!(
                    matches!(err, FirstFrameError::Hello(HelloError::Truncated { .. })),
                    "{name}: {err:?}"
                );
                assert!(err.is_retryable(), "{name}");
                assert!(reply.is_empty(), "{name}: a truncated frame gets no reply");
            }
        }
        assert!(started.elapsed() < Duration::from_secs(2), "{name}");
    }
}

#[tokio::test]
async fn a_silent_peer_times_out_without_a_reply() {
    let (mut ours, mut peer) = duplex(1024);
    let started = Instant::now();
    let err = cross_epoch::accept_first_frame::<MeshHello, _>(&mut ours, VERSION, SHORT)
        .await
        .unwrap_err();
    assert!(
        matches!(err, FirstFrameError::Timeout(d) if d == SHORT),
        "{err:?}"
    );
    assert!(err.is_retryable());
    assert!(started.elapsed() < SHORT + Duration::from_secs(1));
    drop(ours);
    assert!(drain(&mut peer).await.is_empty());
}

/// Reading, the rejection write, the shutdown and the linger share one budget from the
/// call: no phase starts a fresh deadline, even against a peer that never reads or closes.
#[tokio::test]
async fn the_first_frame_deadline_is_one_total_budget() {
    const D: Duration = Duration::from_millis(500);
    let margin = Duration::from_millis(120);
    let foreign = framed(&l0_snapshot("ipc_control_hello.json"));

    // Silent peer that stays open: no linger after the read ran out of time.
    let (mut ours, _peer) = duplex(1024);
    let started = Instant::now();
    let err = cross_epoch::accept_first_frame::<IpcHello, _>(&mut ours, VERSION, D)
        .await
        .unwrap_err();
    assert!(matches!(err, FirstFrameError::Timeout(_)), "{err:?}");
    assert!(
        started.elapsed() < D + margin,
        "silent: {:?}",
        started.elapsed()
    );

    // A Foreign Hello arriving just before the deadline from a peer that stays open: the
    // linger stops at the deadline instead of running its full length.
    let (mut ours, mut peer) = duplex(64 * 1024);
    let input = foreign.clone();
    let feeder = tokio::spawn(async move {
        tokio::time::sleep(D - Duration::from_millis(60)).await;
        peer.write_all(&input).await.unwrap();
        peer
    });
    let started = Instant::now();
    let err = cross_epoch::accept_first_frame::<IpcHello, _>(&mut ours, VERSION, D)
        .await
        .unwrap_err();
    assert!(
        started.elapsed() < D + margin,
        "late: {:?}",
        started.elapsed()
    );
    refusal(&err);
    let mut peer = feeder.await.unwrap();
    drop(ours);
    assert_one_epoch1_rejection(
        HelloPath::Ipc,
        &drain(&mut peer).await,
        &hello::foreign_message(VERSION),
    );

    // A peer that never reads: the blocked rejection write only gets what is left.
    let (mut ours, peer) = duplex(8);
    let (_peer_read, mut peer_write) = tokio::io::split(peer);
    let feeder = tokio::spawn(async move {
        peer_write.write_all(&foreign).await.unwrap();
        peer_write
    });
    let started = Instant::now();
    let err = cross_epoch::accept_first_frame::<IpcHello, _>(&mut ours, VERSION, D)
        .await
        .unwrap_err();
    assert!(
        started.elapsed() < D + margin,
        "unread: {:?}",
        started.elapsed()
    );
    refusal(&err);
    drop(feeder.await.unwrap());

    // Both at once: the Foreign Hello lands just before the deadline and the peer never
    // reads, so the blocked rejection write gets only the little budget left, never a
    // fresh one. The bound stays well below the `2 * D - LATE` a restarted budget takes.
    const LATE: Duration = Duration::from_millis(100);
    let slack = Duration::from_millis(250);
    let (mut ours, peer) = duplex(8);
    let (_peer_read, mut peer_write) = tokio::io::split(peer);
    let input = framed(&l0_snapshot("ipc_control_hello.json"));
    let feeder = tokio::spawn(async move {
        tokio::time::sleep(D - LATE).await;
        peer_write.write_all(&input).await.unwrap();
        peer_write
    });
    let started = Instant::now();
    let err = cross_epoch::accept_first_frame::<IpcHello, _>(&mut ours, VERSION, D)
        .await
        .unwrap_err();
    let elapsed = started.elapsed();
    refusal(&err);
    assert!(elapsed >= D - LATE, "the Hello was not late: {elapsed:?}");
    assert!(
        elapsed < D + slack && D + slack < 2 * D - LATE,
        "late and unread: {elapsed:?}"
    );
    drop(feeder.await.unwrap());
}

#[tokio::test]
async fn a_peer_that_keeps_sending_is_read_only_up_to_the_limits() {
    // An Epoch 1 client streaming a 16 MiB request: the acceptor reads at most the Hello
    // limit plus the bounded linger, answers once and closes.
    for prefix in [HELLO_MAX_LEN, 16 * 1024 * 1024] {
        let (mut ours, peer) = duplex(4096);
        let (mut peer_read, mut peer_write) = tokio::io::split(peer);
        let writer = tokio::spawn(async move {
            let mut sent = 0usize;
            if peer_write.write_all(&prefix.to_be_bytes()).await.is_err() {
                return sent;
            }
            let chunk = [b'x'; 4096];
            while sent < 32 * 1024 * 1024 {
                if peer_write.write_all(&chunk).await.is_err() {
                    break;
                }
                sent += chunk.len();
            }
            sent
        });
        let reader = tokio::spawn(async move {
            let mut reply = Vec::new();
            let _ = peer_read.read_to_end(&mut reply).await;
            reply
        });
        let started = Instant::now();
        let err = cross_epoch::accept_first_frame::<IpcHello, _>(&mut ours, VERSION, SHORT)
            .await
            .unwrap_err();
        drop(ours);
        let sent = tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("writer unblocks once the acceptor closes")
            .unwrap();
        let reply = reader.await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(3), "{prefix}");
        // Payload (if the length was valid) + linger + the pipe buffer.
        let bound = 2 * HELLO_MAX_LEN as usize + 2 * 4096;
        assert!(sent <= bound, "{prefix}: peer wrote {sent} > {bound}");
        if prefix > HELLO_MAX_LEN {
            assert_eq!(refusal(&err).peer.reason, ForeignReason::InvalidLength);
        } else {
            assert_eq!(refusal(&err).peer.reason, ForeignReason::NotJson);
        }
        assert_one_epoch1_rejection(HelloPath::Ipc, &reply, &hello::foreign_message(VERSION));
    }
}

#[tokio::test]
async fn fuzzed_first_frames_never_panic_hang_or_reply_twice() {
    let seeds = [
        l0_snapshot("ipc_control_hello.json"),
        l0_snapshot("mesh_hello.json"),
        l0_snapshot("runner_hello.json"),
        serde_json::to_vec(&IpcHello::new(1, offer(Layer::L1))).unwrap(),
        serde_json::to_vec(&MeshHello::new("node-a", "127.0.0.1:1", offer(Layer::L3))).unwrap(),
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for round in 0..300 {
        let seed = &seeds[round % seeds.len()];
        let mut payload = seed.clone();
        for _ in 0..(next() % 6) {
            let at = (next() as usize) % payload.len().max(1);
            match next() % 3 {
                0 if !payload.is_empty() => payload[at] = next() as u8,
                1 => payload.insert(at.min(payload.len()), next() as u8),
                _ => payload.truncate(at),
            }
        }
        let mut input = framed(&payload);
        if next() % 5 == 0 {
            let cut = (next() as usize) % input.len().max(1);
            input.truncate(cut);
        }
        if input.len() >= 4 && next() % 7 == 0 {
            input[..4].copy_from_slice(&(next() as u32).to_be_bytes());
        }
        let (result, reply) = accept::<MeshHello>(input, true).await;
        if let Err(err) = result {
            if reply.is_empty() {
                continue;
            }
            let payload = hello::read_hello(&mut &reply[..]).expect("a whole frame");
            assert_eq!(reply.len(), 4 + payload.len(), "round {round}: one frame");
            assert!(
                matches!(
                    serde_json::from_slice::<MeshFrame>(&payload).unwrap(),
                    MeshFrame::Unsupported { .. }
                ),
                "round {round}: {err:?}"
            );
        } else {
            assert!(reply.is_empty(), "round {round}");
        }
    }
}

// ---------------------------------------------------------------------------------------
// Dialing side
// ---------------------------------------------------------------------------------------

/// Dials with `hello`, answers with `reply` (or nothing) and returns the dial result plus
/// everything the dialer wrote.
async fn dial<A: HelloMessage + Send + 'static, M: serde::Serialize + Send + Sync + 'static>(
    hello_msg: M,
    reply: Option<Vec<u8>>,
    close: bool,
) -> (Result<A, FirstFrameError>, Vec<u8>) {
    let (mut ours, peer) = duplex(256 * 1024);
    let (mut peer_read, mut peer_write) = tokio::io::split(peer);
    let dialer = tokio::spawn(async move {
        let result = cross_epoch::dial_first_frame::<A, _, _>(&mut ours, &hello_msg, SHORT).await;
        drop(ours);
        result
    });
    let first = hello::read_hello(&mut {
        let mut prefix = [0u8; 4];
        peer_read.read_exact(&mut prefix).await.unwrap();
        let len = u32::from_be_bytes(prefix) as usize;
        let mut buf = prefix.to_vec();
        buf.resize(4 + len, 0);
        peer_read.read_exact(&mut buf[4..]).await.unwrap();
        std::io::Cursor::new(buf)
    })
    .unwrap();
    if let Some(reply) = reply {
        peer_write.write_all(&framed(&reply)).await.unwrap();
    }
    if close {
        peer_write.shutdown().await.unwrap();
    }
    let result = dialer.await.unwrap();
    let mut rest = Vec::new();
    peer_read.read_to_end(&mut rest).await.unwrap();
    let mut written = framed(&first);
    written.extend_from_slice(&rest);
    (result, written)
}

#[tokio::test]
async fn epoch1_replies_are_a_terminal_refusal_with_the_path_recovery() {
    let ipc = || IpcHello::new(9, offer(Layer::L1));
    let mesh = || MeshHello::new("node-a", "127.0.0.1:1", offer(Layer::L3));
    let runner = || RunnerHello::new(offer(Layer::L2));
    let reject = serde_json::to_vec(&MeshFrame::Reject {
        reason: "not paired".into(),
    })
    .unwrap();

    type Case = (
        &'static str,
        Result<(), FirstFrameError>,
        Vec<u8>,
        HelloPath,
        u32,
        Option<&'static str>,
        Recovery,
    );
    let mut cases: Vec<Case> = Vec::new();
    for (name, reply, epoch, version) in [
        (
            "ipc_control_hello_ack.json",
            l0_snapshot("ipc_control_hello_ack.json"),
            1,
            Some("0.4.0"),
        ),
        (
            "ipc_control_unsupported.json",
            l0_snapshot("ipc_control_unsupported.json"),
            0,
            None,
        ),
    ] {
        let (result, written) = dial::<IpcHelloAck, _>(ipc(), Some(reply), false).await;
        cases.push((
            name,
            result.map(drop),
            written,
            HelloPath::Ipc,
            epoch,
            version,
            Recovery::IncompatibleDaemon,
        ));
    }
    for (name, reply, epoch, version) in [
        (
            "mesh_hello_ack.json",
            l0_snapshot("mesh_hello_ack.json"),
            1,
            Some("0.4.0"),
        ),
        (
            "mesh_unsupported.json",
            l0_snapshot("mesh_unsupported.json"),
            0,
            None,
        ),
        ("mesh reject", reject, 0, None),
    ] {
        let (result, written) = dial::<MeshHelloAck, _>(mesh(), Some(reply), false).await;
        cases.push((
            name,
            result.map(drop),
            written,
            HelloPath::Mesh,
            epoch,
            version,
            Recovery::ReinstallViaSsh,
        ));
    }
    for (name, reply, epoch, version) in [
        (
            "runner_hello_ack.json",
            l0_snapshot("runner_hello_ack.json"),
            1,
            Some("0.4.0"),
        ),
        (
            "runner_error.json",
            l0_snapshot("runner_error.json"),
            0,
            None,
        ),
    ] {
        let (result, written) = dial::<RunnerHelloAck, _>(runner(), Some(reply), false).await;
        cases.push((
            name,
            result.map(drop),
            written,
            HelloPath::Runner,
            epoch,
            version,
            Recovery::IsolateRunner,
        ));
    }

    for (name, result, written, path, epoch, version, recovery) in cases {
        let err = result.unwrap_err();
        let refused = refusal(&err);
        assert_eq!(
            (
                refused.path,
                refused.role,
                refused.peer.epoch,
                refused.peer.app_version.as_deref(),
                refused.recovery
            ),
            (path, Role::Dialer, epoch, version, recovery),
            "{name}"
        );
        assert!(!err.is_retryable(), "{name}");
        assert_eq!(err.code(), "foreign", "{name}");
        // The Hello went out exactly once; nothing follows it.
        let hello_payload = hello::read_hello(&mut &written[..]).unwrap();
        assert_eq!(
            written.len(),
            4 + hello_payload.len(),
            "{name}: one Hello, no retry"
        );
    }
}

#[tokio::test]
async fn an_epoch2_rejection_or_transport_failure_is_not_foreign() {
    let rejection = hello::rejection(HelloPath::Mesh, VERSION, "no");
    let (result, _) = dial::<MeshHelloAck, _>(
        MeshHello::new("node-a", "127.0.0.1:1", offer(Layer::L3)),
        Some(serde_json::to_vec(&rejection).unwrap()),
        false,
    )
    .await;
    let err = result.unwrap_err();
    assert!(
        matches!(&err, FirstFrameError::Hello(HelloError::Rejected { message }) if message == "no"),
        "{err:?}"
    );
    assert!(!err.is_retryable());

    let (result, _) = dial::<IpcHelloAck, _>(IpcHello::new(9, offer(Layer::L1)), None, true).await;
    let err = result.unwrap_err();
    assert!(
        matches!(err, FirstFrameError::Hello(HelloError::Truncated { .. })),
        "{err:?}"
    );
    assert!(err.is_retryable() && err.refusal().is_none());

    let started = Instant::now();
    let (result, _) =
        dial::<RunnerHelloAck, _>(RunnerHello::new(offer(Layer::L2)), None, false).await;
    let err = result.unwrap_err();
    assert!(matches!(err, FirstFrameError::Timeout(_)), "{err:?}");
    assert!(err.is_retryable());
    assert!(started.elapsed() < SHORT + Duration::from_secs(1));
}

#[tokio::test]
async fn epoch2_acceptor_and_dialer_complete_the_hello() {
    let (mut a, mut b) = duplex(64 * 1024);
    let local = offer(Layer::L1);
    let acceptor = tokio::spawn(async move {
        let got =
            cross_epoch::accept_first_frame::<IpcHello, _>(&mut a, VERSION, FIRST_FRAME_DEADLINE)
                .await
                .unwrap();
        let session =
            hello::negotiate(HelloPath::Ipc, &offer(Layer::L1), &got.request.offer).unwrap();
        let ack = IpcHelloAck::new(1, "node-b", offer(Layer::L1), session);
        a.write_all(&hello::encode_hello(&ack).unwrap())
            .await
            .unwrap();
        got
    });
    let ack = cross_epoch::dial_first_frame::<IpcHelloAck, _, _>(
        &mut b,
        &IpcHello::new(2, local),
        FIRST_FRAME_DEADLINE,
    )
    .await
    .unwrap();
    assert_eq!(acceptor.await.unwrap().request.pid, 2);
    assert_eq!(ack.node_id, "node-b");
}

#[test]
fn recovery_is_fixed_per_path_and_role() {
    use HelloPath::*;
    use Recovery::*;
    for (path, role, recovery, code) in [
        (Ipc, Role::Dialer, IncompatibleDaemon, "incompatible_daemon"),
        (Ipc, Role::Acceptor, RejectedDialer, "rejected_dialer"),
        (Mesh, Role::Dialer, ReinstallViaSsh, "reinstall_via_ssh"),
        (Mesh, Role::Acceptor, ReinstallViaSsh, "reinstall_via_ssh"),
        (Runner, Role::Dialer, IsolateRunner, "isolate_runner"),
        (Runner, Role::Acceptor, RejectedDialer, "rejected_dialer"),
    ] {
        let got = Recovery::for_peer(path, role);
        assert_eq!((got, got.code()), (recovery, code), "{path:?} {role:?}");
    }
}

/// An Epoch 1 peer that kept writing after its first frame must still read the rejection:
/// closing a TCP socket with unread input sends RST. Windows discards the peer's receive
/// buffer on RST, so only the linger keeps this green there; Linux delivers it regardless.
#[tokio::test]
async fn the_rejection_survives_unread_input_over_tcp() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        cross_epoch::accept_first_frame::<MeshHello, _>(&mut stream, VERSION, SHORT).await
    });

    let mut peer = tokio::net::TcpStream::connect(addr).await.unwrap();
    let hello = l0_snapshot("mesh_hello.json");
    let mut input = framed(&hello);
    input.extend(framed(&vec![b' '; 16 * 1024]));
    peer.write_all(&input).await.unwrap();
    // Let the acceptor answer and close before this side reads anything.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut reply = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), peer.read_to_end(&mut reply))
        .await
        .unwrap()
        .expect("rejection, not a reset");
    assert_one_epoch1_rejection(HelloPath::Mesh, &reply, &hello::foreign_message(VERSION));
    refusal(&acceptor.await.unwrap().unwrap_err());
}
