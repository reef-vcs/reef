//! A row the schema takes and a row it refuses, for each of its `CHECK`s
//! (ADR 0129 decision 4 and its amendment).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

use std::collections::BTreeSet;

use tokio_postgres::error::SqlState;

use crate::support::TestServices;
use crate::support::store::TestStore;

mod support;

type Columns = &'static [(&'static str, &'static str)];

/// A constraint, its table, and what the accepted and the refused row change
/// in the table's [`BASE`] row.
type Case = (&'static str, &'static str, Columns, Columns);

/// The parents the foreign keys need.
const PARENTS: &str = "
    INSERT INTO repositories (repo_id, name, object_format, default_bookmark, created_at, epoch)
        VALUES (1, 'parent', 1, 'main', now(), 1);
    INSERT INTO segments (repo_id, segment_id, state, bytes, live, live_bytes, created_at)
        VALUES (1, decode(repeat('11', 16), 'hex'), 0, 0, 0, 0, now());
    INSERT INTO partial_uploads VALUES
        (1, 't', decode(repeat('11', 32), 'hex'), 2000000, 0, now());
    INSERT INTO attestations VALUES
        (1, repeat('1', 64), 1, now(), '', '', '', '', '', '', '', NULL)";

/// A row every constraint of its table takes.
const BASE: &[(&str, Columns)] = &[
    (
        "store_meta",
        &[
            ("id", "1"),
            ("store_id", "decode(repeat('00', 16), 'hex')"),
            ("owner_id", "decode(repeat('00', 16), 'hex')"),
            ("owner_generation", "0"),
            ("owner_write_id", "decode(repeat('00', 16), 'hex')"),
            ("epoch", "1"),
            ("retention_window_secs", "86400"),
            ("created_at", "now()"),
        ],
    ),
    (
        "signing_keys",
        &[
            ("key_id", "repeat('a', 64)"),
            ("public_key", "''"),
            ("sealed_pkcs8", "''"),
            ("kek_id", "'k'"),
            ("created_at", "now()"),
        ],
    ),
    (
        "tls_identity",
        &[
            ("id", "1"),
            ("sealed_pkcs8", "''"),
            ("kek_id", "'k'"),
            ("certificate", "''"),
            ("not_after", "now()"),
        ],
    ),
    (
        "tokens",
        &[
            ("token_id", "repeat('a', 16)"),
            ("secret_digest", "decode(repeat('00', 32), 'hex')"),
            ("scope", "'read'"),
            ("label", "''"),
            ("created_at", "now()"),
        ],
    ),
    (
        "repositories",
        &[
            ("repo_id", "2"),
            ("name", "'case'"),
            ("object_format", "1"),
            ("default_bookmark", "'main'"),
            ("created_at", "now()"),
            ("epoch", "1"),
        ],
    ),
    ("repo_usage", &[("repo_id", "1"), ("stripe", "0")]),
    (
        "log_heads",
        &[
            ("repo_id", "1"),
            ("head_sequence", "1"),
            ("chain", "decode(repeat('00', 32), 'hex')"),
        ],
    ),
    (
        "attestation_heads",
        &[
            ("repo_id", "1"),
            ("attestation_sequence", "0"),
            ("chain", "decode(repeat('00', 32), 'hex')"),
        ],
    ),
    (
        "operations",
        &[
            ("repo_id", "1"),
            ("sequence", "1"),
            ("id", "repeat('a', 64)"),
            ("kind", "1"),
            ("recorded_at", "now()"),
            ("body", "''"),
        ],
    ),
    (
        "refs",
        &[
            ("repo_id", "1"),
            ("kind", "1"),
            ("name", "'main'"),
            ("commit_id", "decode(repeat('00', 32), 'hex')"),
            ("visibility", "1"),
            ("owner_token_id", "'t'"),
            ("updated_sequence", "1"),
        ],
    ),
    (
        "segments",
        &[
            ("repo_id", "1"),
            ("segment_id", "decode(repeat('22', 16), 'hex')"),
            ("state", "0"),
            ("bytes", "0"),
            ("live", "0"),
            ("live_bytes", "0"),
            ("created_at", "now()"),
        ],
    ),
    (
        "objects",
        &[
            ("repo_id", "1"),
            ("object_id", "decode(repeat('00', 32), 'hex')"),
            ("kind", "1"),
            ("size", "1"),
            ("segment_id", "decode(repeat('11', 16), 'hex')"),
            ("segment_offset", "0"),
            ("complete", "false"),
            ("retained_until", "now()"),
            ("created_at", "now()"),
        ],
    ),
    (
        "partial_uploads",
        &[
            ("repo_id", "1"),
            ("token_id", "'t'"),
            ("object_id", "decode(repeat('22', 32), 'hex')"),
            ("size", "1048577"),
            ("received", "0"),
            ("retained_until", "now()"),
        ],
    ),
    (
        "partial_parts",
        &[
            ("repo_id", "1"),
            ("token_id", "'t'"),
            ("object_id", "decode(repeat('11', 32), 'hex')"),
            ("part_offset", "0"),
            ("data", "''"),
        ],
    ),
    (
        "attestations",
        &[
            ("repo_id", "1"),
            ("attestation_id", "repeat('a', 64)"),
            ("sequence", "2"),
            ("added_at", "now()"),
            ("envelope", "''"),
            ("public_key", "''"),
            ("certificate", "''"),
            ("issuer_public_key", "''"),
            ("subject_key", "''"),
            ("subject_hex", "''"),
            ("predicate_type", "''"),
        ],
    ),
    (
        "attestation_log",
        &[
            ("repo_id", "1"),
            ("sequence", "1"),
            ("chain", "decode(repeat('00', 32), 'hex')"),
        ],
    ),
    (
        "attestation_witnesses",
        &[
            ("repo_id", "1"),
            ("attestation_id", "repeat('1', 64)"),
            ("key_id", "repeat('a', 64)"),
            ("position", "0"),
            ("envelope", "''"),
            ("public_key", "''"),
        ],
    ),
    (
        "staging_pushes",
        &[
            ("repo_id", "1"),
            ("bookmark", "'reef/push/a'"),
            ("tip", "decode(repeat('00', 32), 'hex')"),
            ("last_step_at", "now()"),
        ],
    ),
];

const CASES: &[Case] = &[
    ("store_meta_id_check", "store_meta", &[], &[("id", "2")]),
    (
        "store_meta_store_id_check",
        "store_meta",
        &[],
        &[("store_id", "decode(repeat('00', 15), 'hex')")],
    ),
    (
        "store_meta_owner_id_check",
        "store_meta",
        &[],
        &[("owner_id", "decode(repeat('00', 17), 'hex')")],
    ),
    (
        "store_meta_owner_write_id_check",
        "store_meta",
        &[],
        &[("owner_write_id", "decode(repeat('00', 15), 'hex')")],
    ),
    (
        "store_meta_takeover_owner_id_check",
        "store_meta",
        &[("takeover_owner_id", "decode(repeat('00', 16), 'hex')")],
        &[("takeover_owner_id", "decode(repeat('00', 15), 'hex')")],
    ),
    (
        "store_meta_epoch_check",
        "store_meta",
        &[],
        &[("epoch", "0")],
    ),
    (
        "store_meta_retention_window_secs_check",
        "store_meta",
        &[],
        &[("retention_window_secs", "86399")],
    ),
    (
        "store_meta_retention_pending_secs_check",
        "store_meta",
        &[("retention_pending_secs", "86400")],
        &[("retention_pending_secs", "86399")],
    ),
    (
        "signing_keys_key_id_check",
        "signing_keys",
        &[],
        &[("key_id", "repeat('a', 63)")],
    ),
    ("tls_identity_id_check", "tls_identity", &[], &[("id", "2")]),
    (
        "tokens_token_id_check",
        "tokens",
        &[],
        &[("token_id", "repeat('g', 16)")],
    ),
    (
        "tokens_secret_digest_check",
        "tokens",
        &[],
        &[("secret_digest", "decode(repeat('00', 31), 'hex')")],
    ),
    (
        "tokens_scope_check",
        "tokens",
        &[("scope", "'admin'")],
        &[("scope", "'owner'")],
    ),
    (
        "repositories_blocked_whole",
        "repositories",
        &[
            ("blocked_at", "now()"),
            ("blocked_kind", "1"),
            ("blocked_epoch", "1"),
            ("blocked_sequence", "1"),
        ],
        &[("blocked_at", "now()")],
    ),
    (
        "repositories_epoch_check",
        "repositories",
        &[],
        &[("epoch", "0")],
    ),
    (
        "repositories_object_format_check",
        "repositories",
        &[],
        &[("object_format", "2")],
    ),
    (
        "repo_usage_stripe_check",
        "repo_usage",
        &[("stripe", "15")],
        &[("stripe", "16")],
    ),
    (
        "log_heads_head_sequence_check",
        "log_heads",
        &[],
        &[("head_sequence", "0")],
    ),
    (
        "log_heads_chain_check",
        "log_heads",
        &[],
        &[("chain", "decode(repeat('00', 31), 'hex')")],
    ),
    (
        "attestation_heads_attestation_sequence_check",
        "attestation_heads",
        &[],
        &[("attestation_sequence", "-1")],
    ),
    (
        "attestation_heads_chain_check",
        "attestation_heads",
        &[],
        &[("chain", "''")],
    ),
    (
        "operations_sequence_check",
        "operations",
        &[],
        &[("sequence", "0")],
    ),
    (
        "operations_id_check",
        "operations",
        &[],
        &[("id", "repeat('a', 63)")],
    ),
    (
        "refs_kind_check",
        "refs",
        &[("kind", "2")],
        &[("kind", "3")],
    ),
    ("refs_commit_id_check", "refs", &[], &[("commit_id", "''")]),
    (
        "refs_visibility_check",
        "refs",
        &[("kind", "2"), ("visibility", "2")],
        &[("kind", "2"), ("visibility", "3")],
    ),
    // A bookmark is never a draft.
    ("refs_check", "refs", &[], &[("visibility", "2")]),
    (
        "segments_segment_id_check",
        "segments",
        &[],
        &[("segment_id", "''")],
    ),
    ("segments_state_check", "segments", &[], &[("state", "3")]),
    ("segments_live_check", "segments", &[], &[("live", "-1")]),
    (
        "segments_live_bytes_check",
        "segments",
        &[],
        &[("live_bytes", "-1")],
    ),
    // Dead means dated.
    (
        "segments_check",
        "segments",
        &[("state", "2"), ("dead_at", "now()")],
        &[("state", "2")],
    ),
    // Live means named by an object.
    (
        "segments_check1",
        "segments",
        &[("state", "1"), ("live", "1")],
        &[("state", "1")],
    ),
    (
        "objects_object_id_check",
        "objects",
        &[],
        &[("object_id", "''")],
    ),
    (
        "objects_kind_check",
        "objects",
        &[("kind", "5")],
        &[("kind", "6")],
    ),
    (
        "objects_size_check",
        "objects",
        &[("size", "16777216")],
        &[("size", "16777217")],
    ),
    (
        "objects_segment_offset_check",
        "objects",
        &[],
        &[("segment_offset", "-1")],
    ),
    (
        "objects_check",
        "objects",
        &[("anchored", "true"), ("complete", "true")],
        &[("anchored", "true")],
    ),
    (
        "partial_uploads_object_id_check",
        "partial_uploads",
        &[],
        &[("object_id", "''")],
    ),
    (
        "partial_uploads_size_check",
        "partial_uploads",
        &[],
        &[("size", "1048576")],
    ),
    (
        "partial_uploads_check",
        "partial_uploads",
        &[("received", "1048576")],
        &[("received", "1048577")],
    ),
    (
        "partial_parts_part_offset_check",
        "partial_parts",
        &[("part_offset", "1048576")],
        &[("part_offset", "1")],
    ),
    (
        "attestations_certificate_added",
        "attestations",
        &[("certificate", "'c'"), ("certificate_added_at", "now()")],
        &[("certificate", "'c'")],
    ),
    (
        "attestations_certificate_added",
        "attestations",
        &[],
        &[("certificate_added_at", "now()")],
    ),
    (
        "attestations_attestation_id_check",
        "attestations",
        &[],
        &[("attestation_id", "repeat('a', 63)")],
    ),
    (
        "attestation_log_sequence_check",
        "attestation_log",
        &[],
        &[("sequence", "0")],
    ),
    (
        "attestation_log_chain_check",
        "attestation_log",
        &[],
        &[("chain", "''")],
    ),
    (
        "attestation_witnesses_key_id_check",
        "attestation_witnesses",
        &[],
        &[("key_id", "repeat('a', 63)")],
    ),
    (
        "attestation_witnesses_position_check",
        "attestation_witnesses",
        &[("position", "15")],
        &[("position", "16")],
    ),
    (
        "staging_pushes_bookmark_check",
        "staging_pushes",
        &[],
        &[("bookmark", "'main'")],
    ),
    (
        "staging_pushes_tip_check",
        "staging_pushes",
        &[],
        &[("tip", "''")],
    ),
];

fn insert(table: &str, changes: Columns) -> String {
    let (_, base) = BASE
        .iter()
        .find(|(name, _)| *name == table)
        .expect("a base row");
    let mut row: Vec<(&str, &str)> = base.to_vec();
    for &(column, value) in changes {
        match row.iter_mut().find(|(name, _)| *name == column) {
            Some(found) => found.1 = value,
            None => row.push((column, value)),
        }
    }
    let (columns, values): (Vec<&str>, Vec<&str>) = row.into_iter().unzip();
    format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        columns.join(", "),
        values.join(", ")
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn every_check_takes_a_valid_row_and_refuses_an_invalid_one() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::new(&services).await;
    reef_store::migrate(&store.config, &reef_store::clock::SystemClock)
        .await
        .unwrap();
    let sql = store.sql().await;
    sql.batch_execute(PARENTS).await.unwrap();

    for (constraint, table, valid, invalid) in CASES {
        sql.batch_execute("BEGIN").await.unwrap();
        let taken = sql.batch_execute(&insert(table, valid)).await;
        sql.batch_execute("ROLLBACK").await.unwrap();
        assert!(taken.is_ok(), "{constraint}: the valid row: {taken:?}");

        let refused = sql.batch_execute(&insert(table, invalid)).await;
        let error = refused.expect_err(constraint);
        let error = error.as_db_error().expect("the database's answer");
        assert_eq!(
            *error.code(),
            SqlState::CHECK_VIOLATION,
            "{constraint}: {error}"
        );
        assert_eq!(error.constraint(), Some(*constraint), "{error}");
    }

    let declared: BTreeSet<String> = sql
        .query(
            "SELECT conname::text FROM pg_constraint
             WHERE contype = 'c' AND connamespace = 'public'::regnamespace",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    let covered: BTreeSet<String> = CASES.iter().map(|case| case.0.to_owned()).collect();
    assert_eq!(covered, declared);
}

/// Deleting or changing a referenced row makes Postgres look for the rows that
/// name it. With no index that starts with the key's columns, that reads the
/// whole referencing table, once for each row.
#[tokio::test(flavor = "multi_thread")]
async fn every_foreign_key_has_an_index() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let sql = store.sql().await;
    let unindexed: Vec<String> = sql
        .query(
            "SELECT c.conrelid::regclass::text || '.' || c.conname
             FROM pg_constraint c
             WHERE c.contype = 'f' AND c.connamespace = 'public'::regnamespace
               AND NOT EXISTS (
                   SELECT 1 FROM pg_index i
                   WHERE i.indrelid = c.conrelid AND i.indpred IS NULL
                     AND (i.indkey::int2[])[0:cardinality(c.conkey) - 1] @> c.conkey)",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    // One exception. A segment id is 128 random bits, so an index on it alone
    // finds what names a segment. With the repository beside it, lookups by
    // object id were planned through that index and read whole repositories.
    assert_eq!(unindexed, ["objects.objects_repo_id_segment_id_fkey"]);
    let by_segment: String = sql
        .query_one(
            "SELECT pg_get_indexdef('objects_by_segment'::regclass)",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(by_segment.ends_with("(segment_id)"), "{by_segment}");
}
