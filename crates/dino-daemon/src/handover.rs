//! dinod becoming another dino in place (a newer one, as an update installs it), its sessions
//! going on. It becomes that dino in the same process (`exec`), so the programs in its terminals
//! stay its children and whatever started it (launchd) sees no change, and the descriptors it
//! keeps open across that are the next dinod's from the start: each terminal's master, the socket
//! clients connect to, the proxy's listening sockets. What isn't on disk already goes in a record
//! the next dinod reads as it starts: which descriptor is what, each terminal's program and size,
//! what the proxy knows that running agents count on (`dino_proxy::Kept`), and the sessions closed
//! with time left to undo it. Each terminal's screen is kept beside it, whole, and nothing of a
//! terminal is read between that and the next dinod's first read (`dino_term::hold_unread`).
//!
//! `dino restart` asks for it (crates/dino/src/client.rs), and starts dinod as after `dino stop`
//! whenever this doesn't come through: the dino asked can't take over (it says why, and goes on),
//! or the one taking over can't read the record or doesn't get to serving in `TAKES` (it ends).

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dino_term::Pane;

use serde::{Deserialize, Serialize};

use crate::{Daemon, SavedSession, agentserver};

/// The record's form: a dino takes over only from one that writes the form it reads.
pub const FORMAT: u32 = 1;
/// Names the record to the dino started over this one.
const ENV: &str = "DINO_HANDOVER";
/// How long the dino taking over has to get to serving. One that doesn't holds every session
/// where nothing reaches it: it ends, and the next dinod resumes them.
const TAKES: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
struct Record {
    format: u32,
    /// The build that wrote it, for the log.
    from: String,
    /// When the terminals were last read, in Unix milliseconds.
    unread_since: u64,
    socket: RawFd,
    lock: RawFd,
    proxy: RawFd,
    remote: RawFd,
    kept: dino_proxy::Kept,
    launchd: Option<String>,
    terminals: Vec<Terminal>,
    #[serde(default)]
    closed: Vec<Closed>,
}

/// A session's terminal, its program running, and what the session knew of it that only starting
/// the program again would tell.
#[derive(Serialize, Deserialize)]
pub(crate) struct Terminal {
    pub id: String,
    pub master: RawFd,
    pub pid: u32,
    pub cols: u16,
    pub rows: u16,
    /// Where the session started.
    pub cwd: PathBuf,
    /// Where its agent serves its own API.
    #[serde(default)]
    pub server: Option<agentserver::Address>,
    #[serde(default)]
    pub reach: Vec<String>,
}

/// A session closed with time left to undo it: where it was in the list, and how long is left.
#[derive(Serialize, Deserialize)]
pub(crate) struct Closed {
    pub session: SavedSession,
    pub at: usize,
    pub left_ms: u64,
}

/// What this dinod was handed as it started, until each part is taken.
pub(crate) struct Carried {
    pub socket: std::os::unix::net::UnixListener,
    pub lock: std::fs::File,
    pub proxy: Option<dino_proxy::Carried>,
}

struct Taken {
    since: Instant,
    unread_since: u64,
    count: usize,
    /// Each with the pane that shows what its terminal did, once that's read.
    terminals: HashMap<String, (Terminal, std::thread::JoinHandle<Arc<Pane>>)>,
    closed: Vec<Closed>,
}

/// dinod ends one way at a time: becoming another dino (held through `go`), or stopping (held
/// for good). A stop asked while it was becoming another dino was answered, its sessions closed,
/// and dinod went on as the new dino all the same.
pub(crate) static ENDING: Mutex<()> = Mutex::new(());
/// A stop is waiting for `ENDING`: `go` gives way to it.
pub(crate) static STOPPING: AtomicBool = AtomicBool::new(false);

/// Set for dinod by what keeps it under launchd when that is the app's executable and can become,
/// on SIGUSR2, the app's executable as it is on disk by then (the app's `DinodHost`). macOS gives
/// what dinod starts the privacy permissions of that process's app: once an update has put a new
/// app in its place, it's the new one's again only when both have become it.
const HOST_ENV: &str = "DINO_HOST_BECOMES";
static HOST: AtomicBool = AtomicBool::new(false);

/// As dinod starts, before any thread: whether what keeps it can become the new app (`HOST_ENV`),
/// kept out of what dinod starts.
pub(crate) fn note_host() {
    if std::env::var_os(HOST_ENV).is_some() {
        // SAFETY: before dinod starts any thread.
        unsafe { std::env::remove_var(HOST_ENV) };
        HOST.store(true, Ordering::SeqCst);
    }
}

/// An app can keep its sessions running across an update of itself: dinod becomes the new dino,
/// and under launchd what keeps it becomes the new app.
pub(crate) fn keeps_sessions() -> bool {
    crate::LAUNCHD_LABEL.get().is_none() || HOST.load(Ordering::SeqCst)
}

static TAKEN: Mutex<Option<Taken>> = Mutex::new(None);
static SERVING: AtomicBool = AtomicBool::new(false);
/// This dinod's own socket and lock, to hand on in turn.
pub(crate) static OWN: Mutex<Option<(RawFd, RawFd)>> = Mutex::new(None);

fn dir(home: &Path) -> PathBuf {
    home.join("handover")
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn close_on_exec(fd: RawFd, on: bool) {
    // SAFETY: flags of a descriptor of ours.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, if on { flags | libc::FD_CLOEXEC } else { flags & !libc::FD_CLOEXEC });
        }
    }
}

/// Become the dino at `exe`, the sessions going on. Returns only when it couldn't, with why:
/// dinod goes on as it was.
pub(crate) fn go(d: &Daemon, exe: &Path) -> anyhow::Error {
    // It reads the record this one writes, or it isn't asked to take over.
    let theirs = std::process::Command::new(exe).arg("handover-format").output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if theirs.as_deref() != Some(&FORMAT.to_string()) {
        return anyhow::anyhow!("{} doesn't take over from this dino (its record's form: {theirs:?}, this one's: {FORMAT})", exe.display());
    }
    let Some((socket, lock)) = *OWN.lock().unwrap() else { return anyhow::anyhow!("no socket to hand over") };
    // As for a stop: what a dinod started afresh resumes from, should the one taking over end.
    crate::save(d);
    crate::save_live_screens(d, true);
    // What only this process holds ends with it; the next one starts its own.
    crate::lid::stop(d);
    crate::awake::stop(d);
    for s in d.previews.lock().unwrap().drain(..) {
        s.stop();
    }
    let now = Instant::now();
    let closed: Vec<_> = d.closed.lock().unwrap().iter().filter(|c| !c.session.pane.is_exited()).map(|c| (c.session.clone(), c.at, c.until.saturating_duration_since(now))).collect();
    let record_closed = closed.iter().map(|(s, at, left)| Closed { session: crate::snapshot(d, s), at: *at, left_ms: left.as_millis() as u64 }).collect();
    let sessions = d.sessions.lock().unwrap().clone();
    // No terminal is read from here on.
    let gate = dino_term::hold_unread();
    let home = &d.home;
    let _ = std::fs::remove_dir_all(dir(home));
    if let Err(e) = std::fs::create_dir_all(dir(home)) {
        return anyhow::anyhow!("couldn't keep the terminals' screens: {e}");
    }
    let unread_since = now_ms();
    let mut terminals = vec![];
    for s in sessions.iter().chain(closed.iter().map(|c| &c.0)).filter(|s| !s.pane.is_exited()) {
        let (Some(master), Some(pid)) = (s.pane.master_fd(), s.pane.pid()) else { continue };
        let (cols, rows) = s.pane.size();
        terminals.push(Terminal { id: s.id.clone(), master, pid, cols, rows, cwd: s.cwd.clone(), server: s.server.clone(), reach: s.reach.clone() });
    }
    // Their screens, scrollback and all, each on a thread of its own: that's most of the wait.
    let screens = std::thread::scope(|scope| {
        let live = sessions.iter().chain(closed.iter().map(|c| &c.0)).filter(|s| terminals.iter().any(|t| t.id == s.id));
        let writing: Vec<_> = live.map(|s| scope.spawn(|| crate::write_private(&dir(home).join(&s.id), &s.pane.replay(dino_term::MAX_HISTORY)))).collect();
        writing.into_iter().try_for_each(|w| w.join().unwrap_or_else(|_| Err(std::io::Error::other("it panicked"))))
    });
    if let Err(e) = screens {
        let _ = std::fs::remove_dir_all(dir(home));
        return anyhow::anyhow!("couldn't keep the terminals' screens: {e}");
    }
    let (proxy, remote) = d.proxy.listeners();
    let record = Record {
        format: FORMAT,
        from: crate::BUILD.get().cloned().flatten().unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
        unread_since,
        socket,
        lock,
        proxy: proxy.as_raw_fd(),
        remote: remote.as_raw_fd(),
        kept: d.proxy.kept(),
        launchd: crate::LAUNCHD_LABEL.get().cloned(),
        terminals,
        closed: record_closed,
    };
    // Private: it holds the proxy's secret, until the next dinod has read it.
    let path = dir(home).join("record.json");
    if let Err(e) = crate::write_private(&path, &serde_json::to_vec(&record).unwrap_or_default()) {
        let _ = std::fs::remove_dir_all(dir(home));
        return anyhow::anyhow!("couldn't write the record: {e}");
    }
    let kept: Vec<RawFd> = [record.socket, record.lock, record.proxy, record.remote].into_iter().chain(record.terminals.iter().map(|t| t.master)).collect();
    for fd in &kept {
        close_on_exec(*fd, false);
    }
    // In a debug build, for the tests: time for a stop to be asked meanwhile.
    if cfg!(debug_assertions) && std::env::var("DINO_HANDOVER_TEST").as_deref() == Ok("slow") {
        std::thread::sleep(Duration::from_secs(1));
    }
    let mut cmd = std::process::Command::new(exe);
    std::os::unix::process::CommandExt::arg0(&mut cmd, "dino");
    cmd.arg("daemon").env(ENV, &path);
    if HOST.load(Ordering::SeqCst) {
        cmd.env(HOST_ENV, "1");
    }
    // Only returns if it failed: this dinod goes on, its descriptors its own again.
    let e = if STOPPING.load(Ordering::SeqCst) {
        std::io::Error::other("dinod was asked to stop meanwhile")
    } else {
        eprintln!("{} dinod handing {} terminals over to {}", crate::stamp(), record.terminals.len(), exe.display());
        std::os::unix::process::CommandExt::exec(&mut cmd)
    };
    for fd in &kept {
        close_on_exec(*fd, true);
    }
    let _ = std::fs::remove_dir_all(dir(home));
    drop(gate);
    anyhow::anyhow!("couldn't start {}: {e}", exe.display())
}

/// As dinod starts, before any thread: what the dinod before it in this process handed it, if it
/// was started that way. With a record it can't read it ends: every terminal closes with it, and
/// the dinod started next resumes the sessions, as after one that crashed.
pub(crate) fn begin() -> Option<Carried> {
    let path = std::env::var_os(ENV)?;
    // SAFETY: before dinod starts any thread.
    unsafe { std::env::remove_var(ENV) };
    let since = Instant::now();
    let record: Option<Record> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).filter(|r: &Record| r.format == FORMAT);
    // Its secret isn't left on disk.
    let _ = std::fs::remove_file(&path);
    // In a debug build, for the tests: a dino that can't read the record, or never gets to serving.
    let test = if cfg!(debug_assertions) { std::env::var("DINO_HANDOVER_TEST").ok() } else { None };
    let Some(record) = record.filter(|_| test.as_deref() != Some("unreadable")) else {
        eprintln!("{} dinod: couldn't read what the dino before it handed over: it ends, and the next dinod resumes its sessions", crate::stamp());
        std::process::exit(1);
    };
    let takes = if test.is_some() { Duration::from_secs(2) } else { TAKES };
    std::thread::spawn(move || {
        std::thread::sleep(takes);
        if !SERVING.load(Ordering::SeqCst) {
            eprintln!("{} dinod: not serving {} s after taking over: it ends, and the next dinod resumes its sessions", crate::stamp(), takes.as_secs());
            // SAFETY: ends the process at once, whatever the thread that is stuck holds.
            unsafe { libc::_exit(1) };
        }
    });
    if test.as_deref() == Some("hangs") {
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
    for fd in [record.socket, record.lock, record.proxy, record.remote].into_iter().chain(record.terminals.iter().map(|t| t.master)) {
        close_on_exec(fd, true);
    }
    if let Some(label) = record.launchd {
        let _ = crate::LAUNCHD_LABEL.set(label);
    }
    eprintln!("{} dinod taking over {} terminals from {}", crate::stamp(), record.terminals.len(), record.from);
    // What the dinod before started besides: nothing waits for those, so each is waited for here
    // as it ends, rather than left a zombie.
    for pid in dino_core::procinfo::children_of(std::process::id()).into_iter().filter(|p| !record.terminals.iter().any(|t| t.pid == *p)) {
        std::thread::spawn(move || {
            // SAFETY: a child of this process that nothing else waits for.
            unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0) };
        });
    }
    // Their screens are read from here on, each on a thread of its own, while dinod starts.
    let screens = Path::new(&path).parent().map(Path::to_path_buf).unwrap_or_default();
    let showing = |t: &Terminal| {
        let (file, cols, rows) = (screens.join(&t.id), t.cols, t.rows);
        std::thread::spawn(move || Pane::showing(cols, rows, &std::fs::read(file).unwrap_or_default()))
    };
    let terminals: HashMap<_, _> = record.terminals.into_iter().map(|t| (t.id.clone(), (showing(&t), t))).map(|(id, (pane, t))| (id, (t, pane))).collect();
    *TAKEN.lock().unwrap() = Some(Taken { since, unread_since: record.unread_since, count: terminals.len(), terminals, closed: record.closed });
    // SAFETY: descriptors the dinod before left open for this one, named in its record; each is
    // owned once, here.
    unsafe {
        Some(Carried {
            socket: std::os::unix::net::UnixListener::from_raw_fd(record.socket),
            lock: std::fs::File::from_raw_fd(record.lock),
            proxy: Some(dino_proxy::Carried { listener: std::net::TcpListener::from_raw_fd(record.proxy), remote: std::net::TcpListener::from_raw_fd(record.remote), kept: record.kept }),
        })
    }
}

/// Whether this dinod took over from one before it in this process.
pub(crate) fn carried() -> bool {
    TAKEN.lock().unwrap().is_some()
}

/// Session `id`'s terminal was handed over, and not taken yet.
pub(crate) fn has(id: &str) -> bool {
    TAKEN.lock().unwrap().as_ref().is_some_and(|t| t.terminals.contains_key(id))
}

/// The terminal handed over for session `id`, and the pane showing what it did, once.
pub(crate) fn take(id: &str) -> Option<(Terminal, OwnedFd, Arc<Pane>)> {
    let (t, pane) = TAKEN.lock().unwrap().as_mut()?.terminals.remove(id)?;
    // SAFETY: as in `begin`; taken out of the map, so owned once.
    let master = unsafe { OwnedFd::from_raw_fd(t.master) };
    Some((t, master, pane.join().ok()?))
}

/// The sessions that were closed with time left to undo it, once.
pub(crate) fn closed() -> Vec<Closed> {
    TAKEN.lock().unwrap().as_mut().map(|t| std::mem::take(&mut t.closed)).unwrap_or_default()
}

/// The sessions are back. Terminals handed over that none of them took (none was saved for them):
/// their programs stop.
pub(crate) fn settle(home: &Path) {
    let left: Vec<Terminal> = TAKEN.lock().unwrap().as_mut().map(|t| t.terminals.drain().map(|(_, (t, _))| t).collect()).unwrap_or_default();
    for t in left {
        eprintln!("{} dinod: no session for the terminal handed over as {}: stopping its program", crate::stamp(), t.id);
        // SAFETY: as in `take`.
        drop(unsafe { OwnedFd::from_raw_fd(t.master) });
        dino_term::stop(t.pid);
    }
    let _ = std::fs::remove_dir_all(dir(home));
}

/// dinod answers its socket from now on. After taking over, how long that took is logged: the
/// time nothing read the terminals or answered, of which this dinod's own start.
pub(crate) fn serving() {
    SERVING.store(true, Ordering::SeqCst);
    if let Some(t) = TAKEN.lock().unwrap().as_ref() {
        if HOST.load(Ordering::SeqCst) {
            // SAFETY: a signal to this process's parent, which asked for it (`HOST_ENV`).
            unsafe { libc::kill(libc::getppid(), libc::SIGUSR2) };
        }
        eprintln!(
            "{} dinod took over {} terminals: unanswered for {} ms, {} ms of it this dino starting",
            crate::stamp(),
            t.count,
            now_ms().saturating_sub(t.unread_since),
            t.since.elapsed().as_millis()
        );
    }
}
