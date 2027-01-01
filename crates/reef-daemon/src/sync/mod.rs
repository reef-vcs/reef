//! The daemon's side of a store (R4.03, ADR 0127). PR 10c-1 pushes; PR 11 adds cloning,
//! following and the reset.

mod push;

#[cfg(feature = "testing")]
pub use push::PushPoint;
pub use push::{StorePush, StorePushError, StorePushTarget, StorePushed, StorePushes, push};
