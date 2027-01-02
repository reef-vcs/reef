//! A change's provenance summary (R3.25, R3.37): its newest records, read
//! and re-verified once, and the message that says who produced a commit.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use reef_api::v1;

use reef_lib::jj::old_ids::OldIds;

use crate::daemon::AppState;
use crate::db::{DbError, ProvenanceFilter};
use crate::model::RepoId;

/// Provenance records read per change.
pub(crate) const RECORDS_READ: usize = 200;
/// Sessions listed per side.
pub(crate) const SESSIONS_LISTED: usize = 10;

/// Unix milliseconds of `time`.
fn millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// A change's newest records, read and verified once per response, and
/// how many it has in all.
pub(crate) struct ChangeRecords {
    pub(crate) records: Vec<v1::ProvenanceRecord>,
    pub(crate) total: u64,
}

pub(crate) fn change_records(
    state: &AppState,
    repo: RepoId,
    change_id: &str,
) -> Result<ChangeRecords, DbError> {
    let db = &state.db;
    let filter = ProvenanceFilter {
        change_ids: vec![change_id.to_owned()],
        ..ProvenanceFilter::default()
    };
    let rows = db.list_provenance(repo, &filter, None, RECORDS_READ)?;
    let total = if rows.len() < RECORDS_READ {
        u64::try_from(rows.len()).unwrap_or(u64::MAX)
    } else {
        db.provenance_count_by_change(repo, change_id)?
    };
    Ok(ChangeRecords {
        records: crate::provenance::read::read_records(db, rows, false)?,
        total,
    })
}

/// Unix milliseconds of `time`.
pub(crate) fn timestamp_millis(time: &prost_types::Timestamp) -> i64 {
    time.seconds
        .saturating_mul(1000)
        .saturating_add(i64::from(time.nanos.div_euclid(1_000_000)))
}

/// The provenance summary of `change`'s records (`change_id`), about the
/// commit `commit_id` committed at `committed_at`. Blocking.
pub(crate) fn commit_provenance(
    state: &AppState,
    repo: RepoId,
    change_id: &str,
    change: &ChangeRecords,
    commit_id: &str,
    old: Option<&OldIds>,
    committed_at: SystemTime,
) -> Result<v1::ConflictSideProvenance, DbError> {
    let db = &state.db;
    let records = &change.records;
    let valid = |record: &&v1::ProvenanceRecord| record.signature() == v1::SignatureCheck::Valid;
    let invalid = records.iter().filter(|record| !valid(record)).count();
    // A record from before a migration names the commit by a git id.
    let names = crate::old_ids::commit_and_old_names(old, commit_id);
    let mut commit_record = records
        .iter()
        .find(|record| names.contains(&record.commit_id))
        .cloned();
    for name in &names {
        if commit_record.is_some() {
            break;
        }
        if let Some(stored) = db.provenance_by_commit(repo, name)?
            && stored.row.change_id == change_id
        {
            commit_record = crate::provenance::read::read_records(db, vec![stored], false)?
                .into_iter()
                .next();
        }
    }
    // The newest record that verifies, at or before the commit, else the
    // newest that verifies: a record that does not verify never speaks
    // for a side.
    let at = millis(committed_at);
    let latest_record = records
        .iter()
        .filter(valid)
        .find(|record| {
            record
                .recorded_at
                .as_ref()
                .is_some_and(|t| timestamp_millis(t) <= at)
        })
        .or_else(|| records.iter().find(valid))
        .cloned();
    let mut order: Vec<&str> = Vec::new();
    let mut counts: HashMap<&str, u64> = HashMap::new();
    for record in records {
        if record.session_id.is_empty() {
            continue;
        }
        let count = counts.entry(record.session_id.as_str()).or_insert(0);
        if *count == 0 {
            order.push(record.session_id.as_str());
        }
        *count += 1;
    }
    let mut sessions = Vec::new();
    for session in order.iter().take(SESSIONS_LISTED) {
        if let Some(row) = db.provenance_session(session)? {
            sessions.push(
                state
                    .provenance
                    .session_message(&row, counts.get(session).copied().unwrap_or(0))?,
            );
        }
    }
    Ok(v1::ConflictSideProvenance {
        change_id: change_id.to_owned(),
        commit_record,
        latest_record,
        sessions,
        sessions_total: u32::try_from(order.len()).unwrap_or(u32::MAX),
        records: change.total,
        invalid_records: u64::try_from(invalid).unwrap_or(u64::MAX),
    })
}
