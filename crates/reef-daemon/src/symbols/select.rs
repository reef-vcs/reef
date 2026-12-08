//! The symbol index's cross-check for R3.18's selection (ADR 0111): the
//! files of a tree that call, by name or SCIP symbol, a definition a diff
//! added, removed, changed or moved.
//!
//! The answer can only add targets: a caller in a target the change's
//! paths and the owners' `uses` table would leave unaffected makes that
//! target affected, and names a missing dependency edge. A name the index
//! cannot answer for makes the whole set required instead (`capped`).

use std::collections::{BTreeMap, BTreeSet};

use reef_lib::jj::diff::{DiffFormat, DiffOptions, DiffPair};
use reef_lib::jj::files::Tree;
use reef_policy::{Caller, MAX_CALLERS};
use reef_symbols::Role;

use super::diff::{self, MAX_CANDIDATES, SymbolDiff, SymbolRequest};
use super::query::Current;
use super::store::{Found, RefKey, Source, Store};
use super::{SymbolError, SymbolIndex};

/// Names [`callers`] looks up at most; more is `capped`.
pub(crate) const MAX_SELECT_NAMES: usize = 5_000;

/// The cross-check's answer: a state word and the callers.
pub(crate) struct Reached {
    /// `followed`, or why the whole set is required: `too_many_files` or
    /// `capped`.
    pub(crate) state: &'static str,
    /// Sorted by path, then name, then the file the definition is in.
    pub(crate) callers: Vec<Caller>,
}

/// One key a change is looked up by, and the changed file that defines it.
struct Ask {
    /// The name, or the SCIP symbol, to look up as a reference.
    key: Lookup,
    /// The file the changed definition is in, on the judged tree.
    defined_in: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Lookup {
    Name(String),
    Symbol(String),
}

/// The callers in `tree` (the judged tree, indexed) of what `pairs`
/// changes. `pairs` is `None` when more than [`reef_lib::jj::diff::RENAME_LIMIT`]
/// files differ.
pub(crate) fn callers(
    index: &SymbolIndex,
    store: &Store,
    tree: &Tree,
    pairs: Option<&[DiffPair]>,
) -> Result<Reached, SymbolError> {
    let Some(pairs) = pairs else {
        return Ok(Reached {
            state: "too_many_files",
            callers: Vec::new(),
        });
    };
    let page: Vec<String> = pairs.iter().map(|pair| pair.path.clone()).collect();
    let diff = diff::compute(
        index,
        store,
        tree,
        Some(pairs),
        &page,
        &SymbolRequest {
            call_sites: 0,
            expand: Vec::new(),
            source: None,
        },
        &options(),
    )?;
    if diff.files.values().any(|file| file.truncated) {
        return Ok(capped());
    }
    let asks = asks_of(&diff);
    if asks.len() > MAX_SELECT_NAMES {
        return Ok(capped());
    }
    let limit = Some(MAX_CANDIDATES + 1);
    // A name changed in more than one file is one key with each home; the
    // caller counts for every one of them.
    let mut homes: BTreeMap<Lookup, Vec<&str>> = BTreeMap::new();
    for ask in &asks {
        homes
            .entry(ask.key.clone())
            .or_default()
            .push(ask.defined_in.as_str());
    }
    let mut current = Current::new(store, tree);
    let mut callers: BTreeSet<(String, String, String)> = BTreeSet::new();
    let names: BTreeSet<&str> = asks
        .iter()
        .filter_map(|ask| match &ask.key {
            Lookup::Name(name) => Some(name.as_str()),
            Lookup::Symbol(_) => None,
        })
        .collect();
    let name_keys: Vec<RefKey<'_>> = names.iter().map(|name| RefKey::Name(name)).collect();
    for (name, rows) in
        names
            .iter()
            .zip(store.find_rows(&name_keys, Some(Role::Reference), limit)?)
    {
        if !keep_rows(
            &Lookup::Name((*name).to_owned()),
            &rows,
            &homes,
            &mut current,
            &mut callers,
        )? {
            return Ok(capped());
        }
    }
    let symbols: BTreeSet<&str> = asks
        .iter()
        .filter_map(|ask| match &ask.key {
            Lookup::Symbol(symbol) => Some(symbol.as_str()),
            Lookup::Name(_) => None,
        })
        .collect();
    let symbol_keys: Vec<RefKey<'_>> = symbols
        .iter()
        .map(|symbol| RefKey::Symbol(symbol))
        .collect();
    for (symbol, rows) in
        symbols
            .iter()
            .zip(store.find_rows(&symbol_keys, Some(Role::Reference), limit)?)
    {
        if !keep_rows(
            &Lookup::Symbol((*symbol).to_owned()),
            &rows,
            &homes,
            &mut current,
            &mut callers,
        )? {
            return Ok(capped());
        }
    }
    Ok(Reached {
        state: "followed",
        callers: callers
            .into_iter()
            .map(|(path, name, defined_in)| Caller {
                path,
                name,
                defined_in,
            })
            .collect(),
    })
}

/// Keeps the callers among one key's rows that the judged tree holds.
/// `false` past a bound, which makes the state `capped`.
fn keep_rows(
    key: &Lookup,
    rows: &[Found],
    homes: &BTreeMap<Lookup, Vec<&str>>,
    current: &mut Current<'_>,
    callers: &mut BTreeSet<(String, String, String)>,
) -> Result<bool, SymbolError> {
    if rows.len() > MAX_CANDIDATES {
        return Ok(false);
    }
    let Some(defined) = homes.get(key) else {
        return Ok(true);
    };
    for hit in rows {
        if !current.keeps(hit, None)? {
            continue;
        }
        for defined_in in defined {
            callers.insert((
                hit.entry.path.clone(),
                hit.occurrence.name.clone(),
                (*defined_in).to_owned(),
            ));
            if callers.len() > MAX_CALLERS {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn capped() -> Reached {
    Reached {
        state: "capped",
        callers: Vec::new(),
    }
}

/// Every key a change the diff added, removed, changed or moved is looked
/// up by, with the file it is defined in. An added definition is asked
/// too: an unchanged caller may already name it, and a same-named
/// definition elsewhere decides what that call resolves to, so dropping
/// added names could hide a dependent target. A change changed only
/// inside its nested definitions carries its nested changes, which are
/// asked themselves; a tags change is looked up by name, a SCIP change by
/// symbol.
fn asks_of(diff: &SymbolDiff) -> Vec<Ask> {
    let mut files: Vec<(&str, &diff::FileSymbols)> = diff
        .files
        .iter()
        .map(|(path, file)| (path.as_str(), file))
        .collect();
    files.sort_by_key(|(path, _)| *path);
    let mut asks: Vec<Ask> = Vec::new();
    let mut seen: BTreeSet<(Lookup, String)> = BTreeSet::new();
    for (path, file) in files {
        if file.coverage != diff::Coverage::Covered {
            continue;
        }
        let scip = file.source == Some(Source::Scip);
        for change in &file.changes {
            let asked = match change.kind {
                reef_symbols::diff::ChangeKind::Changed => !change.nested_only,
                reef_symbols::diff::ChangeKind::Removed
                | reef_symbols::diff::ChangeKind::Moved
                | reef_symbols::diff::ChangeKind::Added => true,
            };
            if !asked {
                continue;
            }
            let key = if scip {
                Lookup::Symbol(change.symbol.clone())
            } else {
                Lookup::Name(change.name.clone())
            };
            if seen.insert((key.clone(), path.to_owned())) {
                asks.push(Ask {
                    key,
                    defined_in: path.to_owned(),
                });
            }
        }
    }
    asks
}

/// The symbol diff's options, as `GetDiff` builds them for a summary page
/// with pairs: only the line bounds matter here, since the pairs are given.
fn options() -> DiffOptions {
    DiffOptions {
        format: DiffFormat::Summary,
        context: 3,
        max_lines: 1_000,
        max_hunk_bytes: 1 << 20,
        max_file_bytes: 16 << 20,
        paths: Vec::new(),
        after: None,
        limit: 0,
        pairs: false,
        sizes: false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use reef_symbols::diff::ChangeKind;

    use super::*;
    use crate::symbols::diff::{FileSymbols, Summary, SymbolChange};

    fn file(source: Option<Source>, changes: Vec<SymbolChange>) -> FileSymbols {
        FileSymbols {
            coverage: diff::Coverage::Covered,
            skip_reason: None,
            source,
            parse_errors: false,
            changes,
            truncated: false,
            hunks: None,
        }
    }

    fn diff_of(files: &[(&str, FileSymbols)]) -> SymbolDiff {
        SymbolDiff {
            files: files
                .iter()
                .map(|(path, file)| ((*path).to_owned(), file.clone()))
                .collect::<HashMap<_, _>>(),
            summary: Summary::default(),
        }
    }

    /// A changed definition is looked up unless its lines changed only
    /// inside its own nested definitions, which are asked themselves; an
    /// added, removed or moved one is asked too.
    #[test]
    fn asks_skip_only_nested_changes() {
        let diff = diff_of(&[(
            "crates/b/src/lib.rs",
            file(
                Some(Source::Tags),
                vec![
                    SymbolChange::sample(ChangeKind::Added, "added", "s1", false),
                    SymbolChange::sample(ChangeKind::Changed, "changed", "s2", false),
                    SymbolChange::sample(ChangeKind::Changed, "nested", "s3", true),
                    SymbolChange::sample(ChangeKind::Removed, "removed", "s4", false),
                    SymbolChange::sample(ChangeKind::Moved, "moved", "s5", false),
                ],
            ),
        )]);
        let asks = asks_of(&diff);
        let names: Vec<&str> = asks
            .iter()
            .map(|ask| match &ask.key {
                Lookup::Name(name) => name.as_str(),
                Lookup::Symbol(_) => "",
            })
            .collect();
        assert_eq!(names, ["added", "changed", "removed", "moved"]);
        assert!(
            asks.iter()
                .all(|ask| ask.defined_in == "crates/b/src/lib.rs")
        );
    }

    /// A file answering from SCIP is looked up by the symbol, not the name,
    /// and case matters there.
    #[test]
    fn a_scip_change_is_asked_by_symbol() {
        let diff = diff_of(&[(
            "crates/a/src/lib.rs",
            file(
                Some(Source::Scip),
                vec![SymbolChange::sample(
                    ChangeKind::Changed,
                    "parse",
                    "scip a parse().",
                    false,
                )],
            ),
        )]);
        let asks = asks_of(&diff);
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].key, Lookup::Symbol("scip a parse().".to_owned()));
        assert_eq!(asks[0].defined_in, "crates/a/src/lib.rs");
    }

    /// A file the index does not cover contributes no asks.
    #[test]
    fn an_uncovered_file_asks_nothing() {
        let mut skipped = file(
            Some(Source::Tags),
            vec![SymbolChange::sample(
                ChangeKind::Changed,
                "parse",
                "s",
                false,
            )],
        );
        skipped.coverage = diff::Coverage::Unsupported;
        let diff = diff_of(&[("crates/a/x.rb", skipped)]);
        assert!(asks_of(&diff).is_empty());
    }
}
