//! What a fetched object cannot do to an old git id (R4.03 PR 9d-1, ADR 0128).

#![allow(clippy::unwrap_used, reason = "test code")]

use reef_objects::ObjectId;
use reef_objects::git::{self, GitHash};
use reef_objects::object::{Commit, Entry, EntryValue, GitMode, Object, Person, Tree};
use reef_pack::{MapKind, MigrationRecord, ObjectCache};

fn encode(object: &Object<'_>) -> Vec<u8> {
    let mut encoding = Vec::new();
    object.encode(&mut encoding);
    encoding
}

mod record {
    use super::*;

    /// A commit from a remote claims a pair by itself. The migrator's record, which a
    /// refusal reads, takes nothing from that.
    #[test]
    fn a_claim_from_a_remote_is_not_read_as_it() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ObjectCache::init(dir.path()).unwrap();
        let record = MigrationRecord::open(dir.path()).unwrap();
        let origin = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
                       author a <a@b> 0 +0000\ncommitter a <a@b> 0 +0000\n\nm\n";
        let person = Person {
            name: "a",
            email: "a@b",
            millis: 0,
            tz_minutes: 0,
        };
        let commit = encode(&Object::Commit(Commit {
            parents: vec![ObjectId::from_bytes(&[0; 32]).unwrap()],
            predecessors: vec![],
            trees: vec![ObjectId::EMPTY_TREE],
            labels: vec![],
            change_id: [1; 16],
            description: "m\n",
            author: person.clone(),
            committer: person,
            git_origin: origin,
            signature: &[],
        }));
        cache.insert(&commit, true).unwrap();
        cache.flush().unwrap();
        let git_id = git::commit_id(GitHash::Sha1, origin).unwrap();
        assert_eq!(
            cache.git_map().claims(MapKind::Commit, &git_id).unwrap(),
            [ObjectId::of(&commit)]
        );
        assert_eq!(record.get(MapKind::Commit, &git_id).unwrap(), None);
        assert_eq!(record.count().unwrap(), 0);
    }
}

mod migrate {
    use super::*;

    /// A tree whose `git_mode` is of another type than its entry would share git's id with
    /// an honest tree, and the old evidence about it (S-454). No writer can put one here.
    #[test]
    fn a_fetched_mismatched_git_mode_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ObjectCache::init(dir.path()).unwrap();
        let value = EntryValue::Tree(ObjectId::EMPTY_TREE);
        let mut encoding = encode(&Object::Tree(Tree {
            entries: vec![Entry {
                name: "d",
                git_mode: Some(GitMode::new(&value, b"040000").unwrap()),
                value,
            }],
        }));
        cache.insert(&encoding, true).unwrap();
        // The kind, the count, the name's length and the name; then the entry's type.
        let at = 4;
        assert_eq!(encoding[at] & 0x0f, 0x04, "a directory");
        encoding[at] -= 1;
        let error = cache.insert(&encoding, true).unwrap_err();
        assert!(error.to_string().contains("git_mode"), "{error}");
    }
}

mod rebuild {
    use super::*;

    /// Packs give back no commit pair, so a rebuild that could not read them from the old
    /// index says so.
    #[test]
    fn says_when_commit_pairs_were_lost() {
        let dir = tempfile::tempdir().unwrap();
        ObjectCache::init(dir.path()).unwrap();
        assert!(
            !ObjectCache::rebuild_index(dir.path())
                .unwrap()
                .commit_pairs_lost
        );
        std::fs::remove_file(dir.path().join("index.sqlite3")).unwrap();
        assert!(
            ObjectCache::rebuild_index(dir.path())
                .unwrap()
                .commit_pairs_lost
        );
    }
}
