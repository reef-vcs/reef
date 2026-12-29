//! A wire between the client and a store that a test can cut, so that a call
//! fails the way a dropped connection fails it.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use reef_sync::{BoxError, MemoryPositions, Position, PositionBook};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

struct Shared {
    upstream: Mutex<SocketAddr>,
    cuts: watch::Sender<()>,
    swallow_requests: AtomicBool,
    swallow_answers: AtomicBool,
    swallowed: AtomicUsize,
}

pub(crate) struct Proxy {
    pub(crate) url: String,
    shared: Arc<Shared>,
}

fn address(url: &str) -> SocketAddr {
    url.strip_prefix("https://")
        .expect("an https URL")
        .parse()
        .expect("an address")
}

async fn carry(client: TcpStream, shared: Arc<Shared>) {
    let mut cut = shared.cuts.subscribe();
    let upstream = *shared
        .upstream
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Ok(server) = TcpStream::connect(upstream).await else {
        return;
    };
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_server, mut to_server) = server.into_split();
    let mut request = vec![0; 1 << 16];
    let mut answer = vec![0; 1 << 16];
    loop {
        tokio::select! {
            read = from_client.read(&mut request) => {
                let Ok(n @ 1..) = read else { return };
                if shared.swallow_requests.load(Ordering::SeqCst) {
                    shared.swallowed.fetch_add(n, Ordering::SeqCst);
                } else if to_server.write_all(&request[..n]).await.is_err() {
                    return;
                }
            }
            read = from_server.read(&mut answer) => {
                let Ok(n @ 1..) = read else { return };
                if shared.swallow_answers.load(Ordering::SeqCst) {
                    shared.swallowed.fetch_add(n, Ordering::SeqCst);
                } else if to_client.write_all(&answer[..n]).await.is_err() {
                    return;
                }
            }
            _ = cut.changed() => return,
        }
    }
}

impl Proxy {
    /// A wire to the store at `url`, reached at [`Proxy::url`].
    pub(crate) async fn start(url: &str) -> Proxy {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bound");
        let at = format!("https://{}", listener.local_addr().expect("an address"));
        let shared = Arc::new(Shared {
            upstream: Mutex::new(address(url)),
            cuts: watch::Sender::new(()),
            swallow_requests: AtomicBool::new(false),
            swallow_answers: AtomicBool::new(false),
            swallowed: AtomicUsize::new(0),
        });
        let accepted = Arc::clone(&shared);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                tokio::spawn(carry(client, Arc::clone(&accepted)));
            }
        });
        Proxy { url: at, shared }
    }

    /// Requests sent from now on never arrive.
    pub(crate) fn swallow_requests(&self) {
        self.shared.swallow_requests.store(true, Ordering::SeqCst);
    }

    /// Answers given from now on never arrive.
    pub(crate) fn swallow_answers(&self) {
        self.shared.swallow_answers.store(true, Ordering::SeqCst);
    }

    /// How many bytes were swallowed.
    pub(crate) fn swallowed(&self) -> usize {
        self.shared.swallowed.load(Ordering::SeqCst)
    }

    /// Drops every connection; new ones are carried whole again.
    pub(crate) fn cut(&self) {
        self.shared.swallow_requests.store(false, Ordering::SeqCst);
        self.shared.swallow_answers.store(false, Ordering::SeqCst);
        self.shared.cuts.send_replace(());
    }

    /// Later connections go to the store at `url`.
    pub(crate) fn retarget(&self, url: &str) {
        *self
            .shared
            .upstream
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = address(url);
    }
}

type Action = Box<dyn FnOnce() + Send>;

/// Positions that run an action when they are next read a number of times,
/// and that can stop saving. The client reads the saved position just before
/// each request it sends, which places the action between two requests.
#[derive(Default)]
pub(crate) struct Tripwire {
    inner: MemoryPositions,
    armed: Mutex<Option<(usize, Action)>>,
    broken: AtomicBool,
}

impl Tripwire {
    /// Runs `action` at the `nth` read from now.
    pub(crate) fn at_read(&self, nth: usize, action: impl FnOnce() + Send + 'static) {
        *self.armed.lock().unwrap_or_else(PoisonError::into_inner) = Some((nth, Box::new(action)));
    }

    /// Saving fails from now on.
    pub(crate) fn break_saving(&self) {
        self.broken.store(true, Ordering::SeqCst);
    }
}

impl PositionBook for Tripwire {
    fn saved(&self) -> Result<Option<Position>, BoxError> {
        let mut armed = self.armed.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((reads, action)) = armed.take() {
            if reads <= 1 {
                action();
            } else {
                *armed = Some((reads - 1, action));
            }
        }
        self.inner.saved()
    }

    fn advance(&self, position: Position) -> Result<(), BoxError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err("the disk is full".into());
        }
        self.inner.advance(position)
    }
}
