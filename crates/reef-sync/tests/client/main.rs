//! The store client against `MemoryStore`, and against a fake store that
//! misbehaves, over TLS on loopback with tokio's paused clock.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod fake;
mod hostile;
mod limits;
mod positions;
mod retry;
mod support;
mod token;
mod update_refs;
