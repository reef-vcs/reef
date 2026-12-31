//! The git guard (R4.14, ADR 0070): `reef` started as jj's git executable, so
//! that every git a fetch or push starts ends.
//!
//! The daemon puts an [`Order`] in [`ENV`]. A `reef` that finds it runs the
//! real git in a session of its own, passes its arguments, standard streams
//! and exit status through, and ends every process of that session at the
//! deadline, at the memory limit, at the bound on what git writes, when the
//! daemon cancels or dies, or on a signal. It says what it did, and what the
//! system refused it, in the order's report file, so the daemon never has to
//! read either out of git's text. What the daemon takes as proof is a line
//! that is there, never one that is missing: a guard that cannot write its
//! first line does not start git.
//!
//! A guard that is itself killed cannot do that, so the daemon does, from
//! the same report ([`end_left_behind`]).
//!
//! The daemon may run a newer `reef` than itself (an upgrade replaces the
//! binary under it), so [`Order`] only grows, with defaults.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::sys::signal::{SigHandler, Signal, kill, killpg, signal};
use nix::unistd::{Pid, getppid, setsid};
use serde::{Deserialize, Serialize};

/// The variable that makes `reef` a git guard. Its value is an [`Order`].
pub const ENV: &str = "REEF_GIT_GUARD";

/// The most git may write to its standard output and error: the daemon holds
/// it in memory, and is given no more. Measured with git 2.54: a push of
/// 3.9 GiB writes under 20 KiB, and a fetch of 100,000 branches 15 MiB.
pub const MOST_WRITTEN: u64 = 64 << 20;

/// What the daemon asks of one guarded git process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    /// The git to run.
    pub git: PathBuf,
    /// The daemon's pid: git ends when the guard's parent is no longer it.
    pub parent: u32,
    /// How long git may run, in milliseconds.
    pub deadline_ms: u64,
    /// The most memory git's processes may hold, in bytes.
    pub memory: u64,
    /// Where the guard appends what happened ([`Report`]).
    pub report: PathBuf,
    /// A file whose existence ends git: the daemon creates it to stop.
    pub cancel: PathBuf,
}

/// Why the guard ended git.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// It ran longer than the deadline.
    Deadline,
    /// It held more than the memory limit.
    Memory,
    /// It wrote more than [`MOST_WRITTEN`].
    Output,
    /// The daemon stopped or died, or the guard was signalled.
    Cancelled,
}

impl Ended {
    fn word(self) -> &'static str {
        match self {
            Ended::Deadline => "deadline",
            Ended::Memory => "memory",
            Ended::Output => "output",
            Ended::Cancelled => "cancelled",
        }
    }
}

/// A call the guard needs and the system refuses it, as a sandbox does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Listing processes: what left git's group outlives it, and the memory
    /// limit is off.
    List,
    /// Reading a process's memory: the memory limit is off.
    Measure,
    /// Signalling: what git started cannot be ended.
    Signal,
}

impl Refused {
    /// The word for it in a report and a log.
    pub fn word(self) -> &'static str {
        match self {
            Refused::List => "list",
            Refused::Measure => "measure",
            Refused::Signal => "signal",
        }
    }
}

/// What a guard wrote to its report file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a line the report may hold, on its own"
)]
pub struct Report {
    /// A guard ran: false when the program the daemon started was not one.
    pub started: bool,
    /// Why it ended git, if it did.
    pub ended: Option<Ended>,
    /// Why it could not start git, if it could not.
    pub no_git: Option<String>,
    /// That it did not start git: it was ended first.
    pub not_run: bool,
    /// The session the last git runs in.
    pub session: Option<u32>,
    /// That git is gone: it ended, or the guard ended it.
    pub done: bool,
    /// That git ended by its own exit: what it printed is what it had to say.
    pub exited: bool,
    /// What the system refused.
    pub refused: Vec<Refused>,
}

impl Report {
    /// Reads the report at `path`; a missing file is an empty report.
    pub fn read(path: &Path) -> Report {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let mut report = Report::default();
        for line in text.lines() {
            match line.split_once(' ').unwrap_or((line, "")) {
                ("started", _) => report.started = true,
                ("ended", "deadline") => report.ended = Some(Ended::Deadline),
                ("ended", "memory") => report.ended = Some(Ended::Memory),
                ("ended", "output") => report.ended = Some(Ended::Output),
                ("ended", _) => report.ended = Some(Ended::Cancelled),
                ("no-git", why) => report.no_git = Some(why.to_owned()),
                ("not-run", _) => report.not_run = true,
                // A step runs git more than once on one report: an earlier
                // run's `done` and `exited` say nothing of this one.
                ("session", id) => {
                    report.session = id.parse().ok();
                    (report.done, report.exited) = (false, false);
                }
                ("refused", word) => {
                    let all = [Refused::List, Refused::Measure, Refused::Signal];
                    if let Some(what) = all.into_iter().find(|what| what.word() == word)
                        && !report.refused.contains(&what)
                    {
                        report.refused.push(what);
                    }
                }
                ("done", _) => report.done = true,
                ("exited", _) => report.exited = true,
                _ => {}
            }
        }
        report
    }
}

/// Ends what a guard that died left running, as its report at `path` names
/// it. Does nothing when the guard saw git gone: a helper git left running
/// on purpose stays. Call it only when the guard has exited.
pub fn end_left_behind(path: &Path) {
    let report = Report::read(path);
    if let Some(session) = report.session
        && !report.done
    {
        end_session(session, &mut Refusals::new(path));
    }
}

/// Whether this process was started as a guard.
pub fn requested() -> bool {
    std::env::var_os(ENV).is_some()
}

/// The longest pause between two looks at git.
const TICK: Duration = Duration::from_millis(20);
/// How often git's memory is measured.
const MEMORY_EVERY: Duration = Duration::from_millis(100);
/// How long git's streams are read after it exits: a helper it left running
/// on purpose (`git credential-cache`) may hold them open for hours.
const DRAIN: Duration = Duration::from_secs(1);

static SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: i32) {
    SIGNALLED.store(true, Ordering::SeqCst);
}

/// Runs this process as a guard: git with this process's arguments, under
/// the [`Order`] in [`ENV`]. Call it first in `main`.
pub fn run() -> ExitCode {
    let order = std::env::var(ENV)
        .map_err(|error| error.to_string())
        .and_then(|text| serde_json::from_str::<Order>(&text).map_err(|e| e.to_string()));
    let order = match order {
        Ok(order) => order,
        Err(error) => return fail(&format!("{ENV} is not an order: {error}")),
    };
    if let Err(error) = note(&order.report, "started") {
        return fail(&format!(
            "reef cannot write its report {}, so it does not start git: {error}",
            order.report.display()
        ));
    }
    #[allow(unsafe_code, reason = "installing a signal handler")]
    for name in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        // SAFETY: the handler only stores to an atomic.
        if unsafe { signal(name, SigHandler::Handler(on_signal)) }.is_err() {
            return fail("cannot install a signal handler");
        }
    }
    // A deadline already past leaves git no time: do not start what would be
    // ended at once, so the daemon can say nothing was sent.
    let expired = (order.deadline_ms == 0).then_some(Ended::Deadline);
    if let Some(why) = stop_wanted(&order).or(expired) {
        let _ = note(&order.report, "not-run");
        let _ = note(&order.report, &format!("ended {}", why.word()));
        return fail("reef ended git before it started");
    }
    let mut command = Command::new(&order.git);
    command
        .args(std::env::args_os().skip(1))
        .env_remove(ENV)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A session of its own: every helper and ssh git starts is in it, and it
    // has no terminal, so nothing can stop to ask a question.
    #[allow(unsafe_code, reason = "setsid between fork and exec")]
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        command.pre_exec(|| setsid().map(drop).map_err(std::io::Error::from));
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = note(&order.report, &format!("no-git {error}"));
            return fail(&format!("cannot run {}: {error}", order.git.display()));
        }
    };
    let written = Arc::new(AtomicU64::new(0));
    let (done, drained) = mpsc::channel();
    if let Some(out) = child.stdout.take() {
        relay(out, std::io::stdout(), Arc::clone(&written), done.clone());
    }
    if let Some(err) = child.stderr.take() {
        relay(err, std::io::stderr(), Arc::clone(&written), done.clone());
    }
    drop(done);

    let session = child.id();
    let _ = note(&order.report, &format!("session {session}"));
    let mut refusals = Refusals::new(&order.report);
    let (status, ended) = watch(&order, &mut child, &written, &mut refusals);
    let gone = ended.is_none() || {
        end_session(session, &mut refusals);
        if let Err(error) = child.kill()
            && error.kind() == std::io::ErrorKind::PermissionDenied
        {
            refusals.note(Refused::Signal);
        }
        reap(&mut child)
    };
    if gone {
        let _ = note(&order.report, "done");
    }
    let until = Instant::now() + DRAIN;
    while drained
        .recv_timeout(until.saturating_duration_since(Instant::now()))
        .is_ok()
    {}
    // One that wrote past the bound and exited between two looks.
    let ended =
        ended.or_else(|| (written.load(Ordering::Relaxed) > MOST_WRITTEN).then_some(Ended::Output));
    // Not so for a git that something else killed.
    if ended.is_none() && status.is_some_and(|status| status.code().is_some()) {
        let _ = note(&order.report, "exited");
    }
    if let Some(why) = ended {
        let _ = note(&order.report, &format!("ended {}", why.word()));
        return fail(&format!(
            "reef ended git: {}",
            match why {
                Ended::Deadline => "it did not finish in time",
                Ended::Memory => "it used more than the memory limit",
                Ended::Output => "it wrote more than any fetch or push does",
                Ended::Cancelled => "the daemon stopped",
            }
        ));
    }
    status.map_or_else(|| ExitCode::from(128), pass_on)
}

/// Waits for git, until it ends by itself or `order` says to end it.
fn watch(
    order: &Order,
    child: &mut std::process::Child,
    written: &AtomicU64,
    refusals: &mut Refusals<'_>,
) -> (Option<ExitStatus>, Option<Ended>) {
    let started = Instant::now();
    let deadline = Duration::from_millis(order.deadline_ms);
    // Measured at the first look too, which is when a refusal shows.
    let mut measured: Option<Instant> = None;
    let mut pause = Duration::from_millis(1);
    let mut held = 0;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (Some(status), None),
            Ok(None) => {}
            Err(_) => return (None, Some(Ended::Cancelled)),
        }
        let mut why = stop_wanted(order);
        if why.is_none() && started.elapsed() >= deadline {
            why = Some(Ended::Deadline);
        }
        if why.is_none() && measured.is_none_or(|at| at.elapsed() >= MEMORY_EVERY) {
            measured = Some(Instant::now());
            held = session_memory(child.id(), refusals);
        }
        if why.is_none() && held > order.memory {
            why = Some(Ended::Memory);
        }
        // What git wrote is counted at every look: at local speed a flood
        // passes gigabytes between two measures of its processes.
        if why.is_none() && written.load(Ordering::Relaxed) > MOST_WRITTEN {
            why = Some(Ended::Output);
        }
        if why.is_some() {
            return (None, why);
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(TICK);
    }
}

/// Whether something other than git's own run asks for it to end.
fn stop_wanted(order: &Order) -> Option<Ended> {
    let orphaned = u32::try_from(getppid().as_raw()).ok() != Some(order.parent);
    (SIGNALLED.load(Ordering::SeqCst) || orphaned || order.cancel.exists())
        .then_some(Ended::Cancelled)
}

/// git's exit status as this process's: the same code, or the same signal.
fn pass_on(status: ExitStatus) -> ExitCode {
    if let Some(code) = status.code() {
        return ExitCode::from(u8::try_from(code).unwrap_or(128));
    }
    let number = status.signal().unwrap_or_default();
    if let Ok(name) = Signal::try_from(number) {
        #[allow(unsafe_code, reason = "restoring a signal's default action")]
        // SAFETY: SIG_DFL is no handler of ours.
        let restored = unsafe { signal(name, SigHandler::SigDfl) };
        if restored.is_ok() {
            let _ = nix::sys::signal::raise(name);
        }
    }
    ExitCode::from(128_u8.saturating_add(u8::try_from(number).unwrap_or(0)))
}

/// Copies `from` to `to` as it arrives, counting the bytes. A reader that
/// went away is not git's to notice: the rest is read and dropped.
fn relay(
    mut from: impl Read + Send + 'static,
    mut to: impl Write + Send + 'static,
    written: Arc<AtomicU64>,
    done: mpsc::Sender<()>,
) {
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 16 * 1024];
        let mut open = true;
        loop {
            match from.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    // Past the bound nothing more is passed on: between two
                    // looks at git a flood would give the daemon gigabytes.
                    let before = written.fetch_add(read as u64, Ordering::Relaxed);
                    open = open
                        && before + read as u64 <= MOST_WRITTEN
                        && to
                            .write_all(&buffer[..read])
                            .and_then(|()| to.flush())
                            .is_ok();
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = done.send(());
    });
}

/// Appends `line` to the report.
fn note(report: &Path, line: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(report)?;
    writeln!(file, "{}", line.replace('\n', " "))
}

/// `why` as git would print it, so jj keeps it in its error.
fn fail(why: &str) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "fatal: {why}");
    ExitCode::from(128)
}

/// What the system has refused this process, each written once to a report.
struct Refusals<'a> {
    report: &'a Path,
    noted: Vec<Refused>,
}

impl<'a> Refusals<'a> {
    fn new(report: &'a Path) -> Refusals<'a> {
        Refusals {
            report,
            noted: Vec::new(),
        }
    }

    fn note(&mut self, what: Refused) {
        if !self.noted.contains(&what) {
            self.noted.push(what);
            let _ = note(self.report, &format!("refused {}", what.word()));
        }
    }
}

/// How long git is waited for after it was killed: where signals are refused
/// it runs on, and the guard must end all the same.
const REAP: Duration = Duration::from_secs(5);

/// Whether git is gone, waiting at most [`REAP`].
fn reap(child: &mut std::process::Child) -> bool {
    let until = Instant::now() + REAP;
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Whether a report's `session` may be ended: never 0 or 1, which on macOS
/// holds nearly every process of the user, and never the caller's own, so a
/// wrong report cannot end the daemon and what it runs.
fn may_end(session: u32) -> bool {
    let own = nix::unistd::getsid(None)
        .ok()
        .and_then(|own| u32::try_from(own.as_raw()).ok());
    session > 1 && own.is_some_and(|own| own != session)
}

/// Kills git's process group, which needs no list of processes, and every
/// process of `session`, again until none is left: one may fork while the
/// others die.
fn end_session(session: u32, refusals: &mut Refusals<'_>) {
    let Some(leader) = i32::try_from(session).ok().filter(|_| may_end(session)) else {
        return;
    };
    let leader = Pid::from_raw(leader);
    let until = Instant::now() + REAP;
    loop {
        // macOS answers EPERM for a group of zombies only, so the leader is
        // asked before that counts as a refusal.
        if killpg(leader, Signal::SIGKILL) == Err(Errno::EPERM)
            && kill(leader, None) == Err(Errno::EPERM)
        {
            refusals.note(Refused::Signal);
        }
        let members = members(session, refusals);
        if members.is_empty() || Instant::now() >= until {
            return;
        }
        let (mut killed, mut refused) = (false, false);
        for pid in members {
            match kill(Pid::from_raw(pid), Signal::SIGKILL) {
                Ok(()) => killed = true,
                Err(Errno::EPERM) => refused = true,
                Err(_) => {}
            }
        }
        if refused {
            refusals.note(Refused::Signal);
            if !killed {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The living processes of `session`.
fn members(session: u32, refusals: &mut Refusals<'_>) -> Vec<i32> {
    let Ok(session) = i32::try_from(session) else {
        return Vec::new();
    };
    let Some(all) = all_processes() else {
        refusals.note(Refused::List);
        return Vec::new();
    };
    all.into_iter()
        .filter(|pid| {
            nix::unistd::getsid(Some(Pid::from_raw(*pid))).is_ok_and(|sid| sid.as_raw() == session)
                && alive(*pid)
        })
        .collect()
}

/// The memory `session`'s processes hold that is not a mapped file: git maps
/// its packs, which the system takes back when it needs to.
fn session_memory(session: u32, refusals: &mut Refusals<'_>) -> u64 {
    let mut held = 0_u64;
    for pid in members(session, refusals) {
        match memory_of(pid) {
            Some(bytes) => held = held.saturating_add(bytes),
            None => refusals.note(Refused::Measure),
        }
    }
    held
}

/// Every process's id; `None` where listing them is refused.
#[cfg(target_os = "linux")]
fn all_processes() -> Option<Vec<i32>> {
    let listed = std::fs::read_dir("/proc").ok()?;
    Some(
        listed
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect(),
    )
}

#[cfg(target_os = "linux")]
fn alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(") ")
                .map(|(_, rest)| !rest.starts_with('Z'))
        })
        .unwrap_or(false)
}

/// What `pid` holds, 0 for one that is gone; `None` where reading it is
/// refused.
#[cfg(target_os = "linux")]
fn memory_of(pid: i32) -> Option<u64> {
    let status = match std::fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(status) => status,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return None,
        Err(_) => return Some(0),
    };
    Some(
        status
            .lines()
            .filter_map(|line| line.strip_prefix("RssAnon:"))
            .filter_map(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
            .map(|kib| kib.saturating_mul(1024))
            .sum(),
    )
}

#[cfg(target_os = "macos")]
fn all_processes() -> Option<Vec<i32>> {
    #[allow(unsafe_code, reason = "listing processes")]
    // SAFETY: a null buffer asks for the count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let count = usize::try_from(count).ok().filter(|count| *count > 0)?;
    let mut pids = vec![0_i32; count + 64];
    let bytes = i32::try_from(size_of_val(pids.as_slice())).unwrap_or(i32::MAX);
    #[allow(unsafe_code, reason = "listing processes")]
    // SAFETY: the buffer is `bytes` long.
    let filled = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(usize::try_from(filled).ok().filter(|filled| *filled > 0)?);
    pids.retain(|pid| *pid > 0);
    Some(pids)
}

/// `proc_listallpids` leaves zombies out, and `getsid` refuses them.
#[cfg(target_os = "macos")]
fn alive(_: i32) -> bool {
    true
}

#[cfg(target_os = "macos")]
fn memory_of(pid: i32) -> Option<u64> {
    #[allow(unsafe_code, reason = "a plain C struct")]
    // SAFETY: all zeroes is a valid rusage_info_v2.
    let mut usage: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    #[allow(unsafe_code, reason = "reading a process's memory footprint")]
    // SAFETY: the flavor matches the struct.
    let read = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V2,
            std::ptr::from_mut(&mut usage).cast(),
        )
    };
    match read {
        0 => Some(usage.ri_phys_footprint),
        _ if Errno::last() == Errno::EPERM => None,
        _ => Some(0),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn all_processes() -> Option<Vec<i32>> {
    Some(Vec::new())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn alive(_: i32) -> bool {
    false
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn memory_of(_: i32) -> Option<u64> {
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_session_of_gits_may_be_ended() {
        let own = u32::try_from(nix::unistd::getsid(None).unwrap().as_raw()).unwrap();
        assert!(!may_end(0));
        assert!(!may_end(1));
        assert!(!may_end(own));
        assert!(may_end(own + 1));
    }

    #[test]
    fn reports_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report");
        assert_eq!(Report::read(&path), Report::default());
        for line in ["started", "ended memory", "no-git it is not\nthere"] {
            note(&path, line).unwrap();
        }
        assert_eq!(
            Report::read(&path),
            Report {
                started: true,
                ended: Some(Ended::Memory),
                no_git: Some("it is not there".to_owned()),
                ..Report::default()
            }
        );
        // An earlier run's end says nothing of the next one.
        for line in ["done", "exited", "session 7"] {
            note(&path, line).unwrap();
        }
        let report = Report::read(&path);
        assert!(!report.done && !report.exited, "{report:?}");
    }
}
