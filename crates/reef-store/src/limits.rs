//! Who may hold what (ADR 0129 decision 13): the connections of a replica and
//! of an address, the close of a connection that shows no token, and the calls
//! in flight.
//!
//! Nothing here judges a token. A full table closes connections and never lets
//! a call through, so none of it can keep a revoked token working.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::clock::Clock;

/// How long a connection may show no live token.
pub(crate) const UNPROVEN_FOR: Duration = Duration::from_secs(30);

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
    PerAddress,
    Handshakes,
}

impl Refusal {
    pub(crate) fn limit(self) -> &'static str {
        match self {
            Self::PerAddress => "connections_per_address",
            Self::Handshakes => "handshakes_per_address",
        }
    }
}

#[derive(Default)]
struct Address {
    connections: usize,
    handshaking: usize,
}

impl Address {
    /// Whether forgetting it loses nothing.
    fn idle(&self) -> bool {
        self.connections == 0
    }
}

struct Connection {
    /// Unknown until a trusted proxy's header is read.
    address: Option<IpAddr>,
    /// Since when it has shown no live token; `None` before its handshake ends.
    unproven_since: Option<Duration>,
    /// The token it showed last.
    token: Option<String>,
    end: CancellationToken,
}

#[derive(Default)]
struct State {
    next: u64,
    connections: HashMap<u64, Connection>,
    addresses: HashMap<IpAddr, Address>,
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
                end,
            },
        );
        Some(Slot {
            admission: Arc::clone(self),
            id,
        })
    }

    /// Closes each connection that has shown no live token for
    /// [`UNPROVEN_FOR`]. One whose token `live` no longer answers for is back
    /// to showing none. Returns how many were closed.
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
            }
            let expired = connection.token.is_none()
                && connection
                    .unproven_since
                    .is_some_and(|since| now.saturating_sub(since) >= UNPROVEN_FOR);
            if expired && !connection.end.is_cancelled() {
                connection.end.cancel();
                closed += 1;
            }
        }
        addresses.retain(|_, address| !address.idle());
        closed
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
        let ip = address_of(client);
        let mut state = self.admission.state();
        let address = state.addresses.entry(ip).or_default();
        if address.connections >= caps.per_address {
            return Err(Refusal::PerAddress);
        }
        if address.handshaking >= caps.handshaking_per_address {
            return Err(Refusal::Handshakes);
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

    /// What a request on the connection tells the limits.
    pub(crate) fn peer(&self) -> Peer {
        Peer {
            admission: Arc::clone(&self.admission),
            id: self.id,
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
    }
}

/// The connection a request came on.
#[derive(Clone)]
pub(crate) struct Peer {
    admission: Arc<Admission>,
    id: u64,
}

impl Peer {
    /// A request showed the live token `token_id`: the connection stays open.
    pub(crate) fn live(&self, token_id: &str) {
        let mut state = self.admission.state();
        if let Some(connection) = state.connections.get_mut(&self.id) {
            connection.token = Some(token_id.to_owned());
        }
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
        connect(&admission, "192.0.2.1").unwrap();

        let slots = Slots::new(2);
        let one = (slots.take("a").unwrap(), slots.take("a").unwrap());
        assert!(slots.take("a").is_none());
        assert!(slots.take("b").is_some());
        drop(one);
        assert!(slots.take("a").is_some());
    }
}
