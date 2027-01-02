//! `objects`, `segments`, `partial_uploads` and `partial_parts` (ADR 0129
//! decisions 5 to 7).
//!
//! Every statement names its repository. One that locks or writes several rows
//! takes them in id order, so that two writers of overlapping ids do not
//! deadlock. Each transaction that writes these tables holds the repository's
//! [`fence`], shared.
//!
//! None joins `objects` to what another part of it selected: with no
//! statistics for a new repository the planner expects one row of it, and
//! would compare every row with every id.
//!
//! A commit's `generation`, the longest path to it from the root, is written
//! by the statement that sets its `complete`: [`insert`] or [`set_complete`].
//! Every parent of a complete commit is a complete commit, so has one, in a
//! database that never held commits written before generations were.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use reef_objects::{Kind, ObjectId};
use reef_store_core::fetch::{Commit, Read};
use reef_store_core::names::RepoId;
use reef_store_core::objects::{Expect, Facts, Known, Partial, Verified, edge_ids};
use tokio_postgres::GenericClient;

use super::DbError;
use crate::segment::SegmentId;

/// An object's row, as a read and a walk need it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Stored {
    pub(crate) facts: Facts,
    pub(crate) complete: bool,
    pub(crate) segment: SegmentId,
    pub(crate) offset: u32,
    pub(crate) size: u32,
}

/// An object to insert, at `offset` in the segment that holds its bytes.
pub(crate) struct New<'a> {
    pub(crate) object: &'a Verified,
    pub(crate) offset: u32,
    pub(crate) complete: bool,
}

/// Takes the repository's fence, shared, until the transaction ends.
pub(crate) async fn fence(client: &impl GenericClient, repo: RepoId) -> Result<(), DbError> {
    client
        .execute("SELECT pg_advisory_xact_lock_shared($1)", &[&repo.as_i64()])
        .await?;
    Ok(())
}

/// The store's retention window.
pub(crate) async fn retention(client: &impl GenericClient) -> Result<Duration, DbError> {
    let row = client
        .query_one(
            "SELECT retention_window_secs FROM store_meta WHERE id = 1",
            &[],
        )
        .await?;
    u64::try_from(row.get::<_, i64>(0))
        .map(Duration::from_secs)
        .map_err(|_| DbError::Corrupt("a negative retention window".to_owned()))
}

fn bytes_of(ids: &[ObjectId]) -> Vec<&[u8]> {
    ids.iter().map(|id| id.as_bytes().as_slice()).collect()
}

fn object_id(bytes: &[u8]) -> Result<ObjectId, DbError> {
    ObjectId::from_bytes(bytes)
        .map_err(|_| DbError::Corrupt("an object id is not 32 bytes".to_owned()))
}

/// Keeps every object of `ids` that the repository holds until `until`, and
/// answers each with its `complete` flag. An anchored row is not written: it
/// is never collected. Each row that had expired by `expired`, and so may be
/// in a collection that is under way, is recorded as resurrected.
///
/// `ids` are sorted.
pub(crate) async fn extend(
    client: &impl GenericClient,
    repo: RepoId,
    ids: &[ObjectId],
    until: SystemTime,
    expired: SystemTime,
) -> Result<HashMap<ObjectId, bool>, DbError> {
    let repo = repo.as_i64();
    // The rows are locked here, in id order, and what had expired is recorded
    // before the next statement moves it.
    client
        .execute(
            "WITH prev AS MATERIALIZED (
                 SELECT object_id, retained_until FROM objects
                 WHERE repo_id = $1 AND object_id = ANY($2) AND NOT anchored
                 ORDER BY object_id FOR UPDATE
             )
             INSERT INTO gc_resurrected (repo_id, object_id)
             SELECT $1, object_id FROM prev WHERE retained_until <= $3",
            &[&repo, &bytes_of(ids), &expired],
        )
        .await?;
    let extended = client
        .query(
            "UPDATE objects SET retained_until = GREATEST(retained_until, $3)
             WHERE repo_id = $1 AND object_id = ANY($2) AND NOT anchored
             RETURNING object_id, complete",
            &[&repo, &bytes_of(ids), &until],
        )
        .await?;
    let mut found = HashMap::with_capacity(ids.len());
    for row in &extended {
        found.insert(object_id(row.get(0))?, row.get(1));
    }
    let rest: Vec<ObjectId> = ids
        .iter()
        .filter(|id| !found.contains_key(id))
        .copied()
        .collect();
    if rest.is_empty() {
        return Ok(found);
    }
    // A statement of its own, so that a row anchored while the one above
    // waited for it is seen. Nothing is un-anchored.
    let anchored = client
        .query(
            "SELECT object_id, complete FROM objects
             WHERE repo_id = $1 AND object_id = ANY($2) AND anchored",
            &[&repo, &bytes_of(&rest)],
        )
        .await?;
    for row in &anchored {
        found.insert(object_id(row.get(0))?, row.get(1));
    }
    Ok(found)
}

/// Those of `ids` the repository holds.
pub(crate) async fn held(
    client: &impl GenericClient,
    repo: RepoId,
    ids: &[ObjectId],
) -> Result<HashSet<ObjectId>, DbError> {
    let found = client
        .query(
            "SELECT object_id FROM objects WHERE repo_id = $1 AND object_id = ANY($2)",
            &[&repo.as_i64(), &bytes_of(ids)],
        )
        .await?;
    found.iter().map(|row| object_id(row.get(0))).collect()
}

fn facts(row: &tokio_postgres::Row) -> Result<Facts, DbError> {
    let corrupt = || DbError::Corrupt("an object row".to_owned());
    let kind = u8::try_from(row.get::<_, i16>(1))
        .ok()
        .and_then(Kind::from_byte)
        .ok_or_else(corrupt)?;
    Ok(Facts {
        kind,
        content_size: row
            .get::<_, Option<i64>>(2)
            .map(|size| u64::try_from(size).map_err(|_| corrupt()))
            .transpose()?,
        level: row
            .get::<_, Option<i16>>(3)
            .map(|level| u8::try_from(level).map_err(|_| corrupt()))
            .transpose()?,
    })
}

/// The rows of those of `ids` the repository holds.
pub(crate) async fn stored(
    client: &impl GenericClient,
    repo: RepoId,
    ids: &[ObjectId],
) -> Result<HashMap<ObjectId, Stored>, DbError> {
    let found = client
        .query(
            "SELECT object_id, kind, content_size, level, complete,
                    segment_id, segment_offset, size
             FROM objects WHERE repo_id = $1 AND object_id = ANY($2)",
            &[&repo.as_i64(), &bytes_of(ids)],
        )
        .await?;
    found
        .iter()
        .map(|row| {
            let corrupt = || DbError::Corrupt("an object row".to_owned());
            let segment = <[u8; 16]>::try_from(row.get::<_, &[u8]>(5)).map_err(|_| corrupt())?;
            Ok((
                object_id(row.get(0))?,
                Stored {
                    facts: facts(row)?,
                    complete: row.get(4),
                    segment: SegmentId(segment),
                    offset: u32::try_from(row.get::<_, i32>(6)).map_err(|_| corrupt())?,
                    size: u32::try_from(row.get::<_, i32>(7)).map_err(|_| corrupt())?,
                },
            ))
        })
        .collect()
}

/// The rows one fetch of a plan's query answers.
const PORTAL_ROWS: usize = 500;

fn generation(row: &tokio_postgres::Row, column: usize) -> Result<Option<u64>, DbError> {
    row.get::<_, Option<i64>>(column)
        .map(u64::try_from)
        .transpose()
        .map_err(|_| DbError::Corrupt("a negative generation".to_owned()))
}

fn parents(bytes: &[u8]) -> Result<Vec<ObjectId>, DbError> {
    bytes.chunks(32).map(object_id).collect()
}

/// What `read` asks for: the commits of those of its ids the repository holds,
/// and their ancestors down to its floor; `None` where the object is not a
/// commit. The ids asked about are answered first, so its limit is to be at
/// least their number. No more than that many ids are looked up, parents that
/// are not stored among them, so what one query does is bounded whatever the
/// commits name.
///
/// The rows are read through a portal and go to `rows` some hundred at a
/// time, until it answers `false`. Between two fetches no query runs, so
/// stopping leaves the connection fit for the next caller. Postgres ends a
/// fetch after `within`.
pub(crate) async fn ancestors(
    client: &mut tokio_postgres::Client,
    repo: RepoId,
    read: &Read,
    within: Duration,
    mut rows: impl FnMut(Vec<(ObjectId, Option<Commit>)>) -> bool,
) -> Result<(), DbError> {
    let (repo, ids) = (repo.as_i64(), bytes_of(&read.from));
    let limit = i64::try_from(read.limit).unwrap_or(i64::MAX);
    let floor = i64::try_from(read.floor).unwrap_or(i64::MAX);
    let commit = i16::from(Kind::Commit.byte());
    let tx = client.build_transaction().read_only(true).start().await?;
    let timeout = format!("SET LOCAL statement_timeout = {}", within.as_millis());
    tx.batch_execute(&timeout).await?;
    // The parents of a commit lead its edges. Only ids go through the
    // recursion, so that Postgres holds little for it and nothing on disk; the
    // parents are read again as the rows are answered. Each step looks one id
    // up at a time: a join would leave the planner, which expects one row of a
    // repository it has no statistics for, to compare every row with every id.
    let portal = tx
        .bind(
            "WITH RECURSIVE walk (object_id) AS (
                 SELECT object_id FROM objects WHERE repo_id = $1 AND object_id = ANY($2)
               UNION
                 SELECT substring(held.parents FROM nth * 32 + 1 FOR 32)
                 FROM walk
                 CROSS JOIN LATERAL (
                     SELECT substring(edges FROM 1 FOR parent_count * 32) AS parents
                     FROM objects
                     WHERE repo_id = $1 AND object_id = walk.object_id AND kind = $4
                       AND (generation IS NULL OR generation > $5)
                     OFFSET 0
                 ) AS held
                 CROSS JOIN LATERAL generate_series(0, length(held.parents) / 32 - 1) AS nth
             )
             SELECT found.object_id, found.parents, found.generation
             FROM (SELECT object_id FROM walk LIMIT $3) AS named
             CROSS JOIN LATERAL (
                 SELECT object_id, generation, CASE WHEN kind = $4 THEN
                            COALESCE(substring(edges FROM 1 FOR parent_count * 32), ''::bytea)
                        END AS parents
                 FROM objects
                 WHERE repo_id = $1 AND object_id = named.object_id
                 OFFSET 0
             ) AS found",
            &[&repo, &ids, &limit, &commit, &floor],
        )
        .await?;
    let most = i32::try_from(PORTAL_ROWS).unwrap_or(i32::MAX);
    loop {
        let fetched = tx.query_portal(&portal, most).await?;
        let found = fetched
            .iter()
            .map(|row| {
                let commit = row
                    .get::<_, Option<&[u8]>>(1)
                    .map(|bytes| Ok::<_, DbError>((parents(bytes)?, generation(row, 2)?)))
                    .transpose()?;
                Ok((object_id(row.get(0))?, commit))
            })
            .collect::<Result<Vec<_>, DbError>>()?;
        if !rows(found) || fetched.len() < PORTAL_ROWS {
            break;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// The sizes of the caller's partial uploads of those of `ids` it has one of.
pub(crate) async fn upload_sizes(
    client: &impl GenericClient,
    repo: RepoId,
    token_id: &str,
    ids: &[ObjectId],
) -> Result<HashMap<ObjectId, u64>, DbError> {
    let found = client
        .query(
            "SELECT object_id, size FROM partial_uploads
             WHERE repo_id = $1 AND token_id = $2 AND object_id = ANY($3)",
            &[&repo.as_i64(), &token_id, &bytes_of(ids)],
        )
        .await?;
    found
        .iter()
        .map(|row| Ok((object_id(row.get(0))?, unsigned(row.get(1))?)))
        .collect()
}

/// What a new parent needs to know of the stored ones of `ids`, its children,
/// and the generations of the commits among them. Each unanchored one that had
/// expired by `expired` is recorded as resurrected: the new parent is what
/// reaches it now.
pub(crate) async fn children(
    client: &impl GenericClient,
    repo: RepoId,
    ids: &[ObjectId],
    expired: SystemTime,
) -> Result<(HashMap<ObjectId, Known>, HashMap<ObjectId, u64>), DbError> {
    if ids.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }
    let found = client
        .query(
            "WITH found AS (
                 SELECT object_id, kind, content_size, level, complete, anchored, retained_until,
                        generation
                 FROM objects WHERE repo_id = $1 AND object_id = ANY($2)
             ), resurrected AS (
                 INSERT INTO gc_resurrected (repo_id, object_id)
                 SELECT $1, object_id FROM found WHERE NOT anchored AND retained_until <= $3
             )
             SELECT object_id, kind, content_size, level, complete, generation FROM found",
            &[&repo.as_i64(), &bytes_of(ids), &expired],
        )
        .await?;
    let mut known = HashMap::with_capacity(found.len());
    let mut generations = HashMap::new();
    for row in &found {
        let id = object_id(row.get(0))?;
        known.insert(
            id,
            Known {
                facts: facts(row)?,
                complete: row.get(4),
            },
        );
        if let Some(found) = generation(row, 5)? {
            generations.insert(id, found);
        }
    }
    Ok((known, generations))
}

/// The generation of each of `commits`, given with its parents: one more than
/// the highest of theirs, and 1 with none. `below` are those of commits that
/// are not among `commits`. A commit with a parent in neither gets none.
fn generations(
    commits: &HashMap<ObjectId, Vec<ObjectId>>,
    below: &HashMap<ObjectId, u64>,
) -> HashMap<ObjectId, u64> {
    let mut found: HashMap<ObjectId, u64> = HashMap::with_capacity(commits.len());
    // An explicit stack: a chain is as long as a call can make it. An id is
    // the hash of what names its parents, so none is under itself.
    let mut stack: Vec<(ObjectId, bool)> = commits.keys().map(|id| (*id, false)).collect();
    while let Some((id, parents_done)) = stack.pop() {
        if found.contains_key(&id) {
            continue;
        }
        let parents = &commits[&id];
        if !parents_done {
            stack.push((id, true));
            stack.extend(
                parents
                    .iter()
                    .filter(|parent| commits.contains_key(parent) && !found.contains_key(parent))
                    .map(|parent| (*parent, false)),
            );
            continue;
        }
        let highest = parents.iter().try_fold(0, |highest, parent| {
            let generation = found.get(parent).or_else(|| below.get(parent))?;
            Some(highest.max(*generation))
        });
        if let Some(highest) = highest {
            found.insert(id, highest + 1);
        }
    }
    found
}

/// Inserts `rows`, which are sorted by id, and answers those that were not
/// there. `below` are the generations of the stored commits they name.
pub(crate) async fn insert(
    client: &impl GenericClient,
    repo: RepoId,
    segment: SegmentId,
    rows: &[New<'_>],
    below: &HashMap<ObjectId, u64>,
    until: SystemTime,
    now: SystemTime,
) -> Result<HashSet<ObjectId>, DbError> {
    let corrupt = || DbError::Corrupt("an object over the schema's bounds".to_owned());
    let count = rows.len();
    let mut ids = Vec::with_capacity(count);
    let mut kinds = Vec::with_capacity(count);
    let mut sizes = Vec::with_capacity(count);
    let mut content_sizes = Vec::with_capacity(count);
    let mut levels = Vec::with_capacity(count);
    let mut change_ids = Vec::with_capacity(count);
    let mut parent_counts = Vec::with_capacity(count);
    let mut edges = Vec::with_capacity(count);
    let mut offsets = Vec::with_capacity(count);
    let mut complete = Vec::with_capacity(count);
    let mut generation = Vec::with_capacity(count);
    let commits: HashMap<ObjectId, Vec<ObjectId>> = rows
        .iter()
        .filter(|row| row.complete && row.object.facts.kind == Kind::Commit)
        .map(|row| {
            let edges = row.object.edges.iter();
            let parents = edges.filter(|edge| edge.expect == Expect::Commit);
            (row.object.id, parents.map(|edge| edge.id).collect())
        })
        .collect();
    let numbered = generations(&commits, below);
    for row in rows {
        let object = row.object;
        let kind = object.facts.kind;
        ids.push(object.id.as_bytes().to_vec());
        kinds.push(i16::from(kind.byte()));
        sizes.push(i32::try_from(object.encoding.len()).map_err(|_| corrupt())?);
        content_sizes.push(
            object
                .facts
                .content_size
                .map(|size| i64::try_from(size).map_err(|_| corrupt()))
                .transpose()?,
        );
        levels.push(object.facts.level.map(i16::from));
        change_ids.push(object.change_id.map(|id| id.to_vec()));
        // The stored parents, which lead the edges: the root commit is not one.
        let parents = object
            .edges
            .iter()
            .filter(|edge| edge.expect == Expect::Commit)
            .count();
        parent_counts.push(
            (kind == Kind::Commit)
                .then(|| i32::try_from(parents).map_err(|_| corrupt()))
                .transpose()?,
        );
        edges.push(
            matches!(kind, Kind::ChunkList | Kind::Tree | Kind::Commit)
                .then(|| edge_ids(&object.edges)),
        );
        offsets.push(i32::try_from(row.offset).map_err(|_| corrupt())?);
        complete.push(row.complete);
        generation.push(
            numbered
                .get(&object.id)
                .map(|found| i64::try_from(*found).map_err(|_| corrupt()))
                .transpose()?,
        );
    }
    let inserted = client
        .query(
            "INSERT INTO objects
                 (repo_id, object_id, kind, size, content_size, level, change_id, parent_count,
                  edges, segment_id, segment_offset, complete, retained_until, created_at,
                  generation)
             SELECT $1, new.object_id, new.kind, new.size, new.content_size, new.level,
                    new.change_id, new.parent_count, new.edges, $2, new.segment_offset,
                    new.complete, $3, $4, new.generation
             FROM unnest($5::bytea[], $6::int2[], $7::int4[], $8::int8[], $9::int2[],
                         $10::bytea[], $11::int4[], $12::bytea[], $13::int4[], $14::bool[],
                         $15::int8[])
                  AS new(object_id, kind, size, content_size, level, change_id, parent_count,
                         edges, segment_offset, complete, generation)
             ON CONFLICT DO NOTHING
             RETURNING object_id",
            &[
                &repo.as_i64(),
                &segment.0.as_slice(),
                &until,
                &now,
                &ids,
                &kinds,
                &sizes,
                &content_sizes,
                &levels,
                &change_ids,
                &parent_counts,
                &edges,
                &offsets,
                &complete,
                &generation,
            ],
        )
        .await?;
    inserted.iter().map(|row| object_id(row.get(0))).collect()
}

/// Sets `complete` on `ids`, each of which a walk found whole, and the
/// generation of the commits among them. The flag is never taken back. The
/// parents of each commit are among `ids` or complete.
pub(crate) async fn set_complete(
    client: &impl GenericClient,
    repo: RepoId,
    ids: &[ObjectId],
) -> Result<(), DbError> {
    if ids.is_empty() {
        return Ok(());
    }
    let repo = repo.as_i64();
    let commit = i16::from(Kind::Commit.byte());
    // Locked in id order first: an `UPDATE` alone takes no order.
    let locked = client
        .query(
            "SELECT object_id, CASE WHEN kind = $3 THEN
                        substring(edges FROM 1 FOR parent_count * 32)
                    END
             FROM objects
             WHERE repo_id = $1 AND object_id = ANY($2) AND NOT complete
             ORDER BY object_id FOR UPDATE",
            &[&repo, &bytes_of(ids), &commit],
        )
        .await?;
    let mut commits = HashMap::new();
    for row in &locked {
        if let Some(bytes) = row.get::<_, Option<&[u8]>>(1) {
            commits.insert(object_id(row.get(0))?, parents(bytes)?);
        }
    }
    let outside: Vec<ObjectId> = commits
        .values()
        .flatten()
        .filter(|parent| !commits.contains_key(parent))
        .copied()
        .collect();
    let mut below = HashMap::new();
    if !outside.is_empty() {
        let found = client
            .query(
                "SELECT object_id, generation FROM objects
                 WHERE repo_id = $1 AND object_id = ANY($2) AND generation IS NOT NULL",
                &[&repo, &bytes_of(&outside)],
            )
            .await?;
        for row in &found {
            if let Some(found) = generation(row, 1)? {
                below.insert(object_id(row.get(0))?, found);
            }
        }
    }
    // One value for all the rows, by id in hex, and looked up by search: a
    // join with the new values could compare every row with every id.
    let numbered = generations(&commits, &below)
        .iter()
        .map(|(id, generation)| format!("\"{}\":{generation}", id.hex()))
        .collect::<Vec<_>>()
        .join(",");
    client
        .execute(
            "UPDATE objects SET complete = true,
                 generation = ($3::text::jsonb ->> encode(object_id, 'hex'))::bigint
             WHERE repo_id = $1 AND object_id = ANY($2) AND NOT complete",
            &[&repo, &bytes_of(ids), &format!("{{{numbered}}}")],
        )
        .await?;
    Ok(())
}

/// The row of a segment about to be written, of `bytes` bytes.
pub(crate) async fn pending_segment(
    client: &impl GenericClient,
    repo: RepoId,
    segment: SegmentId,
    bytes: usize,
    now: SystemTime,
) -> Result<(), DbError> {
    let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
    client
        .execute(
            "INSERT INTO segments (repo_id, segment_id, state, bytes, live, live_bytes, created_at)
             VALUES ($1, $2, 0, $3, 0, 0, $4)",
            &[&repo.as_i64(), &segment.0.as_slice(), &bytes, &now],
        )
        .await?;
    Ok(())
}

/// Makes a pending segment live, with the rows that name it, or dead at `now`
/// when none does.
pub(crate) async fn settle_segment(
    client: &impl GenericClient,
    repo: RepoId,
    segment: SegmentId,
    live: usize,
    live_bytes: i64,
    now: SystemTime,
) -> Result<(), DbError> {
    let live = i32::try_from(live).unwrap_or(i32::MAX);
    let repo = repo.as_i64();
    // By the key alone: a `state = 0` beside it would have the planner read
    // every pending segment of the repository through their index.
    let state: Option<i16> = client
        .query_opt(
            "SELECT state FROM segments WHERE repo_id = $1 AND segment_id = $2 FOR UPDATE",
            &[&repo, &segment.0.as_slice()],
        )
        .await?
        .map(|row| row.get(0));
    // One that is not pending may be swept, and its bytes with it.
    if state != Some(0) {
        return Err(DbError::Corrupt(
            "a segment lost its pending row".to_owned(),
        ));
    }
    client
        .execute(
            "UPDATE segments SET
                 state = CASE WHEN $3::int4 > 0 THEN 1 ELSE 2 END,
                 live = $3, live_bytes = $4,
                 dead_at = CASE WHEN $3::int4 > 0 THEN NULL ELSE $5::timestamptz END
             WHERE repo_id = $1 AND segment_id = $2",
            &[&repo, &segment.0.as_slice(), &live, &live_bytes, &now],
        )
        .await?;
    Ok(())
}

/// One caller's partial upload of one object.
#[derive(Clone, Copy)]
pub(crate) struct Upload<'a> {
    pub(crate) repo: RepoId,
    pub(crate) token_id: &'a str,
    pub(crate) id: ObjectId,
}

fn unsigned(value: i64) -> Result<u64, DbError> {
    u64::try_from(value).map_err(|_| DbError::Corrupt("a partial upload's size".to_owned()))
}

impl Upload<'_> {
    /// What is held, with its row locked until the transaction ends.
    pub(crate) async fn lock(
        &self,
        client: &impl GenericClient,
    ) -> Result<Option<Partial>, DbError> {
        let row = client
            .query_opt(
                "SELECT size, received FROM partial_uploads
                 WHERE repo_id = $1 AND token_id = $2 AND object_id = $3 FOR UPDATE",
                &[
                    &self.repo.as_i64(),
                    &self.token_id,
                    &self.id.as_bytes().as_slice(),
                ],
            )
            .await?;
        row.map(|row| {
            Ok(Partial {
                size: unsigned(row.get(0))?,
                received: unsigned(row.get(1))?,
            })
        })
        .transpose()
    }

    /// Starts an upload of `size` bytes that holds none; `false` when another
    /// call of this caller started it meanwhile.
    pub(crate) async fn start(
        &self,
        client: &impl GenericClient,
        size: u64,
        until: SystemTime,
    ) -> Result<bool, DbError> {
        let started = client
            .execute(
                "INSERT INTO partial_uploads
                     (repo_id, token_id, object_id, size, received, retained_until)
                 VALUES ($1, $2, $3, $4, 0, $5)
                 ON CONFLICT DO NOTHING",
                &[
                    &self.repo.as_i64(),
                    &self.token_id,
                    &self.id.as_bytes().as_slice(),
                    &i64::try_from(size).unwrap_or(i64::MAX),
                    &until,
                ],
            )
            .await?;
        Ok(started == 1)
    }

    /// Stores the part at `offset`, which is what is held, and keeps the
    /// upload until `until`.
    pub(crate) async fn append(
        &self,
        client: &impl GenericClient,
        offset: u64,
        data: &[u8],
        until: SystemTime,
    ) -> Result<(), DbError> {
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let length = i64::try_from(data.len()).unwrap_or(i64::MAX);
        let (repo, id) = (self.repo.as_i64(), self.id.as_bytes().as_slice());
        client
            .execute(
                "INSERT INTO partial_parts (repo_id, token_id, object_id, part_offset, data)
                 VALUES ($1, $2, $3, $4, $5)",
                &[&repo, &self.token_id, &id, &offset, &data],
            )
            .await?;
        client
            .execute(
                "UPDATE partial_uploads
                 SET received = received + $4, retained_until = GREATEST(retained_until, $5)
                 WHERE repo_id = $1 AND token_id = $2 AND object_id = $3",
                &[&repo, &self.token_id, &id, &length, &until],
            )
            .await?;
        Ok(())
    }

    /// Keeps the upload, if there is one, until `until`.
    pub(crate) async fn extend(
        &self,
        client: &impl GenericClient,
        until: SystemTime,
    ) -> Result<(), DbError> {
        client
            .execute(
                "UPDATE partial_uploads SET retained_until = GREATEST(retained_until, $4)
                 WHERE repo_id = $1 AND token_id = $2 AND object_id = $3",
                &[
                    &self.repo.as_i64(),
                    &self.token_id,
                    &self.id.as_bytes().as_slice(),
                    &until,
                ],
            )
            .await?;
        Ok(())
    }

    /// The bytes held, in order.
    pub(crate) async fn bytes(&self, client: &impl GenericClient) -> Result<Vec<u8>, DbError> {
        let parts = client
            .query(
                "SELECT data FROM partial_parts
                 WHERE repo_id = $1 AND token_id = $2 AND object_id = $3
                 ORDER BY part_offset",
                &[
                    &self.repo.as_i64(),
                    &self.token_id,
                    &self.id.as_bytes().as_slice(),
                ],
            )
            .await?;
        let mut bytes = Vec::new();
        for part in &parts {
            bytes.extend_from_slice(part.get(0));
        }
        Ok(bytes)
    }

    /// Removes the upload and its parts, and answers how many bytes it held.
    pub(crate) async fn delete(&self, client: &impl GenericClient) -> Result<u64, DbError> {
        let row = client
            .query_opt(
                "DELETE FROM partial_uploads
                 WHERE repo_id = $1 AND token_id = $2 AND object_id = $3
                 RETURNING received",
                &[
                    &self.repo.as_i64(),
                    &self.token_id,
                    &self.id.as_bytes().as_slice(),
                ],
            )
            .await?;
        row.map_or(Ok(0), |row| unsigned(row.get(0)))
    }
}
