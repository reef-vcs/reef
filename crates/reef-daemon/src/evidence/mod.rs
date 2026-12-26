//! The daemon's witnessing of attestation rows (R4.01, ADR 0127 decision
//! 11): evidence and provenance rows are witnessed with the current
//! authority key when added, the upgrade backfill witnesses older rows,
//! and every judgement of a key uses the row's witness time.

pub(crate) mod witness;
