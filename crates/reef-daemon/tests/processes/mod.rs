//! What a test's fetch, push or guard left running.

#![allow(unreachable_pub, reason = "a module of more than one test binary")]
#![allow(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::process::Command;
use std::time::{Duration, Instant};

/// The processes whose command line holds `needle`, a test server's own left
/// out: what a fetch or push left running.
pub fn left_running(needle: &str) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let listed = Command::new("ps")
            .args(["-A", "-ww", "-o", "pid=,stat=,command="])
            .output()
            .unwrap();
        let found: Vec<String> = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter(|line| line.contains(needle) && !line.contains("--stateless-rpc"))
            // A dead process not yet reaped runs nothing.
            .filter(|line| !line.split_whitespace().nth(1).is_some_and(|s| s.starts_with('Z')))
            .map(str::to_owned)
            .collect();
        if found.is_empty() || Instant::now() >= deadline {
            return found;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
