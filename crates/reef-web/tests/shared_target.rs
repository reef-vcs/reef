//! Two checkouts of this crate sharing one target directory, as Reef
//! workspaces do under one `CARGO_TARGET_DIR` (#386): a build in the second
//! must read its own files, even after the first is gone.

#![allow(
    clippy::expect_used,
    reason = "test helpers; a panic is the failure report"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

/// A workspace root holding a copy of this crate at `crates/reef-web`, the
/// same relative path in every copy, so cargo gives both the same units.
fn checkout(root: &Path) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crate_dir = root.join("crates/reef-web");
    for entry in ["src", "placeholder"] {
        copy_tree(&source.join(entry), &crate_dir.join(entry));
    }
    for file in ["Cargo.toml", "README.md", "build.rs"] {
        fs::copy(source.join(file), crate_dir.join(file)).expect("copy");
    }
    fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/reef-web"]
resolver = "3"

[workspace.package]
version = "0.0.0"
edition = "2024"
rust-version = "1.97.1"
license = "Apache-2.0"
repository = "https://example.invalid"
homepage = "https://example.invalid"
authors = ["test"]

[workspace.lints.rust]
"#,
    )
    .expect("write the workspace manifest");
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create directory");
    for entry in fs::read_dir(from).expect("read directory") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy");
        }
    }
}

fn cargo(root: &Path, target: &Path, args: &[&str]) {
    let output = Command::new(env!("CARGO"))
        .args(args)
        .args(["--offline", "--quiet", "--target-dir"])
        .arg(target)
        .current_dir(root)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("run cargo");
    assert!(
        output.status.success(),
        "cargo {args:?} in {} failed:\n{}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_build_in_one_checkout_does_not_read_another() {
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR")).join("shared-target");
    let _ = fs::remove_dir_all(&scratch);
    let (first, second, target) = (
        scratch.join("first"),
        scratch.join("second"),
        scratch.join("target"),
    );
    // The second exists before the first builds, as when agents work at
    // once, so cargo takes the build script's output as fresh in it.
    checkout(&first);
    checkout(&second);
    cargo(&first, &target, &["build"]);
    fs::remove_dir_all(&first).expect("remove the first checkout");
    // A unit the first never built compiles the crate again in the second.
    cargo(&second, &target, &["test", "--no-run"]);
    let _ = fs::remove_dir_all(&scratch);
}
