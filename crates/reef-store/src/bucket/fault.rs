//! [`FaultBucket`]: any bucket, with faults to order.

use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use hyper::body::Bytes;

use super::{Bucket, BucketError, Condition, Key, List, ListPage, Put};

/// Where a request fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailPoint {
    /// A PUT fails with nothing written.
    Put,
    /// A PUT is applied, and its answer is lost.
    PutAfter,
    /// A GET or HEAD fails.
    Get,
    /// A DELETE fails with nothing removed.
    Delete,
    /// A DELETE is applied, and its answer is lost.
    DeleteAfter,
    /// A listing fails.
    List,
    /// A listing leaves out the key of the last PUT.
    ListStale,
    /// Any request waits this long, then goes through.
    Stall(Duration),
    /// From now on the bucket ignores every PUT's condition. Unlike the other
    /// faults it stays: it is what a server without conditional writes does.
    NoConditional,
}

/// Which keys a fault applies to, by the bucket's layout (ADR 0129 decision 5).
/// A listing matches by its prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyMatch {
    /// Every key.
    Any,
    /// Segments of objects, under `r/`.
    Segments,
    /// A PUT of a body longer than this.
    LargerThan(u64),
    /// Ledger keys, under `l/`.
    Ledger,
    /// The records under `meta/`.
    Meta,
}

impl KeyMatch {
    fn matches(self, key: &str, body: u64) -> bool {
        let under = |part: &str| key.starts_with(part) || key.contains(&format!("/{part}"));
        match self {
            Self::Any => true,
            Self::Segments => under("r/") && key.contains("/s/"),
            Self::LargerThan(size) => body > size,
            Self::Ledger => under("l/"),
            Self::Meta => under("meta/"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Put,
    Get,
    Delete,
    List,
}

#[derive(Default)]
struct Plan {
    queued: Vec<(KeyMatch, FailPoint)>,
    ignore_conditions: Vec<KeyMatch>,
    last_put: Option<String>,
}

/// A [`Bucket`] that fails the requests [`FaultBucket::fail`] names, and
/// passes the rest through.
pub struct FaultBucket {
    inner: Arc<dyn Bucket>,
    plan: Mutex<Plan>,
}

fn injected() -> BucketError {
    BucketError::Transport("injected fault".to_owned())
}

impl FaultBucket {
    /// `inner`, with no fault planned.
    pub fn new(inner: Arc<dyn Bucket>) -> Self {
        Self {
            inner,
            plan: Mutex::default(),
        }
    }

    /// Fails the next request that `keys` and `at` both match. Faults queue,
    /// and each is used once, but for [`FailPoint::NoConditional`].
    pub fn fail(&self, keys: KeyMatch, at: FailPoint) {
        if at == FailPoint::NoConditional {
            self.plan().ignore_conditions.push(keys);
        } else {
            self.plan().queued.push((keys, at));
        }
    }

    /// Forgets every planned fault, the ones that stay among them.
    pub fn clear(&self) {
        let mut plan = self.plan();
        plan.queued.clear();
        plan.ignore_conditions.clear();
    }

    fn plan(&self) -> MutexGuard<'_, Plan> {
        self.plan.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the first planned fault for this request.
    fn take(&self, op: Op, key: &str, body: u64) -> Option<FailPoint> {
        let mut plan = self.plan();
        let at = plan.queued.iter().position(|(keys, at)| {
            let applies = match at {
                FailPoint::Put | FailPoint::PutAfter => op == Op::Put,
                FailPoint::Get => op == Op::Get,
                FailPoint::Delete | FailPoint::DeleteAfter => op == Op::Delete,
                FailPoint::List | FailPoint::ListStale => op == Op::List,
                FailPoint::Stall(_) => true,
                FailPoint::NoConditional => false,
            };
            applies && keys.matches(key, body)
        })?;
        Some(plan.queued.remove(at).1)
    }

    async fn stall(fault: Option<FailPoint>) {
        if let Some(FailPoint::Stall(wait)) = fault {
            tokio::time::sleep(wait).await;
        }
    }
}

#[async_trait]
impl Bucket for FaultBucket {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        let size = bytes.len() as u64;
        let fault = self.take(Op::Put, key.as_str(), size);
        Self::stall(fault).await;
        if fault == Some(FailPoint::Put) {
            return Err(injected());
        }
        let ignored = self
            .plan()
            .ignore_conditions
            .iter()
            .any(|keys| keys.matches(key.as_str(), size));
        let condition = if ignored { Condition::None } else { condition };
        let put = self.inner.put(key, bytes, condition).await?;
        if matches!(put, Put::Created { .. }) {
            self.plan().last_put = Some(key.as_str().to_owned());
        }
        if fault == Some(FailPoint::PutAfter) {
            return Err(injected());
        }
        Ok(put)
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        let fault = self.take(Op::Get, key.as_str(), 0);
        Self::stall(fault).await;
        if fault == Some(FailPoint::Get) {
            return Err(injected());
        }
        self.inner.get(key, range).await
    }

    async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError> {
        let fault = self.take(Op::Get, key.as_str(), 0);
        Self::stall(fault).await;
        if fault == Some(FailPoint::Get) {
            return Err(injected());
        }
        self.inner.head(key).await
    }

    async fn delete(&self, key: &Key) -> Result<(), BucketError> {
        let fault = self.take(Op::Delete, key.as_str(), 0);
        Self::stall(fault).await;
        if fault == Some(FailPoint::Delete) {
            return Err(injected());
        }
        self.inner.delete(key).await?;
        if fault == Some(FailPoint::DeleteAfter) {
            return Err(injected());
        }
        Ok(())
    }

    async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError> {
        let fault = self.take(Op::List, request.prefix, 0);
        Self::stall(fault).await;
        if fault == Some(FailPoint::List) {
            return Err(injected());
        }
        let mut page = self.inner.list(request).await?;
        if fault == Some(FailPoint::ListStale) {
            let last = self.plan().last_put.clone();
            page.keys.retain(|(key, _)| Some(key) != last.as_ref());
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bucket::fs::FsBucket;

    #[tokio::test]
    async fn each_fault_takes_effect_once_where_it_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let bucket = FaultBucket::new(Arc::new(FsBucket::new(dir.path())));
        let ledger = Key::new("s/l/1").unwrap();
        let put = async |key: &Key| {
            let body = Bytes::from_static(b"x");
            bucket.put(key, body, Condition::None).await
        };
        let held = async |key: &Key| bucket.head(key).await.unwrap().is_some();

        bucket.fail(KeyMatch::Ledger, FailPoint::Put);
        put(&Key::new("s/meta/owner").unwrap()).await.unwrap();
        put(&ledger).await.unwrap_err();
        assert!(!held(&ledger).await, "Put writes nothing");

        bucket.fail(KeyMatch::Ledger, FailPoint::PutAfter);
        put(&ledger).await.unwrap_err();
        assert!(held(&ledger).await, "PutAfter writes");
        put(&ledger).await.unwrap();

        bucket.fail(KeyMatch::Any, FailPoint::Get);
        bucket.head(&ledger).await.unwrap_err();
        bucket.fail(KeyMatch::Any, FailPoint::Get);
        bucket.get(&ledger, None).await.unwrap_err();
        bucket.get(&ledger, None).await.unwrap().unwrap();

        bucket.fail(KeyMatch::Any, FailPoint::Delete);
        bucket.delete(&ledger).await.unwrap_err();
        assert!(held(&ledger).await, "Delete removes nothing");
        bucket.fail(KeyMatch::Any, FailPoint::DeleteAfter);
        bucket.delete(&ledger).await.unwrap_err();
        assert!(!held(&ledger).await, "DeleteAfter removes");

        let list = List {
            prefix: "",
            delimiter: None,
            start_after: None,
            max_keys: 10,
            continuation: None,
        };
        bucket.fail(KeyMatch::Any, FailPoint::List);
        bucket.list(&list).await.unwrap_err();
        bucket.list(&list).await.unwrap();

        bucket.fail(KeyMatch::LargerThan(1), FailPoint::Put);
        put(&ledger).await.unwrap();
        bucket
            .put(&ledger, Bytes::from_static(b"xx"), Condition::None)
            .await
            .unwrap_err();

        bucket.fail(KeyMatch::Segments, FailPoint::Put);
        put(&ledger).await.unwrap();
        put(&Key::new("r/1/s/2").unwrap()).await.unwrap_err();
    }
}
