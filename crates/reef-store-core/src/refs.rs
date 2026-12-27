//! The `UpdateRefs` decision procedure in ADR 0127 decision 9's order (ADR
//! 0129 decision 1).

use std::collections::{BTreeMap, BTreeSet};

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_objects::ObjectId;
use tonic::Status;

use crate::closure::WalkOutcome;
use crate::errors;
use crate::limits::{MAX_DESCRIPTION_BYTES, MAX_REF_UPDATES};
use crate::names::{RefKey, is_lower_hex, parse_change_id, parse_object_id, visible_agent};

/// One validated update of a `UpdateRefs` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidUpdate {
    /// The ref the update names.
    pub key: RefKey,
    /// The commit it expects, empty when the ref must not exist.
    pub expected: Option<ObjectId>,
    /// The new commit, empty when the ref is deleted.
    pub new: Option<ObjectId>,
    /// The visibility the request names.
    pub visibility: v1::Visibility,
}

/// A validated `UpdateRefs` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidUpdates {
    /// The repository named by the request.
    pub repository: String,
    /// The validated updates, in request order.
    pub updates: Vec<ValidUpdate>,
    /// The operation's description.
    pub description: String,
    /// The operation's `reef-agent` value.
    pub agent: String,
}

/// Validates the shape of an `UpdateRefs` request before any storage is read.
pub fn validate_update_refs(_request: v1::UpdateRefsRequest) -> Result<ValidUpdates, Status> {
    todo!()
}

/// One ref as the store holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefRow {
    /// The commit the ref names.
    pub commit: ObjectId,
    /// The ref's visibility.
    pub visibility: v1::Visibility,
    /// The caller that created the ref, kept on update.
    pub owner_token_id: String,
    /// The identity that created the ref, kept on update.
    pub owner_identity_id: String,
    /// The store sequence that last wrote the ref.
    pub updated_sequence: u64,
}

/// The outcome of the first two steps of `UpdateRefs`.
#[derive(Clone, Debug)]
pub enum Planned {
    /// Every update already holds: record nothing.
    AlreadyApplied,
    /// Continue with steps 3 to 6.
    Plan(RefPlan),
}

/// What is known about one new commit when `UpdateRefs` checks completeness.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitFacts {
    /// Whether the commit's closure is complete.
    pub complete: bool,
    /// Whether the object is a stored commit.
    pub is_commit: bool,
    /// The commit's change id.
    pub change_id: Option<[u8; 16]>,
    /// Phase 2's walk outcome, for `OBJECTS_MISSING`'s lists.
    pub walk: Option<WalkOutcome>,
}

/// The plan of steps 3 to 6 of `UpdateRefs`.
#[derive(Clone, Debug)]
pub struct RefPlan {
    _private: (),
}

impl RefPlan {
    /// Steps 1 and 2: already applied, and expectations.
    pub fn new(_updates: ValidUpdates, _current: BTreeMap<RefKey, RefRow>) -> Result<Planned, Status> {
        todo!()
    }

    /// The distinct new commits the plan names, in first-seen order.
    pub fn new_commits(&self) -> Vec<ObjectId> {
        todo!()
    }

    /// Steps 3 and 4: completeness and change-id agreement.
    pub fn check_objects(
        self,
        _facts: &BTreeMap<ObjectId, CommitFacts>,
    ) -> Result<RefPlan, Status> {
        todo!()
    }

    /// The bookmarks this plan moves or deletes.
    pub fn moved_bookmarks(&self) -> Vec<String> {
        todo!()
    }

    /// Steps 5 and 6: protected bookmarks, then apply and record one
    /// operation.
    pub fn apply(
        self,
        _protected: &BTreeSet<String>,
        _caller: &Caller,
        _at: Recorded,
    ) -> Result<Applied, Status> {
        todo!()
    }
}

/// Where and when a ref update is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recorded {
    /// The repository.
    pub repo: crate::names::RepoId,
    /// The repository's epoch.
    pub epoch: u64,
    /// The operation's sequence.
    pub sequence: u64,
    /// The store's clock, in unix milliseconds.
    pub now_ms: i64,
}

/// One write to the refs table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefWrite {
    /// Insert or replace a ref.
    Upsert(RefKey, RefRow),
    /// Delete a ref.
    Delete(RefKey),
}

/// What applying a plan wrote.
#[derive(Clone, Debug)]
pub struct Applied {
    /// The recorded operation, with its id left empty for the caller to chain.
    pub operation: v1::StoreOperation,
    /// The ref writes, in update order.
    pub writes: Vec<RefWrite>,
    /// The updates' new targets.
    pub targets: Vec<ObjectId>,
}

// Silence unused imports in the skeleton; the implementation uses them.
#[allow(dead_code, reason = "skeleton before the implementation")]
fn _uses(_: &str) {
    let _ = is_lower_hex("", 0);
    let _ = parse_change_id("");
    let _ = parse_object_id("");
    let _ = visible_agent("");
    let _ = MAX_DESCRIPTION_BYTES + MAX_REF_UPDATES;
    let _ = errors::invalid_argument("", "", BTreeMap::new());
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use reef_api::store::auth::{Caller, Scope};
    use reef_api::store::v1;
    use reef_api::v1::ErrorKind;
    use reef_objects::ObjectId;

    use super::*;
    use crate::names::RepoId;

    fn id(n: u8) -> ObjectId {
        ObjectId::of(&[n])
    }

    fn caller(token: &str, identity: Option<&str>) -> Caller {
        Caller {
            token_id: token.to_owned(),
            identity_id: identity.map(str::to_owned),
            scope: Scope::Write,
        }
    }

    fn at(sequence: u64) -> Recorded {
        Recorded {
            repo: RepoId(1),
            epoch: 1,
            sequence,
            now_ms: 1_700_000_000_000,
        }
    }

    fn request(updates: Vec<v1::RefUpdate>) -> v1::UpdateRefsRequest {
        v1::UpdateRefsRequest {
            repository: "r".to_owned(),
            updates,
            description: "d".to_owned(),
            agent: "a".to_owned(),
        }
    }

    fn bookmark(name: &str) -> v1::Ref {
        v1::Ref {
            name: Some(v1::r#ref::Name::Bookmark(name.to_owned())),
        }
    }

    fn change_ref(change_id: &str) -> v1::Ref {
        v1::Ref {
            name: Some(v1::r#ref::Name::ChangeId(change_id.to_owned())),
        }
    }

    fn update(reference: v1::Ref, expected: &str, new: &str) -> v1::RefUpdate {
        v1::RefUpdate {
            r#ref: Some(reference),
            expected_commit_id: expected.to_owned(),
            new_commit_id: new.to_owned(),
            visibility: i32::from(v1::Visibility::Unspecified),
        }
    }

    fn row(commit: ObjectId, owner_token_id: &str, owner_identity_id: &str) -> RefRow {
        RefRow {
            commit,
            visibility: v1::Visibility::Shared,
            owner_token_id: owner_token_id.to_owned(),
            owner_identity_id: owner_identity_id.to_owned(),
            updated_sequence: 1,
        }
    }

    fn reason(status: &Status) -> (String, tonic::Code, BTreeMap<String, String>) {
        let detail = reef_api::error::detail(status).expect("ErrorDetail");
        (detail.reason, status.code(), detail.metadata)
    }

    #[test]
    fn an_update_that_holds_records_nothing() {
        let target = id(1);
        let current = BTreeMap::from([(
            RefKey::Bookmark("b".to_owned()),
            row(target, "tok", ""),
        )]);
        // The ref already names the commit.
        let valid = validate_update_refs(request(vec![update(bookmark("b"), "", &target.hex())]))
            .expect("valid");
        assert!(matches!(
            RefPlan::new(valid, current.clone()).expect("planned"),
            Planned::AlreadyApplied
        ));
        // Deleting a ref that is absent also holds.
        let current = BTreeMap::from([(
            RefKey::Bookmark("other".to_owned()),
            row(target, "tok", ""),
        )]);
        let valid =
            validate_update_refs(request(vec![update(bookmark("missing"), "", "")])).expect("valid");
        assert!(matches!(
            RefPlan::new(valid, current).expect("planned"),
            Planned::AlreadyApplied
        ));
        // But moving it does not.
        let current = BTreeMap::from([(
            RefKey::Bookmark("b".to_owned()),
            row(target, "tok", ""),
        )]);
        let valid = validate_update_refs(request(vec![update(
            bookmark("b"),
            &target.hex(),
            &id(2).hex(),
        )]))
        .expect("valid");
        assert!(matches!(
            RefPlan::new(valid, current).expect("planned"),
            Planned::Plan(_)
        ));
    }

    #[test]
    fn expectations_fail_before_completeness() {
        let current_commit = id(1);
        let current = BTreeMap::from([(
            RefKey::Bookmark("b".to_owned()),
            row(current_commit, "tok", ""),
        )]);
        let new = id(2);
        let valid = validate_update_refs(request(vec![update(
            bookmark("b"),
            &id(3).hex(),
            &new.hex(),
        )]))
        .expect("valid");
        let status = RefPlan::new(valid, current).expect_err("expectation fails");
        let (why, code, metadata) = reason(&status);
        assert_eq!(why, reef_api::error::REF_MOVED);
        assert_eq!(code, tonic::Code::FailedPrecondition);
        assert_eq!(
            metadata.get("moved").map(String::as_str),
            Some(format!("bookmark:b={}", current_commit.hex()).as_str())
        );
        assert_eq!(metadata.get("moved_count").map(String::as_str), Some("1"));
    }

    #[test]
    fn owner_is_kept_on_update() {
        let old_commit = id(1);
        let new_commit = id(2);
        let created = id(3);
        let current = BTreeMap::from([(
            RefKey::Bookmark("old".to_owned()),
            row(old_commit, "tok-a", "id-a"),
        )]);
        let valid = validate_update_refs(request(vec![
            update(bookmark("old"), &old_commit.hex(), &new_commit.hex()),
            update(bookmark("fresh"), "", &created.hex()),
        ]))
        .expect("valid");
        let Planned::Plan(plan) = RefPlan::new(valid, current).expect("planned") else {
            panic!("expected a plan");
        };
        let applied = plan
            .apply(
                &BTreeSet::new(),
                &caller("tok-b", Some("id-b")),
                at(7),
            )
            .expect("applied");
        assert_eq!(applied.writes.len(), 2);
        let RefWrite::Upsert(key, updated) = &applied.writes[0] else {
            panic!("expected an upsert");
        };
        assert_eq!(key, &RefKey::Bookmark("old".to_owned()));
        assert_eq!(updated.commit, new_commit);
        assert_eq!(updated.owner_token_id, "tok-a");
        assert_eq!(updated.owner_identity_id, "id-a");
        assert_eq!(updated.updated_sequence, 7);
        let RefWrite::Upsert(key, fresh) = &applied.writes[1] else {
            panic!("expected an upsert");
        };
        assert_eq!(key, &RefKey::Bookmark("fresh".to_owned()));
        assert_eq!(fresh.commit, created);
        assert_eq!(fresh.owner_token_id, "tok-b");
        assert_eq!(fresh.owner_identity_id, "id-b");
        assert_eq!(applied.operation.token_id, "tok-b");
        assert_eq!(applied.operation.identity_id, "id-b");
        assert_eq!(applied.operation.sequence, 7);
    }

    #[test]
    fn checks_run_in_0127_order() {
        let a = id(10);
        let b = id(11);
        let c = id(12);
        let change_hex = "ab".repeat(16);
        let current = BTreeMap::from([(
            RefKey::Bookmark("protected".to_owned()),
            row(a, "tok", ""),
        )]);
        let mut facts = BTreeMap::new();
        facts.insert(
            b,
            CommitFacts {
                complete: true,
                is_commit: true,
                change_id: Some([0xbb; 16]),
                walk: None,
            },
        );
        facts.insert(
            c,
            CommitFacts {
                complete: false,
                is_commit: true,
                change_id: Some([0xcc; 16]),
                walk: Some(WalkOutcome {
                    missing: vec![id(99)],
                    invalid: vec![],
                    newly_complete: vec![],
                    exhausted: false,
                }),
            },
        );

        // Step 2: expectations fail first.
        let failing = request(vec![
            update(bookmark("protected"), &id(50).hex(), &b.hex()),
            update(change_ref(&change_hex), "", &c.hex()),
        ]);
        let status = RefPlan::new(validate_update_refs(failing).expect("valid"), current.clone())
            .expect_err("step 2");
        assert_eq!(reason(&status).0, reef_api::error::REF_MOVED);

        // Step 3: with the expectation fixed, the incomplete commit reports.
        let ordered = request(vec![
            update(bookmark("protected"), &a.hex(), &b.hex()),
            update(change_ref(&change_hex), "", &c.hex()),
        ]);
        let Planned::Plan(plan) =
            RefPlan::new(validate_update_refs(ordered).expect("valid"), current.clone())
                .expect("plan")
        else {
            panic!("expected a plan");
        };
        let plan = plan.check_objects(&facts).expect_err("step 3");
        assert_eq!(reason(&plan).0, reef_api::error::OBJECTS_MISSING);

        // Step 4: completeness fixed, the change id mismatch reports.
        facts.get_mut(&c).expect("c").complete = true;
        facts.get_mut(&c).expect("c").walk = None;
        let Planned::Plan(plan) = RefPlan::new(
            validate_update_refs(request(vec![
                update(bookmark("protected"), &a.hex(), &b.hex()),
                update(change_ref(&change_hex), "", &c.hex()),
            ]))
            .expect("valid"),
            current.clone(),
        )
        .expect("plan") else {
            panic!("expected a plan");
        };
        let status = plan.check_objects(&facts).expect_err("step 4");
        assert_eq!(reason(&status).0, reef_api::error::CHANGE_ID_MISMATCH);

        // Step 5: change id fixed, the protected bookmark reports on apply.
        facts.get_mut(&c).expect("c").change_id = Some([0xab; 16]);
        let Planned::Plan(plan) = RefPlan::new(
            validate_update_refs(request(vec![
                update(bookmark("protected"), &a.hex(), &b.hex()),
                update(change_ref(&change_hex), "", &c.hex()),
            ]))
            .expect("valid"),
            current.clone(),
        )
        .expect("plan") else {
            panic!("expected a plan");
        };
        let plan = plan.check_objects(&facts).expect("steps 3 and 4 pass");
        assert_eq!(plan.moved_bookmarks(), vec!["protected".to_owned()]);
        let protected = BTreeSet::from(["protected".to_owned()]);
        let status = plan
            .clone()
            .apply(&protected, &caller("tok", None), at(2))
            .expect_err("step 5");
        assert_eq!(reason(&status).0, reef_api::error::BOOKMARK_PROTECTED);

        // Step 6: nothing left to fail, the operation is recorded.
        let applied = plan
            .apply(&BTreeSet::new(), &caller("tok", None), at(2))
            .expect("step 6");
        assert_eq!(applied.operation.kind, i32::from(v1::StoreOperationKind::Refs));
        assert_eq!(applied.operation.ref_changes.len(), 2);
        assert_eq!(applied.targets, vec![b, c]);
        assert_eq!(applied.operation.description, "d");
        assert_eq!(applied.operation.agent, "a");
        let _ = ErrorKind::InvalidArgument;
    }
}
