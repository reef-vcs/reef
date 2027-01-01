//! Every interleaving of the fence (ADR 0129 decision 8), with a database whose
//! standby is promoted while the old primary keeps running. The [`Beat`], the
//! [`Lease`] and [`Held::covers`] are the ones production runs.
//!
//! What is searched, each with a control that breaks it:
//!
//! - only a GET of the record gives a lease, 30 s from when it was *sent*, so
//!   no replica of an old owner holds one 30 s after a takeover's PUT;
//! - nothing read from Postgres is keyed before a commit made after the read,
//!   on the same server, was acknowledged;
//! - with asynchronous replication that is not enough;
//! - an operator who restores an older copy of the record does not stop the
//!   heartbeat, gives no second owner and loses no key.
//!
//! A commit reaches the primary's readers and the standby later, and is
//! acknowledged only once the standby has it. A session that ends while it
//! waits leaves its commit to become visible and never be acknowledged, as
//! Postgres does. A promotion takes what has reached the standby.
//!
//! A tick is 10 s, and everything else happens within one. A server makes one
//! `write_id`, and only which generations are equal, one apart or further is
//! kept, so the states are finite. Lock 3, a second repository, pooled
//! connections, epochs and a process that pauses between its check and its
//! request are not modelled: two sessions may beat at once.
//!
//! The searches under `#[ignore]` are the whole ones, of tens of millions of
//! states; the others are the same with less room.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use super::beat::{Answer, Ask, Beat, Found};
use super::lease::{Held, LEASE, Lease};
use super::record::{DbIdentity, Here, Id, OwnerRecord, Row};

const TICK: Duration = Duration::from_secs(10);
const NOW: Duration = Duration::from_secs(1000);
/// Ticks a lease lasts from when its GET was sent.
const TICKS: u8 = 3;
const _: () = assert!(LEASE.as_secs() == TICK.as_secs() * TICKS as u64);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
enum Server {
    Old,
    New,
}
use Server::{New, Old};

/// A generation, and which server's `write_id` it has.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
struct Mark {
    generation: u8,
    by: Server,
}

const FIRST: Mark = Mark {
    generation: 0,
    by: Old,
};
const STORE: Id = Id([3; 16]);
const OWNER: Id = Id([4; 16]);

fn identity() -> DbIdentity {
    DbIdentity {
        system_identifier: 7,
        database_oid: 7,
        instance: String::new(),
    }
}

fn here() -> Here {
    Here {
        identity: identity(),
        home: String::new(),
    }
}

fn write_id(by: Server) -> Id {
    match by {
        Old => Id([1; 16]),
        New => Id([2; 16]),
    }
}

fn row(mark: Mark) -> Row {
    Row {
        store_id: STORE,
        owner_id: OWNER,
        generation: mark.generation.into(),
        write_id: write_id(mark.by),
        system_identifier: identity().system_identifier,
        database_oid: identity().database_oid,
    }
}

/// What `meta/owner` holds: this database's write, or that of one that took
/// over.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Record {
    Ours(Mark),
    Another,
}

impl Record {
    fn body(self) -> OwnerRecord {
        let (owner_id, database_oid, mark) = match self {
            Self::Ours(mark) => (OWNER, identity().database_oid, mark),
            Self::Another => (Id([5; 16]), 8, FIRST),
        };
        OwnerRecord {
            store_id: STORE,
            owner_id,
            generation: mark.generation.into(),
            write_id: write_id(mark.by),
            identity: DbIdentity {
                database_oid,
                ..identity()
            },
            home: Some(here().home),
            heartbeat_ms: 0,
        }
    }

    fn of(body: &OwnerRecord) -> Self {
        if body.owner_id != OWNER {
            return Self::Another;
        }
        Self::Ours(mark(body))
    }
}

fn mark(record: &OwnerRecord) -> Mark {
    Mark {
        generation: u8::try_from(record.generation).expect("few generations"),
        by: if record.write_id == write_id(Old) {
            Old
        } else {
            New
        },
    }
}

/// An answer to a GET, `age` ticks after it was sent.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Heard {
    record: Record,
    age: u8,
}

/// When a GET was sent that is `age` ticks old.
fn sent(age: u8) -> Duration {
    NOW.saturating_sub(TICK * u32::from(age))
}

/// The real lease of a replica that has heard `heard`.
fn lease(heard: Option<Heard>) -> Lease {
    let mut lease = Lease::default();
    if let Some(Heard { record, age }) = heard {
        lease.hear(Some(record.body()), sent(age));
    }
    lease
}

/// What a request holds that took the record `mark`.
fn held(mark: Mark) -> Held {
    let heard = Heard {
        record: Record::Ours(mark),
        age: 0,
    };
    lease(Some(heard))
        .held(&here(), NOW)
        .expect("a lease just heard")
}

/// The real beat, from the record `over` it read to the commit it asks for on
/// reading the row `from` on `on`, and what that would commit.
fn judged(over: Mark, from: Mark, on: Server) -> Option<(Beat, Mark)> {
    let (mut beat, _) = Beat::start(here(), write_id(on), 0);
    beat.step(Answer::Record(Some(Found {
        record: Record::Ours(over).body(),
        etag: String::new(),
    })));
    match beat.step(Answer::Row(row(from))) {
        Ask::Commit { from: read, record } => {
            assert_eq!(read, row(from), "the commit is conditional on the row");
            Some((beat, mark(&record)))
        }
        Ask::Done(_) => None,
        ask => panic!("no commit before the PUT: {ask:?}"),
    }
}

/// The first operation of the one repository, by the server that made it.
type Op = Server;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Db {
    mark: Mark,
    op: Option<Op>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Commit {
    Fence(Mark),
    Op(Op),
    /// The ledger's after a read: it changes nothing that is read.
    Ack,
}

/// Who waits for a commit's acknowledgement.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Waiter {
    Beat(usize),
    Request,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Entry {
    commit: Commit,
    visible: bool,
    waiter: Option<Waiter>,
}

/// The old primary, which is the only one until the promotion.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct Primary {
    base: Db,
    tail: Vec<Entry>,
    /// How much of `tail` the standby has.
    replicated: usize,
}

fn apply(db: &mut Db, commit: Commit) {
    match commit {
        Commit::Fence(mark) => db.mark = mark,
        Commit::Op(op) => db.op = Some(op),
        Commit::Ack => {}
    }
}

impl Primary {
    fn shows(&self) -> Db {
        let mut db = self.base;
        for entry in self.tail.iter().filter(|e| e.visible) {
            apply(&mut db, entry.commit);
        }
        db
    }

    fn on_standby(&self) -> Db {
        let mut db = self.base;
        for entry in &self.tail[..self.replicated] {
            apply(&mut db, entry.commit);
        }
        db
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Get {
    age: u8,
    answer: Option<Record>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Beating {
    /// The record was read.
    Read(Mark),
    /// The commit [`judged`] said, from the row `from`, waits on `on`.
    Waits { on: Server, over: Mark, from: Mark },
    /// The PUT is ready.
    Puts { over: Mark, put: Mark },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Request {
    /// It took the record last heard, and is about to read.
    Sent(Mark),
    /// It read this operation, and waits for the commit after the read.
    Waits(Op),
    /// It may key this operation.
    Keys(Op),
    /// It waits for the commit of an operation of its own.
    Writes,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct World {
    old: Primary,
    new: Option<Db>,
    record: Record,
    /// PUTs whose senders gave up: over which record, and what.
    orphans: BTreeSet<(Mark, Mark)>,
    /// A copy of the record an operator has made and may put back, once.
    copy: Option<Mark>,
    restored: bool,
    beats: [Option<Beating>; 2],
    /// The lease, GET and request are of one replica, whose beats are the
    /// first of `beats`.
    lease: Option<Heard>,
    get: Option<Get>,
    request: Option<Request>,
    /// What the ledger holds at the repository's first position.
    key: Option<Op>,
    /// Ticks since the takeover's PUT.
    taken: u8,
}

#[derive(Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is one rule, or one fault"
)]
struct Config {
    /// The old primary acknowledges only what the standby has.
    synchronous: bool,
    /// The commit after the read, before the key.
    ack: bool,
    /// A row must cover the record the request held.
    covers: bool,
    /// A lease is dated from its GET's answer, not from when it was sent.
    dated_late: bool,
    /// Another database may take over.
    takeover: bool,
    /// An operator may restore an older copy of the record.
    restores: bool,
    /// Follows requests, without the clock: no lease runs out, which only
    /// allows them more.
    operations: bool,
    /// Follows the replica's lease: its GETs, its restarts and the clock.
    /// No beat depends on one.
    leases: bool,
    /// How many sessions beat.
    beats: usize,
    /// Commits of the old primary that may be in flight.
    tail: usize,
    /// PUTs given up that may still land: any beyond these never does. A row
    /// further ahead than one makes a later generation at every beat, so
    /// without a bound they have none.
    orphans: usize,
}

const RULES: Config = Config {
    synchronous: true,
    ack: true,
    covers: true,
    dated_late: false,
    takeover: false,
    restores: false,
    operations: true,
    leases: true,
    beats: 1,
    tail: 3,
    orphans: 2,
};

type Moves = Vec<(String, World)>;

impl World {
    fn start() -> Self {
        Self {
            old: Primary {
                base: Db {
                    mark: FIRST,
                    op: None,
                },
                tail: Vec::new(),
                replicated: 0,
            },
            new: None,
            record: Record::Ours(FIRST),
            orphans: BTreeSet::new(),
            copy: None,
            restored: false,
            beats: [None; 2],
            lease: None,
            get: None,
            request: None,
            key: None,
            taken: 0,
        }
    }

    /// Whether the replica has a lease.
    fn valid(&self) -> bool {
        lease(self.lease).held(&here(), NOW).is_some()
    }

    /// The replica hears `record`, from a GET sent `age` ticks ago.
    fn hear(&mut self, record: Record, age: u8) {
        let mut after = lease(self.lease);
        after.hear(Some(record.body()), sent(age));
        self.lease = after.heard().and_then(|(body, sent)| {
            let ago = NOW.saturating_sub(sent).as_secs();
            let age = u8::try_from(ago / TICK.as_secs()).ok()?;
            Some(Heard {
                record: Record::of(body?),
                age,
            })
            .filter(|heard| heard.age < TICKS)
        });
    }

    fn row(&self, on: Server) -> Option<Db> {
        match on {
            Old => Some(self.old.shows()),
            New => self.new,
        }
    }

    /// Sends a commit to `on`; false when the old primary has no room for it,
    /// or the row it writes is locked.
    fn commit(&mut self, config: Config, on: Server, commit: Commit, waiter: Waiter) -> bool {
        if on == New {
            // The new primary has no standby to wait for.
            apply(self.new.as_mut().expect("promoted"), commit);
            self.acknowledged(waiter);
            return true;
        }
        let tail = &self.old.tail;
        let locked = match commit {
            Commit::Fence(_) => tail
                .iter()
                .any(|e| !e.visible && matches!(e.commit, Commit::Fence(_))),
            Commit::Op(_) => tail.iter().any(|e| matches!(e.commit, Commit::Op(_))),
            Commit::Ack => false,
        };
        if locked || tail.len() >= config.tail {
            return false;
        }
        self.old.tail.push(Entry {
            commit,
            visible: false,
            waiter: Some(waiter),
        });
        true
    }

    fn acknowledged(&mut self, waiter: Waiter) {
        match waiter {
            Waiter::Beat(r) => {
                let Some(Beating::Waits { on, over, from }) = self.beats[r] else {
                    return;
                };
                let (mut beat, _) = judged(over, from, on).expect("it asked to commit");
                self.beats[r] = match beat.step(Answer::Committed(true)) {
                    Ask::Put { record, .. } => Some(Beating::Puts {
                        over,
                        put: mark(&record),
                    }),
                    _ => None,
                };
            }
            Waiter::Request => {
                self.request = match self.request {
                    Some(Request::Waits(op)) => Some(Request::Keys(op)),
                    // Its caller is answered; showing it is another request.
                    _ => None,
                };
            }
        }
    }

    /// The waiter's session ends: its commit, if it still waits, becomes
    /// visible sometime and is never acknowledged.
    fn hang_up(&mut self, waiter: Waiter) {
        let waiting = self.old.tail.iter_mut();
        for entry in waiting.filter(|e| e.waiter == Some(waiter)) {
            entry.waiter = None;
        }
    }

    fn give_up(&mut self, config: Config, r: usize) {
        if let Some(Beating::Puts { over, put }) = self.beats[r].take()
            && self.orphans.len() < config.orphans
        {
            self.orphans.insert((over, put));
        }
        self.hang_up(Waiter::Beat(r));
    }

    /// A PUT over `over` is judged by its `ETag`; whether it landed.
    fn put(&mut self, over: Mark, put: Mark) -> bool {
        let lands = self.record == Record::Ours(over);
        if lands {
            self.record = Record::Ours(put);
        }
        lands
    }

    fn each_generation(&mut self, f: &mut impl FnMut(&mut u8)) {
        let mut mark = |m: &mut Mark| f(&mut m.generation);
        mark(&mut self.old.base.mark);
        for entry in &mut self.old.tail {
            if let Commit::Fence(m) = &mut entry.commit {
                mark(m);
            }
        }
        self.new.iter_mut().for_each(|d| mark(&mut d.mark));
        if let Record::Ours(m) = &mut self.record {
            mark(m);
        }
        self.orphans = std::mem::take(&mut self.orphans)
            .into_iter()
            .map(|(mut over, mut put)| {
                mark(&mut over);
                mark(&mut put);
                (over, put)
            })
            .collect();
        self.copy.iter_mut().for_each(&mut mark);
        for beat in self.beats.iter_mut().flatten() {
            match beat {
                Beating::Read(m) => mark(m),
                Beating::Waits { over, from: m, .. } | Beating::Puts { over, put: m } => {
                    mark(over);
                    mark(m);
                }
            }
        }
        if let Some(Heard {
            record: Record::Ours(m),
            ..
        }) = &mut self.lease
        {
            mark(m);
        }
        if let Some(Get {
            answer: Some(Record::Ours(m)),
            ..
        }) = &mut self.get
        {
            mark(m);
        }
        if let Some(Request::Sent(m)) = &mut self.request {
            mark(m);
        }
    }

    fn canonical(mut self) -> Self {
        // A commit that is visible, on the standby and waited for by nobody is
        // only the row it left.
        while let Some(first) = self.old.tail.first().copied() {
            if self.old.replicated == 0 || !first.visible || first.waiter.is_some() {
                break;
            }
            apply(&mut self.old.base, first.commit);
            self.old.tail.remove(0);
            self.old.replicated -= 1;
        }
        // An orphan whose `ETag` is gone, and cannot come back, never lands.
        let (record, copy) = (self.record, self.copy);
        self.orphans
            .retain(|(over, _)| record == Record::Ours(*over) || copy == Some(*over));
        let mut found = BTreeSet::new();
        self.each_generation(&mut |g| {
            found.insert(*g);
        });
        let mut to = BTreeMap::new();
        let mut last: Option<(u8, u8)> = None;
        for from in found {
            let at = last.map_or(0, |(low, at)| at + (from - low).min(2));
            last = Some((from, at));
            to.insert(from, at);
        }
        self.each_generation(&mut |g| *g = to[g]);
        self
    }
}

fn beat_moves(config: Config, world: &World, r: usize, out: &mut Moves) {
    let who = ["A", "B"][r];
    let mut push = |what: String, next: World| out.push((format!("{who} {what}"), next));
    let Some(beat) = world.beats[r] else {
        if let Record::Ours(mark) = world.record {
            let mut next = world.clone();
            next.beats[r] = Some(Beating::Read(mark));
            // The beat's read of the record renews its replica's lease too.
            if r == 0 && config.leases {
                next.hear(world.record, 0);
            }
            push("starts a beat and reads the record".into(), next);
        }
        return;
    };
    let mut next = world.clone();
    next.give_up(config, r);
    push("gives up its beat".into(), next);
    match beat {
        Beating::Read(over) => {
            for on in [Old, New] {
                let Some(db) = world.row(on) else { continue };
                let Some((_, commit)) = judged(over, db.mark, on) else {
                    continue;
                };
                let mut next = world.clone();
                next.beats[r] = Some(Beating::Waits {
                    on,
                    over,
                    from: db.mark,
                });
                if next.commit(config, on, Commit::Fence(commit), Waiter::Beat(r)) {
                    push(
                        format!("reads the row on {on:?} and commits {commit:?}"),
                        next,
                    );
                }
            }
        }
        Beating::Puts { over, put } => {
            let mut next = world.clone();
            let how = if next.put(over, put) {
                "lands"
            } else {
                "gets 412"
            };
            next.beats[r] = None;
            push(format!("PUT of {put:?} {how}"), next);
        }
        Beating::Waits { .. } => {}
    }
}

fn request_moves(config: Config, world: &World, out: &mut Moves) {
    let mut push = |what: String, next: World| out.push((format!("A's request {what}"), next));
    let Some(request) = world.request else {
        if let Some(Heard {
            record: Record::Ours(mark),
            ..
        }) = world.lease.filter(|_| world.valid())
        {
            let mut next = world.clone();
            next.request = Some(Request::Sent(mark));
            push("starts".into(), next);
        }
        return;
    };
    let mut next = world.clone();
    next.hang_up(Waiter::Request);
    next.request = None;
    push("ends".into(), next);
    match request {
        Request::Sent(taken) => {
            for on in [Old, New] {
                let Some(db) = world.row(on) else { continue };
                if config.covers && !held(taken).covers(&row(db.mark)) {
                    continue;
                }
                let mut next = world.clone();
                match db.op {
                    Some(op) if config.ack => {
                        next.request = Some(Request::Waits(op));
                        if next.commit(config, on, Commit::Ack, Waiter::Request) {
                            push(
                                format!("reads {op:?}'s operation on {on:?} and commits"),
                                next,
                            );
                        }
                    }
                    Some(op) => {
                        next.request = Some(Request::Keys(op));
                        push(format!("reads {op:?}'s operation on {on:?}"), next);
                    }
                    None => {
                        next.request = Some(Request::Writes);
                        if next.commit(config, on, Commit::Op(on), Waiter::Request) {
                            push(format!("commits an operation on {on:?}"), next);
                        }
                    }
                }
            }
        }
        Request::Keys(op) => {
            // `still` asks only for a lease under the same owner, which every
            // record of this database names.
            if lease(world.lease).still(&held(FIRST), &here(), NOW) {
                let mut next = world.clone();
                next.key = next.key.or(Some(op));
                next.request = None;
                push(format!("keys {op:?}'s operation"), next);
            }
        }
        Request::Waits(_) | Request::Writes => {}
    }
}

fn get_moves(config: Config, world: &World, out: &mut Moves) {
    let mut next = world.clone();
    let what = match world.get {
        None => {
            next.get = Some(Get {
                age: 0,
                answer: None,
            });
            "A sends a GET"
        }
        Some(Get { age, answer: None }) => {
            next.get = Some(Get {
                age,
                answer: Some(world.record),
            });
            "the bucket answers A's GET"
        }
        Some(Get {
            age,
            answer: Some(record),
        }) => {
            next.hear(record, if config.dated_late { 0 } else { age });
            next.get = None;
            "A hears its GET"
        }
    };
    out.push((what.into(), next));
    if world.get.is_some() {
        let lost = World {
            get: None,
            ..world.clone()
        };
        out.push(("A's GET is lost".into(), lost));
    }
}

const RESTORES_THE_RECORD: &str = "an operator restores the record";

fn operator_moves(world: &World, out: &mut Moves) {
    let Record::Ours(current) = world.record else {
        return;
    };
    let mut next = world.clone();
    match world.copy {
        None if !world.restored => {
            next.copy = Some(current);
            out.push(("an operator copies the record".into(), next));
        }
        Some(older) if older != current => {
            next.record = Record::Ours(older);
            next.copy = None;
            next.restored = true;
            out.push((RESTORES_THE_RECORD.into(), next));
        }
        _ => {}
    }
}

fn moves(config: Config, world: &World, out: &mut Moves) {
    for r in 0..config.beats {
        beat_moves(config, world, r, out);
    }
    if config.operations {
        request_moves(config, world, out);
    }
    if config.leases {
        lease_moves(config, world, out);
    }
    if config.restores {
        operator_moves(world, out);
    }

    for (over, put) in &world.orphans {
        let mut next = world.clone();
        next.put(*over, *put);
        next.orphans.remove(&(*over, *put));
        out.push((format!("an abandoned PUT of {put:?} lands"), next));
    }
    // The old primary's log.
    for (at, entry) in world.old.tail.iter().enumerate() {
        let durable = at < world.old.replicated || !config.synchronous;
        if !entry.visible && (durable || entry.waiter.is_none()) {
            let mut next = world.clone();
            next.old.tail[at].visible = true;
            out.push((format!("{:?} becomes visible on Old", entry.commit), next));
        }
        if let (true, true, Some(waiter)) = (entry.visible, durable, entry.waiter) {
            let mut next = world.clone();
            next.old.tail[at].waiter = None;
            next.acknowledged(waiter);
            out.push((format!("Old acknowledges {:?}", entry.commit), next));
        }
    }
    if world.new.is_none() {
        if world.old.replicated < world.old.tail.len() {
            let mut next = world.clone();
            next.old.replicated += 1;
            out.push(("a commit reaches the standby".into(), next));
        }
        let mut next = world.clone();
        next.new = Some(world.old.on_standby());
        out.push(("the standby is promoted".into(), next));
    }
}

fn lease_moves(config: Config, world: &World, out: &mut Moves) {
    get_moves(config, world, out);
    let mut next = world.clone();
    next.hang_up(Waiter::Request);
    next.lease = None;
    next.get = None;
    next.request = None;
    out.push(("A restarts".into(), next));
    if !config.operations {
        clock_moves(config, world, out);
    }
}

fn clock_moves(config: Config, world: &World, out: &mut Moves) {
    let mut next = world.clone();
    if let Some(heard) = &mut next.lease {
        heard.age += 1;
    }
    next.lease = next.lease.filter(|heard| heard.age < TICKS);
    // A GET older than a lease is as good as one a lease old.
    if let Some(get) = &mut next.get {
        get.age = (get.age + 1).min(TICKS);
    }
    if world.record == Record::Another {
        next.taken = (next.taken + 1).min(TICKS + 1);
    }
    out.push(("10 s pass".into(), next));
    if config.takeover && world.record != Record::Another {
        let taken = World {
            record: Record::Another,
            ..world.clone()
        };
        out.push(("another database takes over".into(), taken));
    }
}

struct Search {
    states: Vec<World>,
    /// How each state was first reached.
    parents: Vec<(u32, String)>,
    edges: Vec<(u32, u32)>,
    /// Whether a move from the state writes the record, an operator's aside.
    lands: Vec<bool>,
    found: Option<usize>,
}

/// Breadth first from the start, until a state is `bad` or there are no more.
fn search(config: Config, bad: impl Fn(&World) -> bool) -> Search {
    let start = World::start().canonical();
    let mut ids = HashMap::from([(start.clone(), 0_u32)]);
    let mut search = Search {
        states: vec![start],
        parents: vec![(0, String::new())],
        edges: Vec::new(),
        lands: Vec::new(),
        found: None,
    };
    let mut out = Vec::new();
    let mut head = 0;
    while head < search.states.len() {
        assert!(search.states.len() < 60_000_000, "the model is not finite");
        let world = search.states[head].clone();
        if bad(&world) {
            search.found = Some(head);
            break;
        }
        moves(config, &world, &mut out);
        search.lands.push(
            out.iter()
                .any(|(what, next)| next.record != world.record && what != RESTORES_THE_RECORD),
        );
        let from = u32::try_from(head).expect("few states");
        for (what, next) in out.drain(..) {
            let to = *ids.entry(next.canonical()).or_insert_with_key(|next| {
                search.states.push(next.clone());
                search.parents.push((from, what));
                u32::try_from(search.states.len() - 1).expect("few states")
            });
            search.edges.push((from, to));
        }
        head += 1;
    }
    println!("{} states", search.states.len());
    search
}

impl Search {
    fn trace(&self, mut at: usize) -> String {
        let mut steps = Vec::new();
        while at != 0 {
            steps.push(self.parents[at].1.clone());
            at = self.parents[at].0 as usize;
        }
        steps.reverse();
        steps.join("\n")
    }

    fn holds(&self) {
        if let Some(at) = self.found {
            panic!("found:\n{}", self.trace(at));
        }
    }

    /// For a control: its failure is found.
    fn breaks(&self) {
        let at = self.found.expect("the control finds its failure");
        println!("{}", self.trace(at));
    }

    /// Fails on a state from which the record is never written again. Only for
    /// a search without takeovers.
    fn no_lockout(&self) {
        let mut back = vec![Vec::new(); self.states.len()];
        for (from, to) in &self.edges {
            back[*to as usize].push(*from);
        }
        let mut reaches = self.lands.clone();
        let mut todo: Vec<usize> = (0..reaches.len()).filter(|i| reaches[*i]).collect();
        while let Some(at) = todo.pop() {
            for from in &back[at] {
                if !std::mem::replace(&mut reaches[*from as usize], true) {
                    todo.push(*from as usize);
                }
            }
        }
        if let Some(at) = reaches.iter().position(|reaches| !reaches) {
            panic!("locked out:\n{}", self.trace(at));
        }
    }
}

/// The old owner's replica may still act `ticks` after the takeover's PUT.
fn acts_after(ticks: u8) -> impl Fn(&World) -> bool {
    move |w| w.record == Record::Another && w.taken >= ticks && w.valid()
}

/// The ledger holds a position that the surviving database does not have as it
/// is there.
fn keyed_what_was_lost(w: &World) -> bool {
    matches!((w.key, w.new), (Some(op), Some(new)) if new.op != Some(op))
}

const LEASES: Config = Config {
    takeover: true,
    operations: false,
    ..RULES
};

/// No replica of the old owner has a lease 30 s after a takeover's PUT, though
/// one may at 20 s, so the bound is tight.
fn leases_end_with_the_takeover(config: Config) {
    let early = search(config, acts_after(TICKS - 1));
    assert!(early.found.is_some(), "no lease runs 20 s after the PUT");
    search(config, acts_after(TICKS)).holds();
}

#[test]
fn a_lease_ends_30_s_after_a_takeovers_put() {
    leases_end_with_the_takeover(LEASES);
}

#[test]
#[ignore = "two sessions beat: tens of millions of states, run in a release build"]
fn a_lease_ends_30_s_after_a_takeovers_put_with_two_beating() {
    for synchronous in [true, false] {
        // One commit in flight: with more, two sessions that each commit
        // past the other's row have too many states to search them all.
        leases_end_with_the_takeover(Config {
            synchronous,
            beats: 2,
            tail: 1,
            ..LEASES
        });
    }
}

/// With synchronous replication the promoted standby has every position the
/// ledger holds, and the heartbeat is never stuck.
fn the_survivor_has_every_key(config: Config) {
    let search = search(config, keyed_what_was_lost);
    search.holds();
    for op in [Old, New] {
        assert!(search.states.iter().any(|w| w.key == Some(op)), "{op:?}");
    }
    search.no_lockout();
}

#[test]
fn a_promoted_standby_has_every_position_the_ledger_holds() {
    the_survivor_has_every_key(Config { tail: 2, ..RULES });
}

#[test]
#[ignore = "millions of states, run in a release build"]
fn a_promoted_standby_has_every_position_the_ledger_holds_in_the_whole_model() {
    the_survivor_has_every_key(RULES);
    // Refusing a row that does not cover the record is for liveness here: the
    // commit after the read is what keeps the ledger right.
    let uncovered = Config {
        covers: false,
        ..RULES
    };
    search(uncovered, keyed_what_was_lost).holds();
}

const RESTORES: Config = Config {
    restores: true,
    operations: false,
    leases: false,
    tail: 2,
    ..RULES
};

/// An operator who restores an older record does not stop the heartbeat for
/// good.
#[test]
fn a_restored_record_is_written_again() {
    let search = search(RESTORES, |_| false);
    assert!(search.states.iter().any(|w| w.restored));
    search.no_lockout();
}

#[test]
#[ignore = "two sessions beat: tens of millions of states, run in a release build"]
fn a_restored_record_is_written_again_with_two_beating() {
    search(
        Config {
            beats: 2,
            ..RESTORES
        },
        |_| false,
    )
    .no_lockout();
}

/// A restored record names this database still, so it gives a lease and
/// covers more rows. Neither bound depends on which copy it is.
#[test]
#[ignore = "millions of states, run in a release build"]
fn a_restored_record_gives_no_second_owner_and_loses_no_key() {
    leases_end_with_the_takeover(Config {
        restores: true,
        ..LEASES
    });
    the_survivor_has_every_key(Config {
        restores: true,
        tail: 1,
        ..RULES
    });
}

/// A control: a lease dated from the answer outlives the takeover's bound.
#[test]
fn dating_a_lease_from_the_answer_gives_two_owners() {
    let config = Config {
        dated_late: true,
        ..LEASES
    };
    search(config, acts_after(TICKS)).breaks();
}

/// A control: without the commit after the read, an operation the old primary
/// never acknowledged is keyed.
#[test]
fn without_the_commit_after_the_read_a_lost_operation_is_keyed() {
    let config = Config {
        ack: false,
        ..RULES
    };
    search(config, keyed_what_was_lost).breaks();
}

/// What remains, and why an operator stops the old primary first: with
/// asynchronous replication its acknowledgement says nothing of the standby.
#[test]
fn with_asynchronous_replication_a_lost_operation_is_keyed() {
    let config = Config {
        synchronous: false,
        ..RULES
    };
    search(config, keyed_what_was_lost).breaks();
}
