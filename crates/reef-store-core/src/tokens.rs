//! Opaque page and resume tokens (ADR 0127 decisions 8, 9, 10 and 13;
//! ADR 0129 decision 7): a request fingerprint and a keyset cursor.

use tonic::Status;

use crate::errors::page_size as validate_page_size;
use crate::names::RefKey;

/// A stable 64-bit fingerprint of a request's filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Fingerprint(u64);

impl Fingerprint {
    /// The fingerprint's 64 bits.
    pub fn value(self) -> u64 {
        self.0
    }
}

/// Where a continuation token resumes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cursor {
    /// A fetch stream: the count of plan items sent.
    Sent(u64),
    /// A sequence-ordered list: the last sequence sent.
    AfterSequence(u64),
    /// A ref list: the last ref key sent.
    AfterRef(RefKey),
}

/// A stable 64-bit fingerprint of `parts`, for page and resume tokens.
pub fn fingerprint(_parts: &[&[u8]]) -> Fingerprint {
    todo!()
}

/// An opaque continuation token: the fingerprint and `cursor` it resumes at.
pub fn make(_fp: Fingerprint, _cursor: &Cursor) -> String {
    todo!()
}

/// The cursor `token` holds for `fp`, when it is one this store issued.
pub fn parse(_token: &str, _fp: Fingerprint) -> Option<Cursor> {
    todo!()
}

/// The requested page size: 0 means 100, more than 1,000 means 1,000.
pub fn page_size(page_size: i32) -> Result<usize, Status> {
    validate_page_size(page_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_for_other_filters_is_refused() {
        let mine = fingerprint(&[b"list_refs", b"repo", b"a"]);
        let other = fingerprint(&[b"list_refs", b"repo", b"b"]);
        assert_ne!(mine, other);
        let token = make(mine, &Cursor::AfterSequence(7));
        assert_eq!(parse(&token, mine), Some(Cursor::AfterSequence(7)));
        assert_eq!(parse(&token, other), None);
        assert_eq!(parse("garbage", mine), None);
        assert_eq!(parse(&token[..token.len() - 1], mine), None);
    }

    #[test]
    fn a_ref_cursor_round_trips() {
        let fp = fingerprint(&[b"list_refs", b"repo"]);
        for key in [
            RefKey::Bookmark("feature/x".to_owned()),
            RefKey::Bookmark(String::new()),
            RefKey::ChangeId("ab".repeat(16)),
        ] {
            let token = make(fp, &Cursor::AfterRef(key.clone()));
            assert_eq!(parse(&token, fp), Some(Cursor::AfterRef(key)));
        }
        for cursor in [Cursor::Sent(0), Cursor::Sent(42), Cursor::AfterSequence(1_000)] {
            let token = make(fp, &cursor);
            assert_eq!(parse(&token, fp), Some(cursor));
        }
    }
}
