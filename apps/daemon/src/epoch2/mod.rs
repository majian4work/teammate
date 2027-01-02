//! Epoch 2 L1 Delta Push (`docs/design/EPOCH2.md` §9): the revision stream kernel and the
//! layered-frame connection server, fed from committed daemon state by the publisher. Not
//! wired into the default Epoch 1 entry point (switched over in E2-40); the Epoch 1
//! `Subscribe` path in `lib.rs` is unchanged.

pub mod delta_hub;
pub mod l1_server;
mod projection;
pub mod publisher;

#[cfg(all(test, unix))]
mod ipc_e2e_tests;
#[cfg(test)]
mod mesh_tests;
#[cfg(test)]
mod publisher_tests;
#[cfg(test)]
mod tests;
