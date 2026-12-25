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
//! What isn't handed over starts as it does after dinod restarts: what a shell's last command
//! printed and how it ended, notices not yet read, Codex models found unavailable, which account
//! answered whom. What would be worse than that, or wrong on screen, is: the folder a shell is in,
//! the builds left running by sessions before, the accounts found spent and their usage windows, an
//! agent on its way back to its shell (a dino before that says nothing of one: it isn't had back).
//!
//! `dino restart` asks for it (crates/dino/src/client.rs), and starts dinod as after `dino stop`
//! whenever this doesn't come through: the dino asked can't take over (it says why, and goes on),
//! or the one taking over can't read the record or doesn't get to serving in `TAKES` (it ends).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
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
    /// Builds found running for no session when dinod started, still offered to be stopped.
    #[serde(default)]
    leftovers: Vec<(dino_core::ipc::Leftover, u64)>,
    /// The `dino whatsapp run` dinod keeps running (see `whatsapp`), its process id, and when it
    /// started (ms since the epoch).
    #[serde(default)]
    whatsapp: Option<u32>,
    #[serde(default)]
    whatsapp_since: Option<u64>,
    /// Which build of dino it runs (see `whatsapp::build`).
    #[serde(default)]
    whatsapp_build: Option<String>,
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
    /// The folder its shell said it is in.
    #[serde(default)]
    pub shell_cwd: Option<String>,
    /// Something typed into it may be in its input, unsent (see `peers::Draft`).
    #[serde(default)]
    pub draft: bool,
    /// An agent typed into it that has gone or is on its way back, and whether its shell has drawn
    /// a prompt since.
    #[serde(default)]
    pub back: Option<(crate::typed::Back, bool)>,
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
    leftovers: Vec<(dino_core::ipc::Leftover, u64)>,
    whatsapp: Option<crate::whatsapp::Handed>,
}

/// dinod ends one way at a time: becoming another dino (held through `go`), or stopping (held
/// for good). A stop asked while it was becoming another dino was answered, its sessions closed,
/// and dinod went on as the new dino all the same.
pub(crate) static ENDING: Mutex<()> = Mutex::new(());
/// Held (shared) while something is typed into an agent, and until whoever asked has their answer:
/// `go` waits for those. The next dinod would leave its text in there without its Return.
pub(crate) static GIVING: RwLock<()> = RwLock::new(());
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

/// The form the sessions are handed over in, when an app can keep them running across an update
/// of itself: dinod becomes the new dino, and under launchd what keeps it becomes the new app.
pub(crate) fn hands_over() -> Option<u32> {
    (crate::LAUNCHD_LABEL.get().is_none() || HOST.load(Ordering::SeqCst)).then_some(FORMAT)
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

/// Become the dino at `exe` (`dino daemon`) in this process, with `env` in its environment and
/// only `keep`, its standard input and its outputs open in it. Returns only when it couldn't.
///
/// Nothing else crosses: what a library opened without close-on-exec stayed open in every dinod
/// after (macOS's `com.apple.netsrc` socket, one more each time). `posix_spawn` as "a more
/// featureful execve" (`POSIX_SPAWN_SETEXEC`) keeps open the descriptors it is told to and no
/// other (`POSIX_SPAWN_CLOEXEC_DEFAULT`).
///
/// It closes the ones marked close-on-exec before it looks at that list, though (a listed one
/// still marked is "Bad file descriptor"), so `keep` are unmarked first, as late as can be: a
/// program another thread starts between that and the call gets them too, dinod's lock and every
/// terminal among them, for as long as it runs. Nothing holds those starts off; macOS has no way
/// to change the marks for this thread alone, as Linux does below.
#[cfg(target_os = "macos")]
fn become_dino(exe: &Path, env: &[(&str, &OsStr)], keep: &[RawFd]) -> std::io::Error {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        /// spawn.h, not in libc: `fd` stays open in the new program.
        fn posix_spawn_file_actions_addinherit_np(actions: *mut libc::posix_spawn_file_actions_t, fd: libc::c_int) -> libc::c_int;
    }
    let c = |bytes: Vec<u8>| CString::new(bytes).map_err(|_| std::io::Error::other("a NUL in its path or environment"));
    let pointers = |of: &[CString]| of.iter().map(|s| s.as_ptr().cast_mut()).chain([std::ptr::null_mut()]).collect::<Vec<_>>();
    let run = || -> std::io::Result<std::io::Error> {
        let path = c(exe.as_os_str().as_bytes().to_vec())?;
        let args = [c(b"dino".to_vec())?, c(b"daemon".to_vec())?];
        let own = std::env::vars_os().filter(|(k, _)| !env.iter().any(|(e, _)| k == e));
        let vars = own.chain(env.iter().map(|(k, v)| (k.into(), v.into()))).map(|(k, v)| c([k.as_bytes(), b"=", v.as_bytes()].concat()));
        let vars = vars.collect::<std::io::Result<Vec<_>>>()?;
        let (argv, envp) = (pointers(&args), pointers(&vars));
        // SAFETY: both objects are made and freed here; the strings outlive the call.
        unsafe {
            let (mut attr, mut actions) = (std::mem::zeroed(), std::mem::zeroed());
            libc::posix_spawnattr_init(&mut attr);
            libc::posix_spawn_file_actions_init(&mut actions);
            libc::posix_spawnattr_setflags(&mut attr, (libc::POSIX_SPAWN_SETEXEC | libc::POSIX_SPAWN_CLOEXEC_DEFAULT) as libc::c_short);
            for fd in (0..=2).filter(|fd| libc::fcntl(*fd, libc::F_GETFD) >= 0).chain(keep.iter().copied()) {
                posix_spawn_file_actions_addinherit_np(&mut actions, fd);
            }
            keep.iter().for_each(|fd| close_on_exec(*fd, false));
            let e = libc::posix_spawn(std::ptr::null_mut(), path.as_ptr(), &actions, &attr, argv.as_ptr(), envp.as_ptr());
            keep.iter().for_each(|fd| close_on_exec(*fd, true));
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attr);
            Ok(std::io::Error::from_raw_os_error(e))
        }
    };
    run().unwrap_or_else(|e| e)
}

/// As on macOS, by other means: Linux has no such call, so every other descriptor is marked
/// close-on-exec and `keep` unmarked, on a thread with a copy of dinod's descriptors of its own
/// (`unshare`), which ends with it. Where that isn't allowed (a container's seccomp filter may
/// refuse `unshare`), it's done among dinod's own, and a program another thread starts in the
/// moment before `execve` gets them.
#[cfg(not(target_os = "macos"))]
fn become_dino(exe: &Path, env: &[(&str, &OsStr)], keep: &[RawFd]) -> std::io::Error {
    let mut cmd = std::process::Command::new(exe);
    std::os::unix::process::CommandExt::arg0(&mut cmd, "dino");
    cmd.arg("daemon").envs(env.iter().copied());
    let keep = keep.to_vec();
    let exec = move || {
        // SAFETY: only this thread's view of the descriptors changes.
        let own = unsafe { libc::unshare(libc::CLONE_FILES) } == 0;
        let open: Vec<RawFd> = std::fs::read_dir("/proc/thread-self/fd").into_iter().flatten().flatten().filter_map(|f| f.file_name().to_str()?.parse().ok()).collect();
        open.into_iter().filter(|fd| *fd > 2).for_each(|fd| close_on_exec(fd, true));
        keep.iter().for_each(|fd| close_on_exec(*fd, false));
        let e = std::os::unix::process::CommandExt::exec(&mut cmd);
        if !own {
            keep.iter().for_each(|fd| close_on_exec(*fd, true));
        }
        e
    };
    std::thread::spawn(exec).join().unwrap_or_else(|_| std::io::Error::other("it panicked"))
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
    let _giving = GIVING.write().unwrap();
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
    // What's become of the agents in its shells by now, and said of it there, only this dinod knows.
    crate::watch_shells(d);
    crate::killed::watch(d, true);
    let mut terminals = vec![];
    for s in sessions.iter().chain(closed.iter().map(|c| &c.0)).filter(|s| !s.pane.is_exited()) {
        let (Some(master), Some(pid)) = (s.pane.master_fd(), s.pane.pid()) else { continue };
        let (cols, rows) = s.pane.size();
        let shell_cwd = s.pane.shared.cwd.lock().unwrap().clone();
        let draft = s.draft.lock().unwrap().is_pending();
        let back = s.back.lock().unwrap().clone().zip(s.was.lock().unwrap().clone()).map(|(b, was)| {
            let seen = s.pane.shared.prompts.load(Ordering::Relaxed) > b.prompts;
            (crate::typed::Back { agent: Some(was), ..b }, seen)
        });
        terminals.push(Terminal { id: s.id.clone(), master, pid, cols, rows, cwd: s.cwd.clone(), server: s.server.clone(), reach: s.reach.clone(), shell_cwd, draft, back });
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
    // The calls that ended since the last look, for the usage statistics: the proxy's list of them
    // ends with this process.
    crate::stats::flush(d);
    let (proxy, remote) = d.proxy.listeners();
    // Nothing more started from here: the next dinod waits for this one, or none.
    let whatsapp = crate::whatsapp::hand_over();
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
        leftovers: d.leftovers.lock().unwrap().clone(),
        whatsapp: whatsapp.as_ref().map(|w| w.0),
        whatsapp_since: whatsapp.as_ref().and_then(|w| w.1),
        whatsapp_build: whatsapp.and_then(|w| w.2),
    };
    // Private: it holds the proxy's secret, until the next dinod has read it.
    let path = dir(home).join("record.json");
    if let Err(e) = crate::write_private(&path, &serde_json::to_vec(&record).unwrap_or_default()) {
        let _ = std::fs::remove_dir_all(dir(home));
        crate::whatsapp::kept_on();
        return anyhow::anyhow!("couldn't write the record: {e}");
    }
    let keep: Vec<RawFd> = [record.socket, record.lock, record.proxy, record.remote].into_iter().chain(record.terminals.iter().map(|t| t.master)).collect();
    // In a debug build, for the tests: it waits here for a stop to be asked.
    if cfg!(debug_assertions) && std::env::var("DINO_HANDOVER_TEST").as_deref() == Ok("stop") {
        let until = Instant::now() + Duration::from_secs(20);
        while !STOPPING.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // And one that opens a descriptor as a library does, without close-on-exec.
    if cfg!(debug_assertions) && std::env::var("DINO_HANDOVER_TEST").as_deref() == Ok("open") {
        // SAFETY: a copy of this process's standard error.
        unsafe { libc::dup(2) };
    }
    // What keeps it can become the new app still, in the next dino's eyes too.
    let mut env = vec![(ENV, path.as_os_str())];
    if HOST.load(Ordering::SeqCst) {
        env.push((HOST_ENV, OsStr::new("1")));
    }
    // Only returns if it failed: this dinod goes on.
    let e = if STOPPING.load(Ordering::SeqCst) {
        std::io::Error::other("dinod was asked to stop meanwhile")
    } else {
        eprintln!("{} dinod handing {} terminals over to {}", crate::stamp(), record.terminals.len(), exe.display());
        become_dino(exe, &env, &keep)
    };
    let _ = std::fs::remove_dir_all(dir(home));
    drop(gate);
    crate::whatsapp::kept_on();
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
    let takes = if test.as_deref() == Some("hangs") { Duration::from_secs(2) } else { TAKES };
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
    // as it ends, rather than left a zombie. Its WhatsApp bot is waited for as this one's.
    for pid in dino_core::procinfo::children_of(std::process::id()).into_iter().filter(|p| !record.terminals.iter().any(|t| t.pid == *p) && record.whatsapp != Some(*p)) {
        std::thread::spawn(move || {
            // SAFETY: a child of this process that nothing else waits for.
            unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0) };
        });
    }
    // Their screens are read from here on, each on a thread of its own, while dinod starts.
    let screens = Path::new(&path).parent().map(Path::to_path_buf).unwrap_or_default();
    let showing = |t: &Terminal| {
        let (file, cols, rows, shell_cwd) = (screens.join(&t.id), t.cols, t.rows, t.shell_cwd.clone());
        std::thread::spawn(move || {
            let pane = Pane::showing(cols, rows, &std::fs::read(file).unwrap_or_default());
            *pane.shared.cwd.lock().unwrap() = shell_cwd;
            pane
        })
    };
    let terminals: HashMap<_, _> = record.terminals.into_iter().map(|t| (t.id.clone(), (showing(&t), t))).map(|(id, (pane, t))| (id, (t, pane))).collect();
    *TAKEN.lock().unwrap() = Some(Taken {
        since,
        unread_since: record.unread_since,
        count: terminals.len(),
        terminals,
        closed: record.closed,
        leftovers: record.leftovers,
        whatsapp: record.whatsapp.map(|pid| (pid, record.whatsapp_since, record.whatsapp_build)),
    });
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

/// The builds the dinod before found running for no session, once.
pub(crate) fn leftovers() -> Vec<(dino_core::ipc::Leftover, u64)> {
    TAKEN.lock().unwrap().as_mut().map(|t| std::mem::take(&mut t.leftovers)).unwrap_or_default()
}

/// The `dino whatsapp run` the dinod before ran, once.
pub(crate) fn whatsapp() -> Option<crate::whatsapp::Handed> {
    TAKEN.lock().unwrap().as_mut().and_then(|t| t.whatsapp.take())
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
        // SAFETY: a child of this process that nothing else waits for, stopped: not left a zombie.
        unsafe { libc::waitpid(t.pid as libc::pid_t, std::ptr::null_mut(), 0) };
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(of: &serde_json::Value) -> String {
        of.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(" ")).unwrap_or_default()
    }

    /// What one dinod hands the next, by name, and the least an older dino's record has. A field
    /// added, removed or renamed (here or in the proxy's `Kept`) fails this until someone has
    /// decided what a dino on the other side of the change does: a record without the new field
    /// has to read right (its default), or `FORMAT` changes and an update across it resumes the
    /// sessions instead of keeping them. And until what is and isn't carried, at the top of this
    /// file, says so.
    #[test]
    fn what_is_handed_over_changes_only_on_purpose() {
        let older = serde_json::json!({
            "format": 1, "from": "", "unread_since": 0, "socket": 3, "lock": 4, "proxy": 5, "remote": 6, "launchd": null,
            "kept": {"secret": ""},
            "terminals": [{"id": "1", "master": 7, "pid": 8, "cols": 80, "rows": 24, "cwd": "/"}],
        });
        let record: Record = serde_json::from_value(older).expect("a record from the first dino that handed over");
        assert_eq!(FORMAT, 1, "the record above is format 1's: keep one for each format a dino still takes over from");
        let record = serde_json::to_value(record).unwrap();
        let closed = serde_json::to_value(Closed { session: SavedSession::default(), at: 0, left_ms: 0 }).unwrap();
        let now = [fields(&record), fields(&record["terminals"][0]), fields(&record["kept"]), fields(&closed)];
        let known = [
            "format from unread_since socket lock proxy remote kept launchd terminals closed leftovers whatsapp whatsapp_since whatsapp_build",
            "id master pid cols rows cwd server reach shell_cwd draft back",
            "secret tokens sessions limited quotas",
            "session at left_ms",
        ];
        assert_eq!(now, known);
    }

    /// An agent on its way back is written as the dinos before this one read it, `agent` and all: one
    /// field of it missing, they can't read any of the record, and every session ends.
    #[test]
    fn an_agent_on_its_way_back_is_read_by_the_dino_before() {
        #[derive(Deserialize)]
        #[allow(dead_code, reason = "read, as 0.1.14 did")]
        struct Back {
            agent: crate::typed::Typed,
            prompts: u64,
            ran: Option<Duration>,
            died: Option<String>,
            #[serde(default)]
            cut: bool,
            typed: bool,
        }
        let agent = crate::typed::Typed { agent: "claude".into(), conversation: Some("c".into()), ..Default::default() };
        let back = crate::typed::Back { agent: Some(agent), prompts: 3, at: Instant::now(), ran: Some(Duration::from_secs(1)), died: None, cut: true, typed: false };
        let written = serde_json::to_string(&(back, true)).unwrap();
        let (read, _): (Back, bool) = serde_json::from_str(&written).unwrap();
        assert_eq!(read.agent.conversation.as_deref(), Some("c"));
        // And theirs by this one.
        let theirs = r#"[{"agent":{"agent":"claude"},"prompts":3,"ran":null,"died":null,"typed":true},false]"#;
        assert!(serde_json::from_str::<(crate::typed::Back, bool)>(theirs).unwrap().0.typed);
    }
}
