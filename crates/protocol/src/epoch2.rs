//! Epoch 2 Protobuf schemas (`docs/design/EPOCH2.md` §2, §5).
//!
//! The code is generated from `crates/protocol/proto/teammate/*/v1` by
//! `cargo xtask protocol generate` and committed under `src/generated/`; never edit it by
//! hand. These modules are separate from the Epoch 1 JSON types in this crate and are not
//! on any wire yet. L0 stays JSON and never uses them.
//!
//! [`hello`] is the Epoch 2 L0 Hello/Ack and cross-epoch classification; [`frame`] is the
//! layered frame codec used after the Hello; [`io`] reads both from an async stream;
//! [`cross_epoch`] runs the first frame on a live connection and turns a Foreign peer into a
//! terminal refusal. None of them is wired into a default connection yet.

pub mod cross_epoch;
pub mod frame;
pub mod hello;
pub mod io;

/// L1: Desktop/CLI <-> local `tmated`.
#[allow(clippy::all, clippy::pedantic, missing_docs)]
pub mod l1 {
    include!("generated/teammate.l1.v1.rs");
}

/// L2: `tmated` <-> `tmate-runner`. Never references L1 or L3.
#[allow(clippy::all, clippy::pedantic, missing_docs)]
pub mod l2 {
    include!("generated/teammate.l2.v1.rs");
}

/// L3: `tmated` <-> `tmated` Mesh data plane.
#[allow(clippy::all, clippy::pedantic, missing_docs)]
pub mod l3 {
    include!("generated/teammate.l3.v1.rs");
}
