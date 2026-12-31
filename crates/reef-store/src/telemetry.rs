//! The store's log field names (ADR 0009, ADR 0129 decision 14). The store
//! links neither `reef-lib` nor `reef-daemon`, so it names its own.

/// The field names events and spans may use. `tracing`'s macros take field
/// names as identifiers, so these constants cannot be passed to them; they
/// fix the spelling for code, tests, and log consumers. Besides these, a
/// field may end in `_count`, `_ms`, or `_bytes`. A test in this module
/// checks every event and span in this crate against the list.
pub mod fields {
    /// A store repository, by its 16-hex id.
    pub const REPOSITORY_ID: &str = "repository_id";
    /// The id of the token a call was made with.
    pub const TOKEN_ID: &str = "token_id";
    /// An RPC method, or a bucket operation.
    pub const METHOD: &str = "method";
    /// A log or attestation sequence.
    pub const SEQUENCE: &str = "sequence";
    /// A bucket segment.
    pub const SEGMENT_ID: &str = "segment_id";
    /// An object, in hex.
    pub const OBJECT_ID: &str = "object_id";
    /// A repository's epoch.
    pub const EPOCH: &str = "epoch";
    /// An error, with its source chain.
    pub const ERROR: &str = "error";
    /// A file the operator named.
    pub const PATH: &str = "path";
    /// Which ledger: `log` or `att`.
    pub const KIND: &str = "kind";
    /// A schema migration, by its file's name.
    pub const MIGRATION: &str = "migration";
    /// A signing key, by its id.
    pub const KEY_ID: &str = "key_id";
    /// A database's oid.
    pub const DATABASE_OID: &str = "database_oid";
    /// A database cluster's system identifier.
    pub const SYSTEM_IDENTIFIER: &str = "system_identifier";
    /// Where a listener is.
    pub const ADDRESS: &str = "address";
    /// The SPKI pin of a listener's certificate.
    pub const PIN: &str = "pin";
    /// A bound that refused, by its name in `reef_store_resource_refusals_total`.
    pub const LIMIT: &str = "limit";

    /// Every name above.
    pub const ALL: &[&str] = &[
        REPOSITORY_ID,
        TOKEN_ID,
        METHOD,
        SEQUENCE,
        SEGMENT_ID,
        OBJECT_ID,
        EPOCH,
        ERROR,
        PATH,
        KIND,
        MIGRATION,
        KEY_ID,
        DATABASE_OID,
        SYSTEM_IDENTIFIER,
        ADDRESS,
        PIN,
        LIMIT,
    ];
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::fields;

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// The arguments of a call, split at top-level commas. `text` starts just
    /// after the opening parenthesis.
    fn args(text: &str) -> Vec<&str> {
        let (mut depth, mut start, mut in_str, mut escaped) = (0_u32, 0, false, false);
        let mut out = Vec::new();
        for (i, c) in text.char_indices() {
            if in_str {
                match c {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => in_str = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' if depth == 0 => {
                    out.push(&text[start..i]);
                    return out;
                }
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(&text[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        out
    }

    fn field_name(arg: &str) -> String {
        let lhs = arg.split_once('=').map_or(arg, |(lhs, _)| lhs);
        lhs.trim().trim_start_matches(['%', '?']).trim().to_owned()
    }

    /// Every field name an event macro or `instrument` attribute in `source`
    /// declares, and every spelling the scan cannot check.
    fn scan(source: &str) -> (Vec<String>, Vec<String>) {
        let (mut names, mut unchecked) = (Vec::new(), Vec::new());
        for level in ["trace", "debug", "info", "warn", "error"] {
            let call = format!("{level}!(");
            for (at, _) in source.match_indices(&call) {
                if !source[..at].ends_with("tracing::") {
                    unchecked.push(call.clone());
                    continue;
                }
                for arg in args(&source[at + call.len()..]) {
                    let arg = arg.trim();
                    // The message ends the fields; format arguments follow it.
                    if arg.starts_with('"') {
                        break;
                    }
                    if !["target:", "parent:", "name:"]
                        .iter()
                        .any(|key| arg.starts_with(key))
                    {
                        names.push(field_name(arg));
                    }
                }
            }
        }
        // Split so the scan of this file does not match the literal itself.
        let attribute = concat!("tracing::", "instrument(");
        for (at, _) in source.match_indices(attribute) {
            for arg in args(&source[at + attribute.len()..]) {
                if let Some(inner) = arg.trim().strip_prefix("fields(") {
                    names.extend(args(inner).into_iter().map(field_name));
                }
            }
        }
        for call in [
            concat!("event", "!("),
            concat!("span", "!("),
            concat!("#[", "instrument("),
        ] {
            unchecked.extend(source.match_indices(call).map(|_| call.to_owned()));
        }
        (names, unchecked)
    }

    /// `docs/store-server.md` tells operators to alert on these and to act on
    /// them, so each is there as it is logged.
    #[test]
    fn the_log_texts_the_documents_name_are_logged() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let document = fs::read_to_string(manifest.join("../../docs/store-server.md")).unwrap();
        let mut files = Vec::new();
        rust_files(&manifest.join("src"), &mut files);
        // A literal that runs over lines is one text.
        let sources: String = files
            .iter()
            // This file holds every text below.
            .filter(|file| !file.ends_with("telemetry.rs"))
            .map(|file| fs::read_to_string(file).unwrap())
            .map(|source| source.split("\\\n").map(str::trim_start).collect::<String>())
            .collect();
        for text in [
            "an address is in backoff",
            "every revocation made before",
            "has its note",
            "refusing at a bound",
            "refusing tokens that were revoked",
            "refusing tokens that were revoked and that the database holds as live",
            "revocations in the database have no note in the bucket yet",
            "revocations still have no note",
            "the bucket could not be used",
            "this database does not own the bucket",
            "was retired",
        ] {
            let named = format!("`{text}`");
            assert!(document.contains(&named), "the document lacks {named}");
            assert!(sources.contains(text), "no source logs {named}");
        }
    }

    #[test]
    fn scan_finds_fields() {
        // Built at run time so this file's own source holds no calls to scan.
        let source = format!(
            "tracing::{}!(epoch = %e, %error, target: \"t\", \"msg {{x}}\", x = 1);\n\
             #[tracing::{}(skip_all, fields(method = %m, size_bytes))]\n\
             {}!(\"bare\");",
            "info", "instrument", "warn",
        );
        let (names, unchecked) = scan(&source);
        assert_eq!(names, ["epoch", "error", "method", "size_bytes"]);
        assert_eq!(unchecked, [format!("{}!(", "warn")]);
    }

    /// Field names drift silently, and log consumers key on them, so every
    /// event and span in this crate must use a name from [`fields`].
    #[test]
    fn field_names_are_standard() {
        let mut files = Vec::new();
        rust_files(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let mut checked = 0;
        for file in files {
            let (names, unchecked) = scan(&fs::read_to_string(&file).unwrap());
            for name in &names {
                assert!(
                    fields::ALL.contains(&name.as_str())
                        || ["_count", "_ms", "_bytes"]
                            .iter()
                            .any(|suffix| name.ends_with(suffix)),
                    "{}: field `{name}` is not in telemetry::fields and has no _count, _ms, or \
                     _bytes suffix",
                    file.display()
                );
            }
            assert!(
                unchecked.is_empty(),
                "{}: {unchecked:?} cannot be checked; use tracing::<level>! and \
                 #[tracing::instrument]",
                file.display()
            );
            checked += names.len();
        }
        assert!(checked > 0, "no fields found; the scanner is broken");
    }
}
