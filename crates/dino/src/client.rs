//! Talking to dinod: start it on demand, make requests, attach terminal streams.

use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dino_core::ipc::{self, Request, Response};

/// Connect to dinod, starting it in the background if it isn't running.
pub fn connect() -> io::Result<UnixStream> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    let path = ipc::socket_path();
    if let Ok(s) = UnixStream::connect(&path) {
        return Ok(s);
    }
    // On a new Mac dino's folder isn't there yet: made here, private, before dinod's log goes in it.
    let dir = dino_core::config_dir();
    if !dir.exists() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    }
    // Private: what dinod logs names sessions, paths and errors.
    let log = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(dir.join("dinod.log"))?;
    // `mode` is only for a new one: an older log may be open to others.
    let _ = log.set_permissions(std::fs::Permissions::from_mode(0o600));
    // Through launchd when there's a launch agent for it, so what dinod runs has the app's
    // permissions (see launchd.rs). launchd may wait up to 2 s to start it again (ThrottleInterval).
    #[cfg(target_os = "macos")]
    let asked = crate::launchd::start();
    // Through systemd when `dino service install` put a unit in.
    #[cfg(target_os = "linux")]
    let asked = crate::systemd::start();
    if asked && let Some(s) = wait_for(&path, Duration::from_secs(15)) {
        return Ok(s);
    }
    // launchd couldn't run it (an app since deleted, say): as below, and the lock keeps a
    // late one from launchd from being a second dinod.
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("daemon").stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    // Own session, so it outlives this terminal. No signal held back, as an attach has them (`relay`).
    unsafe {
        cmd.pre_exec(|| {
            libc_setsid();
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            Ok(())
        });
    }
    cmd.spawn()?;
    wait_for(&path, Duration::from_secs(5)).map_or_else(|| UnixStream::connect(&path), Ok)
}

/// How `restart` went.
pub enum Restarted {
    /// dinod wasn't running: started.
    Started,
    /// dinod is this dino now, its sessions as they were.
    Kept,
    /// dinod was stopped and started, its sessions resuming, and why.
    Resumed(String),
    /// dinod was asked to stop meanwhile (`dino stop`), and stops: whoever asked wants it stopped,
    /// and the next one started is this dino anyway.
    Stopped,
    /// dinod couldn't become this dino and is left stopped (`or_stop`), and why; or wasn't running.
    Left(Option<String>),
}

/// How long dinod has to answer that it can't become another dino, or to let the connection go
/// as it does: it saves its sessions and their screens first, which takes moments.
const BECOMES_WITHIN: Duration = Duration::from_secs(20);

/// Have the running dinod become this dino (the one at this path now: an update put it in the
/// place of the one dinod runs), its sessions going on in their terminals (`Request::Handover`).
/// Whenever that doesn't come through, dinod starts as after `dino stop` and the sessions resume:
/// it answers that it can't (an older dinod doesn't know the request), and is stopped; or the
/// dino taking over ends (it couldn't read what it was handed, or didn't get to serving). A dinod
/// asked to stop meanwhile stops, and stays stopped.
///
/// `or_stop`: where it doesn't come through, dinod is left stopped for whoever asked to start: the
/// app, which registers its launch agent again first when an update changed it.
pub fn restart(or_stop: bool) -> io::Result<Restarted> {
    let path = ipc::socket_path();
    let Ok(mut asked) = UnixStream::connect(&path) else {
        if or_stop {
            return Ok(Restarted::Left(None));
        }
        connect()?;
        return Ok(Restarted::Started);
    };
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    ipc::write_json(&mut asked, &Request::Handover { exe: Some(exe) })?;
    // It only answers when it can't; becoming this dino closes its end. One that does neither is
    // stuck, and isn't waited for: what runs this goes on (the app opens again).
    // (macOS refuses a timeout on a connection already let go: reading that one says so at once.)
    let _ = asked.set_read_timeout(Some(BECOMES_WITHIN));
    let answer = ipc::read_frame(&mut asked);
    if answer.as_ref().is_err_and(|e| matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)) {
        return Err(io::Error::other(format!("dino's background service didn't answer in {} s when asked to become this dino; it was left as it is", BECOMES_WITHIN.as_secs())));
    }
    if let Ok((_, answer)) = answer {
        let why = match serde_json::from_slice(&answer) {
            Ok(Response::Stopping) => return Ok(Restarted::Stopped),
            Ok(Response::Error { message }) => message,
            _ => "it didn't say why".into(),
        };
        let _ = Control::open_existing().and_then(|mut c| c.request(&Request::Shutdown));
        let gone = Instant::now() + Duration::from_secs(15);
        while UnixStream::connect(&path).is_ok() && Instant::now() < gone {
            std::thread::sleep(Duration::from_millis(50));
        }
        if or_stop {
            return Ok(Restarted::Left(Some(why)));
        }
        connect()?;
        return Ok(Restarted::Resumed(why));
    }
    // It answers within moments, or ends within `handover::TAKES`.
    let until = Instant::now() + Duration::from_secs(45);
    while Instant::now() < until {
        let Ok(mut s) = UnixStream::connect(&path) else {
            let why = "this dino couldn't take the running sessions over".to_string();
            if or_stop {
                return Ok(Restarted::Left(Some(why)));
            }
            connect()?;
            return Ok(Restarted::Resumed(why));
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
        if ipc::write_json(&mut s, &Request::Version).is_ok() && ipc::read_frame(&mut s).is_ok() {
            return Ok(Restarted::Kept);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::other("dino's background service stopped answering as it restarted"))
}

/// A connection to dinod once it's listening at `path`, within `wait`.
fn wait_for(path: &std::path::Path, wait: Duration) -> Option<UnixStream> {
    let deadline = Instant::now() + wait;
    loop {
        match UnixStream::connect(path) {
            Ok(s) => return Some(s),
            Err(_) if Instant::now() > deadline => return None,
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn libc_setsid() {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe {
        setsid();
    }
}

/// A long-lived control connection for repeated requests.
pub struct Control(UnixStream);

impl Control {
    pub fn open() -> io::Result<Self> {
        connect().map(Control)
    }

    /// Connect only if dinod is already running; never starts it.
    pub fn open_existing() -> io::Result<Self> {
        UnixStream::connect(ipc::socket_path()).map(Control)
    }

    pub fn request(&mut self, req: &Request) -> io::Result<Response> {
        ipc::write_json(&mut self.0, req)?;
        let (_, payload) = ipc::read_frame(&mut self.0)?;
        serde_json::from_slice(&payload).map_err(io::Error::other)
    }
}

/// The session this runs in, by id.
pub fn session() -> Option<String> {
    std::env::var("DINO_SESSION").ok().filter(|s| !s.is_empty())
}

pub fn request(req: &Request) -> io::Result<Response> {
    Control::open()?.request(req)
}

/// The dinod `dino attach` attaches to. In a surface dino made for the session (`--fresh`: an app
/// pane, the quick terminal) only a running one, waited for as a reattach waits:
/// what made the surface starts dinod, with its own environment (the app's `dino ping`, launchd).
/// Ghostty runs a pane's command under login(1), which sets HOME to the user's own, so a dinod
/// started from a pane for a second dino (a test's own HOME and DINO_HOME) would resume its
/// sessions in the user's home.
fn attach_connection(fresh: bool) -> io::Result<UnixStream> {
    if !fresh {
        return connect();
    }
    wait_for(&ipc::socket_path(), Duration::from_secs(5)).ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "dinod isn't running"))
}

/// How much scrollback the terminal this runs in keeps, in bytes, when it says
/// (`DINO_SCROLLBACK_LIMIT`, Ghostty's `scrollback-limit` in a dino pane): the session's replay
/// brings that much rather than a short one.
fn scrollback() -> Option<u64> {
    std::env::var("DINO_SCROLLBACK_LIMIT").ok()?.parse().ok()
}

/// How long a pane keeps trying when dinod lets its connection go before answering.
const ATTACH_RETRY_FOR: Duration = Duration::from_secs(10);

/// Attached to session `id` through `connect`, tried again for a while when dinod lets the
/// connection go before it answers: it was stopping, or the one replacing it was starting (as
/// when the app updates it), and a pane opened then attaches to the dinod that comes up rather
/// than failing with "failed to fill whole buffer" (2026-10-21).
fn attach_retrying(connect: impl Fn() -> io::Result<UnixStream>, id: &str, cols: u16, rows: u16) -> io::Result<UnixStream> {
    let deadline = Instant::now() + ATTACH_RETRY_FOR;
    loop {
        match connect().and_then(|s| attach_on(s, id, cols, rows, false)) {
            Err(e) if dropped(&e) && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            other => return other,
        }
    }
}

/// The connection went before dinod answered: not an answer of its own. "Socket is not connected"
/// by its number: `attach_connection` says "dinod isn't running" by the same kind.
pub fn dropped(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionRefused) || e.raw_os_error() == Some(libc::ENOTCONN)
}

/// `wait`: if the session has ended, answer once it's resumed.
fn attach_on(mut s: UnixStream, id: &str, cols: u16, rows: u16, wait: bool) -> io::Result<UnixStream> {
    ipc::write_json(&mut s, &Request::Attach { id: id.into(), cols, rows, wait, scrollback: scrollback() })?;
    let (_, payload) = ipc::read_frame(&mut s)?;
    match serde_json::from_slice(&payload).map_err(io::Error::other)? {
        Response::Ok => Ok(s),
        Response::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!("unexpected {other:?}"))),
    }
}

/// Whether terminal output draws any text: more than escape sequences, titles and blank lines.
fn visible(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x1b => {
                i += 1;
                match bytes.get(i) {
                    // CSI: parameters up to a final byte.
                    Some(b'[') => {
                        i += 1;
                        while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                            i += 1;
                        }
                    }
                    // OSC, DCS, APC…: up to BEL or ST.
                    Some(b']' | b'P' | b'_' | b'^') => {
                        while i < bytes.len() && bytes[i] != 0x07 && !(bytes[i] == b'\\' && bytes[i - 1] == 0x1b) {
                            i += 1;
                        }
                    }
                    _ => {}
                }
            }
            b if b.is_ascii_whitespace() || b.is_ascii_control() => {}
            _ => return true,
        }
        i += 1;
    }
    false
}

/// `dino attach <id>`: relay between this terminal and the session. When its program ends the
/// last screen stays up, and Enter resumes it in place; exits once the session is removed.
/// Meant to run inside a real terminal surface (Ghostty), which does all the rendering. Ends, and
/// quietly, once the terminal has gone (the window or the app it was in closed): the session runs
/// on in dinod.
pub fn attach_raw(id: &str, fresh: bool) -> anyhow::Result<()> {
    match relay(id, fresh) {
        Err(e) if e.downcast_ref::<io::Error>().and_then(io::Error::get_ref).is_some_and(|e| e.is::<Closed>()) => Ok(()),
        other => other,
    }
}

/// This terminal's output; an error writing it that says it has gone is `Closed`.
struct Screen(io::Stdout);

impl Write for Screen {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes).map_err(closed)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().map_err(closed)
    }
}

/// The terminal `dino attach` runs in has gone.
#[derive(Debug)]
struct Closed;

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the terminal closed")
    }
}

impl std::error::Error for Closed {}

fn closed(e: io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(libc::EIO | libc::EPIPE | libc::ENXIO) => io::Error::other(Closed),
        _ => e,
    }
}

/// This terminal as attach has it: 0 as it was found, 1 raw, 2 showing the session too.
static TERMINAL: AtomicU8 = AtomicU8::new(0);

/// This terminal in raw mode, until dropped or, where nothing is dropped, a panic (a release build
/// aborts on one) or an exit that says so (`leave`).
struct Raw;

impl Raw {
    fn on() -> io::Result<Raw> {
        crossterm::terminal::enable_raw_mode()?;
        TERMINAL.store(1, Ordering::SeqCst);
        let said = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = leave();
            said(info);
        }));
        Ok(Raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = leave();
    }
}

/// The terminal as it was found, once: out of raw mode, and, once it showed the session, the modes
/// that left on undone.
fn leave() -> io::Result<()> {
    match TERMINAL.swap(0, Ordering::SeqCst) {
        0 => Ok(()),
        1 => crossterm::terminal::disable_raw_mode(),
        _ => restore_terminal(&mut Screen(io::stdout())),
    }
}

/// The way to dinod: none until it has answered, what's typed meanwhile kept for then.
#[derive(Default)]
struct Link {
    to: Option<UnixStream>,
    typed: Vec<u8>,
}

impl Link {
    fn send(&mut self, kind: u8, payload: &[u8]) {
        match &mut self.to {
            // A failed write means the socket dropped; the reader reconnects, so keep going.
            Some(s) => drop(ipc::write_frame(s, kind, payload)),
            None if kind == ipc::DATA => self.typed.extend_from_slice(payload),
            None => {}
        }
    }
}

/// How long after Ctrl-C an attach dinod hasn't answered ends: one that's only slow (another Mac's)
/// answers sooner, and Ctrl-C is the program's then.
const GIVES_UP: Duration = Duration::from_secs(2);

fn relay(id: &str, fresh: bool) -> anyhow::Result<()> {
    // Raw before anything else: what's typed as this starts is the program's too, and until then the
    // terminal makes Enter a line feed and takes Ctrl-C and Ctrl-Z for itself. An error is only one
    // once there's something to attach to.
    let raw = Raw::on();
    // What was typed before that, in a line of the terminal's own.
    let mut cooked: libc::c_int = 0;
    if raw.is_ok() && io::stdin().is_terminal() {
        // SAFETY: FIONREAD writes one int.
        unsafe { libc::ioctl(0, libc::FIONREAD, &mut cooked) };
    }
    // Size changes come as SIGWINCH, and what ends this as the others, taken by a thread of its own
    // below: blocked here, before any other thread starts, so none of those gets them. A handler of
    // its own keeps SIGWINCH from being dropped as ignored.
    extern "C" fn winched(_: libc::c_int) {}
    let winch = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGWINCH, libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        libc::signal(libc::SIGWINCH, winched as extern "C" fn(libc::c_int) as libc::sighandler_t);
        set
    };
    let (cols, rows) = crossterm::terminal::size()?;
    // As this terminal last reported it: 0 not yet, 1 lost, 2 gained. Told again after a reattach.
    let focus = Arc::new(AtomicU8::new(0));
    // The session's program has ended: keys don't go to it, Enter resumes it.
    let ended = Arc::new(AtomicBool::new(false));

    let link = Arc::new(Mutex::new(Link::default()));
    let (w, end, sid, fo) = (link.clone(), ended.clone(), id.to_string(), focus.clone());
    std::thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 8192];
        loop {
            let n = match stdin.read(&mut buf) {
                Ok(n) => n,
                // A signal isn't the end of input; stopping here would leave a pane that ignores keys.
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                // The terminal has gone: nothing comes from it again, nor goes to it.
                Err(e) if matches!(e.raw_os_error(), Some(libc::EIO | libc::ENXIO)) => std::process::exit(0),
                Err(e) => {
                    let _ = leave();
                    crate::out::error(&anyhow::anyhow!("couldn't read this terminal: {e}"));
                    std::process::exit(1);
                }
            };
            if n == 0 {
                // Input from elsewhere (a pipe, /dev/null) ended: the terminal is still there, and
                // left as it was found, once dinod has what came of it, or has said no.
                while w.lock().unwrap().to.is_none() {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if !stdin.is_terminal() {
                    let _ = leave();
                }
                std::process::exit(0);
            }
            // Enter, as that line has it.
            let line = n.min(cooked as usize);
            buf[..line].iter_mut().filter(|b| **b == b'\n').for_each(|b| *b = b'\r');
            cooked -= line as libc::c_int;
            let (keys, focused) = take_focus(&buf[..n]);
            if let Some(on) = focused {
                fo.store(if on { 2 } else { 1 }, Ordering::Relaxed);
                w.lock().unwrap().send(ipc::FOCUS, &[on as u8]);
            }
            if keys.is_empty() {
                continue;
            }
            if end.load(Ordering::Relaxed) {
                if keys.contains(&b'\r') && end.swap(false, Ordering::Relaxed) {
                    // The reader below is already waiting for it to come back.
                    if let Ok(Response::Error { message }) = attach_connection(fresh).and_then(|s| Control(s).request(&Request::Resume { id: sid.clone() })) {
                        end.store(true, Ordering::Relaxed);
                        let _ = write!(io::stdout(), "\r\n\x1b[2m{message}\x1b[0m\r\n");
                        let _ = io::stdout().flush();
                    }
                }
                continue;
            }
            let mut link = w.lock().unwrap();
            link.send(ipc::DATA, &keys);
            if link.to.is_none() && keys.contains(&3) && stdin.is_terminal() {
                let w = w.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(GIVES_UP);
                    let link = w.lock().unwrap();
                    if link.to.is_none() {
                        let _ = leave();
                        std::process::exit(130);
                    }
                });
            }
        }
    });
    let w = link.clone();
    std::thread::spawn(move || {
        // A run of size changes (a window dragged, the sidebar sliding in, a split moving) reaches
        // the program as its first and its settled size, not every frame between: an inline TUI
        // like Pi clears and repaints its whole screen on each one, which flickers. One change on
        // its own still goes at once.
        const SETTLE: Duration = Duration::from_millis(50);
        let mut last = (cols, rows);
        let mut sent = Instant::now().checked_sub(SETTLE).unwrap_or_else(Instant::now);
        loop {
            if let Ok(size) = crossterm::terminal::size()
                && size != last
            {
                last = size;
                sent = Instant::now();
                w.lock().unwrap().send(ipc::RESIZE, &ipc::resize_payload(size.0, size.1));
            }
            let mut sig = 0;
            unsafe { libc::sigwait(&winch, &mut sig) };
            if sig != libc::SIGWINCH {
                // Ended by it, as it would have been, the terminal left as it was found.
                let _ = leave();
                unsafe {
                    libc::signal(sig, libc::SIG_DFL);
                    libc::pthread_sigmask(libc::SIG_UNBLOCK, &winch, std::ptr::null_mut());
                    libc::raise(sig);
                }
            }
            if sent.elapsed() < SETTLE {
                let mut seen = crossterm::terminal::size().ok();
                let mut still = Instant::now();
                while still.elapsed() < SETTLE {
                    std::thread::sleep(Duration::from_millis(10));
                    let now = crossterm::terminal::size().ok();
                    if now != seen {
                        seen = now;
                        still = Instant::now();
                    }
                }
            }
        }
    });

    let stream = attach_retrying(|| attach_connection(fresh), id, cols, rows)?;
    let mut reader = stream.try_clone()?;
    let _raw = raw?;
    TERMINAL.store(2, Ordering::SeqCst);
    // In a dino pane (`--fresh`), what ran before attach (login(1)'s "Last login: …") isn't the
    // session's: start from a clean screen and scrollback, then its own replay. In someone's own
    // terminal, their scrollback stays.
    let mut stdout = Screen(io::stdout());
    if fresh {
        let _ = stdout.write_all(dino_daemon::START_OVER);
        let _ = stdout.flush();
    }
    // This terminal reports its focus (mode 1004) to dinod, not to the program: the session's size
    // follows the client the user is looking at, and dinod tells the program if it asked. Kept on
    // whatever the program turns off. The terminal answers at once with the focus it has.
    stdout.write_all(FOCUS_ON)?;
    stdout.flush()?;
    {
        let mut link = link.lock().unwrap();
        link.to = Some(stream);
        // Resized since dinod was told its size.
        if let Ok(size) = crossterm::terminal::size()
            && size != (cols, rows)
        {
            link.send(ipc::RESIZE, &ipc::resize_payload(size.0, size.1));
        }
        let typed = std::mem::take(&mut link.typed);
        if !typed.is_empty() {
            link.send(ipc::DATA, &typed);
        }
    }

    // After a reattach: what's arrived so far, held back (with the old screen left up) until the
    // agent has drawn something, so a restart doesn't blank the pane while it starts.
    let mut held: Option<(Vec<u8>, Instant)> = None;
    'session: loop {
        while let Ok((kind, payload)) = ipc::read_frame(&mut reader) {
            match kind {
                ipc::DATA => {
                    if let Some((buf, since)) = &mut held {
                        buf.extend_from_slice(&payload);
                        if !visible(buf) && since.elapsed() < Duration::from_secs(3) {
                            continue;
                        }
                        // The reattach replays the session's screens and scrollback: this terminal
                        // starts over, from whichever screen it was on.
                        stdout.write_all(dino_daemon::START_OVER)?;
                        stdout.write_all(buf)?;
                        held = None;
                    } else {
                        stdout.write_all(&payload)?;
                    }
                    if memchr::memmem::find(&payload, FOCUS_OFF).is_some() {
                        stdout.write_all(FOCUS_ON)?;
                    }
                    stdout.flush()?;
                }
                // Removed (killed, archived): nothing to come back to.
                ipc::EXIT if payload.is_empty() => break 'session,
                ipc::EXIT => {
                    // Kept: leave its last screen up, say so, and wait for it to be resumed.
                    ended.store(true, Ordering::Relaxed);
                    let note = String::from_utf8_lossy(&payload);
                    // What the program left on: mouse reporting, a hidden cursor, bracketed paste.
                    stdout.write_all(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?25h\x1b[<u\x1b[0m")?;
                    write!(stdout, "\r\n\x1b[2m── {note} ──\x1b[0m\r\n")?;
                    stdout.flush()?;
                    break;
                }
                _ => {}
            }
        }
        // The socket dropped but the session may live on (seen across sleep/wake). Reattach
        // rather than leave a pane that ignores keys; stop once dinod no longer knows the session.
        let mut started = Instant::now();
        let stream = loop {
            std::thread::sleep(Duration::from_millis(100));
            let (cols, rows) = crossterm::terminal::size().unwrap_or((cols, rows));
            // Ended: this blocks until it's resumed, by Enter here or from anywhere else.
            let wait = ended.load(Ordering::Relaxed);
            let tried = Instant::now();
            // Only a running dinod: if it's gone, so is the session, and starting one here would be a surprise.
            match UnixStream::connect(ipc::socket_path()).and_then(|s| attach_on(s, id, cols, rows, wait)) {
                Ok(s) => break s,
                Err(e) if e.kind() == io::ErrorKind::Other => break 'session,
                // Dropped after a long wait (dinod restarting): give it the full time again.
                Err(_) if tried.elapsed() > Duration::from_secs(1) => started = Instant::now(),
                Err(_) if started.elapsed() > Duration::from_secs(5) => break 'session,
                Err(_) => {}
            }
        };
        reader = stream.try_clone()?;
        link.lock().unwrap().to = Some(stream);
        if let f @ 1..=2 = focus.load(Ordering::Relaxed) {
            link.lock().unwrap().send(ipc::FOCUS, &[(f == 2) as u8]);
        }
        ended.store(false, Ordering::Relaxed);
        held = Some((Vec::new(), Instant::now()));
    }
    Ok(leave()?)
}

/// Leave the terminal usable: out of raw mode, and modes the session's program may have left on
/// undone.
fn restore_terminal(stdout: &mut Screen) -> io::Result<()> {
    crossterm::terminal::disable_raw_mode()?;
    stdout.write_all(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1049l\x1b[?1004l\x1b[?25h\x1b[<u\x1b[0m\r\n")?;
    stdout.flush()
}

const FOCUS_ON: &[u8] = b"\x1b[?1004h";
const FOCUS_OFF: &[u8] = b"\x1b[?1004l";

/// Input from this terminal without its focus reports (`ESC [ I`, `ESC [ O`), and the focus the
/// last of them reported.
fn take_focus(input: &[u8]) -> (Vec<u8>, Option<bool>) {
    let mut keys = Vec::with_capacity(input.len());
    let mut focused = None;
    let mut i = 0;
    while i < input.len() {
        match input[i..] {
            [0x1b, b'[', f @ (b'I' | b'O'), ..] => {
                focused = Some(f == b'I');
                i += 3;
            }
            _ => {
                keys.push(input[i]);
                i += 1;
            }
        }
    }
    (keys, focused)
}

#[cfg(test)]
mod tests {
    use super::{Response, UnixStream, attach_retrying, dropped, io, ipc, take_focus, visible};

    #[test]
    fn a_socket_not_connected_was_dropped_but_no_dinod_running_wasnt() {
        assert!(dropped(&io::Error::from_raw_os_error(libc::ENOTCONN)));
        assert!(!dropped(&io::Error::new(io::ErrorKind::NotConnected, "dinod isn't running")));
    }

    #[test]
    fn focus_reports_are_taken_out_of_the_keys() {
        assert_eq!(take_focus(b"ab"), (b"ab".to_vec(), None));
        assert_eq!(take_focus(b"\x1b[I"), (vec![], Some(true)));
        assert_eq!(take_focus(b"a\x1b[Ob\x1b[Ic"), (b"abc".to_vec(), Some(true)));
        assert_eq!(take_focus(b"\x1b[I\x1b[O"), (vec![], Some(false)));
        // Keys that only look alike stay keys: arrows, Escape, SS3.
        assert_eq!(take_focus(b"\x1b[A\x1b\x1bOP\x1b["), (b"\x1b[A\x1b\x1bOP\x1b[".to_vec(), None));
    }

    #[test]
    fn only_drawn_text_is_visible() {
        assert!(!visible(b"\r\n\r\n\x1b[?2026h\x1b[H\x1b[2J\x1b[>4m\x1b]0;\xe2\x9c\xb3 Pelican\x07\x1b]2;x\x1b\\\x1b7\x1b8"));
        assert!(visible(b"\x1b[1m\xe2\x96\x90\xe2\x96\x9b Claude Code"));
        assert!(visible(b"\x1b[31m$ "));
    }

    /// A panic leaves the terminal as it was, a release build's too, which ends there with nothing
    /// dropped: this test again, in a terminal of its own.
    #[test]
    fn a_panic_leaves_the_terminal_as_it_was() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        if std::env::var_os("DINO_TEST_PANICS").is_some() {
            std::mem::forget(super::Raw::on().unwrap());
            println!("raw: {}", crossterm::terminal::is_raw_mode_enabled().unwrap());
            panic!("as it should");
        }
        let modes = |fd: &OwnedFd| unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(fd.as_raw_fd(), &mut t), 0);
            // (PENDIN is the system's own mark, on a terminal back from raw.)
            (t.c_iflag, t.c_oflag, t.c_lflag & !libc::PENDIN)
        };
        let (mut master, mut slave) = (0, 0);
        // SAFETY: two descriptors out, owned here.
        let (_master, slave) = unsafe {
            assert_eq!(libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()), 0);
            (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };
        let before = modes(&slave);
        let mut again = std::process::Command::new(std::env::current_exe().unwrap());
        again.args(["--exact", "client::tests::a_panic_leaves_the_terminal_as_it_was", "--nocapture"]).env("DINO_TEST_PANICS", "1").stdin(slave.try_clone().unwrap());
        // SAFETY: only setsid between fork and exec.
        unsafe { again.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }) };
        let out = again.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("raw: true") && said.contains("as it should"), "{said}");
        assert_eq!(modes(&slave), before);
    }

    /// dinod let the first two connections go unanswered (stopping, then starting): the third,
    /// answered, is the one attached; a refusal of its own is no reason to try again.
    #[test]
    fn a_pane_attaches_to_the_dinod_that_comes_up() {
        let dir = std::env::temp_dir().join(format!("dino-attach-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            for n in 0..4 {
                let (mut c, _) = listener.accept().unwrap();
                let _ = ipc::read_frame(&mut c).unwrap();
                match n {
                    0 | 1 => drop(c),
                    2 => ipc::write_json(&mut c, &Response::Ok).unwrap(),
                    _ => ipc::write_json(&mut c, &Response::Error { message: "no session 9".into() }).unwrap(),
                }
            }
        });
        let connect = || UnixStream::connect(&path);
        assert!(attach_retrying(connect, "222", 80, 24).is_ok());
        let e = attach_retrying(connect, "9", 80, 24).unwrap_err();
        assert_eq!(e.to_string(), "no session 9");
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
