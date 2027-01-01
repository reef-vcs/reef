//! The store conformance suite (R4.01, ADR 0127 decisions 9 and 16).
//!
//! [`run`] runs the suite's 22 named cases against any `reef.store.v1`
//! endpoint and reports each failure or skip; [`run_with`] takes [`Options`]
//! (a configurable per-call timeout). `tests/conformance.rs` runs it against
//! `MemoryStore`; R4.02 runs the same function against its server.
//!
//! [`Control`] is an in-process Rust trait. A case always runs the
//! assertions that need no hook; only the hook-dependent parts report
//! `Skipped` when a store declines them, never `Passed`. An out-of-process
//! server (R4.02) cannot implement `Control` directly, so it either runs the
//! hook-dependent parts in-process (for example through a test build or an
//! embedder that exposes the trait over a test channel), or accepts that its
//! hook-free assertions pass and the hook-dependent parts are reported skipped
//! until it supplies a `Control` bridge.
//!
//! The protocol's `AuthLayer` fails closed: a gRPC health, reflection or
//! metrics service, or any other non-store service, must be declared in the
//! access tables or mounted outside `AuthLayer`. The store serves no
//! `reef.api.v1` service yet: declared `reef.api.v1` methods pass the layer
//! and answer `UNIMPLEMENTED` until R4.11 and R4.13 serve them (with reason
//! `NOT_IMPLEMENTED`), and undeclared methods answer `UNIMPLEMENTED` with
//! reason `UNKNOWN_METHOD`.

#![allow(
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "the suite's named cases and fixture builders read top to bottom; a fixture panic is a suite bug"
)]

use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reef_api::store::v1;
use reef_objects::ObjectId;

mod attestations;
pub(crate) mod fixtures;
mod holds;
mod limits;
mod log;
mod objects;
mod refs;
pub(crate) mod repository;
mod resume;
pub(crate) mod suite;

pub use repository::{Repositories, repository_references};
use suite::{CaseError, Suite, ensure, expect_error, need, ok};

/// Where a store listens and the test hooks it offers.
#[derive(Clone)]
pub struct Endpoint {
    /// The store's gRPC URL, `https://127.0.0.1:<port>`.
    pub url: String,
    /// `sha256:` and lowercase hex SHA-256 of the leaf certificate's SPKI.
    pub pin: String,
    /// The test hooks, when the store offers any.
    pub control: Option<Arc<dyn Control>>,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("url", &self.url)
            .field("pin", &self.pin)
            .field("control", &self.control.is_some())
            .finish()
    }
}

impl Endpoint {
    /// An endpoint at `url` pinned to `pin`.
    pub fn new(url: impl Into<String>, pin: impl Into<String>) -> Self {
        Endpoint {
            url: url.into(),
            pin: pin.into(),
            control: None,
        }
    }

    /// With test hooks for the cases that drive a clock, restore or frames.
    #[must_use]
    pub fn with_control(mut self, control: Arc<dyn Control>) -> Self {
        self.control = Some(control);
        self
    }
}

/// The fixed tokens the suite uses against an endpoint.
#[derive(Clone, Debug)]
pub struct Tokens {
    /// A `read` token.
    pub read: String,
    /// A `write` token.
    pub write: String,
    /// A second `write` token, distinct from `write`, for per-caller uploads.
    pub write_two: String,
    /// An `admin` token.
    pub admin: String,
}

/// A store state snapshot, opaque to the suite.
pub struct Snapshot(Arc<dyn Any + Send + Sync>);

impl Snapshot {
    /// Wraps a store's cloneable state.
    pub fn new<T: Clone + Send + Sync + 'static>(value: T) -> Self {
        Snapshot(Arc::new(value))
    }

    /// `value` downcast to `T`, when the store restored its own type.
    pub fn get<T: 'static>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }
}

impl Clone for Snapshot {
    fn clone(&self) -> Self {
        Snapshot(Arc::clone(&self.0))
    }
}

/// Test hooks a store may offer so the suite drives its clock, its
/// collector, its restore and its streams deterministically. A store that
/// declines a hook makes only the hook-dependent part of a case skipped,
/// never passed.
///
/// `Control` is an in-process trait: an out-of-process server runs its
/// hook-dependent parts in-process or bridges this trait from its test
/// harness.
pub trait Control: Send + Sync {
    /// Moves the store's clock forward by `by`; `false` when declined. The
    /// keepalive check advances this clock, so a store with a real-time
    /// keepalive timer must base the keepalive on this clock or decline the
    /// hook.
    fn advance_clock(&self, _by: Duration) -> bool {
        false
    }

    /// Runs the store's object collector at its current clock; `false` when
    /// declined.
    fn collect(&self) -> bool {
        false
    }

    /// Captures the store's state for a later [`Control::restore`].
    fn snapshot(&self) -> Option<Snapshot> {
        None
    }

    /// Restores `snapshot` and raises the store's epoch by one.
    fn restore(&self, _snapshot: Snapshot) -> bool {
        false
    }

    /// Limits whole-object frames to at most `bytes` of object bytes (one
    /// object per frame when it is smaller than one object), or removes the
    /// limit. `false` when declined.
    fn set_frame_bytes(&self, _bytes: Option<usize>) -> bool {
        false
    }

    /// Cuts the next fetch streams after at most `frames` frames, ending
    /// them at a frame boundary without `done`, as a lost connection would.
    fn cut_after(&self, _frames: Option<u32>) -> bool {
        false
    }

    /// Makes the stored bytes of the object `id` of the repository wrong, so
    /// that a fetch cannot read it; `false` when declined.
    fn corrupt_object(&self, _repository: &str, _id: ObjectId) -> bool {
        false
    }

    /// Appends `count` synthetic store operations to the repository's log.
    fn seed_operations(&self, _repository: &str, _count: u32) -> bool {
        false
    }

    /// Marks `bookmark` as one only landing moves (`BOOKMARK_PROTECTED`).
    fn protect_bookmark(&self, _repository: &str, _bookmark: &str) -> bool {
        false
    }

    /// Fires an empty keepalive frame on live subscriptions now.
    fn keepalive_now(&self) -> bool {
        false
    }

    /// The store's clock now, in unix milliseconds.
    fn now_ms(&self) -> Option<i64> {
        None
    }
}

/// What one case did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The case passed.
    Passed,
    /// The case failed with why.
    Failed(String),
    /// The case could not run here, with why.
    Skipped(String),
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Passed => f.write_str("passed"),
            Outcome::Failed(why) => write!(f, "failed: {why}"),
            Outcome::Skipped(why) => write!(f, "skipped: {why}"),
        }
    }
}

/// One named case's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaseReport {
    /// The case's name.
    pub name: &'static str,
    /// What it did.
    pub outcome: Outcome,
}

/// What [`run`] found across every case.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// One entry per case, in the suite's order.
    pub cases: Vec<CaseReport>,
}

impl Report {
    /// How many cases passed.
    pub fn passed(&self) -> usize {
        self.cases
            .iter()
            .filter(|case| case.outcome == Outcome::Passed)
            .count()
    }

    /// How many cases failed.
    pub fn failed(&self) -> usize {
        self.cases
            .iter()
            .filter(|case| matches!(case.outcome, Outcome::Failed(_)))
            .count()
    }

    /// How many cases were skipped.
    pub fn skipped(&self) -> usize {
        self.cases
            .iter()
            .filter(|case| matches!(case.outcome, Outcome::Skipped(_)))
            .count()
    }

    /// Every failed case's name and why.
    pub fn failures(&self) -> Vec<(&'static str, &str)> {
        self.cases
            .iter()
            .filter_map(|case| match &case.outcome {
                Outcome::Failed(why) => Some((case.name, why.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Every skipped case's name and why.
    pub fn skips(&self) -> Vec<(&'static str, &str)> {
        self.cases
            .iter()
            .filter_map(|case| match &case.outcome {
                Outcome::Skipped(why) => Some((case.name, why.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Whether every case passed and none failed or was skipped.
    pub fn is_green(&self) -> bool {
        self.failed() == 0 && self.skipped() == 0 && self.passed() == self.cases.len()
    }
}

/// The case names, in the suite's order.
pub const CASES: [&str; 23] = [
    "every_rpc_answers",
    "every_reason_is_reachable",
    "object_states",
    "update_refs_needs_complete",
    "writes_retry",
    "streams_resume",
    "large_objects_in_parts",
    "forgeries_are_refused",
    "partial_uploads_are_per_caller",
    "witness_caps",
    "provenance_subjects",
    "subscriptions",
    "log_reach",
    "retained_until_is_a_day_ahead",
    "messages_fit",
    "anchored_outlives_its_ref_by_the_window",
    "a_reader_may_confirm",
    "a_have_skips_an_equal_file",
    "a_resume_after_an_upload_leaves_nothing_out",
    "a_resume_after_a_lost_tree_leaves_nothing_out",
    "a_corrupt_object_is_listed_before_a_token_passes_it",
    "commits_over_the_limits_are_refused",
    "change_ids_per_attestation",
];

/// How the suite runs, including its per-call timeout.
#[derive(Clone, Debug)]
pub struct Options {
    /// The longest one RPC or stream frame may take before the case fails.
    pub call_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            call_timeout: Duration::from_secs(30),
        }
    }
}

/// Runs every case against `endpoint` with `tokens` and the default options.
pub async fn run(endpoint: &Endpoint, tokens: &Tokens) -> Report {
    run_with(endpoint, tokens, &Options::default()).await
}

/// Runs every case against `endpoint` with `tokens` and `options`.
pub async fn run_with(endpoint: &Endpoint, tokens: &Tokens, options: &Options) -> Report {
    run_selected(endpoint, tokens, options, None).await
}

/// Runs only the named cases against `endpoint`, in the suite's order. A
/// partly built server runs the cases it serves (ADR 0129 decision 1).
pub async fn run_only(
    endpoint: &Endpoint,
    tokens: &Tokens,
    options: &Options,
    only: &[&str],
) -> Report {
    run_selected(endpoint, tokens, options, Some(only)).await
}

async fn run_case(suite: &Suite, name: &'static str) -> Result<(), CaseError> {
    match name {
        "every_rpc_answers" => repository::every_rpc_answers(suite).await,
        "every_reason_is_reachable" => repository::every_reason_is_reachable(suite).await,
        "object_states" => objects::object_states(suite).await,
        "update_refs_needs_complete" => refs::update_refs_needs_complete(suite).await,
        "writes_retry" => repository::writes_retry(suite).await,
        "streams_resume" => objects::streams_resume(suite).await,
        "large_objects_in_parts" => objects::large_objects_in_parts(suite).await,
        "forgeries_are_refused" => forgeries_are_refused(suite).await,
        "partial_uploads_are_per_caller" => objects::partial_uploads_are_per_caller(suite).await,
        "witness_caps" => attestations::witness_caps(suite).await,
        "provenance_subjects" => attestations::provenance_subjects(suite).await,
        "subscriptions" => log::subscriptions(suite).await,
        "log_reach" => log::log_reach(suite).await,
        "retained_until_is_a_day_ahead" => objects::retained_until_is_a_day_ahead(suite).await,
        "messages_fit" => messages_fit(suite).await,
        "anchored_outlives_its_ref_by_the_window" => {
            holds::anchored_outlives_its_ref_by_the_window(suite).await
        }
        "a_reader_may_confirm" => holds::a_reader_may_confirm(suite).await,
        "a_have_skips_an_equal_file" => holds::a_have_skips_an_equal_file(suite).await,
        "a_resume_after_an_upload_leaves_nothing_out" => resume::after_an_upload(suite).await,
        "a_resume_after_a_lost_tree_leaves_nothing_out" => resume::after_a_lost_tree(suite).await,
        "commits_over_the_limits_are_refused" => {
            objects::commits_over_the_limits_are_refused(suite).await
        }
        "a_corrupt_object_is_listed_before_a_token_passes_it" => {
            resume::past_a_corrupt_object(suite).await
        }
        "change_ids_per_attestation" => attestations::change_ids_per_attestation(suite).await,
        other => unreachable!("the suite has no case {other}"),
    }
}

async fn run_selected(
    endpoint: &Endpoint,
    tokens: &Tokens,
    options: &Options,
    only: Option<&[&str]>,
) -> Report {
    let selected: Vec<&'static str> = CASES
        .iter()
        .copied()
        .filter(|name| only.is_none_or(|only| only.contains(name)))
        .collect();
    let suite = match tokio::time::timeout(
        options.call_timeout,
        Suite::connect(endpoint, tokens, options.call_timeout),
    )
    .await
    {
        Ok(Ok(suite)) => suite,
        Ok(Err(why)) => {
            return Report {
                cases: selected
                    .iter()
                    .map(|name| CaseReport {
                        name,
                        outcome: Outcome::Failed(format!("connect: {why}")),
                    })
                    .collect(),
            };
        }
        Err(_) => {
            return Report {
                cases: selected
                    .iter()
                    .map(|name| CaseReport {
                        name,
                        outcome: Outcome::Failed(format!(
                            "connect: timed out after {:?}",
                            options.call_timeout
                        )),
                    })
                    .collect(),
            };
        }
    };
    let mut results: Vec<(&'static str, Result<(), CaseError>)> =
        Vec::with_capacity(selected.len());
    for name in selected {
        results.push((name, run_case(&suite, name).await));
    }
    Report {
        cases: results
            .into_iter()
            .map(|(name, result)| CaseReport {
                name,
                outcome: match result {
                    Ok(()) => Outcome::Passed,
                    Err(CaseError::Failed(why)) => Outcome::Failed(why),
                    Err(CaseError::Skipped(why)) => Outcome::Skipped(why),
                },
            })
            .collect(),
    }
}

/// `forgeries_are_refused`: a non-decoding object, a part whose assembled
/// bytes hash to another id, a broken signature, a witness for another
/// attestation and a witness naming another key's id are refused, and
/// nothing is stored.
async fn forgeries_are_refused(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("forgeries", "").await?;
    let write = &suite.tokens.write;

    // A non-decoding object refuses the whole call, the valid one beside it
    // included.
    let (honest_id, honest) = fixtures::blob(b"honest");
    let garbage = vec![0xff, 0x00];
    let garbage_id = ObjectId::of(&garbage);
    expect_error(
        "PutObjects with a non-decoding object",
        suite
            .put_objects(write, &repo.id, vec![honest.clone(), garbage], Vec::new())
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::OBJECT_INVALID,
    )?;
    let states = ok(
        "CheckObjects after a refused object",
        suite
            .check_objects(
                write,
                &repo.id,
                vec![
                    honest_id.as_bytes().to_vec(),
                    garbage_id.as_bytes().to_vec(),
                ],
            )
            .await,
    )?
    .states;
    ensure(
        states == vec![i32::from(v1::ObjectState::Missing); 2],
        format!("a refused call stored an object: {states:?}"),
    )?;

    // A part whose assembled bytes hash to another id: nothing of the
    // object is kept and the partial upload is gone. The assembled bytes
    // are a valid tree over 1 MiB, so only the id check can refuse them.
    let names: Vec<String> = (0..30_000u32).map(|index| format!("f{index:08}")).collect();
    let leaf = ObjectId::of(b"leaf");
    let entries: Vec<_> = names
        .iter()
        .map(|name| fixtures::file_entry(name.as_str(), leaf, false, 1))
        .collect();
    let (right_id, fake) = fixtures::tree(entries);
    let fake_len = fake.len();
    ensure(
        fake_len > limits::MAX_PART_BYTES,
        "the forged tree is not over 1 MiB",
    )?;
    let wrong_id = ObjectId::of(b"another object");
    let part0 = v1::ObjectPart {
        id: wrong_id.as_bytes().to_vec(),
        size: fake_len as u64,
        offset: 0,
        data: fake[..limits::MAX_PART_BYTES].to_vec(),
        complete: false,
    };
    let part1 = v1::ObjectPart {
        id: wrong_id.as_bytes().to_vec(),
        size: fake_len as u64,
        offset: limits::MAX_PART_BYTES as u64,
        data: fake[limits::MAX_PART_BYTES..].to_vec(),
        complete: false,
    };
    let first = ok(
        "PutObjects first part",
        suite
            .put_objects(write, &repo.id, Vec::new(), vec![part0])
            .await,
    )?;
    ensure(
        first
            .parts
            .first()
            .is_some_and(|part| part.received == limits::MAX_PART_BYTES as u64),
        format!("the first part was not held: {:?}", first.parts),
    )?;
    let detail = expect_error(
        "PutObjects part completing to another id",
        suite
            .put_objects(write, &repo.id, Vec::new(), vec![part1])
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::OBJECT_INVALID,
    )?;
    ensure(
        detail.metadata.get("id").map(String::as_str) == Some(wrong_id.hex().as_str()),
        format!("OBJECT_INVALID names no id: {:?}", detail.metadata),
    )?;
    let states = ok(
        "CheckObjects after a forged part",
        suite
            .check_objects(
                write,
                &repo.id,
                vec![right_id.as_bytes().to_vec(), wrong_id.as_bytes().to_vec()],
            )
            .await,
    )?
    .states;
    ensure(
        states == vec![i32::from(v1::ObjectState::Missing); 2],
        format!("a forged part stored an object: {states:?}"),
    )?;
    let probe = ok(
        "probe after a forged part",
        suite
            .put_objects(
                write,
                &repo.id,
                Vec::new(),
                vec![v1::ObjectPart {
                    id: wrong_id.as_bytes().to_vec(),
                    size: fake_len as u64,
                    offset: 0,
                    data: Vec::new(),
                    complete: false,
                }],
            )
            .await,
    )?;
    ensure(
        probe.parts.first().is_some_and(|part| part.received == 0),
        format!("a forged part left a partial upload: {:?}", probe.parts),
    )?;

    // An envelope whose signature fails.
    let signer = fixtures::key(11);
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let (id_a, att_a) = fixtures::evidence_attestation(&signer, tree, "forged");
    let broken = fixtures::broken_signature(&att_a);
    let detail = expect_error(
        "PutAttestations with a broken signature",
        suite
            .put_attestations(
                write,
                v1::PutAttestationsRequest {
                    attestation_change_ids: Vec::new(),
                    repository: repo.id.clone(),
                    attestations: vec![broken],
                    change_ids: Vec::new(),
                },
            )
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::ATTESTATION_INVALID,
    )?;
    ensure(
        detail.metadata.get("index").map(String::as_str) == Some("0")
            && detail.metadata.contains_key("why"),
        format!("ATTESTATION_INVALID metadata: {:?}", detail.metadata),
    )?;

    // A witness for another attestation.
    let (id_b, _att_b) = fixtures::evidence_attestation(&signer, tree, "another");
    let witness_key = fixtures::key(12);
    let mut att = att_a.clone();
    att.witnesses = vec![fixtures::witness(&id_b, 1_700_000_000_000, &witness_key)];
    let detail = expect_error(
        "PutAttestations with a witness for another attestation",
        suite
            .put_attestations(
                write,
                v1::PutAttestationsRequest {
                    attestation_change_ids: Vec::new(),
                    repository: repo.id.clone(),
                    attestations: vec![att],
                    change_ids: Vec::new(),
                },
            )
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::ATTESTATION_INVALID,
    )?;
    ensure(
        detail.metadata.get("witness").map(String::as_str) == Some("0"),
        format!("witness metadata missing: {:?}", detail.metadata),
    )?;

    // A witness naming another key's id.
    let own_key = fixtures::key(13);
    let other_key = fixtures::key(14);
    let mut att = att_a;
    att.witnesses = vec![fixtures::witness_claiming(
        &id_a,
        1_700_000_000_000,
        &own_key,
        &other_key,
    )];
    let detail = expect_error(
        "PutAttestations with a witness naming another key's id",
        suite
            .put_attestations(
                write,
                v1::PutAttestationsRequest {
                    attestation_change_ids: Vec::new(),
                    repository: repo.id.clone(),
                    attestations: vec![att],
                    change_ids: Vec::new(),
                },
            )
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::ATTESTATION_INVALID,
    )?;
    ensure(
        detail.metadata.get("witness").map(String::as_str) == Some("0"),
        format!("witness metadata missing: {:?}", detail.metadata),
    )?;

    // A change id that is not 32 lowercase hex digits refuses the whole
    // call: a client refuses a listing that holds one.
    let (_, unlinked) = fixtures::evidence_attestation(&signer, tree, "bad change id");
    let bad_ids = [
        String::new(),
        "AB".repeat(16),
        "g".repeat(32),
        "a".repeat(31),
        "a".repeat(33),
    ];
    for bad in bad_ids {
        expect_error(
            &format!("PutAttestations with the change id {bad:?}"),
            suite
                .put_attestations(
                    write,
                    v1::PutAttestationsRequest {
                        attestation_change_ids: Vec::new(),
                        repository: repo.id.clone(),
                        attestations: vec![unlinked.clone()],
                        change_ids: vec!["a".repeat(32), bad],
                    },
                )
                .await,
            tonic::Code::InvalidArgument,
            reef_api::v1::ErrorKind::InvalidArgument,
            "",
        )?;
    }

    // An issuer key with no certificate would be bytes that nothing checks.
    let (_, mut stray) = fixtures::evidence_attestation(&signer, tree, "stray issuer");
    stray.issuer_public_key = signer.public_key().spki().to_vec();
    // An envelope within the limit as sent and over it as stored.
    let stretched = fixtures::stretched_attestation(&signer);
    let authority = fixtures::key(198);
    let (_, mut overcertified) = fixtures::evidence_attestation(&signer, tree, "long certificate");
    overcertified.certificate = fixtures::stretched_certificate(&signer, &authority);
    overcertified.issuer_public_key = authority.public_key().spki().to_vec();
    for (what, attestation, why) in [
        ("an issuer key and no certificate", stray, "certificate"),
        ("an envelope over 65,536 bytes as stored", stretched, "size"),
        (
            "a certificate over 65,536 bytes as stored",
            overcertified,
            "size",
        ),
    ] {
        let detail = expect_error(
            &format!("PutAttestations with {what}"),
            suite
                .put_attestations(
                    write,
                    v1::PutAttestationsRequest {
                        attestation_change_ids: Vec::new(),
                        repository: repo.id.clone(),
                        attestations: vec![attestation],
                        change_ids: Vec::new(),
                    },
                )
                .await,
            tonic::Code::InvalidArgument,
            reef_api::v1::ErrorKind::InvalidArgument,
            reef_api::error::ATTESTATION_INVALID,
        )?;
        ensure(
            detail.metadata.get("why").map(String::as_str) == Some(why),
            format!("{what}: metadata is {:?}", detail.metadata),
        )?;
    }

    let listed = ok(
        "ListAttestations after refused forgeries",
        suite
            .list_attestations(
                write,
                v1::ListAttestationsRequest {
                    repository: repo.id,
                    ..Default::default()
                },
            )
            .await,
    )?;
    ensure(
        listed.attestations.is_empty(),
        format!("a refused forgery was stored: {:?}", listed.attestations),
    )?;
    Ok(())
}

/// `messages_fit`: the limits `GetStoreInfo` reports match the protocol's
/// stated values, every response the suite saw was under tonic's 4 MiB
/// limit, and requests sent at a limit were accepted.
async fn messages_fit(suite: &Suite) -> Result<(), CaseError> {
    let info = ok(
        "GetStoreInfo",
        suite.get_store_info(&suite.tokens.read).await,
    )?;
    ensure(
        info.store_revision == reef_api::STORE_REVISION
            && info.store_revision == limits::STORE_REVISION,
        format!(
            "GetStoreInfo reports store_revision {}, not {}/{}",
            info.store_revision,
            reef_api::STORE_REVISION,
            limits::STORE_REVISION
        ),
    )?;
    ensure(
        info.api_revision == reef_api::API_REVISION,
        format!(
            "GetStoreInfo reports api_revision {}, not {}",
            info.api_revision,
            reef_api::API_REVISION
        ),
    )?;
    ensure(
        info.object_formats == [limits::OBJECT_FORMAT],
        format!(
            "GetStoreInfo reports object_formats {:?}, not [{}]",
            info.object_formats,
            limits::OBJECT_FORMAT
        ),
    )?;
    let reported = [
        (
            "max_object_bytes",
            info.max_object_bytes,
            limits::MAX_OBJECT_BYTES,
        ),
        (
            "max_batch_bytes",
            info.max_batch_bytes,
            limits::MAX_BATCH_BYTES,
        ),
        ("max_check_ids", info.max_check_ids, limits::MAX_CHECK_IDS),
        (
            "max_part_bytes",
            info.max_part_bytes,
            limits::MAX_PART_BYTES,
        ),
        (
            "max_batch_entries",
            info.max_batch_entries,
            limits::MAX_BATCH_ENTRIES,
        ),
    ];
    for (field, reported, stated) in reported {
        ensure(
            usize::try_from(reported).ok() == Some(stated),
            format!("GetStoreInfo reports {field} {reported}, not the protocol's {stated}"),
        )?;
    }
    ensure(
        !info.version.is_empty(),
        "GetStoreInfo reports an empty version",
    )?;
    ensure(
        info.epoch >= 1,
        format!("GetStoreInfo reports epoch {}, below 1", info.epoch),
    )?;
    ensure(
        !info.signing_public_key.is_empty()
            && info.signing_key_id
                == reef_evidence::KeyId::of(&info.signing_public_key).to_string(),
        format!(
            "GetStoreInfo's signing_key_id {:?} is not SHA-256 of its signing_public_key",
            info.signing_key_id
        ),
    )?;

    log::large_log_fits(suite).await?;
    attestations::large_listing_fits(suite).await?;

    let repo = suite.fresh_repo("messages", "").await?;
    let write = &suite.tokens.write;

    // PutObjects carrying exactly 3 MiB of object bytes.
    let mut objects = Vec::new();
    let mut total = 0usize;
    let mut seed = 0u8;
    while total < limits::MAX_BATCH_BYTES {
        let remaining = limits::MAX_BATCH_BYTES - total;
        let encoding_len = remaining.min(262_145);
        let mut object = vec![1u8];
        object.resize(encoding_len, seed);
        objects.push(object);
        total += encoding_len;
        seed = seed.wrapping_add(1);
    }
    ensure(
        total == limits::MAX_BATCH_BYTES,
        format!("the test built {total} bytes, not 3 MiB"),
    )?;
    let put = ok(
        "PutObjects at the 3 MiB limit",
        suite
            .put_objects(write, &repo.id, objects, Vec::new())
            .await,
    )?;
    ensure(
        put.ids.len() == 12
            && put
                .states
                .iter()
                .all(|state| *state == i32::from(v1::ObjectState::Complete)),
        format!("PutObjects at the limit answered {:?} states", put.states),
    )?;

    // Fetch all 3 MiB back in frames under tonic's 4 MiB limit.
    let fetch_ids: Vec<Vec<u8>> = put.ids.clone();
    let mut stream = ok(
        "FetchObjects of the 3 MiB batch",
        suite
            .fetch_objects(
                write,
                v1::FetchObjectsRequest {
                    repository: repo.id.clone(),
                    ids: fetch_ids,
                    closure: 0,
                    path_prefixes: Vec::new(),
                    have_ids: Vec::new(),
                    resume_token: String::new(),
                },
            )
            .await,
    )?;
    let mut fetched_bytes = 0usize;
    loop {
        let frame = need(
            suite.next_frame(&mut stream).await?,
            "FetchObjects ended before done",
        )?;
        fetched_bytes += frame.objects.iter().map(Vec::len).sum::<usize>();
        if frame.done {
            break;
        }
    }
    ensure(
        fetched_bytes == limits::MAX_BATCH_BYTES,
        format!("FetchObjects returned {fetched_bytes} bytes, not 3 MiB"),
    )?;

    // CheckObjects naming exactly 10,000 ids.
    let ids: Vec<Vec<u8>> = (0u32..u32::try_from(limits::MAX_CHECK_IDS).unwrap_or(u32::MAX))
        .map(|n| ObjectId::of(&n.to_le_bytes()).as_bytes().to_vec())
        .collect();
    let checked = ok(
        "CheckObjects at the 10,000 id limit",
        suite.check_objects(write, &repo.id, ids.clone()).await,
    )?;
    ensure(
        checked.states.len() == limits::MAX_CHECK_IDS,
        "CheckObjects lost ids",
    )?;

    let confirmed = ok(
        "ConfirmObjects at the 10,000 id limit",
        suite.confirm_objects(write, &repo.id, ids.clone()).await,
    )?;
    ensure(
        confirmed.holds.len() == limits::MAX_CHECK_IDS,
        "ConfirmObjects lost ids",
    )?;

    // FetchObjects naming exactly 10,000 missing ids is accepted too.
    let mut stream = ok(
        "FetchObjects at the 10,000 id limit",
        suite
            .fetch_objects(
                write,
                v1::FetchObjectsRequest {
                    repository: repo.id.clone(),
                    ids: ids.clone(),
                    closure: 0,
                    path_prefixes: Vec::new(),
                    have_ids: Vec::new(),
                    resume_token: String::new(),
                },
            )
            .await,
    )?;
    let frame = need(
        suite.next_frame(&mut stream).await?,
        "FetchObjects at the id limit returned no frame",
    )?;
    ensure(
        frame.missing_ids.len() == limits::MAX_CHECK_IDS,
        format!(
            "FetchObjects reported {} missing ids, not {}",
            frame.missing_ids.len(),
            limits::MAX_CHECK_IDS
        ),
    )?;

    // PutAttestations carrying exactly 50 attestations.
    let signer = fixtures::key(20);
    let attestations: Vec<v1::Attestation> = (0..limits::MAX_ATTESTATIONS)
        .map(|index| {
            fixtures::evidence_attestation(
                &signer,
                "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
                &format!("at-limit {index}"),
            )
            .1
        })
        .collect();
    let stored = ok(
        "PutAttestations at the 50 attestation limit",
        suite
            .put_attestations(
                write,
                v1::PutAttestationsRequest {
                    attestation_change_ids: Vec::new(),
                    repository: repo.id,
                    attestations,
                    change_ids: fixtures::change_ids(limits::MAX_CHANGE_IDS),
                },
            )
            .await,
    )?;
    // The largest answer a put has: every row with every id it can hold.
    ensure(
        stored.stored.len() == limits::MAX_ATTESTATIONS
            && stored.stored.iter().all(|row| {
                row.change_ids.len() == limits::MAX_CHANGE_IDS && row.attestation.is_none()
            }),
        "PutAttestations did not acknowledge 50 rows of 64 change ids",
    )?;

    let max = suite.max_response_len();
    let recorded = suite.responses_seen();
    ensure(
        recorded > 50,
        format!("the suite recorded only {recorded} responses"),
    )?;
    ensure(
        max < limits::MAX_MESSAGE_BYTES,
        format!("a response message was {max} bytes, over tonic's 4 MiB limit"),
    )?;
    Ok(())
}
