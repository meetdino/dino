//! dinod replacing itself with another dino in place (a newer one), its sessions going on: it
//! becomes that dino in the same process (`exec`), so the programs in its terminals stay its
//! children, and the descriptors it keeps open across that are the next dinod's from the start:
//! each terminal's master, the socket clients connect to, the proxy's listening sockets. What
//! isn't on disk already goes in a record the next dinod reads as it starts: which descriptor is
//! what, each terminal's program and size, and the proxy's secret (agents' environments name its
//! port and secret). Each terminal's screen is kept beside it, whole, and nothing of a terminal
//! is read between that and the next dinod's first read (`dino_term::HANDOVER`).
//!
//! A proof of the mechanism: what the proxy knows of a turn under way and an agent's own server
//! address aren't carried yet, and nothing in the app or the CLI asks for it.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::Daemon;

/// The record's form: a dino takes over only from one that writes the form it reads.
pub const FORMAT: u32 = 1;
/// Names the record to the dino started over this one.
const ENV: &str = "DINO_HANDOVER";

#[derive(Serialize, Deserialize)]
struct Record {
    format: u32,
    /// The build that wrote it, for the log.
    from: String,
    socket: RawFd,
    lock: RawFd,
    proxy: RawFd,
    remote: RawFd,
    secret: String,
    launchd: Option<String>,
    terminals: Vec<Terminal>,
}

/// A session's terminal, its program running.
#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Terminal {
    pub id: String,
    pub master: RawFd,
    pub pid: u32,
    pub cols: u16,
    pub rows: u16,
}

/// What this dinod was handed as it started, until each part is taken.
pub(crate) struct Carried {
    pub socket: std::os::unix::net::UnixListener,
    pub lock: std::fs::File,
    pub proxy: Option<dino_proxy::Carried>,
}

static TERMINALS: Mutex<Option<HashMap<String, Terminal>>> = Mutex::new(None);
/// This dinod's own socket and lock, to hand on in turn.
pub(crate) static OWN: Mutex<Option<(RawFd, RawFd)>> = Mutex::new(None);

fn dir(home: &Path) -> PathBuf {
    home.join("handover")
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

/// Become the dino at `exe`, the sessions going on. Returns only when it couldn't: nothing has
/// changed then, and dinod goes on as it was.
pub(crate) fn go(d: &Daemon, exe: &Path) -> anyhow::Error {
    let since = std::time::Instant::now();
    // It reads the record this one writes, or it isn't asked to take over.
    let theirs = std::process::Command::new(exe).arg("handover-format").output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if theirs.as_deref() != Some(&FORMAT.to_string()) {
        return anyhow::anyhow!("{} doesn't take over from this dino (its record's form: {theirs:?}, this one's: {FORMAT})", exe.display());
    }
    let Some((socket, lock)) = *OWN.lock().unwrap() else { return anyhow::anyhow!("no socket to hand over") };
    let asked = since.elapsed();
    crate::save(d);
    let saved = since.elapsed();
    // No terminal is read from here on (see `dino_term::HANDOVER`).
    let gate = dino_term::HANDOVER.write().unwrap();
    let quiet = std::time::Instant::now();
    let home = &d.home;
    let _ = std::fs::remove_dir_all(dir(home));
    if let Err(e) = std::fs::DirBuilder::new().recursive(true).create(dir(home)) {
        return anyhow::anyhow!("couldn't keep the terminals' screens: {e}");
    }
    let sessions = d.sessions.lock().unwrap().clone();
    let mut terminals = vec![];
    for s in sessions.iter().filter(|s| s.host.is_none() && !s.pane.is_exited()) {
        let (Some(master), Some(pid)) = (s.pane.master_fd(), s.pane.pid()) else { continue };
        let (cols, rows) = s.pane.size();
        if let Err(e) = crate::write_private(&dir(home).join(&s.id), &s.pane.replay(dino_term::MAX_HISTORY)) {
            return anyhow::anyhow!("couldn't keep session {}'s screen: {e}", s.id);
        }
        terminals.push(Terminal { id: s.id.clone(), master, pid, cols, rows });
    }
    let (proxy, remote) = d.proxy.listeners();
    let record = Record {
        format: FORMAT,
        from: crate::BUILD.get().cloned().flatten().unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
        socket,
        lock,
        proxy: proxy.as_raw_fd(),
        remote: remote.as_raw_fd(),
        secret: d.proxy.secret().to_string(),
        launchd: crate::LAUNCHD_LABEL.get().cloned(),
        terminals,
    };
    let path = dir(home).join("record.json");
    if let Err(e) = crate::write_private(&path, &serde_json::to_vec(&record).unwrap_or_default()) {
        return anyhow::anyhow!("couldn't write the record: {e}");
    }
    // dinod's own helpers stop with it, as when it stops; the next one starts its own.
    crate::lid::stop(d);
    crate::awake::stop(d);
    crate::build_cache::stop();
    let kept: Vec<RawFd> = [record.socket, record.lock, record.proxy, record.remote].into_iter().chain(record.terminals.iter().map(|t| t.master)).collect();
    for fd in &kept {
        close_on_exec(*fd, false);
    }
    // How long each part took: asking the other dino, saving the sessions, and (since no terminal
    // is read) keeping their screens and stopping dinod's helpers.
    eprintln!(
        "{} dinod handing {} terminals over to {} (asked it {} ms, saved {} ms, terminals unread for {} ms so far)",
        crate::stamp(),
        record.terminals.len(),
        exe.display(),
        asked.as_millis(),
        (saved - asked).as_millis(),
        quiet.elapsed().as_millis()
    );
    let mut cmd = std::process::Command::new(exe);
    std::os::unix::process::CommandExt::arg0(&mut cmd, "dino");
    cmd.arg("daemon").env(ENV, &path);
    if let Some(label) = &record.launchd {
        cmd.env(dino_core::LAUNCHD_ENV, label);
    }
    // Only returns if it failed: this dinod goes on, its descriptors its own again.
    let e = std::os::unix::process::CommandExt::exec(&mut cmd);
    for fd in &kept {
        close_on_exec(*fd, true);
    }
    let _ = std::fs::remove_dir_all(dir(home));
    drop(gate);
    anyhow::anyhow!("couldn't start {}: {e}", exe.display())
}

/// As dinod starts, before any thread: what the dinod before it in this process handed it, if it
/// was started that way. A record it can't read: every descriptor it was left is closed and every
/// program the one before it left is stopped, and it starts as after a stop (sessions resume).
pub(crate) fn begin() -> Option<Carried> {
    let path = std::env::var_os(ENV)?;
    // SAFETY: first thing in dinod, before it starts any thread.
    unsafe { std::env::remove_var(ENV) };
    let record: Option<Record> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).filter(|r: &Record| r.format == FORMAT);
    // Its secret isn't left on disk.
    let _ = std::fs::remove_file(&path);
    let Some(record) = record else {
        abandon();
        return None;
    };
    for fd in [record.socket, record.lock, record.proxy, record.remote].into_iter().chain(record.terminals.iter().map(|t| t.master)) {
        close_on_exec(fd, true);
    }
    if let Some(label) = &record.launchd {
        // SAFETY: as above. (`under_launchd` has run: it's put back for it.)
        let _ = crate::LAUNCHD_LABEL.set(label.clone());
    }
    eprintln!("{} dinod taking over {} terminals from {}", crate::stamp(), record.terminals.len(), record.from);
    *TERMINALS.lock().unwrap() = Some(record.terminals.into_iter().map(|t| (t.id.clone(), t)).collect());
    // SAFETY: descriptors the dinod before left open for this one, named in its record; each is
    // owned once, here.
    unsafe {
        Some(Carried {
            socket: std::os::unix::net::UnixListener::from_raw_fd(record.socket),
            lock: std::fs::File::from_raw_fd(record.lock),
            proxy: Some(dino_proxy::Carried { listener: std::net::TcpListener::from_raw_fd(record.proxy), remote: std::net::TcpListener::from_raw_fd(record.remote), secret: record.secret }),
        })
    }
}

/// Whether this dinod took over from one before it in this process.
pub(crate) fn carried() -> bool {
    TERMINALS.lock().unwrap().is_some()
}

/// The terminal handed over for session `id`, its screen as it was, once.
pub(crate) fn take(home: &Path, id: &str) -> Option<(Terminal, OwnedFd, Vec<u8>)> {
    let t = TERMINALS.lock().unwrap().as_mut()?.remove(id)?;
    let screen = std::fs::read(dir(home).join(id)).unwrap_or_default();
    let _ = std::fs::remove_file(dir(home).join(id));
    // SAFETY: as in `begin`; taken out of the map, so owned once.
    let master = unsafe { OwnedFd::from_raw_fd(t.master) };
    Some((t, master, screen))
}

/// Terminals handed over that no session took (none was saved for them): their programs stop.
pub(crate) fn settle(home: &Path) {
    let left: Vec<Terminal> = TERMINALS.lock().unwrap().as_mut().map(|m| m.drain().map(|(_, t)| t).collect()).unwrap_or_default();
    for t in left {
        eprintln!("{} dinod: no session for the terminal handed over as {}: stopping its program", crate::stamp(), t.id);
        // SAFETY: as in `take`.
        drop(unsafe { OwnedFd::from_raw_fd(t.master) });
        dino_term::stop(t.pid);
    }
    let _ = std::fs::remove_dir_all(dir(home));
}

/// Nothing of what the dinod before left can be taken over: close what it left open (only what
/// was kept open across the `exec` on purpose isn't close-on-exec, this early) and stop its programs.
fn abandon() {
    eprintln!("{} dinod: couldn't read what the dino before it handed over: its programs stop, and their sessions resume", crate::stamp());
    for fd in 3..4096 {
        // SAFETY: flags of whatever descriptor has this number, closed when it was left to us.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::close(fd);
            }
        }
    }
    for pid in dino_core::procinfo::children_of(std::process::id()) {
        dino_term::stop(pid);
    }
}
