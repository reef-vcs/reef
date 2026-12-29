//! [`FsBucket`]: a directory that behaves as a bucket, for tests that need no
//! server. `tests/bucket.rs` holds it and an S3 server to the same checks.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use hyper::body::Bytes;

use super::sigv4::sha256_hex;
use super::{Bucket, BucketError, Condition, Key, List, ListPage, Put};

/// Objects as files in one directory, a key's `/` written `%2F`.
pub struct FsBucket {
    dir: PathBuf,
    /// Makes a condition and its write one step.
    writing: Mutex<()>,
}

fn file_name(key: &str) -> String {
    key.replace('%', "%25").replace('/', "%2F")
}

fn key_of(file: &str) -> String {
    file.replace("%2F", "/").replace("%25", "%")
}

fn etag(bytes: &[u8]) -> String {
    format!("\"{}\"", sha256_hex(bytes))
}

fn failed(error: &std::io::Error) -> BucketError {
    BucketError::Transport(error.to_string())
}

impl FsBucket {
    /// A bucket in `dir`, which exists.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            writing: Mutex::new(()),
        }
    }

    fn read(&self, key: &Key) -> Result<Option<Vec<u8>>, BucketError> {
        match std::fs::read(self.dir.join(file_name(key.as_str()))) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(failed(&error)),
        }
    }
}

#[async_trait]
impl Bucket for FsBucket {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let held = self.read(key)?.map(|held| etag(&held));
        let holds = match condition {
            Condition::None => true,
            Condition::IfNoneMatch => held.is_none(),
            Condition::IfMatch(tag) => held == Some(tag),
        };
        if !holds {
            return Ok(Put::PreconditionFailed);
        }
        std::fs::write(self.dir.join(file_name(key.as_str())), &bytes).map_err(|e| failed(&e))?;
        Ok(Put::Created { etag: etag(&bytes) })
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        let Some(bytes) = self.read(key)? else {
            return Ok(None);
        };
        let tag = etag(&bytes);
        let mut bytes = Bytes::from(bytes);
        if let Some(range) = range {
            let length = bytes.len() as u64;
            if range.start >= range.end || range.start >= length {
                return Err(BucketError::Status {
                    status: 416,
                    code: "InvalidRange".to_owned(),
                    message: format!("{range:?} of {length} bytes"),
                });
            }
            let at = |offset: u64| usize::try_from(offset.min(length)).unwrap_or(usize::MAX);
            bytes = bytes.slice(at(range.start)..at(range.end));
        }
        Ok(Some((bytes, tag)))
    }

    async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError> {
        Ok(self.read(key)?.map(|bytes| bytes.len() as u64))
    }

    async fn delete(&self, key: &Key) -> Result<(), BucketError> {
        match std::fs::remove_file(self.dir.join(file_name(key.as_str()))) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(failed(&error)),
            _ => Ok(()),
        }
    }

    async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError> {
        let mut keys = BTreeSet::new();
        for entry in std::fs::read_dir(&self.dir).map_err(|e| failed(&e))? {
            let entry = entry.map_err(|e| failed(&e))?;
            let key = key_of(&entry.file_name().to_string_lossy());
            if key.starts_with(request.prefix) {
                let modified = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .map_err(|e| failed(&e))?;
                keys.insert((key, modified));
            }
        }
        // A continuation token is the last key or common prefix answered.
        let mut page = ListPage::default();
        let mut last: Option<String> = None;
        for (key, modified) in keys {
            if request
                .start_after
                .is_some_and(|after| key.as_str() <= after)
            {
                continue;
            }
            let common = request.delimiter.and_then(|delimiter| {
                let rest = &key[request.prefix.len()..];
                let end = rest.find(delimiter)? + delimiter.len_utf8();
                Some(key[..request.prefix.len() + end].to_owned())
            });
            let item = common.clone().unwrap_or_else(|| key.clone());
            if request
                .continuation
                .is_some_and(|token| item.as_str() <= token)
                || page.prefixes.last() == Some(&item)
            {
                continue;
            }
            if page.keys.len() + page.prefixes.len() == usize::from(request.max_keys) {
                page.next = last;
                break;
            }
            match common {
                Some(prefix) => page.prefixes.push(prefix),
                None => page.keys.push((key, modified)),
            }
            last = Some(item);
        }
        Ok(page)
    }
}
