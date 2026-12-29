//! Pure domain logic shared by the backend, simulator and protocol tests.
//!
//! No I/O lives here. Everything in this crate is deterministic and unit-testable.

pub mod config;
pub mod influx;
pub mod ota;
pub mod protocol;
pub mod topic;
