//! Which commit wrote each line of a file (R3.37, ADR 0101): jj's
//! annotation over every ancestor of a commit, compacted to spans.

use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::revset::{ResolvedRevsetExpression, RevsetExpression};

use super::files::{self, FileError, MAX_READ_BYTES};
use super::repo::{ChangeIdHex, CommitIdHex};
use crate::error::{Classify, ErrorKind};

/// The most spans one annotation returns.
pub const MAX_SPANS: usize = 1_000;

/// Which lines of a file to annotate, 1-based and inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lines {
    /// Every line.
    Whole,
    /// One range, 1-based and inclusive.
    Range {
        /// The first line.
        start: u32,
        /// The last line, inclusive.
        end: u32,
    },
}

/// Consecutive lines one commit wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    /// The first line, 1-based, in the file at the revision.
    pub start: u32,
    /// The last line, inclusive.
    pub end: u32,
    /// The commit that wrote them.
    pub commit: CommitIdHex,
    /// Its change.
    pub change: ChangeIdHex,
    /// Where the first of them is in that commit's version, 1-based.
    pub origin: u32,
    /// The lines with their newlines, when the caller asked for them.
    pub text: Option<Vec<u8>>,
}

/// A file's lines, each span naming the commit that wrote them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Annotation {
    /// How many lines the file has at the revision.
    pub line_count: u32,
    /// The asked-for lines, in order.
    pub spans: Vec<Span>,
    /// More than [`MAX_SPANS`] spans: ask again from the line after the last.
    pub truncated: bool,
}

/// Why a file could not be annotated.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AnnotateError {
    /// The file could not be read at the revision.
    #[error(transparent)]
    File(#[from] FileError),
    /// The file is larger than an annotation reads.
    #[error("{path} is {size} bytes, more than the {limit} an annotation reads")]
    TooLarge {
        /// The path.
        path: String,
        /// Its size.
        size: u64,
        /// The limit.
        limit: u64,
    },
    /// A line range outside the file.
    #[error("lines {start}-{end} are not in {path}, which has {line_count}")]
    Lines {
        /// The path.
        path: String,
        /// The first line asked for.
        start: u32,
        /// The last line asked for.
        end: u32,
        /// How many lines the file has.
        line_count: u32,
    },
    /// The annotation's revset walk failed.
    #[error("annotating {path} failed: {message}")]
    Walk {
        /// The path.
        path: String,
        /// The error, as text.
        message: String,
    },
}

impl Classify for AnnotateError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::File(error) => error.kind(),
            Self::TooLarge { .. } => ErrorKind::Conflict,
            Self::Lines { .. } => ErrorKind::InvalidArgument,
            Self::Walk { .. } => ErrorKind::Internal,
        }
    }
}

/// Annotate `path` at `commit`: each line's origin commit, compacted to
/// spans, within `lines`; `with_text` keeps each span's bytes.
pub async fn annotate(
    repo: &ReadonlyRepo,
    commit: &CommitIdHex,
    path: &RepoPath,
    lines: Lines,
    with_text: bool,
) -> Result<Annotation, AnnotateError> {
    let read = files::read_file(repo, commit, path, 0, 1).await?;
    if read.size > u64::try_from(MAX_READ_BYTES).unwrap_or(u64::MAX) {
        return Err(AnnotateError::TooLarge {
            path: read.entry.path,
            size: read.size,
            limit: u64::try_from(MAX_READ_BYTES).unwrap_or(u64::MAX),
        });
    }
    let commit = repo
        .store()
        .get_commit_async(&commit.to_id())
        .await
        .map_err(FileError::from)?;
    let mut annotator = jj_lib::annotate::FileAnnotator::from_commit(&commit, path)
        .await
        .map_err(FileError::from)?;
    let domain: std::sync::Arc<ResolvedRevsetExpression> = RevsetExpression::all();
    annotator
        .compute(repo, &domain)
        .await
        .map_err(|error| AnnotateError::Walk {
            path: path.as_internal_file_string().to_owned(),
            message: error.to_string(),
        })?;
    let annotation = annotator.to_annotation();
    let file = path.as_internal_file_string().to_owned();
    let line_count = u32::try_from(annotation.line_origins().count()).unwrap_or(u32::MAX);
    let (start, end) = match lines {
        Lines::Whole => (1, line_count),
        Lines::Range { start, end } => {
            if start == 0 || end < start || end > line_count {
                return Err(AnnotateError::Lines {
                    path: file,
                    start,
                    end,
                    line_count,
                });
            }
            (start, end)
        }
    };
    let mut spans: Vec<Span> = Vec::new();
    let mut truncated = false;
    if line_count > 0 {
        for (index, (origin, text)) in annotation.line_origins().enumerate() {
            let line = u32::try_from(index).unwrap_or(u32::MAX).saturating_add(1);
            if line < start {
                continue;
            }
            if line > end {
                break;
            }
            let origin = origin.unwrap_or_else(|origin| origin);
            if let Some(last) = spans.last_mut()
                && last.commit == CommitIdHex::of(origin.commit.id())
            {
                last.end = line;
                if let Some(bytes) = last.text.as_mut() {
                    bytes.extend_from_slice(text);
                }
                continue;
            }
            if spans.len() == MAX_SPANS {
                truncated = true;
                break;
            }
            spans.push(Span {
                start: line,
                end: line,
                commit: CommitIdHex::of(origin.commit.id()),
                change: ChangeIdHex::of(origin.commit.change_id()),
                origin: u32::try_from(origin.line_number)
                    .unwrap_or(u32::MAX)
                    .saturating_add(1),
                text: with_text.then(|| text.to_vec()),
            });
        }
    }
    Ok(Annotation {
        line_count,
        spans,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jj_lib::backend::{CopyId, TreeValue};
    use jj_lib::commit::Commit;
    use jj_lib::merged_tree_builder::MergedTreeBuilder;
    use jj_lib::repo::ReadonlyRepo;
    use jj_lib::repo_path::RepoPathBuf;
    use jj_lib::settings::UserSettings;
    use jj_lib::transaction::Transaction;
    use tempfile::TempDir;

    use super::*;
    use crate::jj::repo::Repo;
    use crate::jj::settings::{Identity, user_settings};

    const EMAIL: &str = "reef-test@example.com";

    struct Fixture {
        _dir: TempDir,
        repo: Repo,
    }

    impl Fixture {
        async fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("main");
            std::fs::create_dir(&root).expect("create main");
            let settings: UserSettings = user_settings(&Identity {
                name: "Reef Test".into(),
                email: EMAIL.into(),
            })
            .expect("settings");
            let repo = Repo::init_internal_git(&root, &settings)
                .await
                .expect("init repo");
            Self { _dir: dir, repo }
        }

        fn head(&self) -> Arc<ReadonlyRepo> {
            self.repo.readonly()
        }

        fn tx(&self) -> Transaction {
            self.repo.head().start_transaction()
        }

        async fn commit(&mut self, mut tx: Transaction) {
            tx.repo_mut().rebase_descendants().await.unwrap();
            let repo = tx.commit("test").await.unwrap();
            self.repo.set_head(repo);
        }

        async fn write(&mut self, parents: &[&Commit], path: &str, content: &[u8]) -> Commit {
            let mut tx = self.tx();
            let parent_commits: Vec<Commit> =
                parents.iter().map(|commit| (*commit).clone()).collect();
            let base = if parents.is_empty() {
                tx.repo().store().empty_merged_tree()
            } else {
                jj_lib::rewrite::merge_commit_trees(tx.repo(), &parent_commits)
                    .await
                    .unwrap()
            };
            let path = RepoPathBuf::from_internal_string(path).unwrap();
            let store = tx.repo().store();
            let id = store.write_file(&path, &mut &content[..]).await.unwrap();
            let mut builder = MergedTreeBuilder::new(base);
            builder.set_or_remove(
                path,
                Some(TreeValue::File {
                    id,
                    executable: false,
                    copy_id: CopyId::placeholder(),
                }),
            );
            let tree = builder.write_tree().await.unwrap();
            let parents = if parents.is_empty() {
                vec![tx.repo().store().root_commit_id().clone()]
            } else {
                parents.iter().map(|commit| commit.id().clone()).collect()
            };
            let commit = tx
                .repo_mut()
                .new_commit(parents, tree)
                .write()
                .await
                .unwrap();
            self.commit(tx).await;
            commit
        }
    }

    fn path(text: &str) -> RepoPathBuf {
        RepoPathBuf::from_internal_string(text).unwrap()
    }

    fn hex(commit: &Commit) -> CommitIdHex {
        CommitIdHex::of(commit.id())
    }

    async fn annotated(fx: &Fixture, commit: &Commit, lines: Lines, with_text: bool) -> Annotation {
        annotate(&fx.head(), &hex(commit), &path("f"), lines, with_text)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn spans_name_the_commit_that_wrote_each_line() {
        let mut fx = Fixture::new().await;
        let a = fx.write(&[], "f", b"a\nb\nc\n").await;
        let b = fx.write(&[&a], "f", b"a\nB\nc\n").await;
        let c = fx.write(&[&b], "f", b"a\nB\nc\nd\n").await;
        let annotation = annotated(&fx, &c, Lines::Whole, false).await;
        assert_eq!(annotation.line_count, 4);
        assert!(!annotation.truncated);
        let spans: Vec<_> = annotation
            .spans
            .iter()
            .map(|span| {
                (
                    span.start,
                    span.end,
                    span.commit.clone(),
                    span.change.clone(),
                    span.origin,
                )
            })
            .collect();
        assert_eq!(
            spans,
            vec![
                (1, 1, hex(&a), ChangeIdHex::of(a.change_id()), 1),
                (2, 2, hex(&b), ChangeIdHex::of(b.change_id()), 2),
                (3, 3, hex(&a), ChangeIdHex::of(a.change_id()), 3),
                (4, 4, hex(&c), ChangeIdHex::of(c.change_id()), 4),
            ]
        );
    }

    #[tokio::test]
    async fn a_range_keeps_only_its_lines() {
        let mut fx = Fixture::new().await;
        let a = fx.write(&[], "f", b"a\nb\nc\n").await;
        let b = fx.write(&[&a], "f", b"a\nB\nc\n").await;
        let c = fx.write(&[&b], "f", b"a\nB\nc\nd\n").await;
        let annotation = annotated(&fx, &c, Lines::Range { start: 2, end: 3 }, false).await;
        assert_eq!(annotation.line_count, 4);
        let spans: Vec<_> = annotation
            .spans
            .iter()
            .map(|span| (span.start, span.end, span.commit.clone()))
            .collect();
        assert_eq!(spans, vec![(2, 2, hex(&b)), (3, 3, hex(&a))]);
        for lines in [
            Lines::Range { start: 0, end: 1 },
            Lines::Range { start: 2, end: 5 },
            Lines::Range { start: 3, end: 2 },
        ] {
            assert!(matches!(
                annotate(&fx.head(), &hex(&c), &path("f"), lines, false).await,
                Err(AnnotateError::Lines { line_count: 4, .. })
            ));
        }
        let empty = fx.write(&[&c], "empty", b"").await;
        let annotation = annotate(
            &fx.head(),
            &hex(&empty),
            &path("empty"),
            Lines::Whole,
            false,
        )
        .await
        .unwrap();
        assert_eq!((annotation.line_count, annotation.spans.len()), (0, 0));
    }

    #[tokio::test]
    async fn too_large_and_not_a_file() {
        let mut fx = Fixture::new().await;
        let big = vec![b'a'; MAX_READ_BYTES + 1];
        let commit = fx.write(&[], "big", &big).await;
        let error = annotate(&fx.head(), &hex(&commit), &path("big"), Lines::Whole, false)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            AnnotateError::TooLarge { size, limit, .. }
                if size == (MAX_READ_BYTES + 1) as u64
                    && limit == MAX_READ_BYTES as u64
        ));
        let dir = fx.write(&[&commit], "dir/x", b"x\n").await;
        assert!(matches!(
            annotate(&fx.head(), &hex(&dir), &path("dir"), Lines::Whole, false).await,
            Err(AnnotateError::File(FileError::NotAFile { .. }))
        ));
        assert!(matches!(
            annotate(
                &fx.head(),
                &hex(&dir),
                &path("missing"),
                Lines::Whole,
                false
            )
            .await,
            Err(AnnotateError::File(FileError::NotFound { .. }))
        ));
    }

    #[tokio::test]
    async fn spans_stop_at_the_cap() {
        let mut fx = Fixture::new().await;
        let mut content = Vec::new();
        let mut parent: Option<Commit> = None;
        let mut commit = None;
        for i in 1..=1_001 {
            content.extend_from_slice(format!("line {i}\n").as_bytes());
            let parents: Vec<&Commit> = parent.iter().collect();
            let next = fx.write(&parents, "f", &content).await;
            parent = Some(next.clone());
            commit = Some(next);
        }
        let commit = commit.unwrap();
        let annotation = annotated(&fx, &commit, Lines::Whole, true).await;
        assert_eq!(annotation.line_count, 1_001);
        assert_eq!(annotation.spans.len(), MAX_SPANS);
        assert!(annotation.truncated);
        assert_eq!(annotation.spans[0].start, 1);
        assert_eq!(annotation.spans[0].text.as_deref(), Some(&b"line 1\n"[..]));
        assert_eq!(annotation.spans[MAX_SPANS - 1].end, 1_000);
    }

    #[tokio::test]
    async fn an_empty_file_has_no_spans() {
        let mut fx = Fixture::new().await;
        let commit = fx.write(&[], "f", b"").await;
        let annotation = annotated(&fx, &commit, Lines::Whole, true).await;
        assert_eq!((annotation.line_count, annotation.spans.len()), (0, 0));
    }
}
