//! Epoch 2 L1 Delta Push (`docs/design/EPOCH2.md` §9): the revision stream kernel and the
//! layered-frame connection server. Not wired into the default Epoch 1 entry point; the
//! Epoch 1 `Subscribe` path in `lib.rs` is unchanged.

pub mod delta_hub;
pub mod l1_server;

#[cfg(test)]
mod tests;
