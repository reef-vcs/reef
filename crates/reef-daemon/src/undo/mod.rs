//! Undo scoped to who performed an operation (R3.26, ADR 0110).
//!
//! An operation's *owner* is the web session, remote token, or Reef
//! workspace whose call recorded it, read from the operation's attributes
//! ([`scope::OpOwner`]). The workspace is the unit, because it is the only
//! fact Reef records per agent instance; `reef.agent` is display text shared
//! by every instance of a harness, so it never decides.
//!
//! A *caller* is a person, an agent, or a remote token ([`scope::UndoCaller`]).
//! An agent undoes only operations recorded for the workspace it names, or
//! for a workspace of the same identity with the same non-empty declared
//! client session (R3.27's following: the same agent in the next
//! `reef ws run`). A token undoes only operations it recorded, or that were
//! recorded for a workspace it created, naming only its own workspace. A
//! person undoes anything. On the socket that keeps agents from mistakes, not
//! another process of the same user, which can declare a person (ADR 0027);
//! through a token it is enforced.
//!
//! A person's undo is the approval for a foreign one: the web UI's Undo with
//! a passkey touch (R3.47), or `reef undo` at a terminal. There is no policy
//! rule for it, and a refused agent asks a person with a help request
//! (R3.32), whose `next` the refusal builds.
//!
//! Every undo the daemon writes records `reef.undo`
//! ([`reef_lib::jj::oplog::UndoAttr`]): its actor, its scope, the daemon's
//! record of it, and the changes built on what it took back.
//!
//! A change built on what an undo takes back is rebased as an amend of the
//! change below would be, keeping its id and its own diff. Unless its owner
//! is the undoer, it gets a row in [`records`] and a derived
//! `undone_operation` conflict ([`dependents`]), an assignment of kind
//! `undone`, and an instruction when it is proposed; its proposal is not
//! carried until its owner proposes it again.
pub mod dependents;
pub mod records;
pub mod scope;
