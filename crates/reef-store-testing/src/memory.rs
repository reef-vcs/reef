//! `MemoryStore` (stub until the reference server lands).

use std::fmt;
use std::sync::Arc;

use reef_api::store::auth::Scope;

use crate::conformance::{Control, Endpoint};

/// Why `MemoryStore` could not start.
#[derive(Debug)]
pub struct StoreError(String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

/// A reference store for the conformance suite, in memory.
pub struct MemoryStore {
    endpoint: Endpoint,
}

impl MemoryStore {
    /// A builder for a store with its fixed tokens.
    pub fn builder() -> MemoryStoreBuilder {
        MemoryStoreBuilder
    }

    /// Where the store listens and how the suite controls it.
    pub fn endpoint(&self) -> Endpoint {
        self.endpoint.clone()
    }

    /// The store's test hooks for the suite.
    pub fn control(&self) -> Arc<dyn Control> {
        unreachable!("the stub has no running store")
    }

    /// Stops the store.
    pub async fn shutdown(&self) {}
}

/// Configures a [`MemoryStore`] before it starts.
pub struct MemoryStoreBuilder;

impl MemoryStoreBuilder {
    /// Adds a fixed token of `scope`.
    pub fn token(self, _token: &str, _scope: Scope) -> Self {
        self
    }

    /// Starts the store on a loopback port.
    pub async fn start(self) -> Result<MemoryStore, StoreError> {
        Err(StoreError("not implemented yet".to_owned()))
    }
}
