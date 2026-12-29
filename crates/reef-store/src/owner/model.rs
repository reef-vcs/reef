//! Every interleaving of the heartbeat: the [`Beat`] and [`Ownership`] that
//! run in production, against one record in a bucket, with whatever can go
//! wrong between them.
//!
//! - A statement's commit may hang and become visible at any later time, or
//!   never. It holds the row meanwhile.
//! - A PUT may land after its caller gave up, at any later time.
//! - A beat may end at any point, any number of times: a lost lock session, a
//!   failed request or a timeout. Statements run on the lock session, so a
//!   beat that lost it can only have a PUT still in flight.
//! - A replica may stall, sleep or restart at any point.
//! - A standby may be promoted while the old primary keeps running: the old
//!   one receives no more commits and still answers reads, and any read may
//!   come from either.
//! - A second database takes over once it has seen the record unchanged for
//!   60 s, or a copy of the database runs beside it with the same identity.
//!
//! Time moves in ticks of 10 s, and everything else happens within one. Ages
//! replace times, and generations and write ids are renumbered, so the states
//! are finite and no number of beats bounds the search. The search of a copy
//! lets no time pass, so no validity expires in it, and what it finds
//! unreachable stays so with time.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, SystemTime};

use super::beat::{Answer, Ask, Beat, Found};
use super::record::{DbIdentity, Id, OwnerRecord, Pending, Row, Visit};
use super::{Ownership, Reading, Server, VALIDITY};

const NOW: Duration = Duration::from_secs(1000);
const TICK: Duration = Duration::from_secs(10);
/// Ticks without a change of the record before a takeover: 60 s.
const WATCH: u8 = 6;
const OWNER: Id = Id([1; 16]);
const OTHER: Id = Id([2; 16]);
const STORE: Id = Id([3; 16]);
/// The server that runs the database at first.
const FIRST: Server = Server(SystemTime::UNIX_EPOCH);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// [`Ownership::observe`].
    ClearAt,
    /// An advance is dated to the previous observation.
    PreviousObservation,
    /// [`Ownership::observe`] told that every read came from one server.
    AnyServer,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Second {
    /// Another database takes the record over; two replicas run on the first.
    Takeover,
    /// A copy with the same identity runs beside the first, one replica each.
    /// `switched` says the copy's replica saw the database before the copy.
    Copy { switched: bool },
}

#[derive(Clone, Copy)]
struct Config {
    rule: Rule,
    second: Second,
    /// Session timeouts that keep a stalled replica from sending step 4 late,
    /// and a rewrite of the record before a lost step 4 is finished.
    prompt_and_rewrite: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Write {
    Prepare(Pending),
    Finish(Pending),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Database {
    generation: u64,
    pending: Option<Pending>,
    /// A commit that has not become visible.
    hung: Option<Write>,
}

impl Database {
    fn apply(&mut self, write: Write) {
        match write {
            Write::Prepare(pair) => self.pending = Some(pair),
            Write::Finish(pair) => {
                self.generation = pair.generation;
                self.pending = None;
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Running {
    beat: Beat,
    ask: Ask,
    /// Whether this beat has written the record.
    wrote: bool,
}

#[derive(Clone, Default, PartialEq, Eq, Hash)]
struct Replica {
    /// A beat in progress, which holds its database's lock 3.
    running: Option<Running>,
    seen: Ownership,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct World {
    databases: [Option<Database>; 2],
    /// The primary whose standby was promoted to be `databases[0]`.
    old_primary: Option<Database>,
    replicas: [Replica; 2],
    record: OwnerRecord,
    /// PUTs whose callers gave up, still able to land, and whose they are.
    orphans: Vec<(usize, OwnerRecord)>,
    /// Ticks since the record changed.
    quiet: u8,
    /// The generation both databases held, or had pending, when the copy was
    /// made, and whether each has since landed a PUT past it.
    shared: Option<u64>,
    alone: [bool; 2],
}

fn identity() -> DbIdentity {
    DbIdentity {
        system_identifier: 7,
        database_oid: 7,
        instance: String::new(),
    }
}

impl Config {
    fn home(self, replica: usize) -> usize {
        match self.second {
            Second::Takeover => 0,
            Second::Copy { .. } => replica,
        }
    }

    /// The replicas whose validity is followed. The two of one database are
    /// alike, so one stands for both.
    fn watched(self, replica: usize) -> bool {
        replica == 0 || matches!(self.second, Second::Copy { .. })
    }

    fn start() -> World {
        World {
            databases: [
                Some(Database {
                    generation: 2,
                    pending: None,
                    hung: None,
                }),
                None,
            ],
            old_primary: None,
            replicas: Default::default(),
            record: OwnerRecord {
                store_id: STORE,
                owner_id: OWNER,
                generation: 2,
                write_id: Id([0; 16]),
                identity: identity(),
                heartbeat_ms: 0,
            },
            orphans: Vec::new(),
            quiet: 0,
            shared: None,
            alone: [false; 2],
        }
    }

    /// Replica `replica` reads `generation` and `pending` from `server`.
    fn observe(
        self,
        world: &mut World,
        replica: usize,
        server: Server,
        generation: u64,
        pending: bool,
    ) {
        if !self.watched(replica) {
            return;
        }
        let seen = &mut world.replicas[replica].seen;
        let read = |server| Reading {
            server,
            generation,
            pending,
        };
        match self.rule {
            Rule::ClearAt => seen.observe(read(server), NOW),
            Rule::AnyServer => seen.observe(read(FIRST), NOW),
            Rule::PreviousObservation => {
                if seen.generation.is_some_and(|last| generation > last) {
                    seen.valid_until = seen.clear_at.map(|at| at + VALIDITY);
                }
                seen.generation = seen.generation.max(Some(generation));
                seen.clear_at = Some(NOW);
            }
        }
    }
}

/// The record changed: every `ETag` read before is stale, and a PUT in
/// flight under one can no longer land.
struct Stale;

impl Visit for Stale {
    fn generation(&mut self, _: &mut u64) {}
    fn write_id(&mut self, _: &mut Id) {}
    fn etag(&mut self, etag: &mut String) {
        "stale".clone_into(etag);
    }
}

/// The server that runs the databases the replicas write: once a standby is
/// promoted, another than [`FIRST`].
fn writable(world: &World) -> Server {
    match world.old_primary {
        Some(_) => Server(SystemTime::UNIX_EPOCH + TICK),
        None => FIRST,
    }
}

#[derive(Default)]
struct Generations(BTreeSet<u64>);

impl Visit for Generations {
    fn generation(&mut self, generation: &mut u64) {
        self.0.insert(*generation);
    }
    fn write_id(&mut self, _: &mut Id) {}
    fn etag(&mut self, _: &mut String) {}
}

struct Closed(BTreeMap<u64, u64>);

impl Visit for Closed {
    fn generation(&mut self, generation: &mut u64) {
        *generation = self.0[generation];
    }
    fn write_id(&mut self, _: &mut Id) {}
    fn etag(&mut self, _: &mut String) {}
}

struct Up(u64);

impl Visit for Up {
    fn generation(&mut self, generation: &mut u64) {
        *generation += self.0;
    }
    fn write_id(&mut self, _: &mut Id) {}
    fn etag(&mut self, _: &mut String) {}
}

#[derive(Default)]
struct Lowest(Option<u64>);

impl Visit for Lowest {
    fn generation(&mut self, generation: &mut u64) {
        self.0 = Some(self.0.map_or(*generation, |low| low.min(*generation)));
    }
    fn write_id(&mut self, _: &mut Id) {}
    fn etag(&mut self, _: &mut String) {}
}

struct Renumber {
    down: u64,
    ids: Vec<Id>,
}

impl Visit for Renumber {
    fn generation(&mut self, generation: &mut u64) {
        *generation -= self.down;
    }
    fn write_id(&mut self, write_id: &mut Id) {
        let at = self.ids.iter().position(|id| id == write_id);
        let at = at.unwrap_or_else(|| {
            self.ids.push(*write_id);
            self.ids.len() - 1
        });
        *write_id = Id([u8::try_from(at).expect("few ids at once"); 16]);
    }
    fn etag(&mut self, _: &mut String) {}
}

impl World {
    fn visit(&mut self, visit: &mut impl Visit) {
        visit.record(&mut self.record);
        let old = self.old_primary.iter_mut();
        for database in self.databases.iter_mut().flatten().chain(old) {
            visit.generation(&mut database.generation);
            database.pending.iter_mut().for_each(|p| visit.pending(p));
            if let Some(Write::Prepare(pair) | Write::Finish(pair)) = &mut database.hung {
                visit.pending(pair);
            }
        }
        for running in self.replicas.iter_mut().filter_map(|r| r.running.as_mut()) {
            running.beat.visit(visit);
            running.ask.visit(visit);
        }
        self.orphans.iter_mut().for_each(|(_, r)| visit.record(r));
        self.shared.iter_mut().for_each(|g| visit.generation(g));
    }

    /// The record only moves forward, so a database two generations behind it
    /// never writes it again, however far behind it falls. Its own numbers,
    /// and its replica's, move up together to keep the gap at two. Only a
    /// copy falls that far behind, and then each database has one replica.
    fn catch_up(&mut self) {
        for (d, database) in self.databases.iter_mut().enumerate() {
            let Some(database) = database else { continue };
            let Some(behind) = self.record.generation.checked_sub(database.generation + 2) else {
                continue;
            };
            if behind == 0 {
                continue;
            }
            let mut up = Up(behind);
            up.generation(&mut database.generation);
            database.pending.iter_mut().for_each(|p| up.pending(p));
            if let Some(Write::Prepare(pair) | Write::Finish(pair)) = &mut database.hung {
                up.pending(pair);
            }
            let replica = &mut self.replicas[d];
            if let Some(running) = &mut replica.running {
                running.beat.visit(&mut up);
                running.ask.visit(&mut up);
            }
            replica.seen.generation = replica.seen.generation.map(|g| g + behind);
        }
    }

    /// Only the order of generations, and which follows which, decides
    /// anything, so a gap wider than two is as good as two. The old primary
    /// stays where it is while the record goes on.
    fn close_gaps(&mut self) {
        let mut found = Generations::default();
        self.visit(&mut found);
        let seen = self.replicas.iter().filter_map(|r| r.seen.generation);
        found.0.extend(seen);
        let mut last = None;
        let closed = found.0.into_iter().map(|from| {
            let to = last.map_or(from, |(low, at): (u64, u64)| at + (from - low).min(2));
            last = Some((from, to));
            (from, to)
        });
        let mut closed = Closed(closed.collect());
        self.visit(&mut closed);
        for replica in &mut self.replicas {
            replica.seen.generation = replica.seen.generation.map(|g| closed.0[&g]);
        }
    }

    fn canonical(mut self) -> Self {
        self.catch_up();
        if self.old_primary.is_some() {
            self.close_gaps();
        }
        // Only whether a landing is past it matters, and every later one is
        // once the record is.
        let past = self.record.generation - 1;
        self.shared = self.shared.map(|shared| shared.max(past));
        let mut lowest = Lowest::default();
        self.visit(&mut lowest);
        let lowest = lowest.0.expect("the record has a generation");
        // Two below the lowest is kept free for a replica that is behind.
        let down = lowest - 2;
        for replica in &mut self.replicas {
            let generation = &mut replica.seen.generation;
            *generation = generation.map(|g| g.max(lowest - 1) - down);
        }
        self.visit(&mut Renumber {
            down,
            ids: Vec::new(),
        });
        self
    }

    /// Lands a PUT of database `by`.
    fn write_record(&mut self, by: usize, record: OwnerRecord) {
        if self.shared.is_some_and(|shared| record.generation > shared) {
            self.alone[by] = true;
        }
        self.record = record;
        self.quiet = 0;
        self.orphans.clear();
        for running in self.replicas.iter_mut().filter_map(|r| r.running.as_mut()) {
            running.beat.visit(&mut Stale);
            running.ask.visit(&mut Stale);
        }
    }

    fn tick(&mut self) {
        self.quiet = (self.quiet + 1).min(WATCH);
        for replica in &mut self.replicas {
            let seen = &mut replica.seen;
            // Older than `VALIDITY` gives no validity, as none does.
            seen.clear_at = seen
                .clear_at
                .and_then(|at| at.checked_sub(TICK))
                .filter(|at| *at + VALIDITY > NOW);
            seen.valid_until = seen
                .valid_until
                .and_then(|until| until.checked_sub(TICK))
                .filter(|until| *until > NOW);
        }
    }

    /// Ends a replica's beat, which leaves a PUT it may have sent in flight.
    fn give_up(&mut self, config: Config, replica: usize) {
        let home = config.home(replica);
        if let Some(Running {
            ask: Ask::Put { record, etag },
            ..
        }) = self.replicas[replica].running.take()
            && etag == "current"
            && !self.orphans.iter().any(|(_, r)| *r == record)
            && self.orphans.len() < 2
        {
            self.orphans.push((home, record));
        }
    }

    fn answer(&mut self, replica: usize, answer: Answer) {
        let Some(running) = &mut self.replicas[replica].running else {
            return;
        };
        running.ask = running.beat.step(answer);
        if matches!(running.ask, Ask::Done(_)) {
            self.replicas[replica].running = None;
        }
    }
}

/// What may happen next to one replica.
#[allow(clippy::too_many_lines, reason = "one arm per transition of the model")]
fn replica_moves(config: Config, world: &World, r: usize, out: &mut Vec<(Step, World)>) {
    let home = config.home(r);
    let Some(database) = &world.databases[home] else {
        return;
    };
    let replica = &world.replicas[r];
    let mut push = |what, next: World| out.push(((["A", "B"][r], what), next));

    if config.watched(r) {
        let mut next = world.clone();
        config.observe(
            &mut next,
            r,
            writable(world),
            database.generation,
            database.pending.is_some(),
        );
        push("polls", next);
        if let Some(old) = &world.old_primary {
            let mut next = world.clone();
            config.observe(&mut next, r, FIRST, old.generation, old.pending.is_some());
            push("polls the old primary", next);
        }
        if config.second == Second::Takeover {
            let mut next = world.clone();
            next.replicas[r].seen = Ownership::default();
            push("restarts", next);
        }
    }

    let Some(running) = &replica.running else {
        let locked = (0..2).any(|o| config.home(o) == home && world.replicas[o].running.is_some());
        if !locked {
            let mut next = world.clone();
            let fresh = Id([200 + u8::try_from(r).expect("two replicas"); 16]);
            let (beat, ask) = Beat::start(identity(), fresh, 0);
            next.replicas[r].running = Some(Running {
                beat,
                ask,
                wrote: false,
            });
            push("takes lock 3 and starts a beat", next);
        }
        return;
    };

    let mut next = world.clone();
    next.give_up(config, r);
    push("gives up", next);
    let free = database.hung.is_none();

    match &running.ask {
        Ask::ReadRecord => {
            let mut next = world.clone();
            let found = Found {
                record: world.record.clone(),
                etag: "current".to_owned(),
            };
            next.answer(r, Answer::Record(Some(found)));
            push("reads the record", next);
        }
        Ask::ReadRow => {
            let mut next = world.clone();
            config.observe(
                &mut next,
                r,
                writable(world),
                database.generation,
                database.pending.is_some(),
            );
            let row = Row {
                store_id: STORE,
                owner_id: OWNER,
                generation: database.generation,
                pending: database.pending,
            };
            next.answer(r, Answer::Row(row));
            push("reads the row", next);
        }
        Ask::Prepare { pending, seen, .. } if free => {
            let holds = database.generation + 1 == pending.generation
                && database.pending.map(|p| p.write_id) == *seen;
            let mut next = world.clone();
            if holds {
                next.databases[home]
                    .as_mut()
                    .expect("home")
                    .apply(Write::Prepare(*pending));
            }
            next.answer(r, Answer::Prepared(holds));
            push("commits its pair", next);
            if holds {
                let mut next = world.clone();
                next.databases[home].as_mut().expect("home").hung = Some(Write::Prepare(*pending));
                next.give_up(config, r);
                push("commits its pair, which hangs", next);
            }
        }
        Ask::Put { record, etag } => {
            let mut next = world.clone();
            if etag == "current" {
                next.write_record(home, record.clone());
                next.replicas[r].running.as_mut().expect("running").wrote = true;
                next.answer(r, Answer::Put(true));
                push("PUT lands", next);
            } else {
                let own = world.record.write_id == record.write_id;
                next.answer(r, Answer::Put(own));
                push("PUT gets 412 and reads the record", next);
            }
        }
        Ask::Finish { pending, .. } if free => {
            if config.prompt_and_rewrite && !running.wrote {
                let landed = world.record.generation == pending.generation
                    && world.record.write_id == pending.write_id;
                if landed {
                    let mut next = world.clone();
                    next.write_record(home, world.record.clone());
                    next.replicas[r].running.as_mut().expect("running").wrote = true;
                    push("rewrites the record before it finishes a lost step 4", next);
                }
                return;
            }
            let holds =
                database.generation + 1 == pending.generation && database.pending == Some(*pending);
            let mut next = world.clone();
            if holds {
                next.databases[home]
                    .as_mut()
                    .expect("home")
                    .apply(Write::Finish(*pending));
                config.observe(&mut next, r, writable(world), pending.generation, false);
            }
            next.answer(r, Answer::Finished(holds));
            push("commits the generation", next);
            if holds {
                let mut next = world.clone();
                next.databases[home].as_mut().expect("home").hung = Some(Write::Finish(*pending));
                next.give_up(config, r);
                push("commits the generation, which hangs", next);
            }
        }
        Ask::Prepare { .. } | Ask::Finish { .. } | Ask::Done(_) => {}
    }
}

/// Every state one step from `world`.
fn moves(config: Config, world: &World, out: &mut Vec<(Step, World)>) {
    for r in 0..2 {
        replica_moves(config, world, r, out);
    }
    for (d, database) in world.databases.iter().enumerate() {
        let Some(write) = database.as_ref().and_then(|d| d.hung) else {
            continue;
        };
        let mut next = world.clone();
        let target = next.databases[d].as_mut().expect("present");
        target.hung = None;
        out.push((("", "a hung commit is lost"), next.clone()));
        next.databases[d].as_mut().expect("present").apply(write);
        out.push((("", "a hung commit becomes visible"), next));
    }
    for (by, orphan) in &world.orphans {
        let mut next = world.clone();
        next.write_record(*by, orphan.clone());
        out.push((("", "an abandoned PUT lands"), next));
    }
    match config.second {
        Second::Takeover => {
            let mut next = world.clone();
            next.tick();
            if config.prompt_and_rewrite {
                for r in 0..2 {
                    let late = matches!(
                        &next.replicas[r].running,
                        Some(Running {
                            ask: Ask::Finish { .. },
                            wrote: true,
                            ..
                        })
                    );
                    if late {
                        next.give_up(config, r);
                    }
                }
            }
            out.push((("", "10 s pass"), next));
            if let (None, Some(primary)) = (&world.old_primary, &world.databases[0]) {
                let mut next = world.clone();
                next.old_primary = Some(Database {
                    hung: None,
                    ..primary.clone()
                });
                out.push((("", "a standby is promoted"), next));
            }
            if world.record.owner_id == OWNER && world.quiet >= WATCH {
                let mut next = world.clone();
                let taken = OwnerRecord {
                    owner_id: OTHER,
                    generation: world.record.generation + 1,
                    ..world.record.clone()
                };
                next.write_record(1, taken);
                out.push((("", "a second database takes over"), next));
            }
        }
        Second::Copy { switched } => {
            if let (Some(first), None) = (&world.databases[0], &world.databases[1]) {
                let mut next = world.clone();
                next.shared = Some(first.pending.map_or(first.generation, |p| p.generation));
                next.databases[1] = Some(Database {
                    hung: None,
                    ..first.clone()
                });
                if switched {
                    // What it saw, without the validity it still has, so
                    // that any it has later is the copy's.
                    next.replicas[1].seen = Ownership {
                        valid_until: None,
                        ..world.replicas[0].seen
                    };
                }
                out.push((("", "the database is copied, identity and all"), next));
            }
        }
    }
}

/// Who did what.
type Step = (&'static str, &'static str);

/// The reachable states, each with the step that first reached it.
struct Search {
    states: Vec<World>,
    parents: Vec<(u32, Step)>,
    /// From, to, and whether the step is something going wrong.
    edges: Vec<(u32, u32, bool)>,
    /// The first state found for which `bad` holds.
    found: Option<usize>,
}

fn search(config: Config, bad: impl Fn(&World) -> bool) -> Search {
    let start = Config::start().canonical();
    let mut ids = HashMap::from([(start.clone(), 0_u32)]);
    let mut search = Search {
        states: vec![start],
        parents: vec![(0, ("", ""))],
        edges: Vec::new(),
        found: None,
    };
    let mut head = 0;
    let mut out = Vec::new();
    while head < search.states.len() {
        assert!(search.states.len() < 3_000_000, "the model is not finite");
        let world = search.states[head].clone();
        if bad(&world) {
            search.found = Some(head);
            break;
        }
        moves(config, &world, &mut out);
        let from = u32::try_from(head).expect("few states");
        for (label, next) in out.drain(..) {
            let next = next.canonical();
            let to = if let Some(to) = ids.get(&next) {
                *to
            } else {
                let to = u32::try_from(search.states.len()).expect("few states");
                ids.insert(next.clone(), to);
                search.states.push(next);
                search.parents.push((from, label));
                to
            };
            let fault = [
                "gives up",
                "restarts",
                "hangs",
                "takes over",
                "is copied",
                "is promoted",
            ]
            .iter()
            .any(|fault| label.1.contains(fault));
            search.edges.push((from, to, fault));
        }
        head += 1;
    }
    search
}

impl Search {
    fn trace(&self, mut at: usize) -> String {
        let mut steps = Vec::new();
        while at != 0 {
            let (who, what) = self.parents[at].1;
            steps.push(format!("{who} {what}").trim_start().to_owned());
            at = self.parents[at].0 as usize;
        }
        steps.reverse();
        steps.join("\n")
    }

    /// The states from which none of `good` can be reached without a step
    /// that is something going wrong.
    fn stuck(&self, good: impl Fn(&World) -> bool, lost: impl Fn(&World) -> bool) -> Vec<usize> {
        let mut back = vec![Vec::new(); self.states.len()];
        for (from, to, fault) in &self.edges {
            if !*fault {
                back[*to as usize].push(*from as usize);
            }
        }
        let mut reaches: Vec<bool> = self.states.iter().map(&good).collect();
        let mut todo: Vec<usize> = (0..self.states.len()).filter(|i| reaches[*i]).collect();
        while let Some(at) = todo.pop() {
            for from in &back[at] {
                if !reaches[*from] {
                    reaches[*from] = true;
                    todo.push(*from);
                }
            }
        }
        (0..self.states.len())
            .filter(|i| !reaches[*i] && !lost(&self.states[*i]))
            .collect()
    }
}

fn valid(world: &World, replica: usize) -> bool {
    world.replicas[replica].seen.is_valid(NOW)
}

fn two_owners(world: &World) -> bool {
    world.record.owner_id == OTHER && valid(world, 0)
}

const CORRECTED: Config = Config {
    rule: Rule::ClearAt,
    second: Second::Takeover,
    prompt_and_rewrite: false,
};

#[test]
fn no_interleaving_gives_two_owners_or_a_lockout() {
    let search = search(CORRECTED, two_owners);
    if let Some(at) = search.found {
        panic!("two owner-valid databases:\n{}", search.trace(at));
    }
    let taken = |w: &World| w.record.owner_id == OTHER;
    assert!(search.states.iter().any(taken), "no takeover was reached");
    assert!(search.states.iter().any(|w| valid(w, 0)));
    let failed_over = |w: &World| w.old_primary.is_some() && valid(w, 0);
    assert!(
        search.states.iter().any(failed_over),
        "no failover was reached"
    );
    let stuck = search.stuck(|w| valid(w, 0), taken);
    if let Some(at) = stuck.first() {
        panic!(
            "locked out: {} states from which the owner is never valid again, the first:\n{}",
            stuck.len(),
            search.trace(*at)
        );
    }
    println!("{} states", search.states.len());
}

/// The model finds what it should: the rules this one replaces overlap.
#[test]
fn dating_an_advance_to_the_previous_observation_gives_two_owners() {
    for prompt_and_rewrite in [false, true] {
        let config = Config {
            rule: Rule::PreviousObservation,
            prompt_and_rewrite,
            ..CORRECTED
        };
        let search = search(config, two_owners);
        let at = search.found.expect("an overlap");
        let trace = search.trace(at);
        assert!(trace.contains("hang") || !prompt_and_rewrite, "{trace}");
        println!("prompt_and_rewrite={prompt_and_rewrite}:\n{trace}\n");
    }
}

/// The rule without the server: the reads of an old primary that still runs
/// date the replica's view past a takeover, and the advance it then reads
/// from the new one makes it the second writer.
#[test]
fn dating_an_advance_across_servers_gives_two_owners() {
    let config = Config {
        rule: Rule::AnyServer,
        ..CORRECTED
    };
    let search = search(config, two_owners);
    let at = search.found.expect("an overlap");
    let trace = search.trace(at);
    assert!(trace.contains("polls the old primary"), "{trace}");
    println!("{trace}");
}

/// What remains for a copy that keeps the database's identity.
#[test]
fn a_copy_with_the_same_identity_overlaps_once_and_never_advances_beside_it() {
    for switched in [false, true] {
        let config = Config {
            second: Second::Copy { switched },
            ..CORRECTED
        };
        let search = search(config, |_| false);
        let any = |holds: &dyn Fn(&World) -> bool| search.states.iter().any(holds);
        // Two databases that each went on advancing would be two owners for
        // as long as it lasted: only one ever writes the record again.
        assert!(!any(&|w| w.alone == [true, true]));
        assert!(any(&|w| w.alone[0]) && any(&|w| w.alone[1]));
        // Both replicas are valid at once for a while after the copy.
        assert!(any(&|w| valid(w, 0) && valid(w, 1)));
        // The copy's replica becomes valid on the beat the two share only if
        // it saw the database before the copy.
        let from_the_shared_beat = any(&|w| !w.alone[1] && valid(w, 1));
        assert_eq!(from_the_shared_beat, switched, "switched={switched}");
        println!("switched={switched}: {} states", search.states.len());
    }
}
