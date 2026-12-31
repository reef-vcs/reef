//! What a test's fetch, push or guard left running. `pgrep`, never `ps`:
//! `ps` is setuid, and a macOS sandbox, the CI runner's too, refuses to run
//! it.

#![allow(unreachable_pub, reason = "a module of more than one test binary")]
#![allow(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::process::Command;
use std::time::{Duration, Instant};

/// The processes `pgrep` finds with `args`.
pub fn pgrep(args: &[&str]) -> Vec<i32> {
    let listed = Command::new("pgrep").args(args).output().unwrap();
    // 1 says there is none; anything else must not read as none.
    assert!(
        matches!(listed.status.code(), Some(0 | 1)),
        "pgrep {args:?}: {listed:?}"
    );
    String::from_utf8_lossy(&listed.stdout)
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect()
}

/// The processes whose command line holds `needle`, a test server's own left
/// out.
pub fn running(needle: &str) -> Vec<i32> {
    let server = pgrep(&["-f", "--", "--stateless-rpc"]);
    let mut found = pgrep(&["-f", "--", needle]);
    found.retain(|pid| !server.contains(pid));
    found
}

/// What [`running`] still finds after three seconds: what a fetch or push
/// left behind.
pub fn left_running(needle: &str) -> Vec<i32> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let found = running(needle);
        if found.is_empty() || Instant::now() >= deadline {
            return found;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
