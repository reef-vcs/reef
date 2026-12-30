//! jj-lib store factories with the `reef` backend (ADR 0128 decisions 6, 12 and 13).
//!
//! The working copy stays jj's, and so do the index, workspace, operation and operation heads
//! stores, each in another directory (`fence`); only the object backend is new. A store
//! remote is resolved from `.jj/repo/store/reef/remote.toml` through a [`SourceResolver`].

use std::io;
use std::path::Path;
use std::sync::Arc;

use jj_lib::backend::{Backend, BackendLoadError};
use jj_lib::default_backend_factories::default_backend_factories;
use jj_lib::repo::StoreFactories;
use jj_lib::simple_backend::SimpleBackend;
use jj_lib::simple_workspace_store::SimpleWorkspaceStore;
use reef_pack::ObjectSource;
use serde::{Deserialize, Serialize};

use super::fence::{ReefIndexStore, ReefOpHeadsStore, ReefOpStore, ReefWorkspaceStore};
use super::reef_backend::ReefBackend;

/// A repository's store remote, as `.jj/repo/store/reef/remote.toml` records it
/// (ADR 0128 decision 12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteConfig {
    /// The remote's name, such as `origin`.
    pub name: String,
    /// The store endpoint URL.
    pub url: String,
    /// The store repository id the remote serves.
    pub repository: String,
    /// The store's pinned certificate fingerprint, when one is configured.
    pub fingerprint: Option<String>,
}

/// Turns a store remote's configuration into an object source (ADR 0128
/// decision 13). The daemon implements this in R4.03 PR 10 and later.
pub trait SourceResolver: Send + Sync {
    /// The source for `remote`, or `None` when no source can reach it.
    fn resolve(&self, remote: &RemoteConfig) -> Option<Arc<dyn ObjectSource>>;
}

/// The resolver of a local-only repository: it has no remote sources.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSources;

impl SourceResolver for NoSources {
    fn resolve(&self, _remote: &RemoteConfig) -> Option<Arc<dyn ObjectSource>> {
        None
    }
}

/// Which object backend a loaded repository uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// jj's git backend.
    Git,
    /// [`ReefBackend`], over Reef objects and the local cache.
    Reef,
}

impl BackendKind {
    /// The backend's name: `git` or `reef`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Reef => "reef",
        }
    }
}

/// jj-lib's default store factories plus the `reef` backend and the stores that keep a Reef
/// repository's other files in directories of their own. The backend's factory reads
/// `remote.toml` under the store directory and resolves the source through `sources`; a
/// repository without `remote.toml` resolves to no remote.
pub fn store_factories(sources: Arc<dyn SourceResolver>) -> StoreFactories {
    let mut factories = default_backend_factories();
    // Reef repositories use git or reef; jj's Simple backend would otherwise
    // be reported as `BackendKind::Git` by `Repo::backend_kind`.
    factories.add_backend(
        SimpleBackend::NAME,
        Box::new(|_settings, _store_path| {
            Err(BackendLoadError::new(io::Error::new(
                io::ErrorKind::Unsupported,
                "the Simple backend is not a supported Reef repository",
            )))
        }),
    );
    factories.add_op_store(
        ReefOpStore::NAME,
        Box::new(|_settings, store_path, root_data| {
            Ok(Box::new(ReefOpStore::load(store_path, root_data)))
        }),
    );
    factories.add_op_heads_store(
        ReefOpHeadsStore::NAME,
        Box::new(|_settings, store_path| Ok(Box::new(ReefOpHeadsStore::load(store_path)))),
    );
    factories.add_index_store(
        ReefIndexStore::NAME,
        Box::new(|_settings, store_path| Ok(Box::new(ReefIndexStore::load(store_path)?))),
    );
    factories.add_workspace_store(
        ReefWorkspaceStore::NAME,
        Box::new(|_settings, store_path| Ok(Box::new(ReefWorkspaceStore::load(store_path)?))),
    );
    // jj writes its own name over a `workspace_store/type` it finds missing, as it can between
    // migration's renames, so that name does not say whose map this is.
    factories.add_workspace_store(
        SimpleWorkspaceStore::NAME,
        Box::new(|_settings, store_path| {
            Ok(if ReefWorkspaceStore::is_in(store_path)? {
                Box::new(ReefWorkspaceStore::load(store_path)?)
            } else {
                Box::new(SimpleWorkspaceStore::load(store_path)?)
            })
        }),
    );
    factories.add_backend(
        ReefBackend::NAME,
        Box::new(move |_settings, store_path| {
            let source = remote_source(&store_path.join("reef"), sources.as_ref())?;
            let backend = ReefBackend::load(store_path, source)?;
            Ok(Box::new(backend) as Box<dyn Backend>)
        }),
    );
    factories
}

/// The source for the remote in `reef_dir/remote.toml`, if there is one.
fn remote_source(
    reef_dir: &Path,
    sources: &dyn SourceResolver,
) -> Result<Option<Arc<dyn ObjectSource>>, BackendLoadError> {
    let path = reef_dir.join("remote.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(BackendLoadError::new(error)),
    };
    let remote: RemoteConfig = toml::from_str(&text).map_err(BackendLoadError::new)?;
    Ok(sources.resolve(&remote))
}
