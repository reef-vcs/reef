//! A store to talk to, and objects to send it.

use std::sync::Arc;
use std::time::Duration;

use reef_api::store::auth::Scope;
use reef_client::remote::{RemoteUrl, Token};
use reef_objects::{Commit, Object, ObjectId, Person};
use reef_store_testing::{MemoryStore, MemoryStoreBuilder};
use reef_sync::{
    Credential, MemoryPositions, PositionBook, RefKey, RefUpdate, Repository, Store, StoreRemote,
};

pub(crate) const TOKEN: &str = "reef_0123456789abcdef_a-secret-nobody-may-see";

/// Keeps the paused clock moving in small steps. Left to advance by itself,
/// it jumps to the next timer whenever the runtime is idle, which includes
/// while bytes are still crossing loopback: a 30 s time limit would fire.
pub(crate) fn ticker() {
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
}

pub(crate) fn remote(url: &str, pin: &str) -> StoreRemote {
    StoreRemote {
        url: RemoteUrl::parse(url).expect("an https URL"),
        pin: Some(pin.to_owned()),
    }
}

pub(crate) fn credential(remote: &StoreRemote) -> Credential {
    Credential {
        remote: remote.clone(),
        token: Token::new(TOKEN),
    }
}

pub(crate) async fn connect(url: &str, pin: &str) -> Store {
    let remote = remote(url, pin);
    Store::connect(&remote, &credential(&remote))
        .await
        .expect("connected")
}

/// A `MemoryStore` with one repository.
pub(crate) struct Fixture {
    pub(crate) memory: MemoryStore,
    pub(crate) store: Store,
    pub(crate) repository: Repository,
    pub(crate) positions: Arc<MemoryPositions>,
}

pub(crate) async fn fixture_with(builder: MemoryStoreBuilder) -> Fixture {
    ticker();
    let memory = builder
        .token(TOKEN, Scope::Admin)
        .start()
        .await
        .expect("a store");
    let endpoint = memory.endpoint();
    let store = connect(&endpoint.url, &endpoint.pin).await;
    let id = store
        .create_repository("sync", "main")
        .await
        .expect("created")
        .id;
    let positions = Arc::new(MemoryPositions::default());
    let repository = store
        .repository(&id, Arc::clone(&positions) as Arc<dyn PositionBook>)
        .await
        .expect("opened");
    Fixture {
        memory,
        store,
        repository,
        positions,
    }
}

pub(crate) async fn fixture() -> Fixture {
    fixture_with(MemoryStore::builder()).await
}

pub(crate) fn encode(object: &Object<'_>) -> (ObjectId, Vec<u8>) {
    let mut bytes = Vec::new();
    object.encode(&mut bytes);
    (ObjectId::of(&bytes), bytes)
}

/// A commit over the empty tree on the root commit: complete on its own.
pub(crate) fn commit(seed: u8) -> (ObjectId, Vec<u8>) {
    commit_on(seed, ObjectId::ROOT_COMMIT, "a commit")
}

/// A commit too large to send whole: 2.5 MiB.
pub(crate) fn large_commit() -> (ObjectId, Vec<u8>) {
    commit_on(0, ObjectId::ROOT_COMMIT, &"x".repeat(5 << 19))
}

pub(crate) fn commit_on(seed: u8, parent: ObjectId, description: &str) -> (ObjectId, Vec<u8>) {
    let person = Person {
        name: "A Test",
        email: "test@example.test",
        millis: 1_700_000_000_000,
        tz_minutes: 0,
    };
    encode(&Object::Commit(Commit {
        parents: vec![parent],
        predecessors: Vec::new(),
        trees: vec![ObjectId::EMPTY_TREE],
        labels: Vec::new(),
        change_id: [seed; 16],
        description,
        author: person.clone(),
        committer: person,
        git_origin: &[],
        signature: &[],
    }))
}

/// Uploads one commit per seed and returns their ids.
pub(crate) async fn upload<const N: usize>(
    repository: &Repository,
    seeds: [u8; N],
) -> [ObjectId; N] {
    let commits = seeds.map(commit);
    let encodings: Vec<Vec<u8>> = commits.iter().map(|(_, bytes)| bytes.clone()).collect();
    repository.put_objects(&encodings).await.expect("uploaded");
    commits.map(|(id, _)| id)
}

pub(crate) fn bookmark(name: &str, expected: Option<ObjectId>, new: Option<ObjectId>) -> RefUpdate {
    RefUpdate {
        key: RefKey::Bookmark(name.to_owned()),
        expected,
        new,
        visibility: reef_api::store::v1::Visibility::Unspecified,
    }
}

pub(crate) async fn apply(repository: &Repository, updates: &[RefUpdate]) {
    repository
        .update_refs(updates, "", "")
        .await
        .expect("applied");
}

/// The store's bookmarks and where they are.
pub(crate) async fn bookmarks(repository: &Repository) -> Vec<(String, ObjectId)> {
    repository
        .list_refs(&[], &[])
        .await
        .expect("listed")
        .refs
        .into_iter()
        .map(|r| (r.key.name().to_owned(), r.commit))
        .collect()
}
