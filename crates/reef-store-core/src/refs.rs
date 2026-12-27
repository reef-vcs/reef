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
pub fn validate_update_refs(request: v1::UpdateRefsRequest) -> Result<ValidUpdates, Status> {
    if request.updates.is_empty() || request.updates.len() > MAX_REF_UPDATES {
        return Err(errors::invalid_argument(
            "",
            format!(
                "UpdateRefs takes 1 to {MAX_REF_UPDATES} updates, not {}",
                request.updates.len()
            ),
            BTreeMap::new(),
        ));
    }
    if request.description.len() > MAX_DESCRIPTION_BYTES {
        return Err(errors::invalid_argument(
            "",
            format!("description is over {MAX_DESCRIPTION_BYTES} bytes"),
            BTreeMap::new(),
        ));
    }
    if !visible_agent(&request.agent) {
        return Err(errors::invalid_argument(
            "",
            "agent is not visible ASCII of at most 256 bytes",
            BTreeMap::new(),
        ));
    }
    let mut updates = Vec::with_capacity(request.updates.len());
    let mut seen = std::collections::HashSet::new();
    for update in &request.updates {
        let Some(wire) = update.r#ref.as_ref() else {
            return Err(errors::invalid_argument(
                "",
                "an update names no ref",
                BTreeMap::new(),
            ));
        };
        let Some(key) = RefKey::from_wire(wire) else {
            return Err(errors::invalid_argument(
                "",
                "an update names a ref that is not a bookmark or a 32-hex change id",
                BTreeMap::new(),
            ));
        };
        if !seen.insert(key.clone()) {
            return Err(errors::invalid_argument(
                "",
                format!("the ref {} is updated twice", key.label()),
                BTreeMap::new(),
            ));
        }
        let expected = parse_commit_id(&update.expected_commit_id)?;
        let new = parse_commit_id(&update.new_commit_id)?;
        let visibility = v1::Visibility::try_from(update.visibility).map_err(|_| {
            errors::invalid_argument(
                "",
                "visibility is not one of the protocol's values",
                BTreeMap::new(),
            )
        })?;
        updates.push(ValidUpdate {
            key,
            expected,
            new,
            visibility,
        });
    }
    Ok(ValidUpdates {
        repository: request.repository,
        updates,
        description: request.description,
        agent: request.agent,
    })
}

fn parse_commit_id(text: &str) -> Result<Option<ObjectId>, Status> {
    if text.is_empty() {
        return Ok(None);
    }
    if !is_lower_hex(text, 64) {
        return Err(errors::invalid_argument(
            "",
            "a commit id is not 64 lowercase hex digits",
            BTreeMap::new(),
        ));
    }
    parse_object_id(text).map(Some).ok_or_else(|| {
        errors::invalid_argument(
            "",
            "a commit id is not 64 lowercase hex digits",
            BTreeMap::new(),
        )
    })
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
    updates: ValidUpdates,
    current: BTreeMap<RefKey, RefRow>,
    holds: Vec<bool>,
}

fn requested_visibility(update: &ValidUpdate, existing: Option<&RefRow>) -> v1::Visibility {
    if matches!(update.key, RefKey::Bookmark(_)) {
        v1::Visibility::Shared
    } else {
        match update.visibility {
            v1::Visibility::Unspecified => {
                existing.map_or(v1::Visibility::Shared, |entry| entry.visibility)
            }
            requested => requested,
        }
    }
}

impl RefPlan {
    /// Steps 1 and 2: already applied, and expectations.
    #[allow(
        clippy::new_ret_no_self,
        reason = "the sketch's step-1 constructor returns AlreadyApplied or the plan"
    )]
    pub fn new(
        updates: ValidUpdates,
        current: BTreeMap<RefKey, RefRow>,
    ) -> Result<Planned, Status> {
        let holds: Vec<bool> = updates
            .updates
            .iter()
            .map(|update| {
                let existing = current.get(&update.key);
                match update.new {
                    None => existing.is_none(),
                    Some(target) => existing.is_some_and(|entry| {
                        entry.commit == target
                            && entry.visibility == requested_visibility(update, Some(entry))
                    }),
                }
            })
            .collect();
        if holds.iter().all(|held| *held) {
            return Ok(Planned::AlreadyApplied);
        }
        let mut moved = Vec::new();
        for update in &updates.updates {
            let current_target = current
                .get(&update.key)
                .map(|entry| entry.commit.hex())
                .unwrap_or_default();
            let expected = update
                .expected
                .map(|commit| commit.hex())
                .unwrap_or_default();
            if current_target != expected {
                moved.push((update.key.clone(), current_target));
            }
        }
        if !moved.is_empty() {
            return Err(errors::ref_moved(&moved));
        }
        Ok(Planned::Plan(RefPlan {
            updates,
            current,
            holds,
        }))
    }

    /// The distinct new commits the plan names, in first-seen order.
    pub fn new_commits(&self) -> Vec<ObjectId> {
        let mut commits = Vec::new();
        for update in &self.updates.updates {
            if let Some(commit) = update.new
                && !commits.contains(&commit)
            {
                commits.push(commit);
            }
        }
        commits
    }

    /// Steps 3 and 4: completeness and change-id agreement.
    pub fn check_objects(self, facts: &BTreeMap<ObjectId, CommitFacts>) -> Result<RefPlan, Status> {
        let mut missing: Vec<ObjectId> = Vec::new();
        let mut invalid: Vec<ObjectId> = Vec::new();
        let add = |list: &mut Vec<ObjectId>, id: ObjectId| {
            if !list.contains(&id) {
                list.push(id);
            }
        };
        for update in &self.updates.updates {
            let Some(id) = update.new else {
                continue;
            };
            let Some(fact) = facts.get(&id) else {
                add(&mut missing, id);
                continue;
            };
            if fact.complete && fact.is_commit {
                continue;
            }
            let listed = fact
                .walk
                .as_ref()
                .is_some_and(|walk| !walk.missing.is_empty() || !walk.invalid.is_empty());
            if let Some(walk) = &fact.walk {
                for id in &walk.missing {
                    add(&mut missing, *id);
                }
                for id in &walk.invalid {
                    add(&mut invalid, *id);
                }
            }
            if !listed {
                if fact.is_commit {
                    add(&mut missing, id);
                } else {
                    add(&mut invalid, id);
                }
            }
        }
        if !missing.is_empty() || !invalid.is_empty() {
            return Err(errors::objects_missing(&missing, &invalid));
        }
        for update in &self.updates.updates {
            let RefKey::ChangeId(change_id) = &update.key else {
                continue;
            };
            let Some(id) = update.new else {
                continue;
            };
            let Some(fact) = facts.get(&id) else {
                return Err(errors::invalid_argument(
                    "",
                    "a change ref must name a commit",
                    BTreeMap::new(),
                ));
            };
            let Some(carried) = fact.change_id.filter(|_| fact.is_commit) else {
                return Err(errors::invalid_argument(
                    "",
                    "a change ref must name a commit",
                    BTreeMap::new(),
                ));
            };
            let Some(wanted) = parse_change_id(change_id) else {
                return Err(errors::invalid_argument(
                    "",
                    "a change id is not 32 lowercase hex digits",
                    BTreeMap::new(),
                ));
            };
            if carried != wanted {
                return Err(errors::conflict(
                    reef_api::error::CHANGE_ID_MISMATCH,
                    "a change ref's commit carries another change id",
                    BTreeMap::from([
                        ("change_id".to_owned(), change_id.clone()),
                        ("commit_id".to_owned(), id.hex()),
                    ]),
                ));
            }
        }
        Ok(self)
    }

    /// The bookmarks this plan moves or deletes.
    pub fn moved_bookmarks(&self) -> Vec<String> {
        self.updates
            .updates
            .iter()
            .zip(&self.holds)
            .filter_map(|(update, held)| match &update.key {
                RefKey::Bookmark(name) if !held => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    /// Steps 5 and 6: protected bookmarks, then apply and record one
    /// operation.
    pub fn apply(
        self,
        protected: &BTreeSet<String>,
        caller: &Caller,
        at: Recorded,
    ) -> Result<Applied, Status> {
        for (update, held) in self.updates.updates.iter().zip(&self.holds) {
            if let RefKey::Bookmark(name) = &update.key
                && protected.contains(name)
                && !held
            {
                return Err(errors::conflict(
                    reef_api::error::BOOKMARK_PROTECTED,
                    format!("bookmark {name} is moved only by landing"),
                    BTreeMap::from([("bookmark".to_owned(), name.clone())]),
                ));
            }
        }
        let mut writes = Vec::with_capacity(self.updates.updates.len());
        let mut changes = Vec::with_capacity(self.updates.updates.len());
        let mut targets = Vec::new();
        for (update, _held) in self.updates.updates.iter().zip(&self.holds) {
            let existing = self.current.get(&update.key);
            let old_commit_id = existing.map(|entry| entry.commit.hex()).unwrap_or_default();
            let after_visibility = if update.new.is_none() {
                existing.map_or(v1::Visibility::Unspecified, |entry| entry.visibility)
            } else {
                requested_visibility(update, existing)
            };
            let after_visibility = if matches!(update.key, RefKey::Bookmark(_)) {
                v1::Visibility::Shared
            } else {
                after_visibility
            };
            match update.new {
                None => writes.push(RefWrite::Delete(update.key.clone())),
                Some(commit) => {
                    let (owner_token_id, owner_identity_id) = existing.map_or_else(
                        || {
                            (
                                caller.token_id.clone(),
                                caller.identity_id.clone().unwrap_or_default(),
                            )
                        },
                        |entry| {
                            (
                                entry.owner_token_id.clone(),
                                entry.owner_identity_id.clone(),
                            )
                        },
                    );
                    writes.push(RefWrite::Upsert(
                        update.key.clone(),
                        RefRow {
                            commit,
                            visibility: after_visibility,
                            owner_token_id,
                            owner_identity_id,
                            updated_sequence: at.sequence,
                        },
                    ));
                    targets.push(commit);
                }
            }
            changes.push(v1::RefChange {
                r#ref: Some(update.key.wire()),
                old_commit_id,
                new_commit_id: update.new.map(|commit| commit.hex()).unwrap_or_default(),
                visibility: i32::from(after_visibility),
            });
        }
        let operation = v1::StoreOperation {
            id: String::new(),
            repository_id: at.repo.to_string(),
            sequence: at.sequence,
            kind: v1::StoreOperationKind::Refs.into(),
            recorded_at: Some(crate::objects::ts(at.now_ms)),
            description: self.updates.description,
            identity_id: caller.identity_id.clone().unwrap_or_default(),
            token_id: caller.token_id.clone(),
            agent: self.updates.agent,
            ref_changes: changes,
            attributes: BTreeMap::new(),
        };
        Ok(Applied {
            operation,
            writes,
            targets,
        })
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
        let current = BTreeMap::from([(RefKey::Bookmark("b".to_owned()), row(target, "tok", ""))]);
        // The ref already names the commit.
        let valid = validate_update_refs(request(vec![update(bookmark("b"), "", &target.hex())]))
            .expect("valid");
        assert!(matches!(
            RefPlan::new(valid, current.clone()).expect("planned"),
            Planned::AlreadyApplied
        ));
        // Deleting a ref that is absent also holds.
        let current =
            BTreeMap::from([(RefKey::Bookmark("other".to_owned()), row(target, "tok", ""))]);
        let valid = validate_update_refs(request(vec![update(bookmark("missing"), "", "")]))
            .expect("valid");
        assert!(matches!(
            RefPlan::new(valid, current).expect("planned"),
            Planned::AlreadyApplied
        ));
        // But moving it does not.
        let current = BTreeMap::from([(RefKey::Bookmark("b".to_owned()), row(target, "tok", ""))]);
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
            .apply(&BTreeSet::new(), &caller("tok-b", Some("id-b")), at(7))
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
    #[allow(
        clippy::too_many_lines,
        reason = "one scenario walks steps 2 to 6 of ADR 0127 decision 9's order"
    )]
    fn checks_run_in_0127_order() {
        let a = id(10);
        let b = id(11);
        let c = id(12);
        let change_hex = "ab".repeat(16);
        let current =
            BTreeMap::from([(RefKey::Bookmark("protected".to_owned()), row(a, "tok", ""))]);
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
                    unanswered: false,
                }),
            },
        );

        // Step 2: expectations fail first.
        let failing = request(vec![
            update(bookmark("protected"), &id(50).hex(), &b.hex()),
            update(change_ref(&change_hex), "", &c.hex()),
        ]);
        let status = RefPlan::new(
            validate_update_refs(failing).expect("valid"),
            current.clone(),
        )
        .expect_err("step 2");
        assert_eq!(reason(&status).0, reef_api::error::REF_MOVED);

        // Step 3: with the expectation fixed, the incomplete commit reports.
        let ordered = request(vec![
            update(bookmark("protected"), &a.hex(), &b.hex()),
            update(change_ref(&change_hex), "", &c.hex()),
        ]);
        let Planned::Plan(plan) = RefPlan::new(
            validate_update_refs(ordered).expect("valid"),
            current.clone(),
        )
        .expect("plan") else {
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
        assert_eq!(
            applied.operation.kind,
            i32::from(v1::StoreOperationKind::Refs)
        );
        assert_eq!(applied.operation.ref_changes.len(), 2);
        assert_eq!(applied.targets, vec![b, c]);
        assert_eq!(applied.operation.description, "d");
        assert_eq!(applied.operation.agent, "a");
        let _ = ErrorKind::InvalidArgument;
    }

    fn incomplete_walk(missing: Vec<ObjectId>) -> CommitFacts {
        CommitFacts {
            complete: false,
            is_commit: true,
            change_id: Some([0u8; 16]),
            walk: Some(WalkOutcome {
                missing,
                ..WalkOutcome::default()
            }),
        }
    }

    #[test]
    fn two_refs_to_one_incomplete_commit_list_its_missing_child_once() {
        let commit = id(20);
        let tree = id(21);
        let valid = validate_update_refs(request(vec![
            update(bookmark("a"), "", &commit.hex()),
            update(bookmark("b"), "", &commit.hex()),
        ]))
        .expect("valid");
        let Planned::Plan(plan) = RefPlan::new(valid, BTreeMap::new()).expect("plan") else {
            panic!("expected a plan");
        };
        let facts = BTreeMap::from([(commit, incomplete_walk(vec![tree]))]);
        let status = plan.check_objects(&facts).expect_err("incomplete");
        let (why, _, metadata) = reason(&status);
        assert_eq!(why, reef_api::error::OBJECTS_MISSING);
        assert_eq!(
            metadata.get("missing").map(String::as_str),
            Some(tree.hex().as_str())
        );
        assert_eq!(metadata.get("missing_count").map(String::as_str), Some("1"));
    }

    #[test]
    fn two_commits_sharing_a_missing_tree_list_it_once() {
        let first = id(30);
        let second = id(31);
        let tree = id(32);
        let valid = validate_update_refs(request(vec![
            update(bookmark("a"), "", &first.hex()),
            update(bookmark("b"), "", &second.hex()),
        ]))
        .expect("valid");
        let Planned::Plan(plan) = RefPlan::new(valid, BTreeMap::new()).expect("plan") else {
            panic!("expected a plan");
        };
        let facts = BTreeMap::from([
            (first, incomplete_walk(vec![tree])),
            (second, incomplete_walk(vec![tree])),
        ]);
        let status = plan.check_objects(&facts).expect_err("incomplete");
        let (why, _, metadata) = reason(&status);
        assert_eq!(why, reef_api::error::OBJECTS_MISSING);
        assert_eq!(
            metadata.get("missing").map(String::as_str),
            Some(tree.hex().as_str())
        );
        assert_eq!(metadata.get("missing_count").map(String::as_str), Some("1"));
    }

    /// Builds a commit over a tree over a blob, and drives a `ClosureWalk` on the
    /// commit, either withholding the tree's answer or stopping at `budget`.
    fn cut_short_walk(budget: Option<usize>, withhold_answer: bool) -> (ObjectId, WalkOutcome) {
        use reef_objects::{Commit, Entry, EntryValue, Object, Person, Tree};

        let encode = |object: &Object<'_>| {
            let mut bytes = Vec::new();
            object.encode(&mut bytes);
            bytes
        };
        let blob = encode(&Object::Blob(b"content"));
        let blob_id = ObjectId::of(&blob);
        let tree = encode(&Object::Tree(Tree {
            entries: vec![Entry {
                name: "f",
                value: EntryValue::File {
                    id: blob_id,
                    executable: false,
                    size: 7,
                },
                git_mode: None,
            }],
        }));
        let tree_id = ObjectId::of(&tree);
        let person = Person {
            name: "T",
            email: "t@example.test",
            millis: 0,
            tz_minutes: 0,
        };
        let commit = encode(&Object::Commit(Commit {
            parents: vec![ObjectId::ROOT_COMMIT],
            predecessors: Vec::new(),
            trees: vec![tree_id],
            labels: Vec::new(),
            change_id: [0x11; 16],
            description: "incomplete commit",
            author: person.clone(),
            committer: person,
            git_origin: &[],
            signature: &[],
        }));
        let commit_id = ObjectId::of(&commit);
        let (commit_facts, commit_edges) =
            crate::objects::inspect(&commit).expect("commit decodes");
        let (tree_facts, tree_edges) = crate::objects::inspect(&tree).expect("tree decodes");
        let mut walk = crate::closure::ClosureWalk::new(&[commit_id], budget);
        while let Some(ids) = walk.wants() {
            for id in ids {
                if id == commit_id {
                    walk.feed(
                        id,
                        Some(crate::closure::Node {
                            facts: commit_facts,
                            complete: false,
                            edges: Some(commit_edges.clone()),
                        }),
                    );
                } else if id == tree_id && !withhold_answer {
                    walk.feed(
                        id,
                        Some(crate::closure::Node {
                            facts: tree_facts,
                            complete: false,
                            edges: Some(tree_edges.clone()),
                        }),
                    );
                }
            }
        }
        (commit_id, walk.finish())
    }

    fn update_to_cut_short_commit(outcome: &WalkOutcome, commit: ObjectId) -> Status {
        let valid =
            validate_update_refs(request(vec![update(bookmark("main"), "", &commit.hex())]))
                .expect("valid");
        let Planned::Plan(plan) = RefPlan::new(valid, BTreeMap::new()).expect("plan") else {
            panic!("expected a plan");
        };
        let facts = BTreeMap::from([(
            commit,
            CommitFacts {
                complete: false,
                is_commit: true,
                change_id: Some([0x11; 16]),
                walk: Some(outcome.clone()),
            },
        )]);
        plan.check_objects(&facts).expect_err("step 3 refuses")
    }

    #[test]
    fn an_unanswered_walk_refuses_an_incomplete_commit() {
        let (commit, outcome) = cut_short_walk(None, true);
        assert!(outcome.unanswered);
        assert!(outcome.missing.is_empty() && outcome.invalid.is_empty());
        let status = update_to_cut_short_commit(&outcome, commit);
        let (why, _, metadata) = reason(&status);
        assert_eq!(why, reef_api::error::OBJECTS_MISSING);
        assert_eq!(
            metadata.get("missing").map(String::as_str),
            Some(commit.hex().as_str())
        );
        assert_eq!(metadata.get("missing_count").map(String::as_str), Some("1"));
    }

    #[test]
    fn an_exhausted_walk_refuses_an_incomplete_commit() {
        let (commit, outcome) = cut_short_walk(Some(1), false);
        assert!(outcome.exhausted);
        assert!(outcome.missing.is_empty() && outcome.invalid.is_empty());
        let status = update_to_cut_short_commit(&outcome, commit);
        let (why, _, metadata) = reason(&status);
        assert_eq!(why, reef_api::error::OBJECTS_MISSING);
        assert_eq!(
            metadata.get("missing").map(String::as_str),
            Some(commit.hex().as_str())
        );
        assert_eq!(metadata.get("missing_count").map(String::as_str), Some("1"));
    }
}
