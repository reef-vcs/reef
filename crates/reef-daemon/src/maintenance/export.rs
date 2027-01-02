//! `MaintenanceService.ExportRepository` (R4.16, ADR 0132): a Reef-backend repository
//! written out as a new bare git repository.
//!
//! The repository's thread only loads the head. The walk runs on the blocking pool over
//! that loaded repository, so the repository's other work goes on while it does. A run
//! holds the daemon's maintenance lock, so that no GC removes what it reads and no second
//! export or migration check runs beside it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use futures::FutureExt as _;
use reef_api::v1;
use reef_lib::error::{Classify, ErrorKind, classify_by_source};
use reef_lib::jj::git_export::{
    DirExport, ExportDirError, ExportError, ExportProgress, ExportRequest, ExportStep,
    NotExportable, Why, export_to_dir, find_originals, git_pushes, select_branches,
};
use reef_lib::jj::push::{PushError, with_current_git_config};
use reef_lib::jj::{BackendError, ReadonlyRepo};

use crate::daemon::AppState;
use crate::db::DbError;
use crate::disk::volume;
use crate::error::{Advice, Advise};
use crate::model::RepositoryRecord;
use crate::read::ReadError;
use crate::repo::{RepoHandle, RepoThreadError};

/// The most bytes of names one [`v1::ExportListing`] holds, well under the size of a
/// message a client takes.
const LISTING_BYTES: usize = 1 << 20;

/// Why a repository was not exported. The target is then as it was.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExportRepositoryError {
    /// A git-backed repository, which is ordinary git already.
    #[error(
        "this repository keeps its history in git already, so there is nothing to export and \
         nothing was"
    )]
    AlreadyGit {
        /// The `git push` of each destination.
        pushes: Vec<String>,
    },
    /// A path the daemon would read or write is not absolute.
    #[error("{field} is not an absolute path")]
    NotAbsolute {
        /// The request's field.
        field: &'static str,
    },
    /// The daemon's shutdown stopped the export, which removed what it made.
    #[error("the daemon is stopping, so the export did not finish: run it again")]
    Stopping,
    /// The export failed.
    #[error(transparent)]
    Export(#[from] ExportDirError),
    /// The git configuration could not be read.
    #[error(transparent)]
    Push(#[from] PushError),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The repository could not be loaded.
    #[error(transparent)]
    Read(#[from] ReadError),
    /// The repository's thread is gone.
    #[error(transparent)]
    Thread(#[from] RepoThreadError),
    /// The volume of the target could not be asked how full it is.
    #[error("cannot read {}", path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// The failure.
        source: io::Error,
    },
}

impl Classify for ExportRepositoryError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::AlreadyGit { .. } => ErrorKind::Unsupported,
            Self::NotAbsolute { .. } => ErrorKind::InvalidArgument,
            Self::Stopping => ErrorKind::Unavailable,
            Self::Export(error) => error.kind(),
            Self::Push(error) => error.kind(),
            Self::Db(error) => error.kind(),
            Self::Read(error) => error.kind(),
            Self::Thread(error) => error.kind(),
            Self::Io { source, .. } => classify_by_source(source),
        }
    }
}

impl Advise for ExportRepositoryError {
    fn advice(&self) -> Option<Advice> {
        let hint = match self {
            Self::AlreadyGit { pushes } => format!(
                "Push it with git: {}. Do not use `git push --mirror` or `git clone --mirror`: \
                 they take `refs/jj/keep/*` with them, drafts among them.",
                pushes
                    .iter()
                    .map(|push| format!("`{push}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::NotAbsolute { .. } => {
                "Give an absolute path: the daemon does not know your directory.".to_owned()
            }
            Self::Export(error) => export_hint(error)?,
            Self::Db(error) => return error.advice(),
            Self::Read(error) => return error.advice(),
            _ => return None,
        };
        Some(Advice::hint(hint))
    }
}

/// What to do about a failed export.
fn export_hint(error: &ExportDirError) -> Option<String> {
    let hint = match error {
        ExportDirError::Occupied { .. } => {
            "Name a directory that is not there. To bring an older export up to date, export \
             to a new directory and `git push` from it."
        }
        ExportDirError::NoCommit(_) => "Name a branch to export with `--bookmark <name>`.",
        ExportDirError::NoBookmark(_) => "`reef log` shows the bookmarks there are.",
        ExportDirError::Originals { .. } => {
            "Name the git repository this was migrated from with `--from-git <dir>`, or move \
             the one that cannot be read out of the way."
        }
        ExportDirError::Export(ExportError::Refused {
            why: NotExportable::TreeDiffers { .. },
            ..
        }) => {
            "Name the git repository this was migrated from with `--from-git <dir>`, or export \
             on the machine that migrated it."
        }
        ExportDirError::Export(ExportError::Refused { .. }) => {
            "Leave that branch out, or rewrite the commit named (`reef show <commit>` shows \
             it) so that git can hold it."
        }
        ExportDirError::Export(ExportError::Backend(BackendError::ObjectNotFound { .. })) => {
            "This repository does not hold that object, so it cannot be exported whole: \
             restore it from a backup (`reef restore`), or export on a machine that holds it."
        }
        _ => return None,
    };
    Some(hint.to_owned())
}

/// What `ExportRepository` was asked.
#[derive(Debug)]
pub struct ExportInput {
    /// The repository.
    pub repo: RepositoryRecord,
    /// The target, absolute.
    pub dir: PathBuf,
    /// The bookmarks named by hand.
    pub bookmarks: Vec<String>,
    /// The git repository named by hand, absolute.
    pub from_git: Option<PathBuf>,
}

impl ExportInput {
    /// Reads a request's paths, which the daemon takes only absolute.
    pub fn new(
        repo: RepositoryRecord,
        request: v1::ExportRepositoryRequest,
    ) -> Result<Self, ExportRepositoryError> {
        let absolute = |field, text: String| {
            let path = PathBuf::from(text);
            if path.is_absolute() {
                Ok(path)
            } else {
                Err(ExportRepositoryError::NotAbsolute { field })
            }
        };
        Ok(Self {
            repo,
            dir: absolute("dir", request.dir)?,
            bookmarks: request.bookmarks,
            from_git: (!request.from_git.is_empty())
                .then(|| absolute("from_git", request.from_git))
                .transpose()?,
        })
    }
}

/// Why a git-backed repository is not exported: it names the `git push` to use instead.
pub async fn already_git(
    state: &AppState,
    repo: &RepositoryRecord,
    handle: &RepoHandle,
) -> ExportRepositoryError {
    let pushes = async {
        let destinations = state.db.landing_destinations(repo.id)?;
        handle
            .call_async(move |head| {
                async move {
                    // A remote added since the daemon loaded the repository counts.
                    let loaded =
                        with_current_git_config(&head.repo.readonly(), head.repo.repo_path())
                            .await?;
                    Ok::<_, ExportRepositoryError>(git_pushes(&loaded, &destinations))
                }
                .boxed_local()
            })
            .await?
    };
    match pushes.await {
        Ok(pushes) => ExportRepositoryError::AlreadyGit {
            pushes: pushes.unwrap_or_default(),
        },
        Err(error) => error,
    }
}

/// Exports `input`'s repository. `cancel` stops it, and `progress` is told how far it has
/// got.
pub async fn run(
    state: &AppState,
    handle: &RepoHandle,
    input: ExportInput,
    cancel: Arc<AtomicBool>,
    mut progress: impl FnMut(ExportProgress) + Send + 'static,
) -> Result<(v1::RepositoryExport, Vec<v1::ExportListing>), ExportRepositoryError> {
    // The only job on the repository's thread: a `jj` command may have moved the head.
    let loaded = state.reads.current(handle).await?;
    let destinations = state.db.landing_destinations(input.repo.id)?;
    let floor = disk_floor(state, &input.dir)?;
    state
        .reads
        .run_unbounded(handle, move || async move {
            export(&loaded, &destinations, input, floor, &cancel, &mut progress).await
        })
        .await?
}

async fn export(
    repo: &ReadonlyRepo,
    destinations: &reef_lib::jj::revset::Destinations,
    input: ExportInput,
    min_free_bytes: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(ExportProgress),
) -> Result<(v1::RepositoryExport, Vec<v1::ExportListing>), ExportRepositoryError> {
    let root = input.repo.root.as_path();
    let selected = select_branches(repo, root, destinations, &input.bookmarks).await?;
    let originals = input.from_git.or_else(|| find_originals(repo, root));
    let request = ExportRequest {
        branches: &selected.branches,
        originals: originals.as_deref(),
        min_free_bytes,
        history: &selected.history,
        cancel,
    };
    let made = export_to_dir(repo, &input.dir, &request, progress).await?;
    let summary = v1::RepositoryExport {
        repo_id: input.repo.id.as_hex(),
        dir: input.dir.to_string_lossy().into_owned(),
        from_git: originals
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
        commits: made.history.commits,
        trees: made.history.trees,
        blobs: made.history.blobs,
        tag_objects: made.tag_objects,
        pack_bytes: made.pack_bytes,
        lfs_pointers: made.history.lfs_pointers,
        changed_change_ids: made.history.changed_change_ids,
    };
    Ok((summary, listings(made)))
}

/// The free space to keep on the volume of the directory `dir` is to be in.
fn disk_floor(state: &AppState, dir: &Path) -> Result<u64, ExportRepositoryError> {
    let parent = dir.parent().unwrap_or(dir);
    let space = volume::space(parent).map_err(|source| ExportRepositoryError::Io {
        path: parent.to_owned(),
        source,
    })?;
    Ok(state
        .config
        .file
        .disk
        .floor
        .resolve(space.total, volume::auto_floor))
}

/// The lists of `made`, cut into messages of at most about [`LISTING_BYTES`].
fn listings(made: DirExport) -> Vec<v1::ExportListing> {
    let mut listings = Listings::default();
    for (name, id) in made.refs {
        let id = id.to_string();
        listings.room(name.len() + id.len());
        listings.current.refs.push(v1::ExportedRef { name, id });
    }
    for name in made.plain_tags {
        listings.room(name.len());
        listings.current.plain_tags.push(name);
    }
    for left in made.left_out {
        let (reason, count) = reason(left.why);
        listings.room(left.name.len());
        listings.current.left_out.push(v1::ExportLeftOut {
            name: left.name,
            reason: reason.into(),
            count,
        });
    }
    for path in made.unfinished {
        let path = path.to_string_lossy().into_owned();
        listings.room(path.len());
        listings.current.unfinished.push(path);
    }
    if listings.bytes > 0 {
        listings.full.push(listings.current);
    }
    listings.full
}

#[derive(Default)]
struct Listings {
    full: Vec<v1::ExportListing>,
    current: v1::ExportListing,
    bytes: usize,
}

impl Listings {
    /// Starts another message if `bytes` more would not fit in this one.
    fn room(&mut self, bytes: usize) {
        // Each entry also costs its tags and lengths on the wire.
        let bytes = bytes + 16;
        if self.bytes > 0 && self.bytes + bytes > LISTING_BYTES {
            self.full.push(std::mem::take(&mut self.current));
            self.bytes = 0;
        }
        self.bytes += bytes;
    }
}

fn reason(why: Why) -> (v1::ExportLeftOutReason, u64) {
    use v1::ExportLeftOutReason as Reason;
    let reason = match why {
        Why::NotAsked => Reason::NotAsked,
        Why::NotInOriginals => Reason::NotInOriginals,
        Why::OutsideHistory => Reason::OutsideHistory,
        Why::NoTag => Reason::NoTag,
        Why::Conflicted => Reason::Conflicted,
        Why::Symbolic => Reason::Symbolic,
        Why::Unreadable => Reason::Unreadable,
        Why::NotUtf8 => Reason::NotUtf8,
        Why::NotBranchOrTag => Reason::NotBranchOrTag,
        Why::KeptByJj(count) => return (Reason::KeptByJj, count),
        _ => Reason::Unspecified,
    };
    (reason, 0)
}

/// A step of an export as the API reports it.
pub fn progress_event(progress: ExportProgress) -> v1::ExportRepositoryResponse {
    let step = match progress.step {
        ExportStep::Writing => v1::ExportStep::Writing,
        ExportStep::ReadingBack => v1::ExportStep::ReadingBack,
    };
    v1::ExportRepositoryResponse {
        event: Some(v1::export_repository_response::Event::Progress(
            v1::ExportProgress {
                step: step.into(),
                done: progress.done,
                total: progress.total,
            },
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error names the object, and says where else it may be had.
    #[test]
    fn a_missing_object_says_what_to_do() {
        let hash = "07".repeat(32);
        let missing = BackendError::ObjectNotFound {
            object_type: "file".to_owned(),
            hash: hash.clone(),
            source: None,
        };
        let error = ExportRepositoryError::Export(ExportDirError::Export(missing.into()));
        let said = reef_lib::error::ErrorChain(&error).to_string();
        assert!(said.contains(&hash), "{said}");
        let hint = crate::error::advice_of(&error).unwrap().hint;
        assert!(hint.contains("reef restore"), "{hint}");
    }

    /// No message holds more than a client takes, and no entry is lost or said twice.
    #[test]
    fn long_lists_are_cut_into_messages() {
        let mut listings = Listings::default();
        let names: Vec<String> = (0..5_000).map(|n| format!("{n:01000}")).collect();
        for name in &names {
            listings.room(name.len());
            listings.current.plain_tags.push(name.clone());
        }
        listings.full.push(listings.current);
        assert!(listings.full.len() > 4, "{}", listings.full.len());
        for listing in &listings.full {
            let bytes: usize = listing.plain_tags.iter().map(String::len).sum();
            assert!(bytes <= LISTING_BYTES, "{bytes}");
        }
        let found: Vec<String> = listings
            .full
            .into_iter()
            .flat_map(|listing| listing.plain_tags)
            .collect();
        assert_eq!(found, names);
    }
}
