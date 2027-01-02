//! Epoch 2 L0 Hello/Ack and layered frame codec (`docs/design/EPOCH2.md` §2, §8, §11 E2-03).
//!
//! 1. Golden JSON for every Hello/Ack and Foreign rejection per path, each also decoded by
//!    the Epoch 1 reader types so an Epoch 1 peer reaches its epoch check.
//! 2. First-frame classification: Epoch 1 frames, non-JSON, no epoch, bad lengths.
//! 3. Negotiation: highest common version, control-only, limits, capabilities.
//! 4. Frame codec: golden bytes, split/partial input, oversize/truncated/malformed frames,
//!    limits checked before allocation, zero-copy slices.
//! 5. A deterministic fuzz corpus for both the first frame and the frame decoder.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use bytes::{BufMut, BytesMut};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tmate_protocol::epoch2::frame::{
    self, Frame, FrameDecoder, FrameError, FrameLimits, Layer, LayerLimits, MAX_FRAME_LEN,
    MAX_HEADER_LEN, PREFIX_LEN, ReadFrameError,
};
use tmate_protocol::epoch2::hello::{
    self, BUSINESS_MIN_FRAME_LEN, BUSINESS_MIN_HEADER_LEN, BuildIdentity, ForeignReason,
    HELLO_MAX_LEN, HelloError, HelloMessage, HelloPath, IpcHello, IpcHelloAck, L0_MIN_FRAME_LEN,
    L0_MIN_HEADER_LEN, LayerOffer, MeshHello, MeshHelloAck, Offer, RunnerHello, RunnerHelloAck,
    Session,
};
use tmate_protocol::epoch2::l1;
use tmate_protocol::l0::{L0Envelope, L0Request, L0Response};
use tmate_protocol::{ClientRequest, MeshFrame, RunnerRequest, RunnerResponse};

const HINT: &str = "Epoch 2 L0 Hello shapes are frozen (EPOCH2.md §8): only add optional \
    #[serde(default)] fields, and update snapshots intentionally with UPDATE_EPOCH2_SNAPSHOTS=1";

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn snapshot_path(name: &str) -> PathBuf {
    crate_dir().join("snapshots").join("epoch2").join(name)
}

/// Golden check of the exact pretty JSON. Typed messages keep their struct field order in
/// every build; a `serde_json::Value` must go through [`SortedKeys`] instead, because its
/// object key order follows whether Cargo feature unification enabled
/// `serde_json/preserve_order` (it does under `cargo test --workspace`, not under `-p`).
fn assert_golden_json<T: Serialize>(name: &str, value: &T) -> String {
    let path = snapshot_path(&format!("{name}.json"));
    let actual = format!("{}\n", serde_json::to_string_pretty(value).unwrap());
    if std::env::var("UPDATE_EPOCH2_SNAPSHOTS").as_deref() == Ok("1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing snapshot {}: {e}. {HINT}", path.display()))
        .replace("\r\n", "\n");
    assert_eq!(actual, expected, "snapshot {name}.json changed. {HINT}");
    expected
}

/// Serializes a `serde_json::Value` with every object's keys in sorted order, whatever map
/// type `serde_json::Map` is in this build, so its golden bytes are build-independent.
struct SortedKeys<'a>(&'a serde_json::Value);

impl Serialize for SortedKeys<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self.0 {
            serde_json::Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                let mut out = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    out.serialize_entry(key, &SortedKeys(value))?;
                }
                out.end()
            }
            serde_json::Value::Array(items) => {
                let mut out = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    out.serialize_element(&SortedKeys(item))?;
                }
                out.end()
            }
            scalar => scalar.serialize(serializer),
        }
    }
}

/// Regression guard: `SortedKeys` output never depends on insertion order, so a Value-backed
/// golden passes identically with and without `serde_json/preserve_order`.
#[test]
fn value_goldens_are_independent_of_serde_json_key_order() {
    let reversed: serde_json::Value =
        serde_json::from_str(r#"{"z":1,"b":{"y":[{"k":1,"a":2}],"a":null},"a":"x"}"#).unwrap();
    assert_eq!(
        serde_json::to_string(&SortedKeys(&reversed)).unwrap(),
        r#"{"a":"x","b":{"a":null,"y":[{"a":2,"k":1}]},"z":1}"#
    );
    let mut built = serde_json::Map::new();
    built.insert("message".into(), "m".into());
    built.insert("kind".into(), "unsupported".into());
    let built = serde_json::Value::Object(built);
    assert_eq!(
        serde_json::to_string(&SortedKeys(&built)).unwrap(),
        r#"{"kind":"unsupported","message":"m"}"#
    );
}

fn offer(business: Layer) -> Offer {
    Offer {
        app_version: "0.6.0".into(),
        build: BuildIdentity {
            commit: "0123456789ab".into(),
            target: "x86_64-unknown-linux-gnu".into(),
        },
        layers: vec![LayerOffer::first(Layer::L0), LayerOffer::first(business)],
        capabilities: vec!["delta_push".into()],
    }
}

fn session(path: HelloPath) -> Session {
    let local = offer(path.business_layer());
    hello::negotiate(path, &local, &local).unwrap()
}

/// Decodes `json` with the Epoch 2 type and returns it re-encoded, proving a round trip.
fn roundtrip<T: HelloMessage + PartialEq + std::fmt::Debug>(json: &str, value: &T) {
    let decoded: T = hello::decode_hello(json.as_bytes()).unwrap();
    assert_eq!(&decoded, value);
    let framed = hello::encode_hello(value).unwrap();
    let payload = hello::read_hello(&mut framed.as_slice()).unwrap();
    assert_eq!(hello::decode_hello::<T>(&payload).unwrap(), decoded);
}

fn epoch1<T: DeserializeOwned>(json: &str) -> T {
    serde_json::from_str(json)
        .unwrap_or_else(|e| panic!("Epoch 1 reader cannot parse Epoch 2 frame: {e}\n{json}"))
}

// ---------------------------------------------------------------------------------------
// 1. Golden JSON, readable by Epoch 1
// ---------------------------------------------------------------------------------------

#[test]
fn ipc_hello_and_ack_are_golden_and_reach_the_epoch1_epoch_check() {
    let hello_msg = IpcHello::new(4242, offer(Layer::L1));
    let json = assert_golden_json("ipc_hello", &hello_msg);
    roundtrip(&json, &hello_msg);
    let envelope: L0Envelope = epoch1(&json);
    assert_eq!(envelope.plane, "l0");
    assert_eq!(envelope.epoch, 2);
    assert!(matches!(
        envelope.request,
        L0Request::ControlHello { pid: 4242, .. }
    ));

    let ack = IpcHelloAck::new(
        1717,
        "node-0123abcd",
        offer(Layer::L1),
        session(HelloPath::Ipc),
    );
    let json = assert_golden_json("ipc_hello_ack", &ack);
    roundtrip(&json, &ack);
    match epoch1::<L0Response>(&json) {
        L0Response::ControlHelloAck {
            epoch,
            app_version,
            pid,
            ..
        } => {
            assert_eq!((epoch, app_version.as_str(), pid), (2, "0.6.0", 1717));
        }
        other => panic!("Epoch 1 read {other:?}"),
    }
}

#[test]
fn mesh_hello_and_ack_are_golden_and_reach_the_epoch1_epoch_check() {
    let hello_msg = MeshHello::new("node-0123abcd", "10.0.0.5:7420", offer(Layer::L3));
    let json = assert_golden_json("mesh_hello", &hello_msg);
    roundtrip(&json, &hello_msg);
    assert!(
        !json.contains("join_token"),
        "a cross-epoch probe must never carry a join token"
    );
    match epoch1::<MeshFrame>(&json) {
        MeshFrame::Hello {
            epoch,
            node_id,
            daemon_version,
            join_token,
            ..
        } => {
            assert_eq!(epoch, 2);
            assert_eq!(node_id, "node-0123abcd");
            assert_eq!(daemon_version, "0.6.0");
            assert_eq!(join_token, None);
        }
        other => panic!("Epoch 1 read {other:?}"),
    }

    let ack = MeshHelloAck::new("node-4567efab", offer(Layer::L3), session(HelloPath::Mesh));
    let json = assert_golden_json("mesh_hello_ack", &ack);
    roundtrip(&json, &ack);
    match epoch1::<MeshFrame>(&json) {
        MeshFrame::HelloAck {
            epoch,
            node_id,
            app_version,
            ..
        } => assert_eq!(
            (epoch, node_id.as_str(), app_version.as_str()),
            (2, "node-4567efab", "0.6.0")
        ),
        other => panic!("Epoch 1 read {other:?}"),
    }
}

#[test]
fn runner_hello_and_ack_are_golden_and_reach_the_epoch1_epoch_check() {
    let hello_msg = RunnerHello::new(offer(Layer::L2));
    let json = assert_golden_json("runner_hello", &hello_msg);
    roundtrip(&json, &hello_msg);
    match epoch1::<RunnerRequest>(&json) {
        RunnerRequest::Hello {
            epoch, app_version, ..
        } => assert_eq!((epoch, app_version.as_str()), (2, "0.6.0")),
        other => panic!("Epoch 1 read {other:?}"),
    }

    let ack = RunnerHelloAck::new("runner-7f3a", offer(Layer::L2), session(HelloPath::Runner));
    let json = assert_golden_json("runner_hello_ack", &ack);
    roundtrip(&json, &ack);
    match epoch1::<RunnerResponse>(&json) {
        RunnerResponse::HelloAck {
            epoch,
            runner_id,
            app_version,
            ..
        } => assert_eq!(
            (epoch, runner_id.as_str(), app_version.as_str()),
            (2, "runner-7f3a", "0.6.0")
        ),
        other => panic!("Epoch 1 read {other:?}"),
    }
}

#[test]
fn foreign_rejections_are_golden_and_read_as_epoch1_unsupported() {
    let message = hello::foreign_message("0.6.0");
    for (path, name) in [
        (HelloPath::Ipc, "ipc_foreign_rejection"),
        (HelloPath::Mesh, "mesh_foreign_rejection"),
        (HelloPath::Runner, "runner_foreign_rejection"),
    ] {
        let value = hello::rejection(path, "0.6.0", &message);
        let json = assert_golden_json(name, &SortedKeys(&value));
        let read_message = match path {
            HelloPath::Ipc => match epoch1::<L0Response>(&json) {
                L0Response::Unsupported { message } => message,
                other => panic!("{name}: Epoch 1 read {other:?}"),
            },
            HelloPath::Mesh => match epoch1::<MeshFrame>(&json) {
                MeshFrame::Unsupported { message } => message,
                other => panic!("{name}: Epoch 1 read {other:?}"),
            },
            HelloPath::Runner => match epoch1::<RunnerResponse>(&json) {
                RunnerResponse::Unsupported { message } => message,
                other => panic!("{name}: Epoch 1 read {other:?}"),
            },
        };
        assert_eq!(read_message, message, "{name}");

        // The framed form is what goes on the wire, and an Epoch 2 initiator reads it as
        // a rejection rather than a Foreign peer.
        let frame = hello::rejection_frame(path, "0.6.0", &message);
        let payload = hello::read_hello(&mut frame.as_slice()).unwrap();
        assert_eq!(payload, serde_json::to_vec(&value).unwrap());
        let err = match path {
            HelloPath::Ipc => hello::decode_hello::<IpcHelloAck>(&payload).unwrap_err(),
            HelloPath::Mesh => hello::decode_hello::<MeshHelloAck>(&payload).unwrap_err(),
            HelloPath::Runner => hello::decode_hello::<RunnerHelloAck>(&payload).unwrap_err(),
        };
        assert!(
            matches!(&err, HelloError::Rejected { message: m } if *m == message),
            "{name}: {err:?}"
        );
    }
}

#[test]
fn rejection_frame_clips_long_text_on_char_boundaries() {
    let long = "é".repeat(100_000);
    for path in [HelloPath::Ipc, HelloPath::Mesh, HelloPath::Runner] {
        let frame = hello::rejection_frame(path, &long, &long);
        assert!(frame.len() <= 4 + HELLO_MAX_LEN as usize);
        let payload = hello::read_hello(&mut frame.as_slice()).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        let text = value
            .pointer("/message")
            .or_else(|| value.pointer("/data/message"))
            .and_then(|v| v.as_str())
            .unwrap();
        assert_eq!(text.len(), 1024);
    }
}

// ---------------------------------------------------------------------------------------
// 2. First-frame classification
// ---------------------------------------------------------------------------------------

type Classify = fn(&[u8]) -> (u32, Option<String>, ForeignReason);

fn foreign_of<T: HelloMessage>(payload: &[u8]) -> (u32, Option<String>, ForeignReason) {
    match hello::decode_hello::<T>(payload) {
        Err(HelloError::Foreign(peer)) => (peer.epoch, peer.app_version, peer.reason),
        Err(other) => panic!(
            "expected Foreign for {:?}, got {other:?}",
            String::from_utf8_lossy(payload)
        ),
        Ok(_) => panic!(
            "expected Foreign for {:?}, got a valid hello",
            String::from_utf8_lossy(payload)
        ),
    }
}

fn l0_snapshot(name: &str) -> Vec<u8> {
    std::fs::read(crate_dir().join("snapshots/l0").join(name)).unwrap()
}

#[test]
fn every_epoch1_hello_and_ack_is_foreign_with_its_version() {
    let cases: [(&str, Classify); 6] = [
        ("ipc_control_hello.json", foreign_of::<IpcHello>),
        ("ipc_control_hello_ack.json", foreign_of::<IpcHelloAck>),
        ("mesh_hello.json", foreign_of::<MeshHello>),
        ("mesh_hello_ack.json", foreign_of::<MeshHelloAck>),
        ("runner_hello.json", foreign_of::<RunnerHello>),
        ("runner_hello_ack.json", foreign_of::<RunnerHelloAck>),
    ];
    for (name, classify) in cases {
        let (epoch, version, reason) = classify(&l0_snapshot(name));
        assert_eq!((epoch, reason), (1, ForeignReason::EpochMismatch), "{name}");
        assert!(version.is_some(), "{name}: version should be reported");
    }
}

#[test]
fn epoch1_rejections_and_requests_without_hello_are_foreign() {
    // What an Epoch 1 peer answers to our Hello.
    for (name, classify) in [
        (
            "ipc_control_unsupported.json",
            foreign_of::<IpcHelloAck> as Classify,
        ),
        ("mesh_unsupported.json", foreign_of::<MeshHelloAck>),
        ("runner_unsupported.json", foreign_of::<RunnerHelloAck>),
        ("runner_error.json", foreign_of::<RunnerHelloAck>),
    ] {
        let (epoch, _, reason) = classify(&l0_snapshot(name));
        assert_eq!((epoch, reason), (0, ForeignReason::MissingEpoch), "{name}");
    }
    let reject = serde_json::to_vec(&MeshFrame::Reject {
        reason: "join token rejected".into(),
    })
    .unwrap();
    assert_eq!(
        foreign_of::<MeshHelloAck>(&reject).2,
        ForeignReason::MissingEpoch
    );

    // Epoch 1 short L1 connections send a ClientRequest without any Hello.
    let request = serde_json::to_vec(&ClientRequest::GetStatus).unwrap();
    assert_eq!(
        foreign_of::<IpcHello>(&request),
        (0, None, ForeignReason::MissingEpoch)
    );
}

#[test]
fn non_json_and_epochless_payloads_are_foreign() {
    let cases: &[(&[u8], u32, ForeignReason)] = &[
        (b"", 0, ForeignReason::NotJson),
        (b"\xff\xfe\x00", 0, ForeignReason::NotJson),
        (b"SSH-2.0-OpenSSH_9.6\r\n", 0, ForeignReason::NotJson),
        (b"GET / HTTP/1.1\r\n\r\n", 0, ForeignReason::NotJson),
        (b"{\"epoch\":2", 0, ForeignReason::NotJson),
        (b"{}", 0, ForeignReason::MissingEpoch),
        (b"[2]", 0, ForeignReason::MissingEpoch),
        (b"2", 0, ForeignReason::MissingEpoch),
        (b"null", 0, ForeignReason::MissingEpoch),
        (b"{\"epoch\":\"2\"}", 0, ForeignReason::MissingEpoch),
        (b"{\"epoch\":-2}", 0, ForeignReason::MissingEpoch),
        (b"{\"epoch\":2.0}", 0, ForeignReason::MissingEpoch),
        (b"{\"epoch\":0}", 0, ForeignReason::EpochMismatch),
        (
            b"{\"epoch\":3,\"app_version\":\"9.0.0\"}",
            3,
            ForeignReason::EpochMismatch,
        ),
        (
            b"{\"epoch\":18446744073709551615}",
            u32::MAX,
            ForeignReason::EpochMismatch,
        ),
    ];
    for (payload, epoch, reason) in cases {
        let (got_epoch, _, got_reason) = foreign_of::<IpcHello>(payload);
        assert_eq!((got_epoch, got_reason), (*epoch, *reason), "{payload:?}");
    }
    let (_, version, _) = foreign_of::<MeshHello>(b"{\"epoch\":3,\"daemon_version\":\"9.1.0\"}");
    assert_eq!(version.as_deref(), Some("9.1.0"));
}

#[test]
fn malformed_epoch2_messages_are_invalid_not_foreign() {
    let mesh = serde_json::to_value(MeshHello::new("node-a", "h:1", offer(Layer::L3))).unwrap();
    let ipc = serde_json::to_value(IpcHello::new(1, offer(Layer::L1))).unwrap();
    let mutate = |base: &serde_json::Value, f: &dyn Fn(&mut serde_json::Value)| {
        let mut v = base.clone();
        f(&mut v);
        serde_json::to_vec(&v).unwrap()
    };
    let invalid = |payload: Vec<u8>, decode: fn(&[u8]) -> Result<(), HelloError>| {
        let err = decode(&payload).unwrap_err();
        assert!(
            matches!(err, HelloError::Invalid { .. }),
            "{}: {err:?}",
            String::from_utf8_lossy(&payload)
        );
        assert!(err.warrants_rejection());
    };
    let as_mesh: fn(&[u8]) -> Result<(), HelloError> =
        |p| hello::decode_hello::<MeshHello>(p).map(drop);
    let as_ipc: fn(&[u8]) -> Result<(), HelloError> =
        |p| hello::decode_hello::<IpcHello>(p).map(drop);
    let as_runner: fn(&[u8]) -> Result<(), HelloError> =
        |p| hello::decode_hello::<RunnerHello>(p).map(drop);

    // A Hello for another path.
    invalid(serde_json::to_vec(&mesh).unwrap(), as_ipc);
    invalid(serde_json::to_vec(&ipc).unwrap(), as_mesh);
    invalid(serde_json::to_vec(&ipc).unwrap(), as_runner);
    // Wrong plane, tag, missing required fields, bad offers.
    invalid(mutate(&mesh, &|v| v["plane"] = "l1".into()), as_mesh);
    invalid(
        mutate(&mesh, &|v| {
            v.as_object_mut().unwrap().remove("plane");
        }),
        as_mesh,
    );
    invalid(mutate(&mesh, &|v| v["type"] = "hello_ack".into()), as_mesh);
    invalid(mutate(&mesh, &|v| v["node_id"] = "".into()), as_mesh);
    invalid(
        mutate(&mesh, &|v| {
            v.as_object_mut().unwrap().remove("node_id");
        }),
        as_mesh,
    );
    invalid(
        mutate(&mesh, &|v| v["layers"][0]["min"] = 0.into()),
        as_mesh,
    );
    invalid(
        mutate(&mesh, &|v| v["layers"][0]["min"] = 5.into()),
        as_mesh,
    );
    invalid(
        mutate(&mesh, &|v| v["layers"][1]["max_frame_len"] = 4.into()),
        as_mesh,
    );
    invalid(
        mutate(&mesh, &|v| v["layers"][1]["layer"] = 0.into()),
        as_mesh,
    );
    invalid(
        mutate(&ipc, &|v| v["request"]["layers"] = "l0".into()),
        as_ipc,
    );

    // Unknown fields from a newer Epoch 2 peer are accepted.
    let newer = mutate(&mesh, &|v| {
        v["future_field"] = true.into();
        v["layers"][1]["future_limit"] = 1.into();
        v["build"]["future"] = "x".into();
    });
    hello::decode_hello::<MeshHello>(&newer).unwrap();
}

#[test]
fn hello_length_is_checked_before_allocation() {
    for len in [0u32, HELLO_MAX_LEN + 1, u32::MAX] {
        let err = hello::hello_len(len.to_be_bytes()).unwrap_err();
        assert_eq!(
            err.foreign().map(|p| p.reason),
            Some(ForeignReason::InvalidLength),
            "{len}"
        );
        assert!(err.warrants_rejection());
        // The reader stops after the 4-byte prefix.
        let mut reader = CountingReader::new(
            len.to_be_bytes()
                .into_iter()
                .chain(std::iter::repeat_n(b'{', 1 << 20)),
        );
        assert!(
            hello::read_hello(&mut reader)
                .unwrap_err()
                .foreign()
                .is_some()
        );
        assert_eq!(reader.read, 4, "{len}");
    }
    assert_eq!(
        hello::hello_len(HELLO_MAX_LEN.to_be_bytes()).unwrap(),
        HELLO_MAX_LEN as usize
    );
    assert!(hello::decode_hello::<IpcHello>(&vec![b' '; HELLO_MAX_LEN as usize + 1]).is_err());

    let oversized = Offer {
        capabilities: vec!["x".repeat(HELLO_MAX_LEN as usize)],
        ..offer(Layer::L1)
    };
    let err = hello::encode_hello(&IpcHello::new(1, oversized)).unwrap_err();
    assert_eq!(err.code(), "hello_too_large");
}

#[test]
fn truncated_hello_is_a_bounded_close_not_foreign() {
    let frame = hello::encode_hello(&RunnerHello::new(offer(Layer::L2))).unwrap();
    for cut in [0, 1, 3, 4, 5, frame.len() - 1] {
        let err = hello::read_hello(&mut &frame[..cut]).unwrap_err();
        assert!(
            matches!(err, HelloError::Truncated { have, .. } if have == cut),
            "{cut}: {err:?}"
        );
        assert!(!err.warrants_rejection());
        assert!(err.foreign().is_none());
    }
    let payload = hello::read_hello(&mut frame.as_slice()).unwrap();
    hello::decode_hello::<RunnerHello>(&payload).unwrap();
}

#[test]
fn error_codes_are_stable() {
    let codes = [
        HelloError::Invalid { reason: "".into() }.code(),
        HelloError::Rejected { message: "".into() }.code(),
        HelloError::NoCommonL0 {
            local: None,
            peer: None,
        }
        .code(),
        HelloError::TooLarge { len: 0 }.code(),
        HelloError::Truncated { have: 0, need: 0 }.code(),
        HelloError::Io(io::ErrorKind::Other.into()).code(),
        hello::hello_len([0; 4]).unwrap_err().code(),
    ];
    assert_eq!(
        codes,
        [
            "invalid_hello",
            "rejected",
            "no_common_l0",
            "hello_too_large",
            "hello_truncated",
            "io",
            "foreign"
        ]
    );
    let reasons = [
        ForeignReason::InvalidLength,
        ForeignReason::NotJson,
        ForeignReason::MissingEpoch,
        ForeignReason::EpochMismatch,
    ]
    .map(ForeignReason::code);
    assert_eq!(
        reasons,
        [
            "invalid_length",
            "not_json",
            "missing_epoch",
            "epoch_mismatch"
        ]
    );
}

// ---------------------------------------------------------------------------------------
// 3. Negotiation
// ---------------------------------------------------------------------------------------

fn ranged(layer: Layer, min: u32, max: u32) -> LayerOffer {
    LayerOffer {
        min,
        max,
        ..LayerOffer::first(layer)
    }
}

fn offer_with(layers: Vec<LayerOffer>, capabilities: &[&str]) -> Offer {
    Offer {
        app_version: "0.6.0".into(),
        build: BuildIdentity::default(),
        layers,
        capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
    }
}

#[test]
fn negotiation_picks_the_highest_common_version_and_is_symmetric() {
    let local = offer_with(
        vec![ranged(Layer::L0, 1, 2), ranged(Layer::L1, 1, 3)],
        &["b", "a", "c", "a"],
    );
    let peer = offer_with(
        vec![ranged(Layer::L0, 2, 4), ranged(Layer::L1, 2, 5)],
        &["c", "d", "a", "c"],
    );
    let session = hello::negotiate(HelloPath::Ipc, &local, &peer).unwrap();
    assert_eq!(session.l0.version, 2);
    assert_eq!(session.business.map(|b| (b.layer, b.version)), Some((1, 3)));
    assert_eq!(session.capabilities, ["a", "c"]);
    assert!(!session.control_only());
    assert_eq!(
        hello::negotiate(HelloPath::Ipc, &peer, &local).unwrap(),
        session
    );
    assert_eq!(
        hello::verify_session(HelloPath::Ipc, &local, &peer, &session).unwrap(),
        session
    );
}

#[test]
fn negotiation_without_a_common_business_version_is_control_only() {
    let local = offer_with(vec![ranged(Layer::L0, 1, 1), ranged(Layer::L3, 1, 1)], &[]);
    for peer_layers in [
        vec![ranged(Layer::L0, 1, 1), ranged(Layer::L3, 2, 2)],
        vec![ranged(Layer::L0, 1, 1)],
        // Other paths' layers and unknown layer bytes never count for Mesh.
        vec![
            ranged(Layer::L0, 1, 1),
            ranged(Layer::L1, 1, 1),
            ranged(Layer::L2, 1, 1),
            LayerOffer {
                layer: 9,
                ..ranged(Layer::L0, 1, 1)
            },
        ],
    ] {
        let peer = offer_with(peer_layers, &[]);
        let session = hello::negotiate(HelloPath::Mesh, &local, &peer).unwrap();
        assert!(session.control_only(), "{peer:?}");
        let limits = session.frame_limits();
        assert!(limits.get(Layer::L0).is_some());
        assert!(Layer::ALL[1..].iter().all(|l| limits.get(*l).is_none()));
    }
}

#[test]
fn negotiation_without_a_common_l0_fails() {
    let local = offer_with(vec![ranged(Layer::L0, 1, 1), ranged(Layer::L2, 1, 1)], &[]);
    for peer_layers in [
        vec![ranged(Layer::L0, 2, 3), ranged(Layer::L2, 1, 1)],
        vec![ranged(Layer::L2, 1, 1)],
    ] {
        let peer = offer_with(peer_layers, &[]);
        let err = hello::negotiate(HelloPath::Runner, &local, &peer).unwrap_err();
        assert_eq!(err.code(), "no_common_l0", "{peer:?}");
        assert!(err.warrants_rejection());
    }
}

#[test]
fn negotiation_uses_the_smaller_clamped_limits() {
    let local = offer_with(
        vec![
            LayerOffer {
                max_frame_len: u32::MAX,
                max_header_len: u32::MAX,
                ..ranged(Layer::L0, 1, 1)
            },
            LayerOffer {
                max_frame_len: 1 << 20,
                max_header_len: 4096,
                ..ranged(Layer::L1, 1, 1)
            },
        ],
        &[],
    );
    let peer = offer_with(
        vec![
            ranged(Layer::L0, 1, 1),
            LayerOffer {
                max_frame_len: 2 << 20,
                max_header_len: 1024,
                ..ranged(Layer::L1, 1, 1)
            },
        ],
        &[],
    );
    let session = hello::negotiate(HelloPath::Ipc, &local, &peer).unwrap();
    assert_eq!(
        (session.l0.max_frame_len, session.l0.max_header_len),
        (MAX_FRAME_LEN, MAX_HEADER_LEN)
    );
    let business = session.business.unwrap();
    assert_eq!(
        (business.max_frame_len, business.max_header_len),
        (1 << 20, 1024)
    );
    let limits = session.frame_limits();
    assert_eq!(
        limits.get(Layer::L1),
        Some(LayerLimits {
            max_frame_len: 1 << 20,
            max_header_len: 1024
        })
    );
    assert_eq!(limits.get(Layer::L2), None);

    // A header limit larger than the frame allows is cut to what the frame can hold.
    let tiny = offer_with(
        vec![
            ranged(Layer::L0, 1, 1),
            LayerOffer {
                max_frame_len: BUSINESS_MIN_FRAME_LEN,
                ..ranged(Layer::L1, 1, 1)
            },
        ],
        &[],
    );
    let business = hello::negotiate(HelloPath::Ipc, &local, &tiny)
        .unwrap()
        .business
        .unwrap();
    assert_eq!(
        (business.max_frame_len, business.max_header_len),
        (BUSINESS_MIN_FRAME_LEN, BUSINESS_MIN_FRAME_LEN - 5)
    );
}

#[test]
fn ack_session_must_match_negotiation() {
    let local = offer(Layer::L1);
    let peer = offer(Layer::L1);
    let good = hello::negotiate(HelloPath::Ipc, &local, &peer).unwrap();
    let mut tampered = [
        good.clone(),
        good.clone(),
        good.clone(),
        good.clone(),
        good.clone(),
    ];
    tampered[0].l0.version = 2;
    tampered[1].business = None;
    tampered[2].capabilities.push("admin".into());
    tampered[3].business.as_mut().unwrap().max_frame_len = MAX_FRAME_LEN;
    tampered[3].business.as_mut().unwrap().max_header_len += 1;
    // An Ack cannot shrink L0 below what a control header needs.
    (tampered[4].l0.max_frame_len, tampered[4].l0.max_header_len) = (5, 0);
    for session in tampered {
        let err = hello::verify_session(HelloPath::Ipc, &local, &peer, &session).unwrap_err();
        assert_eq!(err.code(), "invalid_hello", "{session:?}");
    }
    // Invalid local offers are reported too, never silently fixed.
    let broken = offer_with(vec![ranged(Layer::L0, 2, 1)], &[]);
    assert_eq!(
        hello::negotiate(HelloPath::Ipc, &broken, &peer)
            .unwrap_err()
            .code(),
        "invalid_hello"
    );
}

// ---------------------------------------------------------------------------------------
// 4. Frame codec
// ---------------------------------------------------------------------------------------

fn all_layers() -> FrameLimits {
    Layer::ALL.iter().fold(FrameLimits::none(), |l, layer| {
        l.with(*layer, LayerLimits::CEILING)
    })
}

fn l1_envelope() -> l1::Envelope {
    l1::Envelope {
        request_id: 7,
        kind: l1::Kind::KIND_REQUEST.into(),
        revision: Some(300),
        instance_id: Some("inst-1".into()),
        ..Default::default()
    }
}

#[test]
fn frames_match_golden_bytes() {
    let limits = all_layers();
    let mut l0 = BytesMut::new();
    frame::encode_frame(Layer::L0, br#"{"type":"ping"}"#, b"", &limits, &mut l0).unwrap();
    #[rustfmt::skip]
    let golden_l0: &[u8] = &[
        0, 0, 0, 20,       // frame_len = 5 + 15
        0,                 // layer L0
        0, 0, 0, 15,       // header_len
        b'{', b'"', b't', b'y', b'p', b'e', b'"', b':', b'"', b'p', b'i', b'n', b'g', b'"', b'}',
    ];
    assert_eq!(&l0[..], golden_l0);

    let mut l1_frame = BytesMut::new();
    frame::encode_message_frame(Layer::L1, &l1_envelope(), b"hi", &limits, &mut l1_frame).unwrap();
    #[rustfmt::skip]
    let golden_l1: &[u8] = &[
        0, 0, 0, 22,       // frame_len = 5 + 15 + 2
        1,                 // layer L1
        0, 0, 0, 15,       // header_len
        0x08, 0x07,        // request_id = 7
        0x10, 0x01,        // kind = KIND_REQUEST
        0x20, 0xac, 0x02,  // revision = 300
        0x2a, 0x06, b'i', b'n', b's', b't', b'-', b'1', // instance_id
        b'h', b'i',        // body
    ];
    assert_eq!(&l1_frame[..], golden_l1);

    let mut decoder = FrameDecoder::new(limits);
    let decoded = decoder.decode(&mut l1_frame).unwrap().unwrap();
    assert!(l1_frame.is_empty());
    assert_eq!(decoded.layer, Layer::L1);
    assert_eq!(&decoded.body[..], b"hi");
    assert_eq!(
        decoded.decode_header::<l1::Envelope>().unwrap(),
        l1_envelope()
    );
}

#[test]
fn decoded_header_and_body_share_one_buffer() {
    let limits = all_layers();
    let mut buf = BytesMut::new();
    frame::encode_frame(Layer::L2, b"head", &[7u8; 4096], &limits, &mut buf).unwrap();
    let frame = FrameDecoder::new(limits).decode(&mut buf).unwrap().unwrap();
    // SAFETY-free pointer arithmetic check: the body starts right after the header.
    assert_eq!(
        frame.header.as_ptr() as usize + frame.header.len(),
        frame.body.as_ptr() as usize
    );
    assert_eq!(frame.body.len(), 4096);
}

#[test]
fn split_and_coalesced_input_decodes_exactly() {
    let limits = all_layers();
    let frames = [
        Frame {
            layer: Layer::L0,
            header: br#"{"type":"ping"}"#.as_slice().into(),
            body: bytes::Bytes::new(),
        },
        Frame {
            layer: Layer::L3,
            header: bytes::Bytes::new(),
            body: vec![1u8; 1000].into(),
        },
        Frame {
            layer: Layer::L1,
            header: vec![2u8; 300].into(),
            body: vec![3u8; 70_000].into(),
        },
    ];
    let mut wire = BytesMut::new();
    for f in &frames {
        f.encode(&limits, &mut wire).unwrap();
    }
    let wire = wire.freeze();

    for chunk in [1usize, 2, 7, 9, 10, 4096, wire.len()] {
        let mut decoder = FrameDecoder::new(limits);
        let mut buf = BytesMut::new();
        let mut out = Vec::new();
        for piece in wire.chunks(chunk) {
            buf.put_slice(piece);
            while let Some(f) = decoder.decode(&mut buf).unwrap() {
                out.push(f);
            }
        }
        assert_eq!(decoder.decode_eof(&mut buf).unwrap(), None, "chunk {chunk}");
        assert_eq!(out, frames, "chunk {chunk}");
    }

    let mut reader = wire.as_ref();
    for f in &frames {
        assert_eq!(
            &frame::read_frame(&mut reader, &limits).unwrap().unwrap(),
            f
        );
    }
    assert!(frame::read_frame(&mut reader, &limits).unwrap().is_none());
}

fn prefix(frame_len: u32, layer: u8, header_len: u32) -> Vec<u8> {
    let mut p = frame_len.to_be_bytes().to_vec();
    p.push(layer);
    p.extend_from_slice(&header_len.to_be_bytes());
    p
}

#[test]
fn malformed_prefixes_are_rejected_before_any_allocation() {
    let small = LayerLimits {
        max_frame_len: 1024,
        max_header_len: 100,
    };
    let limits = FrameLimits::none()
        .with(Layer::L0, small)
        .with(Layer::L1, small);
    let cases: Vec<(Vec<u8>, &str)> = vec![
        (prefix(0, 0, 0), "frame_too_short"),
        (prefix(4, 0, 0), "frame_too_short"),
        (prefix(10, 4, 0), "unknown_layer"),
        (prefix(10, 255, 0), "unknown_layer"),
        (prefix(10, 2, 0), "layer_not_negotiated"),
        (prefix(1025, 1, 0), "frame_too_large"),
        (prefix(u32::MAX, 1, 0), "frame_too_large"),
        (prefix(MAX_FRAME_LEN + 1, 1, 0), "frame_too_large"),
        (prefix(1024, 1, 101), "header_too_large"),
        (prefix(1024, 1, u32::MAX), "header_too_large"),
        (prefix(10, 1, 6), "header_exceeds_frame"),
        (prefix(5, 0, 1), "header_exceeds_frame"),
    ];
    for (bytes, code) in cases {
        let mut buf = BytesMut::with_capacity(16);
        buf.put_slice(&bytes);
        let err = FrameDecoder::new(limits).decode(&mut buf).unwrap_err();
        assert_eq!(err.code(), code, "{bytes:?}");
        assert!(buf.capacity() <= 64, "{code}: grew to {}", buf.capacity());

        let mut reader = CountingReader::new(bytes.iter().copied().chain(std::iter::repeat(0)));
        match frame::read_frame(&mut reader, &limits) {
            Err(ReadFrameError::Frame(e)) => assert_eq!(e.code(), code),
            other => panic!("{code}: {other:?}"),
        }
        assert_eq!(reader.read, PREFIX_LEN, "{code}: read past the prefix");
    }

    // Exactly at the limits is accepted.
    let mut buf = BytesMut::new();
    buf.put_slice(&prefix(1024, 1, 100));
    buf.put_bytes(0, 1024 - 5);
    let f = FrameDecoder::new(limits).decode(&mut buf).unwrap().unwrap();
    assert_eq!((f.header.len(), f.body.len()), (100, 1024 - 5 - 100));
}

#[test]
fn truncated_frames_are_errors_never_empty_frames() {
    let limits = all_layers();
    let mut wire = BytesMut::new();
    frame::encode_frame(Layer::L1, b"hdr", b"body", &limits, &mut wire).unwrap();
    for cut in 1..wire.len() {
        let mut buf = BytesMut::from(&wire[..cut]);
        let mut decoder = FrameDecoder::new(limits);
        assert_eq!(decoder.decode(&mut buf).unwrap(), None, "cut {cut}");
        let err = decoder.decode_eof(&mut buf).unwrap_err();
        let need = if cut < PREFIX_LEN {
            PREFIX_LEN
        } else {
            wire.len()
        };
        assert_eq!(err, FrameError::Truncated { have: cut, need }, "cut {cut}");

        match frame::read_frame(&mut &wire[..cut], &limits) {
            Err(ReadFrameError::Frame(FrameError::Truncated { have, need: n })) => {
                assert_eq!((have, n), (cut, need), "cut {cut}");
            }
            other => panic!("cut {cut}: {other:?}"),
        }
    }
    assert!(
        frame::read_frame(&mut io::empty(), &limits)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        FrameDecoder::new(limits).decode_eof(&mut BytesMut::new()),
        Ok(None)
    );
}

#[test]
fn encoding_enforces_limits_and_leaves_the_buffer_unchanged_on_error() {
    let limits = FrameLimits::none().with(
        Layer::L1,
        LayerLimits {
            max_frame_len: 64,
            max_header_len: 8,
        },
    );
    let mut dst = BytesMut::from(&b"keep"[..]);
    let check = |result: Result<(), FrameError>, code: &str, dst: &BytesMut| {
        assert_eq!(result.unwrap_err().code(), code);
        assert_eq!(&dst[..], b"keep");
    };
    check(
        frame::encode_frame(Layer::L1, b"", &[0; 60], &limits, &mut dst),
        "frame_too_large",
        &dst,
    );
    check(
        frame::encode_frame(Layer::L1, &[0; 9], b"", &limits, &mut dst),
        "header_too_large",
        &dst,
    );
    check(
        frame::encode_frame(Layer::L2, b"", b"", &limits, &mut dst),
        "layer_not_negotiated",
        &dst,
    );
    check(
        frame::encode_message_frame(Layer::L1, &l1_envelope(), b"", &limits, &mut dst),
        "header_too_large",
        &dst,
    );
    let small = l1::Envelope {
        request_id: 1,
        ..Default::default()
    };
    check(
        frame::encode_message_frame(Layer::L1, &small, &[0; 58], &limits, &mut dst),
        "frame_too_large",
        &dst,
    );
    frame::encode_message_frame(Layer::L1, &small, &[0; 57], &limits, &mut dst).unwrap();
    assert_eq!(dst.len(), 4 + 4 + 64);

    assert_eq!(
        frame::encode_prefix(Layer::L1, 0, usize::MAX, &limits)
            .unwrap_err()
            .code(),
        "frame_too_large"
    );
    assert_eq!(
        frame::encode_prefix(Layer::L1, usize::MAX, 0, &limits)
            .unwrap_err()
            .code(),
        "frame_too_large"
    );
}

#[test]
fn limits_are_clamped_to_the_hard_ceilings() {
    let limits = FrameLimits::none()
        .with(
            Layer::L0,
            LayerLimits {
                max_frame_len: u32::MAX,
                max_header_len: u32::MAX,
            },
        )
        .with(
            Layer::L1,
            LayerLimits {
                max_frame_len: 4,
                max_header_len: 0,
            },
        );
    assert_eq!(limits.get(Layer::L0), Some(LayerLimits::CEILING));
    assert_eq!(
        limits.get(Layer::L1),
        None,
        "an unusable limit disables the layer"
    );
    assert_eq!(
        LayerLimits::clamped(5, 100),
        Some(LayerLimits {
            max_frame_len: 5,
            max_header_len: 0
        })
    );
}

#[test]
fn malformed_protobuf_header_is_reported() {
    let frame = Frame {
        layer: Layer::L1,
        header: vec![0x0a, 0xff].into(),
        body: bytes::Bytes::new(),
    };
    let err = frame.decode_header::<l1::Envelope>().unwrap_err();
    assert_eq!(err.code(), "malformed_header");
}

#[test]
fn frame_error_codes_are_stable() {
    let codes = [
        FrameError::Truncated { have: 0, need: 0 },
        FrameError::FrameTooShort { frame_len: 0 },
        FrameError::UnknownLayer { layer: 9 },
        FrameError::LayerNotNegotiated { layer: Layer::L2 },
        FrameError::FrameTooLarge {
            layer: Layer::L1,
            frame_len: 0,
            max: 0,
        },
        FrameError::HeaderTooLarge {
            layer: Layer::L1,
            header_len: 0,
            max: 0,
        },
        FrameError::HeaderExceedsFrame {
            header_len: 0,
            frame_len: 0,
        },
        FrameError::MalformedHeader {
            layer: Layer::L1,
            reason: String::new(),
        },
    ]
    .map(|e| e.code());
    assert_eq!(
        codes,
        [
            "truncated",
            "frame_too_short",
            "unknown_layer",
            "layer_not_negotiated",
            "frame_too_large",
            "header_too_large",
            "header_exceeds_frame",
            "malformed_header"
        ]
    );
}

// ---------------------------------------------------------------------------------------
// 5. Deterministic fuzz corpus
// ---------------------------------------------------------------------------------------

struct CountingReader<I: Iterator<Item = u8>> {
    bytes: I,
    read: usize,
}

impl<I: Iterator<Item = u8>> CountingReader<I> {
    fn new(bytes: I) -> Self {
        Self { bytes, read: 0 }
    }
}

impl<I: Iterator<Item = u8>> Read for CountingReader<I> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // One byte at a time, so the count is exactly what the reader asked for.
        match (buf.first_mut(), self.bytes.next()) {
            (Some(slot), Some(b)) => {
                *slot = b;
                self.read += 1;
                Ok(1)
            }
            _ => Ok(0),
        }
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn mutate(rng: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut data = seed.to_vec();
    match rng.below(4) {
        0 => data.truncate(rng.below(data.len() + 1)),
        1 => {
            for _ in 0..=rng.below(4) {
                if !data.is_empty() {
                    let i = rng.below(data.len());
                    data[i] ^= 1 << rng.below(8);
                }
            }
        }
        2 => {
            let i = rng.below(data.len() + 1);
            let junk: Vec<u8> = (0..rng.below(16)).map(|_| rng.next() as u8).collect();
            data.splice(i..i, junk);
        }
        _ => data = (0..rng.below(64)).map(|_| rng.next() as u8).collect(),
    }
    data
}

#[test]
fn fuzzed_first_frames_never_panic_or_read_past_the_limit() {
    let seeds: Vec<Vec<u8>> = vec![
        hello::encode_hello(&IpcHello::new(1, offer(Layer::L1))).unwrap(),
        hello::encode_hello(&MeshHello::new("node-a", "h:1", offer(Layer::L3))).unwrap(),
        hello::encode_hello(&RunnerHelloAck::new(
            "runner-1",
            offer(Layer::L2),
            session(HelloPath::Runner),
        ))
        .unwrap(),
        [&[0, 0, 0, 14][..], br#"{"epoch":1}xyz"#].concat(),
        [
            &[0, 0, 0, 17][..],
            &serde_json::to_vec(&ClientRequest::GetStatus).unwrap(),
        ]
        .concat(),
        u32::MAX.to_be_bytes().to_vec(),
    ];
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..20_000 {
        let seed = &seeds[rng.below(seeds.len())];
        let data = mutate(&mut rng, seed);
        let mut reader = CountingReader::new(data.iter().copied());
        match hello::read_hello(&mut reader) {
            Ok(payload) => {
                assert!(payload.len() <= HELLO_MAX_LEN as usize);
                let _ = hello::decode_hello::<IpcHello>(&payload);
                let _ = hello::decode_hello::<MeshHello>(&payload);
                let _ = hello::decode_hello::<RunnerHelloAck>(&payload);
            }
            Err(e) => assert!(
                e.foreign().is_some() || e.code() == "hello_truncated",
                "{e}"
            ),
        }
        assert!(reader.read <= 4 + HELLO_MAX_LEN as usize);
        let _ = hello::decode_hello::<IpcHelloAck>(&data);
        let _ = hello::decode_hello::<MeshHelloAck>(&data);
        let _ = hello::decode_hello::<RunnerHello>(&data);
    }
}

#[test]
fn fuzzed_frames_never_panic_or_grow_past_the_limit() {
    let limit = LayerLimits {
        max_frame_len: 4096,
        max_header_len: 256,
    };
    let limits = FrameLimits::none()
        .with(Layer::L0, limit)
        .with(Layer::L2, limit);
    let mut seed = BytesMut::new();
    frame::encode_frame(Layer::L0, b"{}", b"", &limits, &mut seed).unwrap();
    frame::encode_frame(Layer::L2, &[1; 200], &[2; 3000], &limits, &mut seed).unwrap();
    frame::encode_frame(Layer::L2, b"", b"", &limits, &mut seed).unwrap();
    let seed = seed.to_vec();
    let bound = 2 * (4 + limit.max_frame_len as usize) + 64;

    let mut rng = Rng(0x0123_4567_89ab_cdef);
    for _ in 0..5_000 {
        let data = mutate(&mut rng, &seed);
        let mut decoder = FrameDecoder::new(limits);
        let mut buf = BytesMut::new();
        let mut failed = false;
        for piece in data.chunks(1 + rng.below(700)) {
            buf.put_slice(piece);
            loop {
                match decoder.decode(&mut buf) {
                    Ok(Some(f)) => {
                        assert!(f.header.len() <= 256);
                        assert!(5 + f.header.len() + f.body.len() <= 4096);
                    }
                    Ok(None) => break,
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            assert!(buf.capacity() <= bound, "buffer grew to {}", buf.capacity());
            if failed {
                break;
            }
        }
        if !failed {
            let _ = decoder.decode_eof(&mut buf);
        }
        let mut reader = CountingReader::new(data.iter().copied());
        while let Ok(Some(_)) = frame::read_frame(&mut reader, &limits) {}
    }
}

// ---------------------------------------------------------------------------------------
// Canonical epoch, L0 floor and bounded encoding (review of E2-03)
// ---------------------------------------------------------------------------------------

fn edited(message: &impl Serialize, edit: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
    let mut value = serde_json::to_value(message).unwrap();
    edit(&mut value);
    serde_json::to_vec(&value).unwrap()
}

fn is_invalid<T: HelloMessage + std::fmt::Debug>(payload: &[u8]) -> bool {
    matches!(
        hello::decode_hello::<T>(payload),
        Err(HelloError::Invalid { .. })
    )
}

#[test]
fn only_the_canonical_epoch_decides_and_a_second_epoch_is_rejected() {
    let ipc = IpcHello::new(1, offer(Layer::L1));
    // IPC's canonical epoch is top-level: an Epoch 1 envelope stays Foreign whatever the
    // request body claims.
    let spoofed = edited(&ipc, |v| {
        v["epoch"] = 1.into();
        v["request"]["epoch"] = 2.into();
    });
    assert_eq!(foreign_of::<IpcHello>(&spoofed).0, 1);
    let epochless = edited(&ipc, |v| {
        v.as_object_mut().unwrap().remove("epoch");
        v["request"]["epoch"] = 2.into();
    });
    assert_eq!(
        foreign_of::<IpcHello>(&epochless).2,
        ForeignReason::MissingEpoch
    );
    for body_epoch in [1, 2] {
        let ambiguous = edited(&ipc, |v| v["request"]["epoch"] = body_epoch.into());
        assert!(
            is_invalid::<IpcHello>(&ambiguous),
            "request.epoch {body_epoch}"
        );
    }

    // The runner Ack keeps its epoch in `data`.
    let ack = RunnerHelloAck::new("runner-1", offer(Layer::L2), session(HelloPath::Runner));
    let spoofed = edited(&ack, |v| {
        v["data"]["epoch"] = 1.into();
        v["epoch"] = 2.into();
    });
    assert_eq!(foreign_of::<RunnerHelloAck>(&spoofed).0, 1);
    let ambiguous = edited(&ack, |v| v["epoch"] = 2.into());
    assert!(is_invalid::<RunnerHelloAck>(&ambiguous));

    // Top-level messages have one epoch; an unrelated body cannot add another.
    let mesh = MeshHello::new("node-a", "10.0.0.1:7000", offer(Layer::L3));
    let bytes = hello::encode_hello(&mesh).unwrap();
    assert!(hello::decode_hello::<MeshHello>(&bytes[4..]).is_ok());
}

#[test]
fn duplicate_json_keys_never_fold_into_a_valid_hello() {
    let json = serde_json::to_string(&IpcHello::new(1, offer(Layer::L1))).unwrap();
    assert!(json.contains(r#""epoch":2"#), "{json}");
    for (from, to) in [
        (r#""epoch":2"#, r#""epoch":1,"epoch":2"#),
        (r#""epoch":2"#, r#""epoch":2,"epoch":2"#),
        (r#""plane":"l0""#, r#""plane":"l1","plane":"l0""#),
        (
            r#""type":"control_hello""#,
            r#""type":"x","type":"control_hello""#,
        ),
    ] {
        let payload = json.replacen(from, to, 1);
        assert!(is_invalid::<IpcHello>(payload.as_bytes()), "{payload}");
    }
    // Duplicate keys in nested arrays of objects are found too.
    let nested = json.replacen(r#""min":1"#, r#""min":1,"min":1"#, 1);
    assert_ne!(nested, json);
    assert!(is_invalid::<IpcHello>(nested.as_bytes()));
}

fn l0_limited(max_frame_len: u32, max_header_len: u32) -> Offer {
    offer_with(
        vec![
            LayerOffer {
                max_frame_len,
                max_header_len,
                ..ranged(Layer::L0, 1, 1)
            },
            ranged(Layer::L1, 1, 1),
        ],
        &[],
    )
}

#[test]
fn l0_limits_below_the_control_floor_never_negotiate() {
    let normal = offer_with(vec![ranged(Layer::L0, 1, 1), ranged(Layer::L1, 1, 1)], &[]);
    for (frame, header) in [
        (5, 0),
        (5, u32::MAX),
        (u32::MAX, 0),
        (L0_MIN_FRAME_LEN - 1, u32::MAX),
        (u32::MAX, L0_MIN_HEADER_LEN - 1),
        // The header limit is cut to what the frame holds.
        (L0_MIN_FRAME_LEN - 1, L0_MIN_HEADER_LEN),
    ] {
        let small = l0_limited(frame, header);
        for (local, peer) in [(&normal, &small), (&small, &normal)] {
            assert!(
                matches!(
                    hello::negotiate(HelloPath::Ipc, local, peer),
                    Err(HelloError::Invalid { .. })
                ),
                "{frame}/{header}"
            );
        }
        let bytes = hello::encode_hello(&IpcHello::new(1, small)).unwrap();
        assert!(is_invalid::<IpcHello>(&bytes[4..]), "{frame}/{header}");
    }
    let floor = l0_limited(L0_MIN_FRAME_LEN, L0_MIN_HEADER_LEN);
    for (local, peer) in [(&normal, &floor), (&floor, &normal)] {
        let session = hello::negotiate(HelloPath::Ipc, local, peer).unwrap();
        assert_eq!(
            (session.l0.max_frame_len, session.l0.max_header_len),
            (L0_MIN_FRAME_LEN, L0_MIN_HEADER_LEN)
        );
    }
}

#[test]
fn business_limits_below_the_standard_reply_floor_never_negotiate() {
    let normal = offer_with(
        vec![
            ranged(Layer::L0, 1, 1),
            ranged(Layer::L1, 1, 1),
            ranged(Layer::L2, 1, 1),
            ranged(Layer::L3, 1, 1),
        ],
        &[],
    );
    let limited = |layer: Layer, max_frame_len, max_header_len| {
        offer_with(
            vec![
                ranged(Layer::L0, 1, 1),
                LayerOffer {
                    max_frame_len,
                    max_header_len,
                    ..ranged(layer, 1, 1)
                },
            ],
            &[],
        )
    };
    let paths = [
        (Layer::L1, HelloPath::Ipc),
        (Layer::L2, HelloPath::Runner),
        (Layer::L3, HelloPath::Mesh),
    ];
    for (layer, path) in paths {
        for (frame, header) in [
            (5, 0),
            (5, u32::MAX),
            (u32::MAX, BUSINESS_MIN_HEADER_LEN - 1),
            (BUSINESS_MIN_FRAME_LEN - 1, u32::MAX),
        ] {
            let small = limited(layer, frame, header);
            for (local, peer) in [(&normal, &small), (&small, &normal)] {
                assert!(
                    matches!(
                        hello::negotiate(path, local, peer),
                        Err(HelloError::Invalid { .. })
                    ),
                    "{layer:?} {frame}/{header}"
                );
            }
        }
        let floor = limited(layer, BUSINESS_MIN_FRAME_LEN, BUSINESS_MIN_HEADER_LEN);
        for (local, peer) in [(&normal, &floor), (&floor, &normal)] {
            let business = hello::negotiate(path, local, peer)
                .unwrap()
                .business
                .unwrap();
            assert_eq!(
                (business.max_frame_len, business.max_header_len),
                (BUSINESS_MIN_FRAME_LEN, BUSINESS_MIN_HEADER_LEN),
                "{layer:?}"
            );
        }
    }
}

/// The frozen L0 control records (`src/l0.rs`) that travel as layered L0 headers after
/// the Hello; Hello-plane records and runner data frames are not L0 control headers.
fn l0_control_headers() -> Vec<(String, Vec<u8>)> {
    let dir = crate_dir().join("snapshots/l0");
    let mut headers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| {
            (name.starts_with("ipc_control_") || name.starts_with("mesh_"))
                && !name.contains("hello")
                && name.ends_with(".json")
        })
        .map(|name| {
            let value: serde_json::Value = serde_json::from_slice(&l0_snapshot(&name)).unwrap();
            (name, serde_json::to_vec(&value).unwrap())
        })
        .collect();
    headers.sort();
    headers
}

#[test]
fn layered_l0_control_headers_fit_the_negotiated_floor() {
    let headers = l0_control_headers();
    assert!(headers.len() >= 20, "{}", headers.len());
    let floor = FrameLimits::none().with(
        Layer::L0,
        LayerLimits::clamped(L0_MIN_FRAME_LEN, L0_MIN_HEADER_LEN).unwrap(),
    );
    for (name, header) in &headers {
        let mut buf = BytesMut::new();
        frame::encode_frame(Layer::L0, header, &[], &floor, &mut buf)
            .unwrap_or_else(|e| panic!("{name} ({} bytes): {e}", header.len()));
        let frame = FrameDecoder::new(floor).decode(&mut buf).unwrap().unwrap();
        assert_eq!(
            (frame.layer, &frame.header[..]),
            (Layer::L0, &header[..]),
            "{name}"
        );
        assert!(frame.body.is_empty() && buf.is_empty(), "{name}");
    }
    // The floor is an actual bound for these shapes: the largest must fit with room to grow.
    let largest = headers.iter().map(|(_, h)| h.len()).max().unwrap();
    assert!(largest * 2 <= L0_MIN_HEADER_LEN as usize, "{largest}");
}

#[test]
fn worst_case_hello_rejection_fits_the_hello_frame_limit() {
    // Rejections travel on the Hello plane (`u32be len | JSON`, at most HELLO_MAX_LEN),
    // not in a layered frame. Control characters escape to six bytes (`\u0001`), the
    // worst JSON expansion of the 1024-byte clipped text. Each case pairs a text with
    // its expected UTF-8-safe 1024-byte prefix, written out rather than recomputed.
    let cases = [
        ("\u{1}".repeat(4096), "\u{1}".repeat(1024)),
        // A distinct worst case, so case 0 clips both fields at 1024 six-byte escapes.
        ("\u{2}".repeat(4096), "\u{2}".repeat(1024)),
        (
            "\u{1f}\"\\".repeat(2048),
            format!("{}\u{1f}", "\u{1f}\"\\".repeat(341)),
        ),
        ("é".repeat(4096), "é".repeat(512)),
        // 'é' straddles bytes 1023..1025, so the prefix stops at 1023 bytes.
        (
            format!("a{}", "é".repeat(1000)),
            format!("a{}", "é".repeat(511)),
        ),
        ("v0.5.0".to_owned(), "v0.5.0".to_owned()),
    ];
    for (i, (message, expected_message)) in cases.iter().enumerate() {
        // A different case for app_version, so a swapped or unclipped field fails.
        let (app_version, expected_app_version) = &cases[(i + 1) % cases.len()];
        for path in [HelloPath::Ipc, HelloPath::Mesh, HelloPath::Runner] {
            let frame = hello::rejection_frame(path, app_version, message);
            let len = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
            assert_eq!(len, frame.len() - 4);
            assert!(len <= HELLO_MAX_LEN as usize, "{path:?}: {len}");
            let escaped = |s: &str| s.chars().filter(|c| *c < ' ').count() * 6;
            if message.starts_with('\u{1}') {
                // Proves the two-field worst case was exercised: 2 x 1024 six-byte escapes.
                assert_eq!(
                    escaped(expected_message) + escaped(expected_app_version),
                    2 * 6 * 1024,
                    "{path:?}"
                );
                assert!(len > 2 * 6 * 1024, "{path:?}: {len}");
            }
            let payload = hello::read_hello(&mut frame.as_slice()).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            let fields = match path {
                HelloPath::Ipc | HelloPath::Mesh => value.clone(),
                HelloPath::Runner => value["data"].clone(),
            };
            let rejection: hello::Rejection = serde_json::from_value(fields).unwrap();
            assert_eq!(&rejection.message, expected_message, "{path:?} case {i}");
            assert_eq!(
                &rejection.app_version, expected_app_version,
                "{path:?} case {i}"
            );
            assert_eq!(rejection.epoch, hello::EPOCH);
            let decoded = match path {
                HelloPath::Ipc => hello::decode_hello::<IpcHelloAck>(&payload).map(drop),
                HelloPath::Mesh => hello::decode_hello::<MeshHelloAck>(&payload).map(drop),
                HelloPath::Runner => hello::decode_hello::<RunnerHelloAck>(&payload).map(drop),
            };
            match decoded {
                Err(HelloError::Rejected { message }) => {
                    assert_eq!(&message, expected_message, "{path:?} case {i}");
                }
                other => panic!("{path:?}: {other:?}"),
            }
        }
    }
}

/// Serializes a huge capability list lazily, counting how many items were produced.
struct Endless<'a>(&'a std::cell::Cell<usize>);

impl Serialize for Endless<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(None)?;
        for _ in 0..10_000_000 {
            self.0.set(self.0.get() + 1);
            seq.serialize_element("capability")?;
        }
        seq.end()
    }
}

#[test]
fn oversized_hello_stops_during_serialization() {
    let produced = std::cell::Cell::new(0);
    match hello::encode_hello(&Endless(&produced)) {
        Err(HelloError::TooLarge { len }) => assert!(len > HELLO_MAX_LEN as usize),
        other => panic!("{other:?}"),
    }
    // Each item is 13 bytes of JSON: serialization stopped right after the limit.
    assert!(
        produced.get() <= HELLO_MAX_LEN as usize / 13 + 2,
        "{}",
        produced.get()
    );

    let mut big = offer(Layer::L1);
    big.capabilities = vec!["c".repeat(1000); 66];
    assert!(matches!(
        hello::encode_hello(&IpcHello::new(1, big)),
        Err(HelloError::TooLarge { .. })
    ));
    // Exactly at the limit still encodes.
    let exact = format!("\"{}\"", "x".repeat(HELLO_MAX_LEN as usize - 2));
    let frame =
        hello::encode_hello(&serde_json::from_str::<serde_json::Value>(&exact).unwrap()).unwrap();
    assert_eq!(&frame[..4], &HELLO_MAX_LEN.to_be_bytes());
    assert_eq!(frame.len(), 4 + HELLO_MAX_LEN as usize);
}
