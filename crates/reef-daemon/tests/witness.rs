//! Witnesses in the daemon (R4.01 PR 2 tests 3 to 6, and the follow-ups):
//! evidence and provenance rows are witnessed when added, a later
//! backdated revocation removes the witness, a rotated key keeps its
//! witnesses, the upgrade backfill witnesses only rows added at or after
//! the current authority key's `created_at` and does not hold up start,
//! the executor path is witnessed, and a GC'd row added again is witnessed
//! afresh.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use reef_api::v1::{
    self, AddEvidenceRequest, ClaimJobRequest, CompleteJobRequest, CreateWorkspaceRequest,
    ExecutorInfo, GetChangeRequest, GetProvenanceRequest, IdentityStatus, JobOutcome, JobState,
    RotateAuthorityRequest, SignedEvidence, SubmitJobRequest, Workspace, get_provenance_request,
    submit_job_request,
};
use reef_daemon::client::Client;
use reef_daemon::config::Config;
use reef_daemon::model::{RepoId, Timestamp};
use reef_daemon::testing::{
    SyntheticRepo, TestDaemon, drain_witness_backfill_signals, hold_witness_backfill,
    no_automatic_snapshots, witness_backfill_done, witness_backfill_reached,
};
use reef_evidence::session::{
    Actor, Binding, Custody, IdentityKind, IdentityRef, Issuer, IssuerKind, PresenceProof, certify,
};
use reef_evidence::{Claim, Outcome, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::{Map, Value};

const OWNER: &str = "tester@host";

/// Bounds [`fixture`] while the witness backfill is held. The hold decides
/// the outcome: a start that waited for the backfill would never return, and
/// this only turns that hang into a failure. It is minutes because the
/// fixture also generates a repository, and a loaded runner has taken over
/// 100 s for one of these tests (#706).
const HUNG_FIXTURE: Duration = Duration::from_mins(10);

/// The same guard for one call to a running daemon, short enough that CI's
/// retries name the test well inside the job's time limit.
const HUNG_CALL: Duration = Duration::from_secs(60);

async fn fixture_with(configure: impl FnOnce(&mut Config)) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        config.file.gc.undo_window = Duration::ZERO;
        configure(config);
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    fixture_with(|_| {}).await
}

async fn workspace(client: &Client, repo: &str) -> (Workspace, String) {
    let ws = client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: OWNER.to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    let tree = client
        .get_change(GetChangeRequest {
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
        .tree_id;
    (ws, tree)
}

fn claim(target: &str) -> Claim {
    let at = |seconds| std::time::UNIX_EPOCH + Duration::from_secs(seconds);
    Claim {
        kind: "test".to_owned(),
        result: Outcome::Pass,
        target: Some(target.to_owned()),
        started_on: at(1_793_872_800),
        finished_on: at(1_793_872_872),
        artifacts: Vec::new(),
        annotations: Map::new(),
    }
}

/// The marker a finished backfill pass leaves.
fn backfill_marker(conn: &Connection) -> Option<String> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = 'witness-backfill'",
        [],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

async fn add(
    client: &Client,
    ws: &Workspace,
    tree: &str,
    target: &str,
    key: &SigningKey,
) -> v1::Evidence {
    let envelope = claim(target)
        .sign(&TreeDigest::git(tree).unwrap(), key)
        .unwrap()
        .to_bytes();
    client
        .add_evidence(AddEvidenceRequest {
            repo: String::new(),
            workspace: ws.id.clone(),
            envelope,
            public_key: key.public_key().spki().to_vec(),
            revision: String::new(),
        })
        .await
        .unwrap()
        .evidence
        .unwrap()
}

async fn issue(client: &Client, identity: &str, actor: Actor) -> reef_daemon::client::SessionKey {
    client
        .issue_session_key(identity, actor, None, "")
        .await
        .unwrap()
}

async fn current_authority(client: &Client) -> v1::Authority {
    client
        .list_authorities_all()
        .await
        .unwrap()
        .into_iter()
        .find(|authority| authority.current)
        .unwrap()
}

fn at_ms(timestamp: Option<&prost_types::Timestamp>) -> i64 {
    let t = timestamp.unwrap();
    t.seconds * 1000 + i64::from(t.nanos / 1_000_000)
}

/// A witness envelope built by hand, so the tests that must fail on main
/// compile there.
fn witness_envelope(attestation: &str, witnessed_on: i64, kind: &str, key: &SigningKey) -> Vec<u8> {
    let time = Timestamp(witnessed_on).to_rfc3339();
    let payload = format!(
        "{{\"_type\":\"https://in-toto.io/Statement/v1\",\"subject\":[{{\"name\":\"attestation\",\"digest\":{{\"sha256\":\"{attestation}\"}}}}],\"predicateType\":\"urn:reef-vcs:witness:v1\",\"predicate\":{{\"witnessedOn\":\"{time}\",\"witness\":{{\"kind\":\"{kind}\",\"keyId\":\"{}\"}}}}}}",
        key.public_key().id()
    );
    key.sign(reef_evidence::PAYLOAD_TYPE, payload.as_bytes())
        .to_bytes()
}

#[derive(Debug)]
struct WitnessRow {
    key_id: String,
    witnessed_on: i64,
    envelope: Vec<u8>,
    public_key: Vec<u8>,
}

fn witnesses_of(conn: &Connection, repo_id: &str, attestation_id: &str) -> Vec<WitnessRow> {
    let mut stmt = conn
        .prepare(
            "SELECT key_id, witnessed_on, envelope, public_key FROM attestation_witnesses
             WHERE repo_id = ?1 AND attestation_id = ?2 ORDER BY key_id",
        )
        .unwrap();
    stmt.query_map(rusqlite::params![repo_id, attestation_id], |row| {
        Ok(WitnessRow {
            key_id: row.get(0)?,
            witnessed_on: row.get(1)?,
            envelope: row.get(2)?,
            public_key: row.get(3)?,
        })
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// Asserts that `witness` is a daemon witness for `attestation`, signed at
/// `witnessed_on` under `key_id`'s key, built only from the stored bytes.
fn assert_witness(
    witness: &WitnessRow,
    attestation: &str,
    witnessed_on: i64,
    key_id: &str,
    public_key: &[u8],
) {
    assert_eq!(witness.key_id, key_id);
    assert_eq!(witness.witnessed_on, witnessed_on);
    assert_eq!(witness.public_key, public_key);
    let envelope: Value = serde_json::from_slice(&witness.envelope).unwrap();
    assert_eq!(envelope["signatures"][0]["keyid"], key_id);
    let payload = base64::engine::general_purpose::STANDARD
        .decode(envelope["payload"].as_str().unwrap())
        .unwrap();
    let statement: Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(statement["predicateType"], "urn:reef-vcs:witness:v1");
    assert_eq!(statement["subject"][0]["name"], "attestation");
    assert_eq!(statement["subject"][0]["digest"]["sha256"], attestation);
    assert_eq!(
        statement["predicate"]["witnessedOn"],
        Timestamp(witnessed_on).to_rfc3339()
    );
    assert_eq!(statement["predicate"]["witness"]["kind"], "reef-daemon");
    assert_eq!(statement["predicate"]["witness"]["keyId"], key_id);
}

/// The default identity's id, name and kind.
fn default_identity(conn: &Connection) -> (String, String, String) {
    conn.query_row(
        "SELECT id, name, kind FROM identities ORDER BY created_at, id LIMIT 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

/// `key`'s certificate for the default identity, certified by `authority`,
/// valid from `not_before` to `not_after`.
fn certificate(
    conn: &Connection,
    authority: &SigningKey,
    key: &SigningKey,
    session: &str,
    not_before: i64,
    not_after: i64,
) -> Vec<u8> {
    let (id, name, kind) = default_identity(conn);
    let binding = Binding {
        public_key: key.public_key().clone(),
        identity: IdentityRef {
            id,
            name,
            kind: IdentityKind::parse(&kind).unwrap_or(IdentityKind::Person),
        },
        actor: Actor::Agent,
        agent: None,
        session: session.to_owned(),
        presence: PresenceProof::None,
        custody: Custody::Client,
        not_before_ms: not_before,
        not_after_ms: not_after,
        issuer: Issuer {
            kind: IssuerKind::ReefDaemon,
            key_id: authority.public_key().id().clone(),
            host: "test".to_owned(),
        },
    };
    certify(authority, &binding).unwrap().to_bytes()
}

/// Stores `key`'s session key row directly.
fn insert_session_key(
    conn: &Connection,
    key: &SigningKey,
    certificate: &[u8],
    authority_id: &str,
    session: &str,
    not_before: i64,
    not_after: i64,
) {
    let (identity_id, _, _) = default_identity(conn);
    conn.execute(
        "INSERT INTO session_keys(key_id, session_id, identity_id, authority_id, actor,
                                  presence, custody, certificate, not_before, not_after,
                                  issued_at, issuer_kind)
         VALUES (?1, ?2, ?3, ?4, 'agent', 'none', 'client', ?5, ?6, ?7, ?6, 'reef-daemon')",
        rusqlite::params![
            key.public_key().id().to_string(),
            session,
            identity_id,
            authority_id,
            certificate,
            not_before,
            not_after,
        ],
    )
    .unwrap();
}

/// Stores an evidence row signed by `key` about `tree`, at `added_at`,
/// without a witness.
fn insert_evidence_row(
    conn: &Connection,
    repo_id: &str,
    key: &SigningKey,
    tree: &str,
    target: &str,
    added_at: i64,
) -> String {
    let envelope = claim(target)
        .sign(&TreeDigest::git(tree).unwrap(), key)
        .unwrap()
        .to_bytes();
    let id = reef_evidence::sha256_hex(&envelope);
    conn.execute(
        "INSERT INTO evidence_keys(id, algorithm, public_key, first_seen_at)
         VALUES (?1, 'ed25519', ?2, ?3) ON CONFLICT(id) DO NOTHING",
        rusqlite::params![
            key.public_key().id().to_string(),
            key.public_key().spki(),
            added_at,
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO evidence(repo_id, id, envelope, format, tree_id, kind, result, target,
                              key_id, started_at, finished_at, added_at)
         VALUES (?1, ?2, ?3, 1, ?4, 'test', 'pass', ?5, ?6, ?7, ?8, ?9)",
        rusqlite::params![
            repo_id,
            id,
            envelope,
            tree,
            target,
            key.public_key().id().to_string(),
            1_793_872_800_000_i64,
            1_793_872_872_000_i64,
            added_at,
        ],
    )
    .unwrap();
    id
}

fn insert_witness(
    conn: &Connection,
    repo_id: &str,
    attestation: &str,
    key: &SigningKey,
    witnessed_on: i64,
) {
    let envelope = witness_envelope(attestation, witnessed_on, "reef-daemon", key);
    conn.execute(
        "INSERT INTO attestation_witnesses(repo_id, attestation_id, key_id, witnessed_on,
                                           envelope, public_key)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![
            repo_id,
            attestation,
            key.public_key().id().to_string(),
            witnessed_on,
            envelope,
            key.public_key().spki(),
        ],
    )
    .unwrap();
}

// 3.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_is_witnessed_when_added() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let authority = current_authority(client).await;
    let (ws, tree) = workspace(client, &repo.id).await;
    let key = issue(client, "", Actor::Agent).await;

    // An evidence row.
    let evidence = add(client, &ws, &tree, "witnessed", &key.signing_key).await;
    let path = daemon.state_dir().join("reef.sqlite3");
    let conn = Connection::open(&path).unwrap();
    let rows = witnesses_of(&conn, &repo.id, &evidence.evidence_id);
    assert_eq!(rows.len(), 1, "one witness for the evidence");
    assert_witness(
        &rows[0],
        &evidence.evidence_id,
        at_ms(evidence.added_at.as_ref()),
        &authority.key_id,
        &authority.public_key,
    );

    // A provenance row.
    std::fs::write(Path::new(&ws.path).join("witnessed.txt"), "witnessed\n").unwrap();
    let commit = client
        .snapshot_workspace("", &ws.id, "")
        .await
        .unwrap()
        .commit_id;
    let record = client
        .get_provenance(GetProvenanceRequest {
            repo: repo.id.clone(),
            target: Some(get_provenance_request::Target::CommitId(commit)),
            ..GetProvenanceRequest::default()
        })
        .await
        .unwrap()
        .record
        .unwrap();
    let rows = witnesses_of(&conn, &repo.id, &record.id);
    assert_eq!(rows.len(), 1, "one witness for the provenance record");
    assert_witness(
        &rows[0],
        &record.id,
        at_ms(record.recorded_at.as_ref()),
        &authority.key_id,
        &authority.public_key,
    );
}

// 4.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_backdated_revocation_removes_the_witness() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let path = daemon.state_dir().join("reef.sqlite3");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();

    // T is three hours ago.
    let now = Timestamp::now().0;
    let t = now - 3 * 3_600_000;
    let k1_created = t - 3_600_000;
    let k1_retired = t + 5 * 60_000;
    let s_not_before = t - 10 * 60_000;
    let s_not_after = t + 50 * 60_000;
    let added_at = t + 2 * 3_600_000;
    let witnessed_on = t + 30 * 60_000;
    let invalid_from = t + 20 * 60_000;

    let k1 = SigningKey::from_seed(&[0x11; 32]).unwrap();
    let k2 = SigningKey::from_seed(&[0x22; 32]).unwrap();
    let s = SigningKey::from_seed(&[0x33; 32]).unwrap();
    let session = "ses_0000000000000011";

    let cert = certificate(&conn, &k1, &s, session, s_not_before, s_not_after);
    conn.execute_batch("DELETE FROM identity_authorities")
        .unwrap();
    let insert_authority = |key: &SigningKey, created: i64, retired: Option<i64>| {
        conn.execute(
            "INSERT INTO identity_authorities(id, algorithm, public_key, host, created_at,
                                              retired_at, kind)
             VALUES (?1, 'ed25519', ?2, 'test', ?3, ?4, 'reef-daemon')",
            rusqlite::params![
                key.public_key().id().to_string(),
                key.public_key().spki(),
                created,
                retired,
            ],
        )
        .unwrap();
    };
    insert_authority(&k1, k1_created, Some(k1_retired));
    insert_authority(&k2, k1_retired, None);
    insert_session_key(
        &conn,
        &s,
        &cert,
        k1.public_key().id().as_str(),
        session,
        s_not_before,
        s_not_after,
    );
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let evidence_id = insert_evidence_row(&conn, &repo.id, &s, tree, "retracted", added_at);
    insert_witness(&conn, &repo.id, &evidence_id, &k2, witnessed_on);

    // Judged at the witness time: inside the session key's window.
    let read = client
        .get_evidence(&repo.id, &evidence_id)
        .await
        .unwrap()
        .evidence
        .unwrap();
    let identity = read.identity.unwrap();
    assert_eq!(identity.status(), IdentityStatus::Bound);
    assert_eq!(at_ms(identity.witnessed_at.as_ref()), witnessed_on);

    // A later revocation of K2, backdated to before its witness, removes the
    // witness whatever time it claimed; the row falls back to its receipt
    // time, outside the session key's window.
    conn.execute(
        "UPDATE identity_authorities SET revoked_at = ?1, invalid_from = ?2,
                revoke_reason = 'compromised'
         WHERE id = ?3",
        rusqlite::params![now, invalid_from, k2.public_key().id().to_string()],
    )
    .unwrap();
    let read = client
        .get_evidence(&repo.id, &evidence_id)
        .await
        .unwrap()
        .evidence
        .unwrap();
    let identity = read.identity.unwrap();
    assert_eq!(identity.status(), IdentityStatus::Expired);
    assert_eq!(at_ms(identity.witnessed_at.as_ref()), added_at);
}

// 5.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotated_key_keeps_its_witnesses() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let path = daemon.state_dir().join("reef.sqlite3");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();

    // T is three hours ago; the daemon's current authority K1 is made to
    // have been created an hour before T.
    let now = Timestamp::now().0;
    let t = now - 3 * 3_600_000;
    let k1_created = t - 3_600_000;
    let s_not_before = t - 10 * 60_000;
    let s_not_after = t + 50 * 60_000;
    let added_at = t + 2 * 3_600_000;
    let k1 = SigningKey::from_pkcs8_pem(
        &std::fs::read_to_string(daemon.state_dir().join("identity/authority.pem")).unwrap(),
    )
    .unwrap();
    let k1_id = k1.public_key().id().to_string();
    conn.execute(
        "UPDATE identity_authorities SET created_at = ?1 WHERE id = ?2",
        rusqlite::params![k1_created, k1_id],
    )
    .unwrap();

    let s = SigningKey::from_seed(&[0x44; 32]).unwrap();
    let session = "ses_0000000000000012";
    let cert = certificate(&conn, &k1, &s, session, s_not_before, s_not_after);
    insert_session_key(&conn, &s, &cert, &k1_id, session, s_not_before, s_not_after);
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let evidence_id = insert_evidence_row(&conn, &repo.id, &s, tree, "rotated", added_at);
    insert_witness(&conn, &repo.id, &evidence_id, &k1, t);

    // Judged at the witness time T, inside K1's life and S's window.
    let read = client
        .get_evidence(&repo.id, &evidence_id)
        .await
        .unwrap()
        .evidence
        .unwrap();
    let identity = read.identity.unwrap();
    assert_eq!(identity.status(), IdentityStatus::Bound);
    assert_eq!(at_ms(identity.witnessed_at.as_ref()), t);

    // RotateAuthority retires K1 at now; K1 is unrevoked, its life ends
    // after T, so its witness still counts.
    client
        .rotate_authority(RotateAuthorityRequest::default())
        .await
        .unwrap();
    let read = client
        .get_evidence(&repo.id, &evidence_id)
        .await
        .unwrap()
        .evidence
        .unwrap();
    let identity = read.identity.unwrap();
    assert_eq!(identity.status(), IdentityStatus::Bound);
    assert_eq!(at_ms(identity.witnessed_at.as_ref()), t);
}

// 6.
#[tokio::test(flavor = "multi_thread")]
async fn backfill_witnesses_rows_after_the_current_key() {
    let (daemon, repo) = fixture().await;
    // The fresh start's pass has finished before the database is aged.
    witness_backfill_done().await;
    let authority = current_authority(&daemon.client).await;
    let created_at = at_ms(authority.created_at.as_ref());
    let path = daemon.state_dir().join("reef.sqlite3");

    // Rows written before this ticket have no witness: stand in for them.
    let stopped = daemon.stop_keeping().await;
    let conn = Connection::open(&path).unwrap();
    // As in a database that predates this ticket: the backfill has not run.
    conn.execute("DELETE FROM meta WHERE key = 'witness-backfill'", [])
        .unwrap();
    let key = SigningKey::from_seed(&[0x55; 32]).unwrap();
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let older = insert_evidence_row(&conn, &repo.id, &key, tree, "older", created_at - 1);
    let at = insert_evidence_row(&conn, &repo.id, &key, tree, "at", created_at);
    let after = insert_evidence_row(&conn, &repo.id, &key, tree, "after", created_at + 1000);
    // A provenance row added after the key's creation.
    let provenance_id = "c3".repeat(32);
    conn.execute(
        "INSERT INTO provenance(repo_id, id, envelope, format, commit_id, change_id, tree_id,
                                workspace_id, session_id, sequence, kind, key_id, context_digest,
                                recorded_at)
         VALUES (?1, ?2, x'00', 1, ?3, ?4, ?5, ?6, ?7, 1, 'snapshot', ?8, ?9, ?10)",
        rusqlite::params![
            repo.id,
            provenance_id,
            "d1".repeat(20),
            "e1".repeat(16),
            tree,
            "f1".repeat(8),
            "ses_0000000000000013",
            key.public_key().id().to_string(),
            "0".repeat(64),
            created_at + 2000,
        ],
    )
    .unwrap();
    drop(conn);

    drain_witness_backfill_signals();
    let daemon = stopped.start().await;
    witness_backfill_done().await;
    let stopped = daemon.stop_keeping().await;
    let conn = Connection::open(&path).unwrap();
    for (id, at_time, expect) in [
        (&older, created_at - 1, 0),
        (&at, created_at, 1),
        (&after, created_at + 1000, 1),
        (&provenance_id, created_at + 2000, 1),
    ] {
        let rows = witnesses_of(&conn, &repo.id, id);
        assert_eq!(rows.len(), expect, "{id}");
        if expect == 1 {
            assert_witness(
                &rows[0],
                id,
                at_time,
                &authority.key_id,
                &authority.public_key,
            );
        }
    }
    assert!(
        backfill_marker(&conn).is_some(),
        "the backfill records that it ran"
    );
    let total: i64 = conn
        .query_row("SELECT count(*) FROM attestation_witnesses", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(total, 3);

    // A second start adds nothing.
    drop(conn);
    drain_witness_backfill_signals();
    let daemon = stopped.start().await;
    witness_backfill_done().await;
    let stopped = daemon.stop_keeping().await;
    let conn = Connection::open(&path).unwrap();
    let again: i64 = conn
        .query_row("SELECT count(*) FROM attestation_witnesses", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(again, total);
    assert_eq!(witnesses_of(&conn, &repo.id, &at).len(), 1);
    assert_eq!(witnesses_of(&conn, &repo.id, &older).len(), 0);
    drop(conn);
    drop(stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn executor_job_evidence_is_witnessed_when_added() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let authority = current_authority(client).await;
    let (ws, _tree) = workspace(client, &repo.id).await;
    let job = client
        .submit_job(SubmitJobRequest {
            workspace: ws.id.clone(),
            source: Some(submit_job_request::Source::Revision("@".to_owned())),
            kinds: vec!["test".to_owned()],
            targets: vec!["a".to_owned()],
            ..SubmitJobRequest::default()
        })
        .await
        .unwrap()
        .job
        .unwrap();
    let claimed = client
        .claim_job(ClaimJobRequest {
            executor: Some(ExecutorInfo {
                name: "executor".to_owned(),
                version: "1.0".to_owned(),
                kinds: vec!["test".to_owned()],
                labels: Vec::new(),
            }),
            protocol_version: 1,
            repos: Vec::new(),
            wait: Some(prost_types::Duration {
                seconds: 0,
                nanos: 0,
            }),
            lease: None,
        })
        .await
        .unwrap();
    let claimed_job = claimed.job.unwrap();
    let tree = claimed_job.spec.as_ref().unwrap().tree_id.clone();
    let signer = SigningKey::from_seed(&[0x66; 32]).unwrap();
    let envelope = claim("a")
        .sign(&TreeDigest::git(&tree).unwrap(), &signer)
        .unwrap()
        .to_bytes();
    let evidence_id = reef_evidence::sha256_hex(&envelope);
    let completed = client
        .complete_job(CompleteJobRequest {
            job_id: job.job_id.clone(),
            claim_token: claimed.claim_token,
            outcome: JobOutcome::Done.into(),
            evidence: vec![SignedEvidence {
                envelope,
                public_key: signer.public_key().spki().to_vec(),
            }],
            usage: None,
            message: String::new(),
        })
        .await
        .unwrap();
    assert_eq!(completed.job.unwrap().state(), JobState::Completed);

    let path = daemon.state_dir().join("reef.sqlite3");
    let conn = Connection::open(&path).unwrap();
    let added_at: i64 = conn
        .query_row(
            "SELECT added_at FROM evidence WHERE repo_id = ?1 AND id = ?2",
            rusqlite::params![repo.id, evidence_id],
            |row| row.get(0),
        )
        .unwrap();
    let rows = witnesses_of(&conn, &repo.id, &evidence_id);
    assert_eq!(rows.len(), 1, "one witness for the executor's evidence");
    assert_witness(
        &rows[0],
        &evidence_id,
        added_at,
        &authority.key_id,
        &authority.public_key,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_garbage_collected_row_is_witnessed_again() {
    let (daemon, repo) = fixture_with(|config| config.file.provenance.enabled = false).await;
    let client = &daemon.client;
    let authority = current_authority(client).await;
    let (ws, tree) = workspace(client, &repo.id).await;
    let key = SigningKey::from_seed(&[0x77; 32]).unwrap();
    let first = add(client, &ws, &tree, "gc", &key).await;
    let first_added = at_ms(first.added_at.as_ref());
    let path = daemon.state_dir().join("reef.sqlite3");
    let conn = Connection::open(&path).unwrap();
    assert_eq!(witnesses_of(&conn, &repo.id, &first.evidence_id).len(), 1);

    // Delete the row through GC's evidence-retention path with nothing
    // pinned, and its witness goes in the same transaction.
    let repo_id: RepoId = repo.id.parse().unwrap();
    let none: [String; 0] = [];
    let db = &daemon.handle.state().db;
    db.create_live_tables(&none, &none).unwrap();
    let before = Timestamp(first_added + 1);
    assert_eq!(db.doom_evidence(repo_id, before).unwrap(), 1);
    assert_eq!(db.delete_doomed_evidence(repo_id, before).unwrap(), 1);
    db.drop_live_tables().unwrap();
    assert!(witnesses_of(&conn, &repo.id, &first.evidence_id).is_empty());
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM evidence WHERE repo_id = ?1 AND id = ?2",
            rusqlite::params![repo.id, first.evidence_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);

    // Adding the same envelope again gets a fresh witness at the new
    // added_at, not the old witness.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let again = add(client, &ws, &tree, "gc", &key).await;
    assert_eq!(again.evidence_id, first.evidence_id);
    let second_added = at_ms(again.added_at.as_ref());
    assert!(second_added > first_added);
    let rows = witnesses_of(&conn, &repo.id, &again.evidence_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].witnessed_on, second_added);
    assert_ne!(rows[0].witnessed_on, first_added);
    assert_witness(
        &rows[0],
        &again.evidence_id,
        second_added,
        &authority.key_id,
        &authority.public_key,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn start_does_not_wait_for_the_backfill() {
    let hold = hold_witness_backfill().await;
    drain_witness_backfill_signals();
    let (daemon, _repo) = tokio::time::timeout(HUNG_FIXTURE, fixture())
        .await
        .expect("daemon start waited for the held backfill");
    witness_backfill_reached().await;
    let conn = Connection::open(daemon.state_dir().join("reef.sqlite3")).unwrap();
    assert_eq!(backfill_marker(&conn), None, "no pass ran before release");
    drop(hold);
    witness_backfill_done().await;
    assert!(
        backfill_marker(&conn).is_some(),
        "the backfill finishes after release"
    );
    drop(conn);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rotation_and_adds_do_not_wait_for_the_backfill() {
    let hold = hold_witness_backfill().await;
    drain_witness_backfill_signals();
    let (daemon, repo) = tokio::time::timeout(HUNG_FIXTURE, fixture())
        .await
        .expect("fixture waited for the backfill");
    witness_backfill_reached().await;
    let client = &daemon.client;
    let rotated = tokio::time::timeout(
        HUNG_CALL,
        client.rotate_authority(RotateAuthorityRequest::default()),
    )
    .await
    .expect("RotateAuthority waited for the backfill")
    .unwrap();
    let current = rotated.current.unwrap();
    let (ws, tree) = workspace(client, &repo.id).await;
    let key = SigningKey::from_seed(&[0x88; 32]).unwrap();
    let added = tokio::time::timeout(HUNG_CALL, add(client, &ws, &tree, "during-backfill", &key))
        .await
        .expect("AddEvidence waited for the backfill");
    let path = daemon.state_dir().join("reef.sqlite3");
    let conn = Connection::open(&path).unwrap();
    let rows = witnesses_of(&conn, &repo.id, &added.evidence_id);
    assert_eq!(rows.len(), 1);
    assert_witness(
        &rows[0],
        &added.evidence_id,
        at_ms(added.added_at.as_ref()),
        &current.key_id,
        &current.public_key,
    );
    assert_eq!(backfill_marker(&conn), None, "no pass ran before release");
    drop(hold);
    witness_backfill_done().await;
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_stops_the_backfill_without_the_marker() {
    let (daemon, repo) = fixture().await;
    witness_backfill_done().await;
    let created_at = at_ms(current_authority(&daemon.client).await.created_at.as_ref());
    let path = daemon.state_dir().join("reef.sqlite3");
    let stopped = daemon.stop_keeping().await;
    let conn = Connection::open(&path).unwrap();
    conn.execute("DELETE FROM meta WHERE key = 'witness-backfill'", [])
        .unwrap();
    let key = SigningKey::from_seed(&[0x99; 32]).unwrap();
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let row = insert_evidence_row(&conn, &repo.id, &key, tree, "shutdown", created_at + 1000);
    drop(conn);

    let hold = hold_witness_backfill().await;
    drain_witness_backfill_signals();
    let daemon = stopped.start().await;
    witness_backfill_reached().await;
    let stopped = tokio::time::timeout(HUNG_CALL, daemon.stop_keeping())
        .await
        .expect("stop waited for the backfill");
    drop(hold);
    witness_backfill_done().await;
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        backfill_marker(&conn),
        None,
        "shutdown leaves the marker unset"
    );
    assert!(witnesses_of(&conn, &repo.id, &row).is_empty());
    drop(conn);
    drop(stopped);
}
