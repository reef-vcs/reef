//! Asking for what is missing and taking the pack: gitoxide's own `receive`,
//! with git's idea of what is here.
//!
//! gitoxide takes a wanted commit it has for one it has the history of, so it
//! asks a server for nothing, or not for that branch, where a fetch that was
//! ended, a power cut or another tool left the commit alone. git asks whether
//! the commit is connected to what its refs reach, and fetches it when it is
//! not. So the caller says which commits are here, and the rest is
//! gitoxide's negotiation.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix::negotiate::{Algorithm, Negotiator};
use gix::odb::pack::bundle::write::Outcome as Pack;
use gix::progress::DynNestedProgress;
use gix::protocol::Handshake;
use gix::protocol::fetch::{self, Negotiate, RefMap, Shallow, Tags, negotiate};
use gix::protocol::transport::Service;
use gix::protocol::transport::client::blocking_io::Transport;
use gix::refspec::parse::Operation;

use super::Authenticate;

/// The remote's `wanted` refs, and the handshake they were listed with.
///
/// Not through gitoxide's `Connection`: dropping one tells the server the
/// exchange is over, which over SSH ends it before anything is asked for. Nor
/// its reading of `http.*`: the client has Reef's.
pub(super) fn list<T: Transport>(
    transport: &mut T,
    mut authenticate: Option<Authenticate<'_>>,
    wanted: &[String],
) -> Result<(RefMap, Handshake), String> {
    let mut handshake = gix::protocol::handshake(
        &mut *transport,
        Service::UploadPack,
        |action| match authenticate.as_mut() {
            Some(authenticate) => authenticate(action),
            None => Ok(None),
        },
        Vec::new(),
        &mut gix::progress::Discard,
    )
    .map_err(super::chain)?;
    let fetch_refspecs = wanted
        .iter()
        .map(|name| {
            gix::refspec::parse(name.as_str().into(), Operation::Fetch).map(|spec| spec.to_owned())
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(super::chain)?;
    let ref_map = handshake
        .prepare_lsrefs_or_extract_refmap(
            agent(),
            true,
            fetch::refmap::init::Context {
                fetch_refspecs,
                extra_refspecs: Vec::new(),
            },
        )
        .map_err(super::chain)?
        .fetch_blocking(gix::progress::Discard, transport, false)
        .map_err(super::chain)?;
    Ok((ref_map, handshake))
}

/// What the server is told Reef's client is.
fn agent() -> (&'static str, Option<String>) {
    ("agent", Some(gix::protocol::agent(gix::env::agent())))
}

/// What one fetch asks the server for and puts the answer in.
pub(super) struct Wanted<'a> {
    /// The repository the pack goes into, which reads the real one too.
    pub(super) incoming: &'a gix::Repository,
    pub(super) ref_map: &'a RefMap,
    /// For each of `ref_map`'s mappings, whether its commit is here with
    /// everything it reaches.
    pub(super) complete: &'a [bool],
}

struct Negotiation<'a, 'find, 'cache> {
    wanted: Wanted<'a>,
    graph: gix::negotiate::Graph<'find, 'cache>,
    negotiator: Box<dyn Negotiator>,
}

impl Negotiation<'_, '_, '_> {
    /// Every branch asked for counts: none is a tag, which git leaves to the
    /// server.
    fn ignored(_: &fetch::refmap::Mapping) -> bool {
        false
    }
}

impl Negotiate for Negotiation<'_, '_, '_> {
    fn mark_complete_and_common_ref(&mut self) -> gix::Result<negotiate::Action> {
        if self.wanted.complete.iter().all(|&complete| complete) {
            return Ok(negotiate::Action::SkipToRefUpdate);
        }
        let repo = self.wanted.incoming;
        let alternates = repo.objects.store_ref().alternate_db_paths()?;
        let options = repo.open_options().clone();
        // Called for the marks; what it found present is not asked.
        let _ = negotiate::mark_complete_and_common_ref(
            &repo.objects,
            &repo.refs,
            move || {
                Ok(alternates
                    .into_iter()
                    .filter_map(move |path| gix::open_opts(path.parent()?, options.clone()).ok())
                    .map(|repo| (repo.refs, repo.objects)))
            },
            &mut *self.negotiator,
            &mut self.graph,
            self.wanted.ref_map,
            // Any depth: gitoxide then marks what the refs reach and decides
            // nothing from which commits are present.
            &Shallow::Deepen(1),
            Negotiation::ignored,
        )?;
        Ok(negotiate::Action::MustNegotiate {
            remote_ref_target_known: self.wanted.complete.to_vec(),
        })
    }

    fn add_wants(&mut self, arguments: &mut fetch::Arguments, known: &[bool]) -> bool {
        negotiate::add_wants(
            &self.wanted.incoming.objects,
            arguments,
            self.wanted.ref_map,
            known,
            &Shallow::NoChange,
            Negotiation::ignored,
        )
    }

    fn one_round(
        &mut self,
        state: &mut negotiate::one_round::State,
        arguments: &mut fetch::Arguments,
        previous: Option<&fetch::Response>,
    ) -> gix::Result<(negotiate::Round, bool)> {
        negotiate::one_round(
            &mut *self.negotiator,
            &mut self.graph,
            state,
            arguments,
            previous,
        )
    }
}

/// git's `fetch.negotiationAlgorithm`.
fn algorithm(repo: &gix::Repository) -> Result<Algorithm, String> {
    let named = repo.config_snapshot().string("fetch.negotiationAlgorithm");
    Ok(match named.as_deref().map(Vec::as_slice) {
        None | Some(b"consecutive" | b"default") => Algorithm::Consecutive,
        Some(b"skipping") => Algorithm::Skipping,
        Some(b"noop") => Algorithm::Noop,
        Some(other) => {
            return Err(format!(
                "unknown fetch negotiation algorithm '{}'",
                String::from_utf8_lossy(other)
            ));
        }
    })
}

/// Asks for what `wanted` lacks and writes the pack into `directory`, `None`
/// when nothing is lacking.
pub(super) fn receive<T: Transport>(
    wanted: Wanted<'_>,
    directory: &Path,
    handshake: &mut Handshake,
    transport: &mut T,
    mut progress: impl gix::NestedProgress<SubProgress: 'static>,
) -> Result<Option<Pack>, String> {
    let incoming = wanted.incoming;
    let cache = incoming.commit_graph_if_enabled().ok().flatten();
    let mut negotiation = Negotiation {
        graph: incoming.revision_graph(cache.as_ref()),
        negotiator: algorithm(incoming)?.into_negotiator(),
        wanted,
    };
    let mut pack = None;
    let write = |reader: &mut dyn std::io::BufRead,
                 progress: &mut dyn DynNestedProgress,
                 interrupt: &AtomicBool|
     -> gix::Result<bool> {
        pack = Some(gix::odb::pack::Bundle::write_to_directory(
            reader,
            Some(directory),
            progress,
            interrupt,
            // The objects a thin pack leaves out.
            Some(Box::new(incoming.objects.clone())),
            incoming.object_hash(),
            gix::odb::pack::bundle::write::Options::default(),
        )?);
        Ok(true)
    };
    let shallow_file = incoming.shallow_file().map_err(super::chain)?;
    gix::protocol::fetch(
        &mut negotiation,
        write,
        &mut progress,
        &AtomicBool::new(false),
        fetch::Context {
            handshake,
            transport,
            user_agent: agent(),
            trace_packetlines: false,
        },
        fetch::Options {
            shallow_file,
            shallow: &Shallow::NoChange,
            tags: Tags::None,
            reject_shallow_remote: true,
        },
    )
    .map_err(super::chain)?;
    Ok(pack)
}
