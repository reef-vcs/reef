//! Standard Webhooks signing (R3.46): secrets in a `whsec_` file, one
//! signature per secret over the message's id, timestamp and body, and a
//! fresh `webhook-id`. Rotation signs with every secret in the file, in
//! file order: put the new secret first, keep the old one second.

use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::hmac;
use zeroize::Zeroizing;

/// At most this many secrets in one file: enough for a rotation in
/// progress and a spare.
const MAX_SECRETS: usize = 4;
/// A secret's decoded length, in bytes.
const SECRET_BYTES: std::ops::RangeInclusive<usize> = 24..=64;

/// One `whsec_` secret: 24 to 64 bytes, wiped on drop.
pub(crate) struct Secret(Zeroizing<Vec<u8>>);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

/// Why a secret file could not be read or parsed. The message names the
/// path and the line, never a byte of the secret.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SecretError {
    /// The file could not be read.
    #[error("cannot read the secret file {}", path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// The read error.
        #[source]
        source: std::io::Error,
    },
    /// Group or others may read the file.
    #[error("the secret file {} is readable by others (mode {:04o})", path.display(), mode)]
    Mode {
        /// The file.
        path: PathBuf,
        /// Its permission bits.
        mode: u32,
    },
    /// The file has no secret line.
    #[error("the secret file {} has no secret", path.display())]
    Empty {
        /// The file.
        path: PathBuf,
    },
    /// The file has more than [`MAX_SECRETS`] secret lines.
    #[error(
        "the secret file {} has {count} secrets; at most {MAX_SECRETS} are allowed",
        path.display()
    )]
    TooMany {
        /// The file.
        path: PathBuf,
        /// How many non-blank lines it has.
        count: usize,
    },
    /// One line is not a `whsec_` secret.
    #[error("the secret file {} line {line}: {problem}", path.display())]
    Line {
        /// The file.
        path: PathBuf,
        /// The 1-based line number in the file.
        line: usize,
        /// What is wrong with the line, without its text.
        problem: &'static str,
    },
}

/// Reads `path`: 1 to 4 non-blank lines, each `whsec_` and standard base64
/// (with padding) of 24 to 64 bytes; on Unix, refused when group or others
/// may read it (`mode & 0o077 != 0`).
pub(crate) fn read_secrets(path: &Path) -> Result<Vec<Secret>, SecretError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let metadata = std::fs::metadata(path).map_err(|source| SecretError::Read {
            path: path.to_owned(),
            source,
        })?;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(SecretError::Mode {
                path: path.to_owned(),
                mode,
            });
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    let text =
        Zeroizing::new(
            std::fs::read_to_string(path).map_err(|source| SecretError::Read {
                path: path.to_owned(),
                source,
            })?,
        );
    let lines: Vec<(usize, &str)> = text
        .lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let line = line.trim();
            (!line.is_empty()).then_some((index + 1, line))
        })
        .collect();
    if lines.is_empty() {
        return Err(SecretError::Empty {
            path: path.to_owned(),
        });
    }
    if lines.len() > MAX_SECRETS {
        return Err(SecretError::TooMany {
            path: path.to_owned(),
            count: lines.len(),
        });
    }
    lines
        .into_iter()
        .map(|(line, text)| {
            parse_secret(text).map_err(|problem| SecretError::Line {
                path: path.to_owned(),
                line,
                problem,
            })
        })
        .collect()
}

/// One line: `whsec_` and standard base64 of 24 to 64 bytes.
pub(crate) fn parse_secret(line: &str) -> Result<Secret, &'static str> {
    let encoded = line
        .strip_prefix("whsec_")
        .ok_or("the line does not start with whsec_")?;
    let bytes = Zeroizing::new(
        STANDARD
            .decode(encoded)
            .map_err(|_| "the secret is not standard base64 with padding")?,
    );
    if !SECRET_BYTES.contains(&bytes.len()) {
        return Err("a secret is 24 to 64 bytes");
    }
    Ok(Secret(bytes))
}

/// `v1,<base64 HMAC-SHA256(secret, "{id}.{timestamp}.{body}")>` per secret,
/// in file order, joined by one space.
pub(crate) fn signature(secrets: &[Secret], id: &str, timestamp: i64, body: &[u8]) -> String {
    let prefix = format!("{id}.{timestamp}.");
    let mut content = Vec::with_capacity(prefix.len() + body.len());
    content.extend_from_slice(prefix.as_bytes());
    content.extend_from_slice(body);
    let mut header = String::new();
    for secret in secrets {
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.0.as_slice());
        let tag = hmac::sign(&key, &content);
        if !header.is_empty() {
            header.push(' ');
        }
        header.push_str("v1,");
        header.push_str(&STANDARD.encode(tag.as_ref()));
    }
    header
}

/// `msg_` and 32 lower-case hex digits of 16 random bytes.
pub(crate) fn new_webhook_id() -> String {
    use rand::RngExt as _;
    format!(
        "msg_{:016x}{:016x}",
        rand::rng().random::<u64>(),
        rand::rng().random::<u64>()
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use tempfile::TempDir;

    use super::*;

    fn encoded(bytes: &[u8]) -> String {
        format!("whsec_{}", STANDARD.encode(bytes))
    }

    fn secret_file(text: &str) -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.secret");
        std::fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        (dir, path)
    }

    // Test 9: the Standard Webhooks library test vector.
    #[test]
    fn the_standard_webhooks_vector() {
        let secret = parse_secret("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw").unwrap();
        let header = signature(
            &[secret],
            "msg_p5jXN8AQM9LWM0D4loKWxJek",
            1_614_265_330,
            br#"{"test": 2432232314}"#,
        );
        assert_eq!(header, "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=");
    }

    // Test 10: two lines give two `v1,` entries in file order, one space
    // apart, each verifying alone.
    #[test]
    fn two_secrets_sign_twice() {
        let first = [1_u8; 24];
        let second = [2_u8; 32];
        let (_dir, path) = secret_file(&format!("{}\n{}\n", encoded(&first), encoded(&second)));
        let secrets = read_secrets(&path).unwrap();
        let id = "msg_x";
        let timestamp = 1_700_000_000;
        let body = b"{\"ok\":true}";
        let header = signature(&secrets, id, timestamp, body);
        let parts: Vec<&str> = header.split(' ').collect();
        assert_eq!(parts.len(), 2, "{header}");
        for (part, key_bytes) in parts.iter().zip([&first[..], &second[..]]) {
            let expected = {
                let key = hmac::Key::new(hmac::HMAC_SHA256, key_bytes);
                let content = format!("{id}.{timestamp}.");
                let mut signed = content.into_bytes();
                signed.extend_from_slice(body);
                format!("v1,{}", STANDARD.encode(hmac::sign(&key, &signed).as_ref()))
            };
            assert_eq!(*part, expected);
        }
    }

    // Test 11: a secret is `whsec_` and standard base64 of 24 to 64 bytes.
    #[test]
    fn a_secret_is_whsec_base64_of_24_to_64_bytes() {
        assert_eq!(parse_secret(&encoded(&[7; 24])).unwrap().0.len(), 24);
        assert_eq!(parse_secret(&encoded(&[7; 64])).unwrap().0.len(), 64);
        let valid_no_prefix = STANDARD.encode([7_u8; 24]);
        let short = encoded(&[7; 23]);
        let long = encoded(&[7; 65]);
        // URL-safe base64 uses `-` and `_`, not the standard alphabet.
        let url_safe = format!("whsec_{}", URL_SAFE_NO_PAD.encode([0xff_u8; 24]));
        let bad_lines = [
            valid_no_prefix.as_str(),
            short.as_str(),
            long.as_str(),
            "whsec_!!!!",
            url_safe.as_str(),
        ];
        for line in bad_lines {
            assert!(parse_secret(line).is_err(), "{line}");
            let (_dir, path) = secret_file(&format!("\n{line}\n"));
            let err = read_secrets(&path).unwrap_err();
            let SecretError::Line {
                line: number,
                problem,
                ..
            } = &err
            else {
                panic!("{line}: {err:?}");
            };
            assert_eq!(*number, 2, "{line}");
            assert_ne!(*problem, "");
            assert!(!err.to_string().contains(line), "{err}");
        }

        let (_dir, path) = secret_file(&format!("\n\n{}\n\n", encoded(&[7; 24])));
        assert_eq!(read_secrets(&path).unwrap().len(), 1);

        let five = (1..=5)
            .map(|byte| encoded(&[byte; 24]))
            .collect::<Vec<_>>()
            .join("\n");
        let (_dir, path) = secret_file(&five);
        let err = read_secrets(&path).unwrap_err();
        assert!(
            matches!(err, SecretError::TooMany { count: 5, .. }),
            "{err:?}"
        );

        for empty in ["", "\n\n  \n"] {
            let (_dir, path) = secret_file(empty);
            let err = read_secrets(&path).unwrap_err();
            assert!(matches!(err, SecretError::Empty { .. }), "{err:?}");
        }
    }

    // Test 12: a secret file group or others can read is refused.
    #[cfg(unix)]
    #[test]
    fn a_secret_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        for mode in [0o644, 0o640] {
            let (_dir, path) = secret_file(&format!("{}\n", encoded(&[7; 24])));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let err = read_secrets(&path).unwrap_err();
            let SecretError::Mode { mode: seen, .. } = &err else {
                panic!("{mode:04o}: {err:?}");
            };
            assert_eq!(*seen, mode);
            assert!(err.to_string().contains("readable by others"), "{err}");
        }
        for mode in [0o600, 0o400] {
            let (_dir, path) = secret_file(&format!("{}\n", encoded(&[7; 24])));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(read_secrets(&path).is_ok(), "{mode:04o}");
        }
    }

    // Test 13: 1,000 ids are distinct, `msg_` and 32 lower-case hex digits.
    #[test]
    fn webhook_ids_are_unique_and_dotless() {
        let mut seen = HashSet::new();
        for _ in 0..1_000 {
            let id = new_webhook_id();
            assert!(id.starts_with("msg_"), "{id}");
            assert_eq!(id.len(), 4 + 32, "{id}");
            assert!(
                id[4..]
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                "{id}"
            );
            assert!(!id.contains('.'), "{id}");
            assert!(seen.insert(id));
        }
        assert_eq!(seen.len(), 1_000);
    }
}
