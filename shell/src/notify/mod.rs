//! Banners (R3.39, R3.41): the desktop's own notification service on each
//! platform the app builds for.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
pub use linux::{init, post, retract, take_activation_token};
#[cfg(target_os = "macos")]
pub use macos::{init, post, refresh, retract};
