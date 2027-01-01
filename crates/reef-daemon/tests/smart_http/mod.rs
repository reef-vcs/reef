//! A smart HTTP git server over `git http-backend` whose answers a test
//! breaks: cut before or after an update, hung, endless, unauthorized.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses a different subset"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How the next requests are answered. A "read" is a fetch's or
/// `ls-remote`'s; an "update" is a push that carries commits.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Serve,
    /// An update's connection is closed before git sees it.
    CutBeforeUpdate,
    /// An update is applied and its report never sent.
    CutAfterUpdate,
    /// [`Mode::CutAfterUpdate`] once, and everything after is served. On a
    /// kept connection, curl then sends the push again by itself.
    LoseOneAnswer,
    /// [`Mode::LoseOneAnswer`], with the connection closed while git still
    /// applies the update: as soon as this path exists.
    LoseOneAnswerEarly(PathBuf),
    /// [`Mode::CutAfterUpdate`], and nothing is answered after.
    CutAfterUpdateThenDown,
    /// [`Mode::CutAfterUpdate`], and the branch then moves to this commit.
    CutAfterUpdateThenMoved(String),
    /// An update is applied and the connection left open with no report.
    HangAfterUpdate,
    /// An update is never answered.
    HangUpdate,
    /// An update's connection is closed, and git runs it all the same, as a
    /// server whose client has gone does.
    CutThenApply,
    /// An update is answered with a report that leaves the branch out.
    ReportWithoutTheRef,
    /// A read is never answered.
    HangRead,
    /// An update is answered with progress that never ends.
    EndlessUpdate,
    /// A fetch is answered with an error that repeats the request's head.
    Echo,
    /// A read's ref advertisement never ends.
    EndlessRead,
    /// A fetch is answered with progress that never ends, and no pack.
    EndlessSaying,
    /// A fetch is answered with the pack of [`SmartHttp::send_pack`], and the
    /// answer never ends.
    StallAfterPack,
    /// Everything is dropped.
    Down,
    /// This many reads are dropped, then everything is served.
    DropReads(u32),
    /// Every request needs these Basic credentials (`user:password` in
    /// base64).
    Basic(String),
}

#[derive(Default)]
struct State {
    mode: Mode,
    /// Served to reads instead of the repository: a stale replica.
    stale: Option<PathBuf>,
    reads: u32,
    updates: u32,
    /// Connections stay open for further requests, as real servers' do.
    keep_alive: bool,
    /// Sent for a fetch in place of the repository's pack.
    pack: Option<Vec<u8>>,
    /// Every request's head, once [`SmartHttp::record`] asked for them.
    seen: Option<String>,
    /// See [`SmartHttp::moved`].
    moved: Option<(String, String)>,
}

#[derive(Clone)]
pub struct SmartHttp {
    port: u16,
    root: PathBuf,
    state: Arc<Mutex<State>>,
}

impl SmartHttp {
    /// Serves the bare repositories under `root`.
    pub fn start(root: &Path) -> SmartHttp {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = SmartHttp {
            port: listener.local_addr().unwrap().port(),
            root: root.to_owned(),
            state: Arc::default(),
        };
        let accepting = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = accepting.clone();
                std::thread::spawn(move || server.handle(&stream));
            }
        });
        server
    }

    pub fn url(&self, repo: &str) -> String {
        format!("http://127.0.0.1:{}/{repo}", self.port)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn set(&self, mode: Mode) {
        self.state.lock().unwrap().mode = mode;
    }

    /// Answers without closing the connection, from now on.
    pub fn keep_alive(&self) {
        self.state.lock().unwrap().keep_alive = true;
    }

    /// Answers every fetch with `pack`, whatever was wanted.
    pub fn send_pack(&self, pack: Vec<u8>) {
        self.state.lock().unwrap().pack = Some(pack);
    }

    /// Answers a request whose path starts with `from` with a redirect to
    /// the same path under `to`.
    pub fn moved(&self, from: &str, to: &str) {
        self.state.lock().unwrap().moved = Some((from.to_owned(), to.to_owned()));
    }

    /// Keeps each request's head from now on.
    pub fn record(&self) {
        self.state.lock().unwrap().seen = Some(String::new());
    }

    /// The heads kept.
    pub fn seen(&self) -> String {
        self.state.lock().unwrap().seen.clone().unwrap_or_default()
    }

    pub fn serve_reads_from(&self, stale: Option<PathBuf>) {
        self.state.lock().unwrap().stale = stale;
    }

    /// How many reads started (ref advertisements for a fetch).
    pub fn reads(&self) -> u32 {
        self.state.lock().unwrap().reads
    }

    /// Starts both counts again, after a test's own setup.
    pub fn reset_counts(&self) {
        let mut state = self.state.lock().unwrap();
        (state.reads, state.updates) = (0, 0);
    }

    /// How many updates arrived.
    pub fn updates(&self) -> u32 {
        self.state.lock().unwrap().updates
    }

    /// Waits for the `count`th update to arrive.
    pub fn wait_for_update(&self, count: u32) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.updates() < count {
            assert!(Instant::now() < deadline, "no update arrived");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn handle(&self, stream: &TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        while let Some(request) = Request::read(&mut reader) {
            if !self.answer(stream, &request) {
                return;
            }
        }
    }

    /// Answers one request; whether the connection takes another.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm for each way a server misbehaves"
    )]
    fn answer(&self, stream: &TcpStream, request: &Request) -> bool {
        let advertise_read = request.query == "service=git-upload-pack";
        let update = request.method == "POST"
            && request.path.ends_with("/git-receive-pack")
            // git probes with a flush before a large push.
            && request.body.len() > 4;
        let fetching = request.method == "POST"
            && request.path.ends_with("/git-upload-pack")
            && request.body.windows(13).any(|w| w == b"command=fetch");
        let (mode, stale, keep_alive, pack, moved) = {
            let mut state = self.state.lock().unwrap();
            if let Some(seen) = &mut state.seen {
                seen.push_str(&request.head);
            }
            state.reads += u32::from(advertise_read);
            state.updates += u32::from(update);
            let mode = state.mode.clone();
            if let Mode::DropReads(left) = mode
                && advertise_read
            {
                state.mode = match left {
                    0 | 1 => Mode::Serve,
                    several => Mode::DropReads(several - 1),
                };
            }
            let pack = state.pack.clone();
            let moved = state.moved.clone();
            (mode, state.stale.clone(), state.keep_alive, pack, moved)
        };
        let mut out = stream.try_clone().unwrap();
        // Ends the connection, though the reader still holds it.
        let close = |stream: &TcpStream| {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            false
        };
        if let Some((from, to)) = moved
            && let Some(rest) = request.path.strip_prefix(&from)
        {
            let query = &request.query;
            let _ = write!(
                out,
                "HTTP/1.1 301 Moved\r\nLocation: {to}{rest}?{query}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            return close(stream);
        }
        match &mode {
            Mode::Down => return close(stream),
            Mode::DropReads(left) if advertise_read && *left > 0 => return close(stream),
            Mode::HangRead if advertise_read => {
                hang(out);
                return close(stream);
            }
            Mode::HangUpdate if update => {
                hang(out);
                return close(stream);
            }
            Mode::CutBeforeUpdate if update => return close(stream),
            Mode::EndlessUpdate if update => {
                endless(out);
                return close(stream);
            }
            Mode::Echo if fetching => {
                echo(out, request);
                return close(stream);
            }
            Mode::EndlessRead if advertise_read => {
                endless_advertisement(out);
                return close(stream);
            }
            Mode::EndlessSaying if fetching => {
                endless_saying(out, request);
                return close(stream);
            }
            Mode::StallAfterPack if fetching => {
                let mut answer = before_the_pack(request);
                answer.extend(sideband(pack.as_deref().unwrap_or_default()));
                if out.write_all(&answer).is_ok() {
                    hang(out);
                }
                return close(stream);
            }
            Mode::CutThenApply if update => {
                close(stream);
                request.backend(&self.root, false);
                return false;
            }
            Mode::LoseOneAnswerEarly(applying) if update => {
                self.set(Mode::Serve);
                std::thread::scope(|scope| {
                    scope.spawn(|| request.backend(&self.root, false));
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !applying.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    close(stream);
                });
                return false;
            }
            Mode::ReportWithoutTheRef if update => {
                report_without_the_ref(out);
                return close(stream);
            }
            Mode::Basic(expected) if request.authorization != format!("Basic {expected}") => {
                let _ = out.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"t\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return close(stream);
            }
            _ => {}
        }
        if let Some(pack) = pack.filter(|_| fetching) {
            answer_with_pack(out, request, &pack);
            return close(stream);
        }
        let reading = advertise_read || request.path.ends_with("/git-upload-pack");
        let root = stale
            .filter(|_| reading)
            .unwrap_or_else(|| self.root.clone());
        let answer = request.backend(&root, keep_alive);
        if update {
            match mode {
                Mode::CutAfterUpdate => return close(stream),
                Mode::LoseOneAnswer => {
                    self.set(Mode::Serve);
                    return close(stream);
                }
                Mode::CutAfterUpdateThenDown => {
                    self.set(Mode::Down);
                    return close(stream);
                }
                Mode::CutAfterUpdateThenMoved(commit) => {
                    self.move_to(&request.path, &commit);
                    return close(stream);
                }
                Mode::HangAfterUpdate => {
                    hang(out);
                    return close(stream);
                }
                _ => {}
            }
        }
        out.write_all(&answer).is_ok() && keep_alive || close(stream)
    }

    /// Points every branch but `main` of the pushed repository at `commit`.
    fn move_to(&self, path: &str, commit: &str) {
        let repo = self.root.join(
            path.trim_start_matches('/')
                .trim_end_matches("/git-receive-pack"),
        );
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("--git-dir")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        for name in git(&["for-each-ref", "--format=%(refname)", "refs/heads"]).lines() {
            if name != "refs/heads/main" {
                git(&["update-ref", name, commit]);
            }
        }
    }
}

/// Leaves the connection open until the client goes away.
fn hang(mut stream: TcpStream) {
    let mut byte = [0];
    let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
    let _ = stream.read(&mut byte);
}

/// A receive-pack report of "unpack ok" and no line for the branch.
fn report_without_the_ref(mut stream: TcpStream) {
    // The report, itself in a packet of side-band channel 1.
    let body = "0017\u{1}000eunpack ok\n00000000";
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-receive-pack-result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// A receive-pack report that is all progress and never ends.
fn endless(mut stream: TcpStream) {
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/x-git-receive-pack-result\r\nConnection: close\r\n\r\n",
    );
    // A side-band packet on channel 2: git prints it to stderr.
    let data = [b'x'; 8000];
    let mut packet = format!("{:04x}\u{2}", data.len() + 6).into_bytes();
    packet.extend_from_slice(&data);
    packet.push(b'\n');
    while stream.write_all(&packet).is_ok() {}
}

/// A pkt-line of `data`.
fn packet(data: &[u8]) -> Vec<u8> {
    let mut packet = format!("{:04x}", data.len() + 4).into_bytes();
    packet.extend_from_slice(data);
    packet
}

/// The start of a protocol 2 answer to `request`'s fetch, up to its pack.
fn before_the_pack(request: &Request) -> Vec<u8> {
    let body = String::from_utf8_lossy(&request.body);
    let mut answer = b"HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-result\r\nConnection: close\r\n\r\n".to_vec();
    // A client that has not said `done` is told to take the pack now.
    if !body.contains("0009done\n") {
        let have = body
            .split("have ")
            .nth(1)
            .map(|rest| rest.chars().take(40).collect::<String>());
        answer.extend(packet(b"acknowledgments\n"));
        if let Some(have) = have {
            answer.extend(packet(format!("ACK {have}\n").as_bytes()));
        }
        answer.extend(packet(b"ready\n"));
        answer.extend_from_slice(b"0001");
    }
    answer.extend(packet(b"packfile\n"));
    answer
}

/// `pack` on the sideband's first channel.
fn sideband(pack: &[u8]) -> Vec<u8> {
    pack.chunks(8000)
        .flat_map(|chunk| packet(&[&[1], chunk].concat()))
        .collect()
}

fn answer_with_pack(mut stream: TcpStream, request: &Request, pack: &[u8]) {
    let mut answer = before_the_pack(request);
    answer.extend(sideband(pack));
    answer.extend_from_slice(b"0000");
    let _ = stream.write_all(&answer);
}

fn echo(mut stream: TcpStream, request: &Request) {
    let mut answer = b"HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-result\r\nConnection: close\r\n\r\n".to_vec();
    let said = request.head.replace(['\r', '\n'], " ");
    answer.extend(packet(format!("ERR you sent {said}\n").as_bytes()));
    let _ = stream.write_all(&answer);
}

fn endless_saying(mut stream: TcpStream, request: &Request) {
    let _ = stream.write_all(&before_the_pack(request));
    let mut said = vec![2];
    said.extend_from_slice(&[b'x'; 8000]);
    said.push(b'\n');
    let said = packet(&said);
    while stream.write_all(&said).is_ok() {}
}

/// Capabilities without end.
fn endless_advertisement(mut stream: TcpStream) {
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nConnection: close\r\n\r\n000eversion 2\n",
    );
    let line = packet(format!("x={}\n", "y".repeat(8000)).as_bytes());
    let lines = line.repeat(64);
    while stream.write_all(&lines).is_ok() {}
}

struct Request {
    /// The request line and headers, as sent.
    head: String,
    method: String,
    path: String,
    query: String,
    content_type: String,
    encoding: String,
    protocol: String,
    authorization: String,
    body: Vec<u8>,
}

impl Request {
    fn read(reader: &mut BufReader<TcpStream>) -> Option<Request> {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let mut words = line.split_whitespace();
        let method = words.next()?.to_owned();
        let target = words.next()?.to_owned();
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let mut request = Request {
            head: line.clone(),
            method,
            path: path.to_owned(),
            query: query.to_owned(),
            content_type: String::new(),
            encoding: String::new(),
            protocol: String::new(),
            authorization: String::new(),
            body: Vec::new(),
        };
        let (mut length, mut chunked) = (0_usize, false);
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).ok()?;
            request.head.push_str(&header);
            let Some((name, value)) = header.trim_end().split_once(':') else {
                break;
            };
            let value = value.trim().to_owned();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse().ok()?,
                "transfer-encoding" => chunked = value == "chunked",
                "content-type" => request.content_type = value,
                "content-encoding" => request.encoding = value,
                "git-protocol" => request.protocol = value,
                "authorization" => request.authorization = value,
                _ => {}
            }
        }
        if chunked {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size).ok()?;
                let size = usize::from_str_radix(size.trim(), 16).ok()?;
                let mut chunk = vec![0; size + 2];
                reader.read_exact(&mut chunk).ok()?;
                if size == 0 {
                    break;
                }
                request.body.extend_from_slice(&chunk[..size]);
            }
        } else {
            request.body = vec![0; length];
            reader.read_exact(&mut request.body).ok()?;
        }
        Some(request)
    }

    /// `git http-backend`'s answer, as an HTTP response.
    fn backend(&self, root: &Path, keep_alive: bool) -> Vec<u8> {
        let mut child = Command::new("git")
            .arg("http-backend")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("PATH_INFO", &self.path)
            .env("QUERY_STRING", &self.query)
            .env("REQUEST_METHOD", &self.method)
            .env("CONTENT_TYPE", &self.content_type)
            .env("CONTENT_LENGTH", self.body.len().to_string())
            .env("HTTP_CONTENT_ENCODING", &self.encoding)
            .env("GIT_PROTOCOL", &self.protocol)
            .env("REMOTE_USER", "tester")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(&self.body);
        let output = child.wait_with_output().unwrap().stdout;
        let split = output
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map_or(output.len(), |at| at + 4);
        let (head, body) = output.split_at(split);
        let head = String::from_utf8_lossy(head);
        let status = head
            .lines()
            .find_map(|line| line.strip_prefix("Status: "))
            .unwrap_or("200 OK");
        let mut answer = format!("HTTP/1.1 {status}\r\n");
        for line in head.lines().filter(|line| !line.starts_with("Status:")) {
            if !line.is_empty() {
                answer.push_str(line);
                answer.push_str("\r\n");
            }
        }
        let length = body.len().to_string();
        let after = if keep_alive { "keep-alive" } else { "close" };
        answer.extend([
            "Content-Length: ",
            &length,
            "\r\nConnection: ",
            after,
            "\r\n\r\n",
        ]);
        let mut answer = answer.into_bytes();
        answer.extend_from_slice(body);
        answer
    }
}
