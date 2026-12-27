//! Shared test fixture parameter: the object backends every jj test runs on
//! (R4.03 PR 6, ADR 0128 decision 6).

#![allow(
    clippy::print_stderr,
    dead_code,
    reason = "shared helpers; a failing test names the backend it ran on"
)]

use std::path::Path;

use jj_lib::settings::UserSettings;
use reef_lib::jj::{InitError, Repo};

/// Which object backend a test's fixture runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestBackend {
    /// jj's internal git backend.
    Git,
    /// [`reef_lib::jj::ReefBackend`].
    Reef,
}

/// The backends `Repo::gc` tests run on in R4.03 PR 6. The Reef backend joins
/// in R4.03 PR 7 (Backend::gc), when `GcError::NotGitBackend` goes.
#[allow(
    clippy::doc_markdown,
    reason = "the named deferral label names Backend::gc verbatim"
)]
pub(crate) const REPO_GC_BACKENDS: [TestBackend; 1] = [TestBackend::Git];

impl TestBackend {
    /// Both backends, git first.
    pub(crate) const ALL: [TestBackend; 2] = [TestBackend::Git, TestBackend::Reef];

    /// Prints the backend before a test body runs, so a failure in stderr names
    /// which backend broke.
    pub(crate) fn announce(self) {
        eprintln!("running on {self:?}");
    }

    /// Initializes a repository at `root` with this backend.
    pub(crate) async fn init(
        self,
        root: &Path,
        settings: &UserSettings,
    ) -> Result<Repo, InitError> {
        match self {
            TestBackend::Git => Repo::init_internal_git(root, settings).await,
            TestBackend::Reef => Repo::init_reef(root, settings).await,
        }
    }
}
