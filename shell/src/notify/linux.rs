//! Banners through `org.freedesktop.Notifications` (R3.41). Linux has no
//! permission to read: the desktop's notification service either answers or
//! does not, and the menu says so only when none does.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;

use reef_client::web::WebPath;
use reef_shell::menu::Notices;
use reef_shell::notice::Note;
use reef_shell::{Command, ShellHandle};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::Value;

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const INTERFACE: &str = "org.freedesktop.Notifications";

/// What `post` and `retract` hand the notify thread.
enum Job {
    Post(Note),
    Retract(Vec<String>),
}

/// The queue the shell adapter's calls write to, set by `init`.
static QUEUE: OnceLock<Sender<Job>> = OnceLock::new();

/// The activation token the desktop gave the last banner, for the window to
/// raise itself with on Wayland.
static TOKEN: Mutex<Option<String>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The pending activation token, taken once by the window.
pub fn take_activation_token() -> Option<String> {
    lock(&TOKEN).take()
}

/// Starts the notify thread and connects to the session bus there.
pub fn init(shell: ShellHandle) {
    let (tx, rx) = mpsc::channel();
    let _ = QUEUE.set(tx);
    let posted = Arc::new(Mutex::new(Posted::default()));
    let started = thread::Builder::new()
        .name("reef-notify".to_owned())
        .spawn(move || serve(shell, rx, posted));
    if let Err(error) = started {
        tracing::warn!(%error, "the notification thread did not start");
    }
}

/// Posts a banner; posting its identifier again replaces it. Returns at once.
pub fn post(note: &Note) {
    if let Some(queue) = QUEUE.get() {
        let _ = queue.send(Job::Post(note.clone()));
    }
}

/// Takes banners back. Returns at once.
pub fn retract(ids: &[String]) {
    if let Some(queue) = QUEUE.get() {
        let _ = queue.send(Job::Retract(ids.to_vec()));
    }
}

/// The keys this run posted, the server's id for each, and the id's page.
#[derive(Default)]
pub struct Posted {
    by_key: HashMap<String, u32>,
    by_id: HashMap<u32, (String, WebPath)>,
}

impl Posted {
    /// The id to replace for `key`, or 0 for a new banner.
    pub fn replaces(&mut self, key: &str) -> u32 {
        self.by_key.get(key).copied().unwrap_or(0)
    }

    /// Records the server's `id` for `key`, opening `open` on a click.
    pub fn posted(&mut self, key: String, id: u32, open: WebPath) {
        if let Some(old) = self.by_key.insert(key.clone(), id) {
            self.by_id.remove(&old);
        }
        self.by_id.insert(id, (key, open));
    }

    /// Whether `id` is one this run posted and still knows.
    pub fn knows(&self, id: u32) -> bool {
        self.by_id.contains_key(&id)
    }

    /// Forgets `id` and returns the page it opened, if it was a known one.
    /// The key stays mapped so a later retract still names the banner.
    pub fn closed(&mut self, id: u32) -> Option<WebPath> {
        self.by_id.remove(&id).map(|(_, open)| open)
    }

    /// The ids of the known keys in `keys`, each forgotten.
    pub fn retract(&mut self, keys: &[String]) -> Vec<u32> {
        keys.iter()
            .filter_map(|key| {
                let id = self.by_key.remove(key)?;
                self.by_id.remove(&id);
                Some(id)
            })
            .collect()
    }
}

fn serve(shell: ShellHandle, rx: Receiver<Job>, posted: Arc<Mutex<Posted>>) {
    let ready = Connection::session().and_then(|connection| {
        let proxy = Proxy::new(&connection, SERVICE, PATH, INTERFACE)?;
        let _: (String, String, String, String) = proxy.call("GetServerInformation", &())?;
        Ok(proxy)
    });
    let proxy = match ready {
        Ok(proxy) => proxy,
        Err(error) => {
            tracing::debug!(%error, "no notification service answers");
            shell.send(Command::Notifications(Notices::Unavailable));
            for _ in rx {}
            return;
        }
    };
    shell.send(Command::Notifications(Notices::On));
    spawn_signals(&proxy, &shell, &posted);
    for job in rx {
        match job {
            Job::Post(note) => post_one(&shell, &proxy, &posted, &note),
            Job::Retract(keys) => retract_keys(&shell, &proxy, &posted, &keys),
        }
    }
}

fn post_one(shell: &ShellHandle, proxy: &Proxy<'static>, posted: &Mutex<Posted>, note: &Note) {
    let replaces_id = lock(posted).replaces(&note.id);
    let actions = ["default", "Open"];
    let mut hints = HashMap::new();
    hints.insert("desktop-entry", Value::from("Reef"));
    hints.insert("urgency", Value::from(1_u8));
    let sent: zbus::Result<u32> = proxy.call(
        "Notify",
        &(
            "Reef",
            replaces_id,
            "reef-app",
            note.title.as_str(),
            note.body.as_str(),
            &actions[..],
            hints,
            -1_i32,
        ),
    );
    match sent {
        Ok(id) => {
            lock(posted).posted(note.id.clone(), id, note.open.clone());
            shell.send(Command::Notifications(Notices::On));
        }
        Err(error) => {
            tracing::warn!(%error, "a banner was not posted");
            shell.send(Command::Notifications(Notices::Unavailable));
        }
    }
}

fn retract_keys(
    shell: &ShellHandle,
    proxy: &Proxy<'static>,
    posted: &Mutex<Posted>,
    keys: &[String],
) {
    let ids = lock(posted).retract(keys);
    for id in ids {
        if let Err(error) = proxy.call::<_, _, ()>("CloseNotification", &(id,)) {
            tracing::warn!(%error, "a banner was not closed");
            shell.send(Command::Notifications(Notices::Unavailable));
        }
    }
}

fn spawn_signals(proxy: &Proxy<'static>, shell: &ShellHandle, posted: &Arc<Mutex<Posted>>) {
    let proxy = proxy.clone();
    let shell = shell.clone();
    let posted = Arc::clone(posted);
    let started = thread::Builder::new()
        .name("reef-notify-signals".to_owned())
        .spawn(move || {
            let signals = match proxy.receive_all_signals() {
                Ok(signals) => signals,
                Err(error) => {
                    tracing::warn!(%error, "notification signals did not start");
                    return;
                }
            };
            for message in signals {
                let member = message.header().member().map(|name| name.to_string());
                match member.as_deref() {
                    Some("ActionInvoked") => {
                        if let Ok((id, _)) = message.body().deserialize::<(u32, String)>()
                            && let Some(path) = lock(&posted).closed(id)
                        {
                            shell.send(Command::Open(path));
                        }
                    }
                    Some("ActivationToken") => {
                        if let Ok((id, token)) = message.body().deserialize::<(u32, String)>() {
                            let known = lock(&posted).knows(id);
                            if known {
                                *lock(&TOKEN) = Some(token);
                            }
                        }
                    }
                    Some("NotificationClosed") => {
                        if let Ok((id, _)) = message.body().deserialize::<(u32, u32)>() {
                            let _ = lock(&posted).closed(id);
                        }
                    }
                    _ => {}
                }
            }
        });
    if let Err(error) = started {
        tracing::warn!(%error, "the notification signal thread did not start");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(open: &str) -> WebPath {
        WebPath::parse(open).unwrap()
    }

    #[test]
    fn knows_names_only_posted_ids() {
        let mut posted = Posted::default();
        assert!(!posted.knows(1), "an id this run did not post is unknown");
        posted.posted("a".to_owned(), 1, path("/repos/r/items/help:r:1"));
        assert!(posted.knows(1));
        posted.posted("a".to_owned(), 2, path("/repos/r/items/help:r:1"));
        assert!(!posted.knows(1), "a replaced id is forgotten");
        assert!(posted.knows(2));
        posted.closed(2);
        assert!(!posted.knows(2), "a closed id is forgotten");
    }

    #[test]
    fn a_key_posted_again_replaces_its_id() {
        let mut posted = Posted::default();
        assert_eq!(posted.replaces("a"), 0);
        posted.posted("a".to_owned(), 1, path("/repos/r/items/help:r:1"));
        assert_eq!(posted.replaces("a"), 1);
        posted.posted("a".to_owned(), 2, path("/repos/r/items/help:r:1"));
        assert_eq!(posted.replaces("a"), 2);
        assert_eq!(posted.closed(1), None, "the replaced id is forgotten");
    }

    #[test]
    fn a_closed_banner_is_forgotten() {
        let mut posted = Posted::default();
        let open = path("/repos/r/items/help:r:1");
        posted.posted("a".to_owned(), 7, open.clone());
        assert_eq!(posted.closed(7), Some(open));
        assert_eq!(posted.closed(7), None, "the id is forgotten");
        assert_eq!(
            posted.retract(&["a".to_owned()]),
            vec![7],
            "a later retract still names the key"
        );
    }

    #[test]
    fn retract_names_known_keys_only() {
        let mut posted = Posted::default();
        posted.posted("a".to_owned(), 3, path("/repos/r/items/help:r:1"));
        posted.posted("b".to_owned(), 4, path("/repos/r/items/help:r:2"));
        assert_eq!(
            posted.retract(&["a".to_owned(), "missing".to_owned()]),
            vec![3]
        );
        assert_eq!(posted.replaces("a"), 0);
        assert_eq!(posted.replaces("b"), 4);
        assert_eq!(posted.closed(3), None);
        assert_eq!(posted.retract(&["a".to_owned()]), Vec::<u32>::new());
    }
}
