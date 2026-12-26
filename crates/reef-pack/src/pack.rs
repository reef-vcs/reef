//! The pack file format (ADR 0128 decision 8): a 32-byte header and self-describing records.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use reef_objects::{MAX_OBJECT, ObjectId, decode};

use crate::cache::CacheError;

/// Bytes of a pack's fixed header.
pub(crate) const PACK_HEADER_LEN: usize = 32;
/// Bytes of a record's fixed header, before its payload.
pub(crate) const RECORD_HEADER_LEN: usize = 48;
/// The pack format version written in the header.
pub(crate) const PACK_VERSION: u32 = 1;
/// A record header's magic: `ROBJ`.
pub(crate) const RECORD_MAGIC: u32 = 0x524F_424A;
/// A pack file's leading magic.
pub(crate) const PACK_MAGIC: &[u8; 8] = b"REEFPACK";
/// The zstd compression level of a compressed record.
pub(crate) const ZSTD_LEVEL: i32 = 3;
/// The smallest encoding compressed at all (512 bytes).
pub(crate) const ZSTD_MIN_RAW: usize = 512;
/// A pack seals once its covered length reaches 256 MiB.
pub(crate) const PACK_SEAL_BYTES: i64 = 256 * 1024 * 1024;

/// The 32-byte header of a pack with `id`.
pub(crate) fn pack_header(id: &[u8; 16]) -> [u8; PACK_HEADER_LEN] {
    let mut header = [0u8; PACK_HEADER_LEN];
    header[..8].copy_from_slice(PACK_MAGIC);
    header[8..12].copy_from_slice(&PACK_VERSION.to_be_bytes());
    // Bytes 12..16 are reserved zeros.
    header[16..32].copy_from_slice(id);
    header
}

/// Checks a pack header and returns the pack id it names.
pub(crate) fn parse_pack_header(bytes: &[u8]) -> Result<[u8; 16], String> {
    if bytes.len() < PACK_HEADER_LEN {
        return Err(format!(
            "a pack header is {} bytes, not {PACK_HEADER_LEN}",
            bytes.len()
        ));
    }
    if &bytes[..8] != PACK_MAGIC {
        return Err("a pack does not start with REEFPACK".to_owned());
    }
    let version = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if version != PACK_VERSION {
        return Err(format!("pack version {version} is not {PACK_VERSION}"));
    }
    if bytes[12..16] != [0, 0, 0, 0] {
        return Err("a pack header's reserved bytes are not zero".to_owned());
    }
    let mut id = [0u8; 16];
    id.copy_from_slice(&bytes[16..32]);
    Ok(id)
}

/// The 32 lowercase hex digits naming a pack.
pub(crate) fn pack_name(id: &[u8; 16]) -> String {
    crate::cache::hex(id)
}

/// A random 16-byte pack id from `/dev/urandom`; a time, pid and counter hash if that fails.
pub(crate) fn random_pack_id() -> [u8; 16] {
    let mut id = [0u8; 16];
    if let Ok(mut file) = File::open("/dev/urandom")
        && file.read_exact(&mut id).is_ok()
    {
        return id;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&nanos, &mut hasher);
    std::hash::Hash::hash(&std::process::id(), &mut hasher);
    std::hash::Hash::hash(&counter, &mut hasher);
    let first = std::hash::Hasher::finish(&hasher);
    std::hash::Hash::hash(&first, &mut hasher);
    let second = std::hash::Hasher::finish(&hasher);
    id[..8].copy_from_slice(&first.to_le_bytes());
    id[8..].copy_from_slice(&second.to_le_bytes());
    id
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A record header's fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RecordHeader {
    /// 0 raw, 1 zstd.
    pub codec: u8,
    /// The decoded encoding's length.
    pub raw_len: u32,
    /// The payload's stored length.
    pub stored_len: u32,
    /// The record's object id.
    pub id: ObjectId,
}

/// Encodes one pack record for `encoding` under `id`, compressing with zstd level 3 when the
/// encoding is at least 512 bytes and that saves at least an eighth.
pub(crate) fn encode_record(id: &ObjectId, encoding: &[u8]) -> Result<Vec<u8>, CacheError> {
    let raw_len = u32::try_from(encoding.len())
        .map_err(|_| CacheError::Corrupt("an encoding exceeds u32".to_owned()))?;
    let (codec, payload): (u8, Vec<u8>) = if encoding.len() >= ZSTD_MIN_RAW {
        let compressed = zstd::bulk::compress(encoding, ZSTD_LEVEL).map_err(CacheError::Io)?;
        if compressed.len().saturating_mul(8) <= encoding.len().saturating_mul(7) {
            (1, compressed)
        } else {
            (0, encoding.to_vec())
        }
    } else {
        (0, encoding.to_vec())
    };
    let stored_len = u32::try_from(payload.len())
        .map_err(|_| CacheError::Corrupt("a record payload exceeds u32".to_owned()))?;
    let mut record = Vec::with_capacity(RECORD_HEADER_LEN + payload.len());
    record.extend_from_slice(&RECORD_MAGIC.to_be_bytes());
    record.push(codec);
    record.extend_from_slice(&[0, 0, 0]);
    record.extend_from_slice(&raw_len.to_be_bytes());
    record.extend_from_slice(&stored_len.to_be_bytes());
    record.extend_from_slice(id.as_bytes());
    record.extend_from_slice(&payload);
    Ok(record)
}

/// Parses a record header from at least 48 bytes.
pub(crate) fn parse_record_header(bytes: &[u8]) -> Result<RecordHeader, String> {
    if bytes.len() < RECORD_HEADER_LEN {
        return Err("a record header is shorter than 48 bytes".to_owned());
    }
    let magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != RECORD_MAGIC {
        return Err(format!(
            "record magic {magic:#010x} is not {RECORD_MAGIC:#010x}"
        ));
    }
    let codec = bytes[4];
    if codec != 0 && codec != 1 {
        return Err(format!("unknown record codec {codec}"));
    }
    if bytes[5..8] != [0, 0, 0] {
        return Err("a record header's reserved bytes are not zero".to_owned());
    }
    let raw_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let stored_len = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    if raw_len as usize > MAX_OBJECT {
        return Err(format!("record raw_len {raw_len} exceeds 16 MiB"));
    }
    if stored_len as usize > MAX_OBJECT {
        return Err(format!("record stored_len {stored_len} exceeds 16 MiB"));
    }
    if raw_len == 0 {
        return Err("record raw_len is zero".to_owned());
    }
    let id = ObjectId::from_bytes(&bytes[16..48]).map_err(|error| error.to_string())?;
    Ok(RecordHeader {
        codec,
        raw_len,
        stored_len,
        id,
    })
}

/// Decodes a record's payload and verifies its hash and object rules against `expected_id`.
pub(crate) fn decode_record(
    header: &RecordHeader,
    payload: &[u8],
    expected_id: &ObjectId,
) -> Result<Vec<u8>, String> {
    if header.id != *expected_id {
        return Err("the record's id is not the row's id".to_owned());
    }
    if payload.len()
        != usize::try_from(header.stored_len)
            .map_err(|_| "stored_len does not fit usize".to_owned())?
    {
        return Err("the record payload is not stored_len bytes".to_owned());
    }
    let raw_len = header.raw_len as usize;
    let raw = match header.codec {
        0 => {
            if payload.len() != raw_len {
                return Err("a raw record's payload is not raw_len bytes".to_owned());
            }
            payload.to_vec()
        }
        1 => decompress_exact(payload, raw_len)?,
        other => return Err(format!("unknown record codec {other}")),
    };
    if ObjectId::of(&raw) != *expected_id {
        return Err("the record's payload does not hash to its id".to_owned());
    }
    decode(&raw).map_err(|error| format!("the record's payload is not an object: {error}"))?;
    Ok(raw)
}

fn decompress_exact(payload: &[u8], raw_len: usize) -> Result<Vec<u8>, String> {
    let decoder = zstd::stream::read::Decoder::new(payload)
        .map_err(|error| format!("zstd decoder: {error}"))?;
    let mut out = Vec::with_capacity(raw_len);
    decoder
        .take(raw_len as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|error| format!("zstd payload does not decode: {error}"))?;
    if out.len() != raw_len {
        return Err(format!(
            "zstd payload decoded to {} bytes, not {raw_len}",
            out.len()
        ));
    }
    Ok(out)
}

/// Reads and verifies the record at `offset` of `path`.
pub(crate) fn read_record(
    path: &std::path::Path,
    offset: u64,
    stored: u32,
    expected_id: &ObjectId,
) -> Result<Vec<u8>, RecordReadError> {
    let mut file = File::open(path).map_err(RecordReadError::Io)?;
    read_record_from(&mut file, offset, stored, expected_id)
}

/// Reads and verifies the record at `offset` from an open pack file.
pub(crate) fn read_record_from(
    file: &mut File,
    offset: u64,
    stored: u32,
    expected_id: &ObjectId,
) -> Result<Vec<u8>, RecordReadError> {
    let stored = usize::try_from(stored).map_err(|_| RecordReadError::Corrupt("stored".into()))?;
    if stored < RECORD_HEADER_LEN {
        return Err(RecordReadError::Corrupt(
            "a record is shorter than its header".to_owned(),
        ));
    }
    if stored > MAX_OBJECT.saturating_add(RECORD_HEADER_LEN) {
        return Err(RecordReadError::Corrupt(
            "a record's stored length exceeds the object limit".to_owned(),
        ));
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(RecordReadError::Io)?;
    let mut bytes = vec![0u8; stored];
    file.read_exact(&mut bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            RecordReadError::Corrupt("the record runs past the pack's end".to_owned())
        } else {
            RecordReadError::Io(error)
        }
    })?;
    let header =
        parse_record_header(&bytes[..RECORD_HEADER_LEN]).map_err(RecordReadError::Corrupt)?;
    decode_record(&header, &bytes[RECORD_HEADER_LEN..], expected_id)
        .map_err(RecordReadError::Corrupt)
}

/// Why a record could not be read.
#[derive(Debug)]
pub(crate) enum RecordReadError {
    /// The file could not be opened, sought or read.
    Io(io::Error),
    /// The record's bytes failed verification.
    Corrupt(String),
}
