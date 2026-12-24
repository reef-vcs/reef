//! Id-prefix spellings a revision symbol can name, shared by the daemon's
//! symbol resolver and `reef revert`'s name-shadow check so the two cannot
//! drift: a commit prefix in hex, a change prefix in reverse hex or in hex
//! (either case), and an optional `/<n>` change offset.

/// A change id prefix in both spellings, lowercased.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangePrefix {
    /// Lowercase hex digits.
    pub hex: String,
    /// The same digits in jj's lowercase reverse hex.
    pub reverse: String,
    /// The commit offset from `<prefix>/<n>`, when given.
    pub offset: Option<usize>,
}

/// One id prefix a symbol names, after tags and local bookmarks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdPrefix {
    /// A lowercase hex commit id prefix.
    Commit(String),
    /// A change id prefix, in either alphabet.
    Change(ChangePrefix),
}

/// `symbol` as a commit id prefix: hex digits in either case, no offset.
pub fn commit_prefix(symbol: &str) -> Option<String> {
    (!symbol.is_empty() && symbol.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| symbol.to_ascii_lowercase())
}

/// `symbol` as a change id prefix in hex, with an optional `/<n>` offset.
pub fn hex_change_prefix(symbol: &str) -> Option<ChangePrefix> {
    let (text, offset) = split_offset(symbol)?;
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let hex = text.to_ascii_lowercase();
    let reverse = reverse_of_hex(&hex);
    Some(ChangePrefix {
        hex,
        reverse,
        offset,
    })
}

/// `symbol` as a change id prefix in reverse hex (either case), with an
/// optional `/<n>` offset.
pub fn reverse_hex_change_prefix(symbol: &str) -> Option<ChangePrefix> {
    let (text, offset) = split_offset(symbol)?;
    if text.is_empty()
        || !text
            .bytes()
            .all(|byte| matches!(byte, b'k'..=b'z' | b'K'..=b'Z'))
    {
        return None;
    }
    let reverse = text.to_ascii_lowercase();
    let hex = hex_of_reverse(&reverse);
    Some(ChangePrefix {
        hex,
        reverse,
        offset,
    })
}

/// Every id prefix `symbol` names, in the resolver's order: a commit prefix
/// first, then a change prefix.
pub fn id_prefixes(symbol: &str) -> Vec<IdPrefix> {
    let mut prefixes = Vec::new();
    if let Some(hex) = commit_prefix(symbol) {
        prefixes.push(IdPrefix::Commit(hex));
    }
    if let Some(change) = reverse_hex_change_prefix(symbol).or_else(|| hex_change_prefix(symbol)) {
        prefixes.push(IdPrefix::Change(change));
    }
    prefixes
}

/// Whether `symbol` names any id prefix form.
pub fn is_id_prefix(symbol: &str) -> bool {
    !id_prefixes(symbol).is_empty()
}

/// Splits an optional `/<n>` offset; both sides must be non-empty and `n`
/// must parse as `usize`, as jj's change resolvers require.
fn split_offset(symbol: &str) -> Option<(&str, Option<usize>)> {
    let Some((prefix, suffix)) = symbol.split_once('/') else {
        return Some((symbol, None));
    };
    if prefix.is_empty() || suffix.is_empty() {
        return None;
    }
    let offset = suffix.parse::<usize>().ok()?;
    Some((prefix, Some(offset)))
}

/// Lowercase hex digits in jj's lowercase reverse hex.
fn reverse_of_hex(hex: &str) -> String {
    hex.bytes()
        .map(|digit| match digit {
            b'0'..=b'9' => char::from(b'z' - (digit - b'0')),
            b'a'..=b'f' => char::from(b'p' - (digit - b'a')),
            other => char::from(other),
        })
        .collect()
}

/// Lowercase reverse hex digits in lowercase hex.
fn hex_of_reverse(reverse: &str) -> String {
    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
    reverse
        .bytes()
        .map(|digit| {
            let value = usize::from(b'z'.saturating_sub(digit));
            char::from(HEX_DIGITS.get(value).copied().unwrap_or(b'0'))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(hex: &str, reverse: &str, offset: Option<usize>) -> IdPrefix {
        IdPrefix::Change(ChangePrefix {
            hex: hex.to_owned(),
            reverse: reverse.to_owned(),
            offset,
        })
    }

    #[test]
    fn id_prefixes_lists_every_form_in_resolver_order() {
        assert_eq!(
            id_prefixes("b8f4"),
            vec![
                IdPrefix::Commit("b8f4".to_owned()),
                change("b8f4", "orkv", None)
            ]
        );
        assert_eq!(
            id_prefixes("B8F4"),
            vec![
                IdPrefix::Commit("b8f4".to_owned()),
                change("b8f4", "orkv", None)
            ]
        );
    }

    #[test]
    fn id_prefixes_folds_reverse_hex_either_case() {
        for text in ["orkvqq", "ORKVQQ", "OrKvQq"] {
            assert_eq!(
                id_prefixes(text),
                vec![change("b8f499", "orkvqq", None)],
                "{text}"
            );
        }
        assert_eq!(
            id_prefixes("ORKVQQ/0"),
            vec![change("b8f499", "orkvqq", Some(0))]
        );
    }

    #[test]
    fn id_prefixes_reads_hex_change_prefixes_and_offsets() {
        assert_eq!(id_prefixes("b8f4/2"), vec![change("b8f4", "orkv", Some(2))]);
        assert_eq!(
            id_prefixes("b8f49956/0"),
            vec![change("b8f49956", "orkvqqut", Some(0))]
        );
        assert_eq!(id_prefixes("B8F4/2"), vec![change("b8f4", "orkv", Some(2))]);
    }

    #[test]
    fn id_prefixes_ignores_non_id_symbols() {
        for text in [
            "main", "test", "trunk/", "/0", "k/1/2", "orkvqq/", "orkvqq/x", "kpqx-1", "",
        ] {
            assert!(id_prefixes(text).is_empty(), "{text}");
        }
        assert_eq!(
            id_prefixes("trunk"),
            vec![change("685cf", "trunk", None)],
            "a plain reverse-hex word is a change prefix form that resolves to nothing"
        );
        assert!(!is_id_prefix("main"));
        assert!(is_id_prefix("KPQX"));
        assert!(is_id_prefix("b8f4"));
        assert!(is_id_prefix("b8f4/0"));
    }
}
