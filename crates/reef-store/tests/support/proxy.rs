//! A peer between a replica and Postgres that a test can make silent, as a
//! network that drops packets is: the connection stays open and nothing comes
//! back. Or it can drop only the server's answers, so that the server goes on
//! running what it is sent. It can also end TLS in front of a server that has
//! none.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio_rustls::TlsAcceptor;

/// Where Postgres listens.
#[derive(Clone)]
pub(crate) enum Upstream {
    Tcp(String, u16),
    Unix(PathBuf),
}

trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}

/// Which way an open connection goes silent.
#[derive(Clone, Copy)]
enum Cut {
    Both,
    Answers,
    /// Answers, from the first request that holds these bytes.
    AnswersFrom(&'static [u8]),
    /// [`Cut::AnswersFrom`], for the connections made later too.
    AnswersFromOnEvery(&'static [u8]),
}

pub(crate) struct Proxy {
    pub(crate) port: u16,
    /// Sent to make every open connection silent.
    cut: Arc<watch::Sender<Cut>>,
    silent: Arc<AtomicBool>,
    held: Arc<AtomicUsize>,
    accept: AbortHandle,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl Proxy {
    /// Forwards to `upstream`; with `tls`, the client's side is TLS.
    pub(crate) async fn start(upstream: Upstream, tls: Option<TlsAcceptor>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cut = Arc::new(watch::Sender::new(Cut::Both));
        let silent = Arc::new(AtomicBool::new(false));
        let held = Arc::new(AtomicUsize::new(0));
        let accept = tokio::spawn({
            let (cut, silent, held) = (cut.clone(), silent.clone(), held.clone());
            async move {
                loop {
                    let (client, _) = listener.accept().await.unwrap();
                    if silent.load(Ordering::SeqCst) {
                        held.fetch_add(1, Ordering::SeqCst);
                        tokio::spawn(async move {
                            let _open = client;
                            std::future::pending::<()>().await;
                        });
                        continue;
                    }
                    let mut deaf_from = cut.subscribe();
                    if matches!(*deaf_from.borrow(), Cut::AnswersFromOnEvery(_)) {
                        deaf_from.mark_changed();
                    }
                    tokio::spawn(serve(client, upstream.clone(), tls.clone(), deaf_from));
                }
            }
        })
        .abort_handle();
        Self {
            port,
            cut,
            silent,
            held,
            accept,
        }
    }

    /// Every open connection goes silent; new ones are forwarded.
    pub(crate) fn cut(&self) {
        self.cut.send_replace(Cut::Both);
    }

    /// Every open connection still reaches the server, and hears nothing back.
    pub(crate) fn deafen(&self) {
        self.cut.send_replace(Cut::Answers);
    }

    /// As [`Proxy::deafen`], for an open connection once it sends bytes that
    /// hold `sent`: the server gets them, and nothing comes back from then on.
    pub(crate) fn deafen_from(&self, sent: &'static [u8]) {
        self.cut.send_replace(Cut::AnswersFrom(sent));
    }

    /// As [`Proxy::deafen_from`], for every connection made from now on as
    /// well as the open ones.
    pub(crate) fn deafen_every_from(&self, sent: &'static [u8]) {
        self.cut.send_replace(Cut::AnswersFromOnEvery(sent));
    }

    /// Every open connection goes silent, and new ones are accepted and never
    /// answered, until [`Proxy::resume`].
    pub(crate) fn silence(&self) {
        self.silent.store(true, Ordering::SeqCst);
        self.cut();
    }

    /// New connections are forwarded again. The silent ones stay silent.
    pub(crate) fn resume(&self) {
        self.silent.store(false, Ordering::SeqCst);
    }

    /// How many connections were accepted while silent.
    pub(crate) fn held(&self) -> usize {
        self.held.load(Ordering::SeqCst)
    }
}

async fn serve(
    mut client: TcpStream,
    upstream: Upstream,
    tls: Option<TlsAcceptor>,
    cut: watch::Receiver<Cut>,
) {
    let Some(tls) = tls else {
        return relay(client, upstream, cut).await;
    };
    // Postgres's SSLRequest, which `S` accepts.
    let mut request = [0_u8; 8];
    if client.read_exact(&mut request).await.is_err()
        || request != [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]
        || client.write_all(b"S").await.is_err()
    {
        return;
    }
    if let Ok(client) = tls.accept(client).await {
        relay(client, upstream, cut).await;
    }
}

async fn relay(mut client: impl Duplex, upstream: Upstream, mut cut: watch::Receiver<Cut>) {
    let mut server: Box<dyn Duplex> = match upstream {
        Upstream::Tcp(host, port) => Box::new(TcpStream::connect((host, port)).await.unwrap()),
        Upstream::Unix(path) => Box::new(UnixStream::connect(path).await.unwrap()),
    };
    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => return,
        _ = cut.changed() => {}
    }
    let how = *cut.borrow();
    match how {
        // The server sees the close and gives up the session's locks; the
        // client sees nothing at all.
        Cut::Both => drop(server),
        // The server stays, and whatever the client still sends reaches it.
        // It is told nothing when the client gives up.
        Cut::Answers => {
            let (mut from_client, _keep_open) = tokio::io::split(client);
            let (_unread, mut to_server) = tokio::io::split(server);
            drop(tokio::io::copy(&mut from_client, &mut to_server).await);
            std::future::pending::<()>().await;
        }
        Cut::AnswersFrom(sent) | Cut::AnswersFromOnEvery(sent) => {
            let (mut from_client, mut to_client) = tokio::io::split(client);
            let (mut from_server, mut to_server) = tokio::io::split(server);
            let (mut request, mut answer) = ([0_u8; 8192], [0_u8; 8192]);
            let mut deaf = false;
            loop {
                tokio::select! {
                    read = from_client.read(&mut request) => {
                        let Ok(read @ 1..) = read else { break };
                        deaf |= request[..read].windows(sent.len()).any(|part| part == sent);
                        if to_server.write_all(&request[..read]).await.is_err() {
                            break;
                        }
                    }
                    read = from_server.read(&mut answer), if !deaf => {
                        let Ok(read @ 1..) = read else { break };
                        if to_client.write_all(&answer[..read]).await.is_err() {
                            break;
                        }
                    }
                }
            }
            std::future::pending::<()>().await;
        }
    }
    std::future::pending::<()>().await;
}
