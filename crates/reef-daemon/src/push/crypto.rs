//! The cryptography Web Push needs (R3.40, ADR 0119): the VAPID key and its
//! ES256 JWT, and RFC 8291's `aes128gcm` encryption over an ephemeral
//! ECDH P-256 key. Everything is ring; the daemon adds no crypto crate.
//!
//! The VAPID key is one ECDSA P-256 key in `<state>/remote/push.pem`
//! (`0600`, not in backups, as `key.pem` is not), made on the first
//! `GetPushStatus`. Its JWT names the project as `sub`, never a person's
//! address, and lives 12 hours. The body is padded to 1,024 bytes, so a push
//! service learns nothing from its length (S-420).

use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey};
use ring::hkdf::{HKDF_SHA256, KeyType, Prk, Salt};
use ring::hmac;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};

use super::PushError;

/// The project's URL, the VAPID JWT's `sub`.
pub(crate) const SUBJECT: &str = "https://github.com/reef-vcs/reef";
/// Every record's size in the header; RFC 8188's customary 4,096.
const RECORD_SIZE: u32 = 4_096;
/// The plaintext's size, header included: the padding's target.
pub(crate) const PADDED: usize = 1_024;
/// The JWT's life.
pub(crate) const JWT_LIFE_SECS: u64 = 12 * 60 * 60;

/// A key type for HKDF-Expand's output size.
struct Len(usize);

impl KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn extract(salt: &[u8], ikm: &[u8]) -> Prk {
    Salt::new(HKDF_SHA256, salt).extract(ikm)
}

#[expect(
    clippy::expect_used,
    reason = "HKDF-Expand of at most 32 bytes with SHA-256 cannot fail"
)]
fn expand(prk: &Prk, info: &[&[u8]], len: usize) -> Vec<u8> {
    let mut out = vec![0_u8; len];
    prk.expand(info, Len(len))
        .and_then(|okm| okm.fill(&mut out))
        .expect("an HKDF output of a fixed size");
    out
}

/// The VAPID key and its file.
pub(crate) struct Vapid {
    pair: EcdsaKeyPair,
    public: [u8; 65],
    fingerprint: String,
}

impl std::fmt::Debug for Vapid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vapid")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

impl Vapid {
    /// The key at `dir/push.pem`, made once if there is none. A key file
    /// with group or other bits is tightened (S-45).
    pub(crate) fn load_or_create(dir: &Path) -> Result<Vapid, PushError> {
        let key = |problem: String| PushError::Key {
            path: dir.join("push.pem"),
            problem,
        };
        crate::daemon::ensure_private_dir(dir, true).map_err(|error| PushError::Key {
            path: dir.to_owned(),
            problem: error.to_string(),
        })?;
        let path = dir.join("push.pem");
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                tighten(&path).map_err(|source| PushError::KeyIo {
                    path: path.clone(),
                    source,
                })?;
                Vapid::from_pem(&text).map_err(key)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let random = SystemRandom::new();
                let der = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random)
                    .map_err(|_| key("the random source refused a key".to_owned()))?;
                let text = reef_evidence::keys::pem_encode("PRIVATE KEY", der.as_ref());
                write_private(&path, text.as_bytes()).map_err(|source| PushError::KeyIo {
                    path: path.clone(),
                    source,
                })?;
                tracing::info!(path = %path.display(), "generated the VAPID key");
                Vapid::from_pem(&text).map_err(key)
            }
            Err(error) => Err(PushError::KeyIo {
                path,
                source: error,
            }),
        }
    }

    fn from_pem(text: &str) -> Result<Vapid, String> {
        let der = reef_evidence::keys::pem_decode(text, "PRIVATE KEY")
            .map_err(|error| error.to_string())?;
        let random = SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &random)
            .map_err(|error| error.to_string())?;
        let public: [u8; 65] = pair
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| "the public key is not a 65-byte point".to_owned())?;
        let fingerprint = fingerprint(&public);
        Ok(Vapid {
            pair,
            public,
            fingerprint,
        })
    }

    /// The 65-byte uncompressed public point.
    #[cfg(test)]
    pub(crate) fn public(&self) -> &[u8; 65] {
        &self.public
    }

    /// The key's identity: lowercase hex SHA-256 of the point.
    pub(crate) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// The public point as `applicationServerKey` takes it.
    pub(crate) fn public_base64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.public)
    }

    /// The `Authorization` header for `audience`, signed for `exp` (unix
    /// seconds).
    pub(crate) fn authorization(&self, audience: &str, exp: u64) -> Result<String, PushError> {
        let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = URL_SAFE_NO_PAD
            .encode(format!(r#"{{"aud":"{audience}","exp":{exp},"sub":"{SUBJECT}"}}"#).as_bytes());
        let signing_input = format!("{header}.{claims}");
        let signature = self
            .pair
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .map_err(|_| PushError::Key {
                path: PathBuf::new(),
                problem: "the VAPID key could not sign".to_owned(),
            })?;
        Ok(format!(
            "vapid t={signing_input}.{},k={}",
            URL_SAFE_NO_PAD.encode(signature.as_ref()),
            self.public_base64()
        ))
    }
}

/// Tightens a key file another writer loosened.
fn tighten(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if std::fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Writes `bytes` to `path` through a `0600` temporary and a rename.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let temporary = path.with_extension("tmp");
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)
}

/// The identity of a public point: lowercase hex SHA-256.
pub(crate) fn fingerprint(public: &[u8]) -> String {
    use std::fmt::Write as _;
    ring::digest::digest(&ring::digest::SHA256, public)
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The phone's subscription keys.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Keys<'a> {
    /// Its 65-byte uncompressed P-256 point.
    pub p256dh: &'a [u8],
    /// Its 16-byte auth secret.
    pub auth: &'a [u8],
}

/// One ephemeral ECDH agreement with the subscription's point (R3.40): 65
/// bytes starting `0x04` are only a P-256 point if the curve takes them, so
/// [`SubscribePush`](crate::service::push) asks here before it stores a row.
pub(crate) fn agree(keys: &Keys<'_>) -> Result<(), PushError> {
    let random = SystemRandom::new();
    let private =
        EphemeralPrivateKey::generate(&ECDH_P256, &random).map_err(|_| PushError::Random)?;
    ring::agreement::agree_ephemeral(
        private,
        &UnparsedPublicKey::new(&ECDH_P256, keys.p256dh),
        |_shared| Ok::<(), PushError>(()),
    )
    .map_err(|_| PushError::InvalidKeys { field: "p256dh" })?
}

/// An encrypted body: the `aes128gcm` header and the single record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Body {
    /// What `POST` sends.
    pub bytes: Vec<u8>,
}

/// RFC 8291's `aes128gcm` body for `plaintext`, padded to [`PADDED`].
pub(crate) fn encrypt(keys: &Keys<'_>, plaintext: &[u8]) -> Result<Body, PushError> {
    let random = SystemRandom::new();
    let mut salt = [0_u8; 16];
    ring::rand::SecureRandom::fill(&random, &mut salt).map_err(|_| PushError::Random)?;
    let private =
        EphemeralPrivateKey::generate(&ECDH_P256, &random).map_err(|_| PushError::Random)?;
    let public = private
        .compute_public_key()
        .map_err(|_| PushError::Random)?;
    encrypt_with(
        private,
        public.as_ref(),
        &salt,
        keys,
        plaintext,
        Some(PADDED),
    )
}

/// [`encrypt`] with the ephemeral key and salt given, for the RFC's vector.
fn encrypt_with(
    private: EphemeralPrivateKey,
    server_public: &[u8],
    salt: &[u8; 16],
    keys: &Keys<'_>,
    plaintext: &[u8],
    padded: Option<usize>,
) -> Result<Body, PushError> {
    let peer = UnparsedPublicKey::new(&ECDH_P256, keys.p256dh);
    let (cek, nonce) = ring::agreement::agree_ephemeral(private, &peer, |shared| {
        derive(salt, keys.auth, keys.p256dh, server_public, shared).map_err(|()| PushError::Keys)
    })
    .map_err(|_| PushError::Keys)??;

    let record = seal(&cek, &nonce, plaintext, padded)?;

    let mut bytes = Vec::with_capacity(16 + 4 + 1 + server_public.len() + record.len());
    bytes.extend_from_slice(salt);
    bytes.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    bytes.push(u8::try_from(server_public.len()).unwrap_or(u8::MAX));
    bytes.extend_from_slice(server_public);
    bytes.extend_from_slice(&record);
    Ok(Body { bytes })
}

/// The shared secret's `aes128gcm` content key and nonce: RFC 8291 §3.4.
fn derive(
    salt: &[u8],
    auth: &[u8],
    ua_public: &[u8],
    server_public: &[u8],
    shared: &[u8],
) -> Result<([u8; 16], [u8; 12]), ()> {
    let ikm = extract(auth, shared);
    let mut info = Vec::from(b"WebPush: info\x00".as_slice());
    info.extend_from_slice(ua_public);
    info.extend_from_slice(server_public);
    content_keys(salt, &expand(&ikm, &[&info], 32))
}

/// RFC 8188's CEK and nonce from the salt and the input keying material.
fn content_keys(salt: &[u8], ikm: &[u8]) -> Result<([u8; 16], [u8; 12]), ()> {
    let prk = extract(salt, ikm);
    let cek: [u8; 16] = expand(&prk, &[b"Content-Encoding: aes128gcm\x00".as_slice()], 16)
        .try_into()
        .map_err(|_| ())?;
    let nonce: [u8; 12] = expand(&prk, &[b"Content-Encoding: nonce\x00".as_slice()], 12)
        .try_into()
        .map_err(|_| ())?;
    Ok((cek, nonce))
}

/// The record's plaintext and its tag, with `cek` and `nonce`.
fn seal(
    cek: &[u8; 16],
    nonce: &[u8; 12],
    plaintext: &[u8],
    padded: Option<usize>,
) -> Result<Vec<u8>, PushError> {
    let mut record = plaintext.to_vec();
    record.push(0x02);
    if let Some(size) = padded {
        if record.len() > size {
            return Err(PushError::MessageTooLong {
                length: record.len(),
                limit: size,
            });
        }
        record.resize(size, 0);
    }
    let unbound = UnboundKey::new(&AES_128_GCM, cek).map_err(|_| PushError::Keys)?;
    LessSafeKey::new(unbound)
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(*nonce),
            Aad::empty(),
            &mut record,
        )
        .map_err(|_| PushError::Keys)?;
    Ok(record)
}

/// The `Topic` header for `item`, keyed by the subscription's auth secret
/// (brief, decision 4): 32 base64url characters, naming nothing.
pub(crate) fn topic(auth: &[u8], item: &str) -> String {
    let key = expand(&extract(b"", auth), &[b"reef push topic".as_slice()], 32);
    let hmac = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let digest = hmac::sign(&hmac, item.as_bytes());
    URL_SAFE_NO_PAD
        .encode(digest.as_ref())
        .chars()
        .take(32)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use ring::agreement::EphemeralPrivateKey;
    use ring::rand::SystemRandom;
    use ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;

    use super::*;

    fn b64url(text: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD.decode(text).unwrap()
    }

    /// RFC 8291 Appendix A's intermediate values, and its body.
    #[test]
    fn the_rfc_8291_example() {
        let salt: [u8; 16] = b64url("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let ikm = b64url("S4lYMb_L0FxCeq0WhDx813KgSYqU26kOyzWUdsXYyrg");
        let (cek, nonce) = content_keys(&salt, &ikm).unwrap();
        assert_eq!(URL_SAFE_NO_PAD.encode(cek), "oIhVW04MRdy2XN9CiKLxTg");
        assert_eq!(URL_SAFE_NO_PAD.encode(nonce), "4h_95klXJ5E_qnoN");

        let server_public = b64url(
            "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
        );
        let record = seal(
            &cek,
            &nonce,
            b"When I grow up, I want to be a watermelon",
            None,
        )
        .unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&salt);
        body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
        body.push(65);
        body.extend_from_slice(&server_public);
        body.extend_from_slice(&record);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(&body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    /// A body the sending side makes is what an independent receiver reads:
    /// derive the keys from the other side and open the record.
    #[test]
    fn a_receiver_decrypts_the_padded_body() {
        let random = SystemRandom::new();
        let ua = EphemeralPrivateKey::generate(&ECDH_P256, &random).unwrap();
        let ua_public = ua.compute_public_key().unwrap();
        let auth = [9_u8; 16];
        let plaintext = br#"{"web_push":8030}"#;
        let body = encrypt(
            &Keys {
                p256dh: ua_public.as_ref(),
                auth: &auth,
            },
            plaintext,
        )
        .unwrap();
        assert_eq!(body.bytes.len(), 16 + 4 + 1 + 65 + PADDED + 16);
        let salt: [u8; 16] = body.bytes[..16].try_into().unwrap();
        assert_eq!(
            u32::from_be_bytes(body.bytes[16..20].try_into().unwrap()),
            4096
        );
        assert_eq!(body.bytes[20], 65);
        let server_public = &body.bytes[21..86];
        let mut record = body.bytes[86..].to_vec();
        let (cek, nonce) = ring::agreement::agree_ephemeral(
            ua,
            &UnparsedPublicKey::new(&ECDH_P256, server_public),
            |shared| {
                derive(&salt, &auth, ua_public.as_ref(), server_public, shared)
                    .map_err(|()| unreachable!())
            },
        )
        .unwrap()
        .unwrap();
        let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek).unwrap());
        let opened = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::empty(),
                &mut record,
            )
            .unwrap();
        assert_eq!(&opened[..plaintext.len()], plaintext);
        assert_eq!(opened[plaintext.len()], 0x02);
        assert!(opened[plaintext.len() + 1..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn a_jwt_verifies_and_names_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let vapid = Vapid::load_or_create(dir.path()).unwrap();
        assert_eq!(
            std::fs::metadata(dir.path().join("push.pem"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let token = vapid
            .authorization("https://fcm.googleapis.com", 2_000_000_000)
            .unwrap();
        let token = token.strip_prefix("vapid t=").unwrap();
        let (jwt, key) = token.split_once(",k=").unwrap();
        assert_eq!(key, vapid.public_base64());
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES256");
        let claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["exp"], 2_000_000_000);
        assert_eq!(claims["sub"], SUBJECT);
        let public = vapid.public();
        ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, public)
            .verify(
                format!("{}.{}", parts[0], parts[1]).as_bytes(),
                &URL_SAFE_NO_PAD.decode(parts[2]).unwrap(),
            )
            .unwrap();
    }

    #[test]
    fn another_key_has_another_fingerprint() {
        let one_dir = tempfile::tempdir().unwrap();
        let two_dir = tempfile::tempdir().unwrap();
        let one = Vapid::load_or_create(one_dir.path()).unwrap();
        let two = Vapid::load_or_create(two_dir.path()).unwrap();
        assert_ne!(one.fingerprint(), two.fingerprint());
        let again = Vapid::load_or_create(one_dir.path()).unwrap();
        assert_eq!(one.fingerprint(), again.fingerprint());
    }

    #[test]
    fn a_topic_names_nothing_and_is_stable() {
        let auth = [3_u8; 16];
        let first = topic(&auth, "proposal:repo:key");
        assert_eq!(first.len(), 32);
        assert_eq!(first, topic(&auth, "proposal:repo:key"));
        assert_ne!(first, topic(&auth, "proposal:repo:other"));
        assert_ne!(first, topic(&[4_u8; 16], "proposal:repo:key"));
        assert!(
            first
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    // Review R1: 65 bytes starting `0x04` are the shape of a point; the
    // curve decides whether it is one, and says which key is wrong.
    #[test]
    fn a_point_off_the_curve_is_refused() {
        let random = SystemRandom::new();
        let private = EphemeralPrivateKey::generate(&ECDH_P256, &random).unwrap();
        let public = private.compute_public_key().unwrap();
        assert!(
            agree(&Keys {
                p256dh: public.as_ref(),
                auth: &[1_u8; 16],
            })
            .is_ok()
        );
        let mut nowhere = vec![0x04_u8];
        nowhere.extend([0_u8; 64]);
        let error = agree(&Keys {
            p256dh: &nowhere,
            auth: &[1_u8; 16],
        })
        .unwrap_err();
        assert!(
            matches!(error, PushError::InvalidKeys { field: "p256dh" }),
            "{error}"
        );
    }

    #[test]
    fn a_body_over_the_padding_is_refused() {
        let random = SystemRandom::new();
        let ua = EphemeralPrivateKey::generate(&ECDH_P256, &random).unwrap();
        let ua_public = ua.compute_public_key().unwrap();
        let error = encrypt(
            &Keys {
                p256dh: ua_public.as_ref(),
                auth: &[1_u8; 16],
            },
            &vec![b'a'; PADDED],
        )
        .unwrap_err();
        assert!(matches!(error, PushError::MessageTooLong { .. }), "{error}");
    }

    #[test]
    fn the_fingerprint_is_hex_sha256_of_the_point() {
        let random = SystemRandom::new();
        let pair = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pair.as_ref(), &random)
                .unwrap();
        let public = pair.public_key().as_ref();
        assert_eq!(fingerprint(public).len(), 64);
        assert_eq!(fingerprint(public), fingerprint(public));
    }

    #[test]
    fn a_pem_round_trips() {
        let random = SystemRandom::new();
        let der = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        let text = reef_evidence::keys::pem_encode("PRIVATE KEY", der.as_ref());
        let vapid = Vapid::from_pem(&text).unwrap();
        assert_eq!(vapid.public().len(), 65);
    }
}
