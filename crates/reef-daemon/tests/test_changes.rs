//! `GetDiff` with `tests` through the daemon (R3.23, tests 13 to 20): the
//! assertions a change removes, adds and moves, Rust inline tests, the
//! destination policy's test globs, files moved out of the test paths, the
//! scans that say why a file was not read, the read limit, paging, and a
//! diff too large to look at.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use prost::Message as _;
use reef_api::v1::{
    self, CreateWorkspaceRequest, DiffFormat, EditFilesRequest, FileChangeKind, FileEdit,
    GetDiffRequest, GetDiffResponse, IfNotJj, TestLineKind, TestPathSource, TestPolicyState,
    TestScan, create_workspace_request, edit_files_request, file_edit,
};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::testing::{TestDaemon, no_automatic_snapshots};
use reef_testing::git::init_repo;

/// The fixture helpers, copied from `tests/symbol_diff.rs` (R2.15): a
/// daemon on a scratch repository, one commit per edit.
struct Fixture {
    daemon: TestDaemon,
    repo: String,
    main: String,
}

async fn start() -> Fixture {
    let daemon = TestDaemon::start_with(|config| {
        no_automatic_snapshots(config);
        // The history index's worker would extract entries the counts here
        // race (R2.16).
        config.file.history.enabled = false;
    })
    .await;
    let root = daemon.tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let main = init_repo(&root, &[("README.md", "# fixture\n")]);
    let registered = daemon
        .client
        .register_repository(&root, IfNotJj::InitAlongsideGit)
        .await
        .unwrap();
    Fixture {
        repo: registered.repository.unwrap().id,
        daemon,
        main,
    }
}

/// One edit: content, a delete, or a copy from another path.
enum Edit<'a> {
    Write(&'a str, Vec<u8>),
    Delete(&'a str),
    Copy(&'a str, &'a str),
}

impl Fixture {
    fn client(&self) -> &Client {
        &self.daemon.client
    }

    /// A new commit on `on` making `edits`; its commit id.
    async fn edit(&self, on: &str, edits: Vec<Edit<'_>>) -> String {
        let edits = edits
            .into_iter()
            .map(|edit| match edit {
                Edit::Write(path, bytes) => FileEdit {
                    path: path.to_owned(),
                    action: Some(file_edit::Action::Content(bytes)),
                    executable: None,
                },
                Edit::Delete(path) => FileEdit {
                    path: path.to_owned(),
                    action: Some(file_edit::Action::Delete(v1::FileDelete::default())),
                    executable: None,
                },
                Edit::Copy(path, from) => FileEdit {
                    path: path.to_owned(),
                    action: Some(file_edit::Action::CopyFrom(from.to_owned())),
                    executable: None,
                },
            })
            .collect();
        self.client()
            .edit_files(EditFilesRequest {
                repo: self.repo.clone(),
                target: Some(edit_files_request::Target::NewOn(on.to_owned())),
                edits,
                ..EditFilesRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap()
            .commit_id
    }

    /// A new commit on `on` writing `files`.
    async fn write(&self, on: &str, files: &[(&str, &[u8])]) -> String {
        self.edit(
            on,
            files
                .iter()
                .map(|(path, bytes)| Edit::Write(path, bytes.to_vec()))
                .collect(),
        )
        .await
    }

    /// A new commit on `on` with `path` a symlink to `target`, made in a
    /// workspace because `EditFiles` writes bytes only; its commit id.
    async fn symlink(&self, on: &str, path: &str, target: &str) -> String {
        let created = self
            .client()
            .create_workspace(CreateWorkspaceRequest {
                repo: self.repo.clone(),
                owner: "test@host".to_owned(),
                start: Some(create_workspace_request::Start::NewOn(on.to_owned())),
                ..CreateWorkspaceRequest::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();
        let file = std::path::PathBuf::from(&created.path).join(path);
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(target, &file).unwrap();
        let snapshot = self
            .client()
            .snapshot_workspace(&self.repo, &created.id, "a symlink")
            .await
            .unwrap();
        assert!(snapshot.changed);
        snapshot.commit_id
    }

    /// The test report of `from` against `to`, with `policy` naming the
    /// revision whose policy names test paths.
    async fn report(
        &self,
        from: &str,
        to: &str,
        policy: &str,
    ) -> Result<GetDiffResponse, ClientError> {
        self.client()
            .get_diff_page(GetDiffRequest {
                repo: self.repo.clone(),
                from_revision: from.to_owned(),
                to_revision: to.to_owned(),
                format: DiffFormat::Summary.into(),
                tests: true,
                test_policy_revision: policy.to_owned(),
                ..GetDiffRequest::default()
            })
            .await
    }

    async fn tests(&self, from: &str, to: &str) -> v1::TestChanges {
        self.report(from, to, "")
            .await
            .unwrap()
            .tests
            .expect("the page carries the report")
    }
}

fn file<'a>(tests: &'a v1::TestChanges, path: &str) -> &'a v1::TestFileChange {
    tests
        .files
        .iter()
        .find(|file| file.path == path)
        .unwrap_or_else(|| panic!("no file {path} in {tests:?}"))
}

/// Test 13 of R3.23: the assertions a change removes are called out, its
/// inline tests are compared alone, and a deleted test file's assertions
/// are removed.
#[tokio::test(flavor = "multi_thread")]
async fn removed_assertions_are_called_out() {
    let fixture = start().await;
    let base = fixture
        .write(
            &fixture.main,
            &[
                (
                    "tests/lease.rs",
                    b"assert!(ok());\nassert_eq!(n, 1);\nassert_ne!(a, b);\n",
                ),
                (
                    "src/lib.rs",
                    b"pub fn ok() -> bool {\n    true\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::ok());\n    }\n}\n",
                ),
                ("web/a.test.ts", b"expect(x).toBe(1);\n"),
            ],
        )
        .await;
    let head = fixture
        .edit(
            &base,
            vec![
                Edit::Write(
                    "tests/lease.rs",
                    b"assert_eq!(n, 2);\nassert_ne!(a, b);\n".to_vec(),
                ),
                Edit::Delete("web/a.test.ts"),
                Edit::Write(
                    "src/lib.rs",
                    b"pub fn ok() -> bool {\n    true\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    #[ignore]\n    fn t() {\n        // assert!(super::ok());\n    }\n}\n"
                        .to_vec(),
                ),
            ],
        )
        .await;
    let tests = fixture.tests(&base, &head).await;
    // Test files first, then files with inline tests, each in path order.
    let paths: Vec<&str> = tests.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["tests/lease.rs", "web/a.test.ts", "src/lib.rs"]);
    let lease = file(&tests, "tests/lease.rs");
    assert_eq!(
        TestPathSource::try_from(lease.source),
        Ok(TestPathSource::Convention)
    );
    assert_eq!(lease.pattern, "**/tests/**");
    assert_eq!(lease.assertions_removed, 2);
    assert_eq!(lease.assertions_added, 1);
    assert_eq!(
        lease
            .removed_assertions
            .iter()
            .map(|line| (line.line, line.text.as_str()))
            .collect::<Vec<_>>(),
        [(1, "assert!(ok());"), (2, "assert_eq!(n, 1);")]
    );
    let web = file(&tests, "web/a.test.ts");
    assert_eq!(
        FileChangeKind::try_from(web.kind),
        Ok(FileChangeKind::Deleted)
    );
    assert_eq!(web.assertions_removed, 1);
    let library = file(&tests, "src/lib.rs");
    assert_eq!(
        TestPathSource::try_from(library.source),
        Ok(TestPathSource::Inline)
    );
    assert_eq!(library.assertions_removed, 1);
    assert_eq!(library.skips.len(), 1);
    assert_eq!(library.skips[0].text, "#[ignore]");
    assert_eq!(
        TestLineKind::try_from(library.skips[0].kind),
        Ok(TestLineKind::Skip)
    );
    assert_eq!(
        (
            tests.modified,
            tests.deleted,
            tests.inline,
            tests.assertions_removed,
            tests.assertions_added,
            tests.skips_added,
            tests.not_scanned
        ),
        (1, 1, 1, 4, 1, 1, 0)
    );
    let policy = tests.policy.expect("the report names its policy");
    assert_eq!(
        TestPolicyState::try_from(policy.state),
        Ok(TestPolicyState::NoPolicy)
    );
    assert!(!paths.contains(&"README.md"));
}

/// Test 14 of R3.23: an assertion moved between files is not removed.
#[tokio::test(flavor = "multi_thread")]
async fn moved_assertions_are_not_removed() {
    let fixture = start().await;
    let base = fixture
        .write(&fixture.main, &[("tests/a.rs", b"assert_eq!(x, 1);\n")])
        .await;
    let head = fixture
        .edit(
            &base,
            vec![
                Edit::Write("tests/a.rs", Vec::new()),
                Edit::Write("tests/b.rs", b"assert_eq!(x, 1);\n".to_vec()),
            ],
        )
        .await;
    let tests = fixture.tests(&base, &head).await;
    let paths: Vec<&str> = tests.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["tests/a.rs", "tests/b.rs"]);
    assert_eq!((tests.assertions_removed, tests.assertions_added), (0, 0));
    for name in paths {
        let file = file(&tests, name);
        assert_eq!(
            (file.assertions_removed, file.assertions_added),
            (0, 0),
            "{name}"
        );
    }
}

/// Test 15 of R3.23: the destination policy's globs name test paths, its
/// `except` leaves one out, and the report says which policy it read.
#[tokio::test(flavor = "multi_thread")]
async fn policy_globs_name_test_paths() {
    let fixture = start().await;
    let policy = "version = 1\n\n[owners]\nidentities = [\"alice\"]\n\n[[independent_tests]]\nname = \"checks\"\ncode = [\"src/**\"]\ntests = [\"checks/**\", \"tests/**\"]\nexcept = [\"checks/fixtures/**\"]\n";
    let policy_commit = fixture
        .write(&fixture.main, &[("reef-policy.toml", policy.as_bytes())])
        .await;
    let head = fixture
        .edit(
            &policy_commit,
            vec![
                Edit::Write("checks/lease.rs", b"assert!(ok());\n".to_vec()),
                Edit::Write("checks/fixtures/data.rs", b"assert!(true);\n".to_vec()),
                Edit::Write("tests/x.rs", b"assert!(true);\n".to_vec()),
            ],
        )
        .await;
    let tests = fixture
        .report(&policy_commit, &head, &policy_commit)
        .await
        .unwrap()
        .tests
        .expect("the page carries the report");
    let lease = file(&tests, "checks/lease.rs");
    assert_eq!(
        TestPathSource::try_from(lease.source),
        Ok(TestPathSource::Policy)
    );
    assert_eq!(lease.pattern, "checks");
    assert!(
        tests
            .files
            .iter()
            .all(|f| f.path != "checks/fixtures/data.rs")
    );
    let policy = tests.policy.expect("the report names its policy");
    assert_eq!(
        TestPolicyState::try_from(policy.state),
        Ok(TestPolicyState::Loaded)
    );
    assert_eq!(policy.commit_id, policy_commit);
    assert_eq!(policy.entries, ["checks"]);

    // A policy that does not load leaves the conventions alone.
    let invalid = fixture
        .write(
            &policy_commit,
            &[(
                "reef-policy.toml",
                b"version = 1\n[owners]\nnot_a_field = true\n",
            )],
        )
        .await;
    let tests = fixture
        .report(&policy_commit, &head, &invalid)
        .await
        .unwrap()
        .tests
        .expect("the page carries the report");
    assert_eq!(
        TestPolicyState::try_from(tests.policy.as_ref().unwrap().state),
        Ok(TestPolicyState::Invalid)
    );
    let x = file(&tests, "tests/x.rs");
    assert_eq!(
        TestPathSource::try_from(x.source),
        Ok(TestPathSource::Convention)
    );

    // A revision that does not resolve is the request's error.
    let error = fixture
        .report(&policy_commit, &head, "no-such-revision")
        .await
        .expect_err("a missing revision fails the request");
    assert_eq!(code(&error), tonic::Code::NotFound, "{error}");
}

/// Test 16 of R3.23: a test file renamed out of the test paths is flagged.
#[tokio::test(flavor = "multi_thread")]
async fn a_test_file_moved_out_is_flagged() {
    let fixture = start().await;
    let base = fixture
        .write(&fixture.main, &[("tests/old.rs", b"assert!(x);\n")])
        .await;
    let head = fixture
        .edit(
            &base,
            vec![
                Edit::Copy("src/old.rs", "tests/old.rs"),
                Edit::Delete("tests/old.rs"),
            ],
        )
        .await;
    let tests = fixture.tests(&base, &head).await;
    assert_eq!(tests.files.len(), 1);
    let moved = &tests.files[0];
    assert_eq!(moved.path, "src/old.rs");
    assert_eq!(
        FileChangeKind::try_from(moved.kind),
        Ok(FileChangeKind::Renamed)
    );
    assert_eq!(moved.old_path, "tests/old.rs");
    assert!(moved.moved_out);
    assert_eq!((moved.assertions_removed, moved.assertions_added), (0, 0));
}

/// Test 17 of R3.23: a file that was not read says why.
#[tokio::test(flavor = "multi_thread")]
async fn scans_say_why_a_file_was_not_read() {
    let fixture = start().await;
    let big = vec![b'a'; (1_usize << 20) + 1];
    let head = fixture
        .edit(
            &fixture.main,
            vec![
                Edit::Write("tests/big.rs", big),
                Edit::Write("tests/blob.rs", b"assert!(x);\0\n".to_vec()),
                Edit::Write("tests/data.json", b"{}\n".to_vec()),
            ],
        )
        .await;
    let tests = fixture.tests(&fixture.main, &head).await;
    assert_eq!(
        TestScan::try_from(file(&tests, "tests/big.rs").scan),
        Ok(TestScan::TooLarge)
    );
    assert_eq!(
        TestScan::try_from(file(&tests, "tests/blob.rs").scan),
        Ok(TestScan::Binary)
    );
    let data = file(&tests, "tests/data.json");
    assert_eq!(TestScan::try_from(data.scan), Ok(TestScan::NoRules));
    assert_eq!(data.language, "");
    assert_eq!(tests.not_scanned, 2);
}

/// Test 18 of R3.23: the read limit stops at 16 MiB, before the next file.
#[tokio::test(flavor = "multi_thread")]
async fn the_read_limit_cuts_the_scan() {
    let fixture = start().await;
    let mut content = "assert!(true);\n".repeat(70_000);
    content.truncate(1_000_000);
    let mut commit = fixture.main.clone();
    for index in 0..18 {
        let path = format!("tests/f{index:02}.rs");
        commit = fixture
            .edit(
                &commit,
                vec![Edit::Write(&path, content.as_bytes().to_vec())],
            )
            .await;
    }
    let tests = fixture.tests(&fixture.main, &commit).await;
    for index in 0..17 {
        let path = format!("tests/f{index:02}.rs");
        assert_eq!(
            TestScan::try_from(file(&tests, &path).scan),
            Ok(TestScan::Scanned),
            "{path}"
        );
    }
    assert_eq!(
        TestScan::try_from(file(&tests, "tests/f17.rs").scan),
        Ok(TestScan::Cut)
    );
    assert_eq!(tests.not_scanned, 1);
}

/// Test 19 of R3.23: the report is over the whole diff, on the first page
/// only.
#[tokio::test(flavor = "multi_thread")]
async fn test_changes_only_on_the_first_page() {
    let fixture = start().await;
    let head = fixture
        .edit(
            &fixture.main,
            vec![
                Edit::Write("tests/a.rs", b"assert!(x);\n".to_vec()),
                Edit::Write("tests/b.rs", b"assert!(y);\n".to_vec()),
            ],
        )
        .await;
    let request = GetDiffRequest {
        repo: fixture.repo.clone(),
        from_revision: fixture.main.clone(),
        to_revision: head.clone(),
        format: DiffFormat::Summary.into(),
        tests: true,
        page_size: 1,
        ..GetDiffRequest::default()
    };
    let first = fixture
        .client()
        .get_diff_page(request.clone())
        .await
        .unwrap();
    assert_eq!(first.files.len(), 1);
    let tests = first.tests.as_ref().expect("the first page carries it");
    assert_eq!(tests.files_total, 2);
    assert_eq!(tests.files.len(), 2);
    let second = fixture
        .client()
        .get_diff_page(GetDiffRequest {
            page_token: first.next_page_token.clone(),
            ..request
        })
        .await
        .unwrap();
    assert!(second.tests.is_none(), "a later page carries no report");
}

/// Test 20 of R3.23: more than 1,000 differing files are not looked at.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_diff_reports_too_large() {
    let fixture = start().await;
    // At most 1,000 edits a request, so two commits.
    let paths: Vec<String> = (0..1_001)
        .map(|index| format!("tests/f{index:04}.rs"))
        .collect();
    let head = fixture
        .edit(
            &fixture.main,
            paths[..1_000]
                .iter()
                .map(|path| Edit::Write(path, b"assert!(true);\n".to_vec()))
                .collect(),
        )
        .await;
    let head = fixture
        .edit(
            &head,
            vec![Edit::Write(&paths[1_000], b"assert!(true);\n".to_vec())],
        )
        .await;
    let tests = fixture.tests(&fixture.main, &head).await;
    assert!(tests.diff_too_large);
    assert_eq!(tests.files.len(), 0);
}

/// Blocker 1 of the review: a side over the per-side limit is charged the
/// probe's bytes, so 20 oversized test files cannot read past the request
/// limit.
#[tokio::test(flavor = "multi_thread")]
async fn too_large_sides_count_against_the_read_limit() {
    let fixture = start().await;
    let big = vec![b'a'; usize::try_from(reef_daemon::test_changes::MAX_SIDE_BYTES).unwrap() + 1];
    let paths: Vec<String> = (0..20)
        .map(|index| format!("tests/f{index:02}.rs"))
        .collect();
    let mut commit = fixture.main.clone();
    for chunk in paths.chunks(3) {
        let edits = chunk
            .iter()
            .map(|path| Edit::Write(path, big.clone()))
            .collect();
        commit = fixture.edit(&commit, edits).await;
    }
    let started = Instant::now();
    let tests = fixture.tests(&fixture.main, &commit).await;
    assert!(
        started.elapsed() < Duration::from_secs(120),
        "the request read every oversized file"
    );
    for index in 0..16 {
        let path = format!("tests/f{index:02}.rs");
        assert_eq!(
            TestScan::try_from(file(&tests, &path).scan),
            Ok(TestScan::TooLarge),
            "{path}"
        );
    }
    for index in 16..20 {
        let path = format!("tests/f{index:02}.rs");
        assert_eq!(
            TestScan::try_from(file(&tests, &path).scan),
            Ok(TestScan::Cut),
            "{path}"
        );
    }
    assert_eq!(tests.not_scanned, 20);
}

/// Blocker 2 of the review: the report shares the page's byte bound, so a
/// worst-case report trims its file list instead of making the response
/// larger than the daemon can send.
#[tokio::test(flavor = "multi_thread")]
async fn the_report_is_byte_bounded() {
    const PAGE_BYTES: usize = 3 << 20;
    let fixture = start().await;
    let long = "\u{6e2c}".repeat(200);
    let mut base = fixture.main.clone();
    let paths: Vec<String> = (0..200)
        .map(|index| format!("tests/f{index:03}.ts"))
        .collect();
    let mut assertion = String::new();
    for path in paths.chunks(40) {
        let mut edits = Vec::new();
        for name in path {
            assertion.clear();
            for line in 0..20 {
                writeln!(assertion, "expect(\"{long}\").toBe({line});").unwrap();
            }
            edits.push(Edit::Write(name, assertion.as_bytes().to_vec()));
        }
        base = fixture.edit(&base, edits).await;
    }
    let mut head = base.clone();
    for path in paths.chunks(40) {
        let mut edits = Vec::new();
        for name in path {
            assertion.clear();
            for line in 0..20 {
                writeln!(assertion, "it.skip(\"{long} {line}\", () => {{}});").unwrap();
            }
            edits.push(Edit::Write(name, assertion.as_bytes().to_vec()));
        }
        head = fixture.edit(&head, edits).await;
    }
    let response = fixture.report(&base, &head, "").await.unwrap();
    assert!(
        response.encoded_len() <= PAGE_BYTES,
        "{} bytes",
        response.encoded_len()
    );
    let tests = response.tests.as_ref().expect("the first page carries it");
    assert_eq!(tests.files_total, 200);
    assert!(
        tests.files.len() < 200,
        "the report listed {} files",
        tests.files.len()
    );
    assert_eq!(tests.assertions_removed, 4_000);
    assert_eq!(tests.skips_added, 4_000);
}

/// Blocker 3 of the review: an inline candidate replaced by a symlink, or
/// grown past the side limit, is listed with why rather than dropped into an
/// all-clear.
#[tokio::test(flavor = "multi_thread")]
async fn an_inline_file_that_could_not_be_read_is_listed() {
    let fixture = start().await;
    let src = "fn f() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(true);\n    }\n}\n";
    let base = fixture
        .write(&fixture.main, &[("src/lib.rs", src.as_bytes())])
        .await;

    let big = vec![b'a'; usize::try_from(reef_daemon::test_changes::MAX_SIDE_BYTES).unwrap() + 1];
    let head = fixture
        .edit(&base, vec![Edit::Write("src/lib.rs", big)])
        .await;
    let tests = fixture.tests(&base, &head).await;
    let listed = file(&tests, "src/lib.rs");
    assert_eq!(
        TestPathSource::try_from(listed.source),
        Ok(TestPathSource::Inline)
    );
    assert_eq!(TestScan::try_from(listed.scan), Ok(TestScan::TooLarge));
    assert_eq!((tests.files_total, tests.inline), (1, 1));

    let link = fixture.symlink(&base, "src/lib.rs", "elsewhere.rs").await;
    let tests = fixture.tests(&base, &link).await;
    let listed = file(&tests, "src/lib.rs");
    assert_eq!(
        TestPathSource::try_from(listed.source),
        Ok(TestPathSource::Inline)
    );
    assert_eq!(TestScan::try_from(listed.scan), Ok(TestScan::NotAFile));
    assert_eq!((tests.files_total, tests.inline), (1, 1));
}

fn code(error: &ClientError) -> tonic::Code {
    match error {
        ClientError::Rpc { status, .. } => status.code(),
        other => panic!("{other}"),
    }
}
