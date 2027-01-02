//! What Reef recorded under git ids, on a repository that was migrated to the Reef backend
//! (ADR 0128 decision 16 and its amendments).
//!
//! Two tables say what a git id is now. `git_map` holds the checked pairs. The migrator's
//! record holds what it converted, checked or not. A read that **grants** (a sign-off, a
//! pass, a carried approval) takes a checked pair only, from
//! [`git_check`](super::git_check)'s `checked_commit` and `checked_tree`. One that
//! **refuses, protects or shows** takes the record too, from here, and every answer says
//! which it is ([`Translated`], [`OldNames`]): a reader takes `protecting` to use both, and
//! has to name `Checked` or `checked` to grant on one.
//!
//! Only a migrated repository has an [`OldIds`]. Nothing else pays a lookup.

use std::sync::Arc;

use jj_lib::backend::BackendError;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_objects::ObjectId;
use reef_objects::git::hex;
use reef_pack::{MapKind, ObjectCache};

use super::git_check::{git_id_bytes, other, reef_id};
use super::reef_backend::ReefBackend;

/// The Reef id a git id names now, by how it is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Translated {
    /// A checked pair: it may grant, refuse, protect and be shown.
    Checked(String),
    /// Only the migrator's record says it: it may refuse, protect and be shown.
    Recorded(String),
}

impl Translated {
    /// The id, for a read that refuses, protects or shows, and grants nothing on it.
    pub fn protecting(self) -> String {
        match self {
            Self::Checked(id) | Self::Recorded(id) => id,
        }
    }
}

/// The git ids a Reef commit or tree was known by, by how each is known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OldNames {
    checked: Vec<String>,
    recorded: Vec<String>,
}

impl OldNames {
    /// Those of a checked pair: what a grant may read under.
    pub fn checked(&self) -> &[String] {
        &self.checked
    }

    /// Those only the record knows: nothing read under one may satisfy anything.
    pub fn recorded(&self) -> &[String] {
        &self.recorded
    }

    /// All of them, for a read that refuses, protects or shows, and grants nothing.
    pub fn protecting(&self) -> impl Iterator<Item = &String> {
        self.checked.iter().chain(&self.recorded)
    }
}

/// The translator of a migrated repository's old ids.
#[derive(Clone)]
pub struct OldIds {
    cache: Arc<ObjectCache>,
}

impl std::fmt::Debug for OldIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OldIds").finish_non_exhaustive()
    }
}

impl OldIds {
    /// `repo`'s, when it was migrated: its store holds the migrator's record.
    pub fn of(repo: &ReadonlyRepo) -> Result<Option<OldIds>, BackendError> {
        let Some(backend) = repo.store().backend_impl::<ReefBackend>() else {
            return Ok(None);
        };
        let cache = backend.cache();
        if cache.migration_record().map_err(other)?.is_none() {
            return Ok(None);
        }
        Ok(Some(OldIds {
            cache: Arc::clone(cache),
        }))
    }

    /// What the git commit id `git` names now; `None` for an id that is not a git id, or
    /// that nothing translates.
    pub fn commit(&self, git: &str) -> Result<Option<Translated>, BackendError> {
        self.translated(MapKind::Commit, git)
    }

    /// [`OldIds::commit`] for a tree id.
    pub fn tree(&self, git: &str) -> Result<Option<Translated>, BackendError> {
        self.translated(MapKind::Tree, git)
    }

    /// The git ids the Reef commit `reef` was converted from.
    pub fn names_of_commit(&self, reef: &str) -> Result<OldNames, BackendError> {
        self.names(MapKind::Commit, reef)
    }

    /// [`OldIds::names_of_commit`] for a tree.
    pub fn names_of_tree(&self, reef: &str) -> Result<OldNames, BackendError> {
        self.names(MapKind::Tree, reef)
    }

    fn translated(&self, kind: MapKind, git: &str) -> Result<Option<Translated>, BackendError> {
        let Some(git) = git_id_bytes(git) else {
            return Ok(None);
        };
        if let Some(reef) = self.cache.git_map().to_reef(kind, &git).map_err(other)? {
            return Ok(Some(Translated::Checked(reef.hex())));
        }
        let Some(record) = self.cache.migration_record().map_err(other)? else {
            return Ok(None);
        };
        let row = record.get(kind, &git).map_err(other)?;
        Ok(row.map(|row| Translated::Recorded(row.reef_id.hex())))
    }

    fn names(&self, kind: MapKind, reef: &str) -> Result<OldNames, BackendError> {
        let Some(reef): Option<ObjectId> = reef_id(reef) else {
            return Ok(OldNames::default());
        };
        let map = self.cache.git_map();
        let checked = map.to_git(kind, &reef).map_err(other)?;
        let recorded = match self.cache.migration_record().map_err(other)? {
            Some(record) => record.git_ids(kind, &reef).map_err(other)?,
            None => Vec::new(),
        };
        Ok(OldNames {
            recorded: recorded
                .iter()
                .filter(|id| !checked.contains(id))
                .map(|id| hex(id))
                .collect(),
            checked: checked.iter().map(|id| hex(id)).collect(),
        })
    }
}

/// `commit` as the commit it was converted to, when it is a git id of `ids`' repository:
/// for a read that protects it.
pub(super) fn protected_commit(
    ids: &OldIds,
    commit: &jj_lib::backend::CommitId,
) -> Result<jj_lib::backend::CommitId, BackendError> {
    let found = ids.commit(&commit.hex())?.map(Translated::protecting);
    Ok(found
        .and_then(jj_lib::backend::CommitId::try_from_hex)
        .unwrap_or_else(|| commit.clone()))
}
