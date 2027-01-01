//! Opaque page and resume tokens (ADR 0127 decisions 8, 9, 10 and 13;
//! ADR 0129 decision 7): a request fingerprint and a keyset cursor.

use tonic::Status;

use crate::errors::page_size as validate_page_size;
use crate::names::{RefKey, hex_of, is_lower_hex};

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
    /// A fetch stream.
    Sent {
        /// The count of plan items sent.
        next: u64,
        /// A digest of them.
        plan: u64,
    },
    /// A sequence-ordered list: the last sequence sent.
    AfterSequence(u64),
    /// A ref list: the last ref key sent.
    AfterRef(RefKey),
}

/// A stable 64-bit fingerprint of `parts`, for page and resume tokens.
pub fn fingerprint(parts: &[&[u8]]) -> Fingerprint {
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        hasher.update(&(part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    let digest = hasher.finish();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest.as_ref()[..8]);
    Fingerprint(u64::from_be_bytes(bytes))
}

/// An opaque continuation token: the fingerprint and `cursor` it resumes at.
pub fn make(fp: Fingerprint, cursor: &Cursor) -> String {
    let fp = format!("{:016x}", fp.0);
    match cursor {
        Cursor::Sent { next, plan } => format!("{fp}s{next:016x}{plan:016x}"),
        Cursor::AfterSequence(sequence) => format!("{fp}q{sequence:016x}"),
        Cursor::AfterRef(key) => format!("{fp}r{}{}", key.kind(), hex_of(key.name().as_bytes())),
    }
}

/// The cursor `token` holds for `fp`, when it is one this store issued.
pub fn parse(token: &str, fp: Fingerprint) -> Option<Cursor> {
    if token.len() < 17 || !token.is_ascii() {
        return None;
    }
    let (fp_text, rest) = token.split_at(16);
    if !is_lower_hex(fp_text, 16) || u64::from_str_radix(fp_text, 16).ok()? != fp.0 {
        return None;
    }
    let (tag, payload) = rest.split_at_checked(1)?;
    match tag {
        "s" => {
            let (next, plan) = payload.split_at_checked(16)?;
            Some(Cursor::Sent {
                next: parse_u64_hex(next)?,
                plan: parse_u64_hex(plan)?,
            })
        }
        "q" => Some(Cursor::AfterSequence(parse_u64_hex(payload)?)),
        "r" => {
            let (kind, name_hex) = payload.split_at_checked(1)?;
            if !is_lower_hex(name_hex, name_hex.len()) || !name_hex.len().is_multiple_of(2) {
                return None;
            }
            let mut bytes = Vec::with_capacity(name_hex.len() / 2);
            for pair in name_hex.as_bytes().as_chunks::<2>().0 {
                let hi = (pair[0] as char).to_digit(16)?;
                let lo = (pair[1] as char).to_digit(16)?;
                bytes.push(u8::try_from(hi * 16 + lo).ok()?);
            }
            let name = String::from_utf8(bytes).ok()?;
            match kind {
                "1" => Some(Cursor::AfterRef(RefKey::Bookmark(name))),
                "2" => Some(Cursor::AfterRef(RefKey::ChangeId(name))),
                _ => None,
            }
        }
        _ => None,
    }
}

fn parse_u64_hex(text: &str) -> Option<u64> {
    if !is_lower_hex(text, 16) {
        return None;
    }
    u64::from_str_radix(text, 16).ok()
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
        for cursor in [
            Cursor::Sent { next: 0, plan: 7 },
            Cursor::Sent {
                next: 42,
                plan: u64::MAX,
            },
            Cursor::AfterSequence(1_000),
        ] {
            let token = make(fp, &cursor);
            assert_eq!(parse(&token, fp), Some(cursor));
        }
    }

    #[test]
    fn a_malformed_token_is_refused_without_panicking() {
        let fp = fingerprint(&[b"list_refs", b"repo"]);
        let prefix = format!("{:016x}", fp.value());
        let valid = make(fp, &Cursor::AfterSequence(1));
        let mut too_long = valid.clone();
        too_long.push_str("00");
        let non_hex = format!("g{}", &prefix[1..]);
        let malformed = [
            String::new(),
            "a".to_owned(),
            prefix.clone(),
            format!("{prefix}r"),
            format!("{prefix}r3"),
            format!("{prefix}z00000000000000000"),
            format!("{prefix}s"),
            format!("{prefix}q"),
            format!("{prefix}s000000000000000"),
            format!("{prefix}r2abc"),
            format!("{prefix}r4"),
            non_hex.clone() + "q0000000000000001",
            too_long,
            format!("{prefix}q0000000000000001ff"),
        ];
        for token in &malformed {
            assert_eq!(parse(token, fp), None, "token {token:?} was accepted");
        }
        // A 17-character token ending in 'r': the old parser panicked on it.
        assert_eq!(parse(&format!("{prefix}r"), fp), None);
    }
}
