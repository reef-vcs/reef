//! git's connectivity check: a fetched ref moves only when everything it
//! reaches is here. gitoxide takes a pack that lacks a file, which git
//! refuses.
//!
//! What a ref already reaches is complete, as git takes it to be, so only the
//! commits the new tips add are walked, and in each only what differs from
//! its parents. A tip that a ref names is not walked at all, and asks for no
//! object but its own.

use std::collections::{HashMap, HashSet};

use gix::ObjectId;
use gix::object::Kind;

/// Checks that each of `tips` is a commit, and that everything it reaches is
/// in `repo`; `Err` names what is missing or wrong.
pub(super) fn check(repo: &gix::Repository, tips: &[ObjectId]) -> Result<(), String> {
    for tip in tips {
        if kind(repo, *tip)? != Kind::Commit {
            return Err(format!("{tip} is not a commit"));
        }
    }
    // The usual case when nothing is new, answered from the refs alone.
    let named: HashSet<ObjectId> = repo
        .references()
        .map_err(|error| error.to_string())?
        .all()
        .map_err(|error| error.to_string())?
        .filter_map(|reference| Some(reference.ok()?.try_id()?.detach()))
        .collect();
    if tips.iter().all(|tip| named.contains(tip)) {
        return Ok(());
    }
    let mut held = HashSet::new();
    let references = repo.references().map_err(|error| error.to_string())?;
    for reference in references.all().map_err(|error| error.to_string())? {
        // A broken ref vouches for nothing.
        if let Ok(mut reference) = reference
            && let Ok(id) = reference.peel_to_id()
            && kind(repo, id.detach()) == Ok(Kind::Commit)
        {
            held.insert(id.detach());
        }
    }
    let new: Vec<ObjectId> = tips
        .iter()
        .filter(|tip| !held.contains(*tip))
        .copied()
        .collect();
    if new.is_empty() {
        return Ok(());
    }
    let walk = repo
        .rev_walk(new)
        .with_hidden(held)
        .all()
        .map_err(|error| error.to_string())?;
    let mut seen = HashSet::new();
    for commit in walk {
        let id = commit.map_err(|error| error.to_string())?.id;
        let commit = repo.find_commit(id).map_err(|error| error.to_string())?;
        let tree = commit
            .tree_id()
            .map_err(|error| error.to_string())?
            .detach();
        let bases = commit
            .parent_ids()
            .map(|parent| {
                let parent = repo
                    .find_commit(parent)
                    .map_err(|error| error.to_string())?;
                let tree = parent.tree_id().map_err(|error| error.to_string())?;
                Ok(tree.detach())
            })
            .collect::<Result<Vec<_>, String>>()?;
        check_tree(repo, tree, bases, &mut seen)?;
    }
    Ok(())
}

fn kind(repo: &gix::Repository, id: ObjectId) -> Result<Kind, String> {
    repo.try_find_header(id)
        .map_err(|error| error.to_string())?
        .map(|header| header.kind())
        .ok_or_else(|| format!("{id} is missing"))
}

/// Checks what `tree` holds that none of `bases`, the trees at its path in
/// the commit's parents, does.
fn check_tree(
    repo: &gix::Repository,
    tree: ObjectId,
    bases: Vec<ObjectId>,
    seen: &mut HashSet<ObjectId>,
) -> Result<(), String> {
    // A list, not recursion: a server chooses how deep a tree goes.
    let mut left = vec![(tree, bases)];
    while let Some((id, bases)) = left.pop() {
        if bases.contains(&id) || !seen.insert(id) {
            continue;
        }
        let mut before: HashMap<Vec<u8>, Vec<(ObjectId, bool)>> = HashMap::new();
        for base in bases {
            let base = repo.find_tree(base).map_err(|error| error.to_string())?;
            for entry in base.iter() {
                let entry = entry.map_err(|error| error.to_string())?;
                before
                    .entry(entry.filename().to_vec())
                    .or_default()
                    .push((entry.object_id(), entry.mode().is_tree()));
            }
        }
        let tree = repo.find_tree(id).map_err(|error| error.to_string())?;
        for entry in tree.iter() {
            let entry = entry.map_err(|error| error.to_string())?;
            // A submodule's commit is another repository's.
            if entry.mode().is_commit() {
                continue;
            }
            let (child, is_tree) = (entry.object_id(), entry.mode().is_tree());
            let same = before.get(&entry.filename().to_vec());
            if same.is_some_and(|same| same.contains(&(child, is_tree))) {
                continue;
            }
            if is_tree {
                let bases = same
                    .into_iter()
                    .flatten()
                    .filter(|(_, is_tree)| *is_tree)
                    .map(|(id, _)| *id)
                    .collect();
                left.push((child, bases));
            } else if seen.insert(child) && kind(repo, child)? != Kind::Blob {
                return Err(format!("{child} is not a file"));
            }
        }
    }
    Ok(())
}
