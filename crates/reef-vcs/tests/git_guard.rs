//! `reef` as the git guard (R4.14): the mode the daemon asks for in the
//! environment, which no one sees in the help.

#![allow(clippy::unwrap_used, reason = "a panic is the failure report")]

use std::process::Command;

use reef_client::git_guard::{ENV, Order, Report};

#[test]
fn reef_runs_git_as_a_guard_and_does_not_advertise_it() {
    let tmp = tempfile::tempdir().unwrap();
    let order = Order {
        git: "/bin/echo".into(),
        parent: std::process::id(),
        deadline_ms: 60_000,
        memory: 1 << 30,
        report: tmp.path().join("report"),
        cancel: tmp.path().join("cancel"),
    };
    // Git's own arguments, which `reef`'s parser would refuse.
    let output = Command::new(env!("CARGO_BIN_EXE_reef"))
        .env(ENV, serde_json::to_string(&order).unwrap())
        .args(["-c", "core.fsmonitor=false", "--git-dir", "x", "push"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"-c core.fsmonitor=false --git-dir x push\n");
    assert!(Report::read(&order.report).started);

    let help = Command::new(env!("CARGO_BIN_EXE_reef"))
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8(help.stdout).unwrap().to_lowercase();
    assert!(!help.contains("guard"), "{help}");
}
