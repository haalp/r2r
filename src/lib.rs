//! r2r: move a Cargo crate onto Rattle.
//!
//! Rattle compiles `.rs` files directly as its Rust dialect, so a port is not a
//! rewrite. It is three jobs: find what Rattle refuses, lay the crate out the
//! way Rattle's Bazel rules expect, and (later) lift files to `.rt` so that
//! contracts can be added.

pub mod bold;
pub mod cargo;
pub mod cut;
pub mod expand;
pub mod finding;
pub mod fix;
pub mod manifest;
pub mod pin;
pub mod port;
pub mod report;
pub mod rules;
pub mod scan;
pub mod steps;
pub mod tree;
