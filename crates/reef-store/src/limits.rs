//! Who may hold what (ADR 0129 decision 13): the connections of a replica and
//! of an address, the backoff of an address that guesses tokens, the close of
//! a connection that shows none, and the calls in flight.
//!
//! Nothing here judges a token. A full table or a backed-off address closes
//! connections and never lets a call through, so none of it can keep a revoked
//! token working.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::clock::Clock;

/// How long a connection may show no live token.
pub(crate) const UNPROVEN_FOR: Duration = Duration::from_secs(30);
/// This many refused tokens from an address, within [`FAILURE_WINDOW`], put it
/// in backoff.
const FAILURES: u32 = 10;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// How long after its last live token an address cannot be backed off.
const GOOD_FOR: Duration = Duration::from_mins(10);
/// How long a backoff lasts. It does not grow: what it saves is handshakes,
/// and [`PLACE_EVERY`] bounds those however long it goes on.
const BACKOFF: Duration = Duration::from_secs(60);
/// In backoff, how often an address gets a new connection. A client that
/// retries once every three seconds then takes one place in three, so a
/// neighbour behind the same address gets in within a few tries, and can end
/// the backoff with a live token.
const PLACE_EVERY: Duration = Duration::from_secs(1);
/// How long a connection to be closed, for a token refused in backoff or for
/// filling what is read of it with no live one, is left: the answers it has
/// reach its client, and a live token among what was read is judged.
const LINGER: Duration = Duration::from_secs(1);
/// The most addresses remembered that hold no connection.
const TRACKED: usize = 10_000;

/// An address as the limits count it: IPv4 whole, also when it arrives mapped
/// into IPv6, and IPv6 by its /64, which one host usually holds all of.
pub(crate) fn address_of(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(six) => IpAddr::V6(Ipv6Addr::from(u128::from(six) & !u128::from(u64::MAX))),
        four @ IpAddr::V4(_) => four,
    }
}

/// How many connections a replica and one address may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Caps {
    pub(crate) connections: usize,
    pub(crate) per_address: usize,
    /// Of one address's, how many may be short of the end of their handshake,
    /// so that no address holds every handshake slot.
    pub(crate) handshaking_per_address: usize,
}

/// Which bound closed a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Backoff,
    PerAddress,
    Handshakes,
}

impl Refusal {
    pub(crate) fn limit(self) -> &'static str {
        match self {
            Self::Backoff => "backoff",
            Self::PerAddress => "connections_per_address",
            Self::Handshakes => "handshakes_per_address",
        }
    }
}

#[derive(Default)]
struct Address {
    connections: usize,
    handshaking: usize,
    /// Connections open now that showed a live token.
    proven: usize,
    live_at: Option<Duration>,
    refusals: u32,
    window_from: Duration,
    refused_at: Option<Duration>,
    /// The end of its backoff.
    until: Duration,
    /// In backoff, when it next gets a connection.
    next_place: Duration,
}

impl Address {
    /// Whether a live token works behind it, so that it is never backed off.
    fn good(&self, now: Duration) -> bool {
        self.proven > 0
            || self
                .live_at
                .is_some_and(|at| now.saturating_sub(at) < GOOD_FOR)
    }

    fn backed_off(&self, now: Duration) -> bool {
        now < self.until && !self.good(now)
    }

    /// Whether forgetting it loses nothing.
    fn idle(&self, now: Duration) -> bool {
        self.connections == 0
            && !self.good(now)
            && now >= self.until
            && self
                .refused_at
                .is_none_or(|at| now.saturating_sub(at) >= FAILURE_WINDOW)
    }
}

struct Connection {
    /// Unknown until a trusted proxy's header is read.
    address: Option<IpAddr>,
    /// Since when it has shown no live token; `None` before its handshake ends.
    unproven_since: Option<Duration>,
    /// The token it showed last.
    token: Option<String>,
    /// Since when it is to be closed, unless it shows a live token: it was
    /// refused one while its address was in backoff, or it is read no further.
    doomed_at: Option<Duration>,
    end: CancellationToken,
    /// Cancelled once it has shown a live token.
    proven: CancellationToken,
}

#[derive(Default)]
struct State {
    next: u64,
    connections: HashMap<u64, Connection>,
    addresses: HashMap<IpAddr, Address>,
}

impl State {
    fn address(&mut self, ip: IpAddr, now: Duration) -> &mut Address {
        if self.addresses.len() >= TRACKED && !self.addresses.contains_key(&ip) {
            let forgotten = self
                .addresses
                .iter()
                .filter(|(_, address)| address.connections == 0)
                .min_by_key(|(_, address)| (address.good(now), address.refused_at))
                .map(|(ip, _)| *ip);
            if let Some(forgotten) = forgotten {
                self.addresses.remove(&forgotten);
            }
        }
        self.addresses.entry(ip).or_default()
    }
}

/// The connections of one replica.
pub(crate) struct Admission {
    clock: Arc<dyn Clock>,
    caps: Caps,
    state: Mutex<State>,
}

impl Admission {
    pub(crate) fn new(clock: Arc<dyn Clock>, caps: Caps) -> Arc<Self> {
        Arc::new(Self {
            clock,
            caps,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts a connection just accepted, which `end` closes; `None` when the
    /// replica holds all it may.
    pub(crate) fn open(self: &Arc<Self>, end: CancellationToken) -> Option<Slot> {
        let mut state = self.state();
        if state.connections.len() >= self.caps.connections {
            return None;
        }
        state.next += 1;
        let id = state.next;
        state.connections.insert(
            id,
            Connection {
                address: None,
                unproven_since: None,
                token: None,
                doomed_at: None,
                end,
                proven: CancellationToken::new(),
            },
        );
        Some(Slot {
            admission: Arc::clone(self),
            id,
        })
    }

    /// Closes each connection that has shown no live token for
    /// [`UNPROVEN_FOR`], and each to be closed for [`LINGER`]. One whose token
    /// `live` no longer answers for is back to showing none. Returns how many
    /// were closed.
    pub(crate) fn sweep(&self, live: impl Fn(&str) -> bool) -> usize {
        let now = self.clock.boot_now();
        let mut closed = 0;
        let mut state = self.state();
        let State {
            connections,
            addresses,
            ..
        } = &mut *state;
        for connection in connections.values_mut() {
            if connection.token.as_deref().is_some_and(|id| !live(id)) {
                connection.token = None;
                connection.unproven_since = Some(now);
                if let Some(address) = connection.address.and_then(|ip| addresses.get_mut(&ip)) {
                    address.proven = address.proven.saturating_sub(1);
                }
            }
            let past = |since: Option<Duration>, limit| {
                since.is_some_and(|since| now.saturating_sub(since) >= limit)
            };
            let expired =
                connection.token.is_none() && past(connection.unproven_since, UNPROVEN_FOR);
            if (expired || past(connection.doomed_at, LINGER)) && !connection.end.is_cancelled() {
                connection.end.cancel();
                closed += 1;
            }
        }
        addresses.retain(|_, address| !address.idle(now));
        closed
    }

    pub(crate) fn connections(&self) -> usize {
        self.state().connections.len()
    }

    /// How many addresses are in backoff now.
    pub(crate) fn backed_off(&self) -> usize {
        let now = self.clock.boot_now();
        self.state()
            .addresses
            .values()
            .filter(|address| address.backed_off(now))
            .count()
    }
}

/// A connection's place, given up when dropped.
pub(crate) struct Slot {
    admission: Arc<Admission>,
    id: u64,
}

impl Slot {
    /// Counts the connection against `client`, its address once it is known.
    pub(crate) fn admit(&self, client: IpAddr) -> Result<(), Refusal> {
        let caps = self.admission.caps;
        let now = self.admission.clock.boot_now();
        let ip = address_of(client);
        let mut state = self.admission.state();
        let address = state.address(ip, now);
        if address.connections >= caps.per_address {
            return Err(Refusal::PerAddress);
        }
        if address.handshaking >= caps.handshaking_per_address {
            return Err(Refusal::Handshakes);
        }
        if address.backed_off(now) {
            if now < address.next_place {
                return Err(Refusal::Backoff);
            }
            address.next_place = now + PLACE_EVERY;
        }
        address.connections += 1;
        address.handshaking += 1;
        if let Some(connection) = state.connections.get_mut(&self.id) {
            connection.address = Some(ip);
        }
        Ok(())
    }

    /// Starts the time it has to show a live token.
    pub(crate) fn handshaken(&self) {
        let now = self.admission.clock.boot_now();
        let mut state = self.admission.state();
        let State {
            connections,
            addresses,
            ..
        } = &mut *state;
        let Some(connection) = connections.get_mut(&self.id) else {
            return;
        };
        connection.unproven_since = Some(now);
        if let Some(address) = connection.address.and_then(|ip| addresses.get_mut(&ip)) {
            address.handshaking = address.handshaking.saturating_sub(1);
        }
    }

    /// Cancelled once the connection has shown a live token.
    pub(crate) fn proven(&self) -> CancellationToken {
        let state = self.admission.state();
        let connection = state.connections.get(&self.id);
        connection.map(|c| c.proven.clone()).unwrap_or_default()
    }

    /// It is read no further while it shows no live token, and one that shows
    /// none is closed: what it goes on to send would wait in the kernel.
    pub(crate) fn full(&self) {
        let now = self.admission.clock.boot_now();
        let mut state = self.admission.state();
        if let Some(connection) = state.connections.get_mut(&self.id)
            && connection.token.is_none()
        {
            connection.doomed_at.get_or_insert(now);
        }
    }

    /// What a request on the connection tells the limits.
    pub(crate) fn peer(&self) -> Peer {
        let state = self.admission.state();
        let address = state.connections.get(&self.id).and_then(|c| c.address);
        Peer {
            admission: Arc::clone(&self.admission),
            id: self.id,
            address,
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut state = self.admission.state();
        let Some(connection) = state.connections.remove(&self.id) else {
            return;
        };
        let Some(address) = connection
            .address
            .and_then(|ip| state.addresses.get_mut(&ip))
        else {
            return;
        };
        address.connections = address.connections.saturating_sub(1);
        if connection.unproven_since.is_none() {
            address.handshaking = address.handshaking.saturating_sub(1);
        }
        if connection.token.is_some() {
            address.proven = address.proven.saturating_sub(1);
        }
    }
}

/// The connection a request came on.
#[derive(Clone)]
pub(crate) struct Peer {
    admission: Arc<Admission>,
    id: u64,
    address: Option<IpAddr>,
}

impl Peer {
    /// A request showed the live token `token_id`: the connection stays open,
    /// and its address is not backed off.
    pub(crate) fn live(&self, token_id: &str) {
        let now = self.admission.clock.boot_now();
        let Some(ip) = self.address else { return };
        let mut state = self.admission.state();
        let State {
            connections,
            addresses,
            ..
        } = &mut *state;
        let newly = connections.get_mut(&self.id).is_some_and(|connection| {
            connection.doomed_at = None;
            connection.proven.cancel();
            connection.token.replace(token_id.to_owned()).is_none()
        });
        let Some(address) = addresses.get_mut(&ip) else {
            return;
        };
        if newly {
            address.proven += 1;
        }
        address.live_at = Some(now);
        address.until = Duration::ZERO;
        address.refusals = 0;
    }

    /// Closes the connection: its reader takes nothing, and nothing else frees
    /// what waits for it. Answers whether this was what closed it.
    pub(crate) fn close(&self) -> bool {
        let state = self.admission.state();
        let connection = state.connections.get(&self.id);
        connection.is_some_and(|connection| {
            let first = !connection.end.is_cancelled();
            connection.end.cancel();
            first
        })
    }

    /// A request's token was refused. In backoff the connection is closed for
    /// it. Answers the address, as it is counted, when this refusal began one.
    pub(crate) fn refused(&self) -> Option<IpAddr> {
        let now = self.admission.clock.boot_now();
        let ip = self.address?;
        let mut state = self.admission.state();
        let address = state.address(ip, now);
        let backed_off = address.backed_off(now);
        if !backed_off {
            if now.saturating_sub(address.window_from) >= FAILURE_WINDOW {
                address.window_from = now;
                address.refusals = 0;
            }
            address.refused_at = Some(now);
            address.refusals = address.refusals.saturating_add(1);
            if address.refusals < FAILURES || address.good(now) {
                return None;
            }
            address.until = now + BACKOFF;
            address.refusals = 0;
        }
        if let Some(connection) = state.connections.get_mut(&self.id) {
            connection.doomed_at.get_or_insert(now);
        }
        (!backed_off).then_some(ip)
    }
}

/// At most `most` calls in flight under one key.
pub(crate) struct Slots {
    most: usize,
    held: Mutex<HashMap<String, usize>>,
}

impl Slots {
    pub(crate) fn new(most: usize) -> Arc<Self> {
        Arc::new(Self {
            most,
            held: Mutex::default(),
        })
    }

    /// A place under `key`, or `None` when all are taken.
    pub(crate) fn take(self: &Arc<Self>, key: &str) -> Option<Permit> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let count = held.entry(key.to_owned()).or_insert(0);
        if *count >= self.most {
            return None;
        }
        *count += 1;
        Some(Permit {
            slots: Arc::clone(self),
            key: key.to_owned(),
        })
    }
}

/// One place under a key, given back when dropped.
pub(crate) struct Permit {
    slots: Arc<Slots>,
    key: String,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut held = self
            .slots
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = held.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    /// Seconds a test moves.
    #[derive(Default)]
    struct Seconds(AtomicU64);

    impl Clock for Seconds {
        fn now_ms(&self) -> i64 {
            0
        }

        fn boot_now(&self) -> Duration {
            Duration::from_secs(1000 + self.0.load(Ordering::Relaxed))
        }
    }

    fn admission(per_address: usize) -> (Arc<Seconds>, Arc<Admission>) {
        let clock = Arc::new(Seconds::default());
        let caps = Caps {
            connections: 64,
            per_address,
            handshaking_per_address: per_address,
        };
        (clock.clone(), Admission::new(clock, caps))
    }

    fn connect(admission: &Arc<Admission>, from: &str) -> Result<(Slot, Peer), Refusal> {
        let slot = admission.open(CancellationToken::new()).expect("room");
        slot.admit(from.parse().unwrap())?;
        slot.handshaken();
        let peer = slot.peer();
        Ok((slot, peer))
    }

    /// Whether any of `times` refusals began a backoff.
    fn guess(peer: &Peer, times: u32) -> bool {
        (0..times).fold(false, |began, _| peer.refused().is_some() | began)
    }

    #[test]
    fn an_address_is_ipv4_whole_and_ipv6_by_its_prefix() {
        let of = |ip: &str| address_of(ip.parse().unwrap());
        assert_eq!(of("2001:db8::1"), of("2001:db8::ffff:ffff:ffff:2"));
        assert_ne!(of("2001:db8::1"), of("2001:db8:0:1::1"));
        assert_eq!(of("::ffff:192.0.2.1"), of("192.0.2.1"));
        assert_ne!(of("192.0.2.1"), of("192.0.2.2"));

        let (_, admission) = admission(1);
        let _held = connect(&admission, "2001:db8::1").unwrap();
        assert_eq!(
            connect(&admission, "2001:db8::2").err(),
            Some(Refusal::PerAddress)
        );
        connect(&admission, "2001:db8:0:1::1").unwrap();
    }

    #[test]
    fn a_backed_off_address_gets_one_new_connection_a_second() {
        let (clock, admission) = admission(8);
        let (slot, peer) = connect(&admission, "192.0.2.1").unwrap();
        drop(slot);
        assert!(!guess(&peer, 9));
        assert!(guess(&peer, 1));
        let refused = || connect(&admission, "192.0.2.1").err();
        for _ in 0..3 {
            let (_one, trial) = connect(&admission, "192.0.2.1").unwrap();
            assert_eq!(refused(), Some(Refusal::Backoff));
            connect(&admission, "192.0.2.2").unwrap();
            // Refusals in backoff neither lengthen it nor start another.
            assert!(!guess(&trial, 20));
            clock.0.fetch_add(1, Ordering::Relaxed);
        }
        // A minute after it began it is over, however many came meanwhile.
        clock.0.fetch_add(57, Ordering::Relaxed);
        let _both = (
            connect(&admission, "192.0.2.1").unwrap(),
            connect(&admission, "192.0.2.1").unwrap(),
        );
    }

    #[test]
    fn a_live_token_ends_a_backoff_and_a_refused_one_ends_its_connection() {
        let (clock, admission) = admission(8);
        let (_old, peer) = connect(&admission, "192.0.2.1").unwrap();
        assert!(guess(&peer, 10));
        let end = CancellationToken::new();
        let trial = admission.open(end.clone()).unwrap();
        trial.admit("192.0.2.1".parse().unwrap()).unwrap();
        trial.handshaken();
        trial.peer().refused();
        // Not before its client has had the answer.
        admission.sweep(|_| true);
        assert!(!end.is_cancelled());
        clock.0.fetch_add(1, Ordering::Relaxed);
        admission.sweep(|_| true);
        assert!(end.is_cancelled());

        let (_next, good) = connect(&admission, "192.0.2.1").unwrap();
        good.live("one");
        for _ in 0..3 {
            connect(&admission, "192.0.2.1").unwrap();
        }
    }

    #[test]
    fn a_live_token_keeps_its_address_out_of_backoff_while_it_is_live() {
        let (clock, admission) = admission(8);
        let (slot, peer) = connect(&admission, "192.0.2.1").unwrap();
        peer.live("one");
        let (_other, guesser) = connect(&admission, "192.0.2.1").unwrap();
        // Long past the ten minutes: the open connection vouches.
        clock.0.fetch_add(3 * 3600, Ordering::Relaxed);
        assert!(!guess(&guesser, 30));

        // Revoked: the connection vouches no longer, and ten minutes after the
        // token last worked its address can be backed off. The one closed here
        // is the guesser's, which never showed a token.
        assert_eq!(admission.sweep(|id| id != "one"), 1);
        assert!(guess(&guesser, 10));
        drop(slot);
    }

    #[test]
    fn a_connection_with_no_live_token_is_closed_after_30_s() {
        let (clock, admission) = admission(8);
        let ends: [_; 3] = std::array::from_fn(|_| CancellationToken::new());
        let slots: Vec<_> = ends
            .iter()
            .map(|end| {
                let slot = admission.open(end.clone()).unwrap();
                slot.admit("192.0.2.1".parse().unwrap()).unwrap();
                slot
            })
            .collect();
        slots[0].handshaken();
        slots[1].handshaken();
        slots[1].peer().live("one");

        clock.0.fetch_add(29, Ordering::Relaxed);
        assert_eq!(admission.sweep(|_| true), 0);
        clock.0.fetch_add(1, Ordering::Relaxed);
        assert_eq!(admission.sweep(|_| true), 1);
        // The third is still in its handshake, which its own timeout bounds.
        assert_eq!(
            ends.each_ref().map(CancellationToken::is_cancelled),
            [true, false, false]
        );

        // Once its token has ended, the second has 30 s as a new one does.
        assert_eq!(admission.sweep(|_| false), 0);
        clock.0.fetch_add(30, Ordering::Relaxed);
        assert_eq!(admission.sweep(|_| false), 1);
        assert!(ends[1].is_cancelled());
    }

    #[test]
    fn a_dropped_connection_gives_its_places_back() {
        let (_, admission) = admission(2);
        let held = [
            connect(&admission, "192.0.2.1").unwrap(),
            connect(&admission, "192.0.2.1").unwrap(),
        ];
        assert_eq!(
            connect(&admission, "192.0.2.1").err(),
            Some(Refusal::PerAddress)
        );
        drop(held);
        assert_eq!(admission.connections(), 0);
        connect(&admission, "192.0.2.1").unwrap();

        let slots = Slots::new(2);
        let one = (slots.take("a").unwrap(), slots.take("a").unwrap());
        assert!(slots.take("a").is_none());
        assert!(slots.take("b").is_some());
        drop(one);
        assert!(slots.take("a").is_some());
    }
}
