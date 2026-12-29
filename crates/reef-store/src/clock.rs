//! The store's clocks. Timestamps it records come from [`Clock::now_ms`];
//! durations that must go on counting while the host sleeps, such as how long
//! the ownership of the bucket stays valid (ADR 0129 decision 8), come from
//! [`Clock::boot_now`].

use std::time::{Duration, SystemTime};

use nix::time::{ClockId, clock_gettime};

/// What the store asks for the time. A method on a trait, so that a test can
/// move both clocks without waiting.
pub trait Clock: Send + Sync + 'static {
    /// Milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;
    /// Time since a fixed point before the process started, counting suspend.
    fn boot_now(&self) -> Duration;
}

/// The machine's clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| {
                i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
            })
    }

    fn boot_now(&self) -> Duration {
        boot_now()
    }
}

/// Suspend-counting monotonic time: `CLOCK_BOOTTIME` on Linux, and Apple's
/// `CLOCK_MONOTONIC`, which counts sleep. `std::time::Instant` is Linux's
/// `CLOCK_MONOTONIC`, which does not.
pub fn boot_now() -> Duration {
    #[cfg(target_os = "linux")]
    const BOOT: ClockId = ClockId::CLOCK_MONOTONIC;
    #[cfg(not(target_os = "linux"))]
    const BOOT: ClockId = ClockId::CLOCK_MONOTONIC;
    #[allow(
        clippy::expect_used,
        reason = "clock_gettime fails only for a clock the kernel lacks, and both are always there"
    )]
    let now = clock_gettime(BOOT).expect("the boot clock can be read");
    Duration::from(now)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::process::Command;

    use super::*;

    /// A suspend moves the boot clock and not the monotonic one, and nothing
    /// short of one does; a Linux time namespace shifts only the boot clock
    /// the same way. So the test reads `boot_now` from a copy of itself
    /// started a day ahead on that clock: with any other clock the day is
    /// missing. Stopping a process would not do, because every clock runs on.
    #[test]
    fn boot_now_counts_a_suspend() {
        const CHILD: &str = "REEF_STORE_BOOT_NOW_CHILD";
        const DAY: Duration = Duration::from_hours(24);
        if std::env::var_os(CHILD).is_some() {
            println!("boot_now_ns={}", boot_now().as_nanos());
            return;
        }
        if !cfg!(target_os = "linux") {
            println!("skipped: time namespaces are Linux's");
            return;
        }
        let before = boot_now();
        // An unprivileged user namespace first, then root, as on a CI runner.
        let launchers: [&[&str]; 2] = [
            &["unshare", "--user", "--map-root-user"],
            &["sudo", "-n", "unshare"],
        ];
        let mut refusals = String::new();
        for launcher in launchers {
            let output = Command::new(launcher[0])
                .args(&launcher[1..])
                .args(["--time", "--boottime"])
                .arg(DAY.as_secs().to_string())
                .args(["--fork", "env"])
                .arg(format!("{CHILD}=1"))
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "clock::tests::boot_now_counts_a_suspend"])
                .arg("--nocapture")
                .output();
            let output = match output {
                Ok(output) => output,
                Err(error) => {
                    let _ = writeln!(refusals, "{}: {error}", launcher[0]);
                    continue;
                }
            };
            let stdout = String::from_utf8_lossy(&output.stdout);
            let Some((_, tail)) = stdout.split_once("boot_now_ns=") else {
                refusals.push_str(&String::from_utf8_lossy(&output.stderr));
                continue;
            };
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            let child = Duration::from_nanos(digits.parse().unwrap());
            let moved = child.saturating_sub(before);
            assert!(
                moved >= DAY && moved < DAY + Duration::from_mins(10),
                "a day on the boot clock moved boot_now by {moved:?}"
            );
            return;
        }
        assert!(
            std::env::var_os("REEF_STORE_TESTS_REQUIRE_SERVICES").is_none_or(|v| v != "1"),
            "a time namespace is required here, and was refused:\n{refusals}"
        );
        println!("skipped: no time namespace: {refusals}");
    }
}
