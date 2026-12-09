//! Hot swap for Rust programs. `huss-transform` makes the functions of a crate replaceable,
//! `huss-runtime` loads the code that replaces them, and this crate builds that code and drives the
//! whole: the cargo wrapper that records what was compiled, the shared libraries of a swap, and the
//! watcher that decides between a swap and a restart.

pub mod cargo;
pub mod classify;
pub mod elf;
pub mod event;
pub mod hot;
pub mod native;
pub mod replay;
pub mod report;
pub mod split;

pub use huss_split::profile;
