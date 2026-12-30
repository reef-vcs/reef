//! The git guard (`reef_client::git_guard`) for the daemon's tests.

fn main() -> std::process::ExitCode {
    reef_client::git_guard::run()
}
