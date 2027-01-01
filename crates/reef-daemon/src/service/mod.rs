//! The gRPC services, one module per service of `reef.api.v1` (in the
//! `reef-api` crate's `proto/`), plus [`compat`], the frozen v0
//! `Daemon/Status`. Handlers convert between the generated messages and the
//! daemon's own types (in `convert`) and end in
//! `.map_err(crate::error::status)`.
//!
//! The read RPCs (`status`, `changes`, `diff`, `operations`, and the file
//! reads) run on [`crate::read::Reads`] (R2.02, ADR 0030); the writes
//! (`changes`, undo in `operations`, and `EditFiles`) run through
//! [`crate::workspace::Manager::rewrite`] (R2.03, R2.04). Every declared
//! RPC is implemented; [`crate::error::not_implemented`] stays for RPCs
//! later revisions declare ahead of their tickets.

pub mod artifacts;
pub mod assignments;
pub mod at_operation;
pub mod changes;
pub mod comments;
pub mod compat;
pub mod conflicts;
pub mod daemon;
pub mod diff;
pub mod evidence;
pub mod executor;
pub mod files;
pub mod git;
pub mod history;
pub mod identity;
pub mod inbox;
pub mod landing;
pub mod maintenance;
pub mod operations;
pub mod page;
pub mod policy;
pub mod presence;
pub mod provenance;
pub mod push;
pub mod remote;
pub mod repositories;
pub mod status;
pub mod stores;
pub mod symbols;
pub mod workspaces;

pub(crate) mod backpressure;
pub(crate) mod convert;
pub(crate) mod explain;
pub(crate) mod op_filter;
pub(crate) mod reading;
mod rebase;
mod revert;
pub(crate) mod step;

/// An entry kind as `reef.api.v1.EntryType` names it, for error metadata
/// (R2.04).
pub(crate) fn entry_type_name(kind: reef_lib::jj::diff::EntryKind) -> &'static str {
    convert::entry_type(Some(kind)).as_str_name()
}

use std::future::Future;

use reef_api::v1;
use reef_lib::error::{Classify, ErrorChain, ErrorKind};
use reef_lib::jj::OperationIdHex;
use tonic::Status;
use tonic::metadata::MetadataMap;
use tracing::Instrument as _;

use crate::daemon::AppState;
use crate::error::status;
use crate::model::RepoId;

/// A `reef-agent` request metadata value that is not visible ASCII or is
/// too long: reason `INVALID_AGENT` (R2.03).
#[derive(Debug, thiserror::Error)]
#[error("the {key} request metadata must be visible ASCII of at most {max} bytes", key = reef_api::AGENT_METADATA, max = reef_api::AGENT_MAX_BYTES)]
pub struct InvalidAgent;

impl Classify for InvalidAgent {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

/// The agent a request names in its `reef-agent` metadata, trimmed (R2.03);
/// `None` when absent or empty. Every handler that may record an operation
/// reads it first, before doing anything else.
pub(crate) fn agent_of(metadata: &MetadataMap) -> Result<Option<String>, Status> {
    let Some(value) = metadata.get(reef_api::AGENT_METADATA) else {
        return Ok(None);
    };
    let text = value.to_str().map_err(|_| status(InvalidAgent))?.trim();
    if text.len() > reef_api::AGENT_MAX_BYTES
        || !text.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
    {
        return Err(status(InvalidAgent));
    }
    Ok(Some(text.to_owned()).filter(|text| !text.is_empty()))
}

/// The agent a request is for, as the write paths carry it: its
/// `reef-agent` ([`agent_of`]); through the remote listener (R2.08), that
/// or the token's name, marked with the token
/// ([`reef_lib::jj::oplog::RemoteToken::mark`]), so every operation the
/// call records names the token; through the web listener (R3.31), that
/// marked with the web UI session ([`reef_lib::jj::oplog::mark_web`]). Every handler that may record an
/// operation reads it first.
pub(crate) fn caller_of<T>(request: &tonic::Request<T>) -> Result<Option<String>, Status> {
    let agent = agent_of(request.metadata())?;
    // A web call is a person's: a `reef-agent` it sends is not recorded.
    if let Some(caller) = web_of(request) {
        return Ok(Some(reef_lib::jj::oplog::mark_web("", &caller.session)));
    }
    let Some(caller) = request.extensions().get::<crate::remote::Caller>() else {
        return Ok(agent);
    };
    let token = reef_lib::jj::oplog::RemoteToken {
        id: caller.token_id.clone(),
        name: caller.token_name.clone(),
    };
    // A paired device's call is a page's, so a person's: marked with its
    // token and no agent name, as a web call names none (R3.40).
    if caller.device.is_some() {
        return Ok(Some(token.mark("")));
    }
    Ok(Some(
        token.mark(agent.as_deref().unwrap_or(&caller.token_name)),
    ))
}

/// A page's call (R3.40): the local web UI's or a paired device's. Every
/// rule a page's write follows (`crate::web::rules`) is asked of both; a
/// device's call also passed the device table at the gate, which refused
/// it without a verification where its row needs one.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Page<'a> {
    /// A `reef ui` session.
    Local(&'a crate::web::Caller),
    /// A paired device's token.
    Device,
}

impl Page<'_> {
    /// Whether it is a paired device.
    pub(crate) fn is_device(self) -> bool {
        matches!(self, Page::Device)
    }

    /// The web UI session, for a local page.
    pub(crate) fn web_session(self) -> Option<String> {
        match self {
            Page::Local(caller) => Some(caller.session.clone()),
            Page::Device => None,
        }
    }
}

/// The page `request` came from, if any (R3.40).
pub(crate) fn page_of<T>(request: &tonic::Request<T>) -> Option<Page<'_>> {
    web_of(request).map(Page::Local).or_else(|| {
        remote_of(request)
            .and_then(|caller| caller.device.as_ref())
            .map(|_| Page::Device)
    })
}

/// The remote caller of `request`, if it came through the remote listener
/// (R2.08).
pub(crate) fn remote_of<T>(request: &tonic::Request<T>) -> Option<&crate::remote::Caller> {
    request.extensions().get::<crate::remote::Caller>()
}

/// The web UI caller of `request`, if it came through the web listener
/// (R3.43).
pub(crate) fn web_of<T>(request: &tonic::Request<T>) -> Option<&crate::web::Caller> {
    request.extensions().get::<crate::web::Caller>()
}

/// Takes the request's remote token slot out of its extensions, for a
/// handler whose work outlives the response (#592, #614): the work holds
/// the slot until it ends, so a reset request keeps counting against the
/// token. `None` for a local or web request, which holds no token slot.
pub(crate) fn take_slot<T>(request: &mut tonic::Request<T>) -> Option<crate::remote::tokens::Use> {
    request
        .extensions_mut()
        .remove::<crate::remote::tokens::Use>()
}

/// Runs `work` in a spawned task that owns `slot` until the work ends, when
/// the request is remote (#619): a reset request drops this future while the
/// spawned work goes on, and the token's slot stays held until that work
/// ends. A local or web request has no slot, skips the extra task, and
/// awaits `work` here. A panic in the spawned task maps through `on_join` as
/// the handler maps its own task's join error.
pub(crate) async fn with_slot<T, E, F>(
    slot: Option<crate::remote::tokens::Use>,
    work: F,
    on_join: impl FnOnce(tokio::task::JoinError) -> E,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
{
    let Some(slot) = slot else {
        return work.await;
    };
    let span = tracing::Span::current();
    match crate::old_ids::spawn(
        async move {
            // A remote request's token slot stays held until its work ends,
            // even if the client resets the request first (#619).
            let _slot = slot;
            work.await
        }
        .instrument(span),
    )
    .await
    {
        Ok(result) => result,
        Err(error) => Err(on_join(error)),
    }
}

/// The operation `op_id` of `repo` that a handler just caused, read back in
/// full with its effects (R2.02); `None` when it recorded none (`op_id`
/// empty or absent). Effects that cannot be computed are left unset.
///
/// The write has happened by then, so a read-back that fails never fails
/// the RPC: it is logged, and the operation is reported with what the
/// handler knows (its id, kind, workspace and agent) instead of jj's
/// record.
pub(in crate::service) async fn written_operation(
    state: &AppState,
    repo: RepoId,
    op_id: Option<&str>,
    written: convert::Written<'_>,
) -> Result<Option<v1::Operation>, Status> {
    let Some(op_id) = op_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let id: OperationIdHex = op_id.parse().map_err(status)?;
    match state.manager.operation(repo, id).await {
        Ok(entry) => {
            let mut operation = convert::operation(&entry, repo, written);
            if let Ok(handle) = state.manager.handle(repo) {
                operation.effects = reading::effects_of(state, &handle, None, op_id).await;
            }
            Ok(Some(operation))
        }
        Err(error) => {
            tracing::warn!(
                op_id,
                error = %ErrorChain(&error),
                "cannot read back the operation just written; reporting it by id"
            );
            Ok(Some(convert::unread_operation(op_id, repo, written)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(value: &str) -> MetadataMap {
        let mut metadata = MetadataMap::new();
        metadata.insert(reef_api::AGENT_METADATA, value.parse().unwrap());
        metadata
    }

    fn reason(error: &Status) -> String {
        crate::error::detail_of(error).unwrap().reason
    }

    #[test]
    fn agent_is_trimmed_and_optional() {
        assert_eq!(agent_of(&MetadataMap::new()).unwrap(), None);
        assert_eq!(agent_of(&with("  ")).unwrap(), None);
        assert_eq!(
            agent_of(&with(" planner-1 ")).unwrap().as_deref(),
            Some("planner-1")
        );
        let longest = "a".repeat(reef_api::AGENT_MAX_BYTES);
        assert_eq!(agent_of(&with(&longest)).unwrap(), Some(longest));
    }

    #[test]
    fn bad_agents_are_invalid_agent() {
        let long = "a".repeat(reef_api::AGENT_MAX_BYTES + 1);
        let error = agent_of(&with(&long)).unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert_eq!(reason(&error), reef_api::error::INVALID_AGENT);
        // Not visible ASCII: tonic accepts the bytes, `to_str` does not.
        let mut metadata = MetadataMap::new();
        metadata.insert(
            reef_api::AGENT_METADATA,
            tonic::metadata::MetadataValue::try_from("agent\u{e9}".as_bytes()).unwrap(),
        );
        let error = agent_of(&metadata).unwrap_err();
        assert_eq!(reason(&error), reef_api::error::INVALID_AGENT);
    }
}
