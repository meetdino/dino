//! Terminal panes: an emulator (`alacritty_terminal`) fed with a program's output, for replays,
//! text and the state dinod reports. Output arrives from a local PTY or is fed in; input goes out
//! to the PTY.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Grid, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::{Cell, Flags, Hyperlink};
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{Color as AColor, Handler, Hyperlink as VteHyperlink, KeyboardModes, KeyboardModesApplyBehavior, NamedColor, Processor, Rgb};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

/// Colors reported to apps that query them (OSC 10/11); agents use this to pick a light/dark theme.
/// How long a program gets to leave after the terminal hangs up on it, then after SIGTERM.
const HANGUP_GRACE: Duration = Duration::from_secs(1);
const TERM_GRACE: Duration = Duration::from_secs(2);

/// The live processes of terminal session `session` (its program runs as the session's leader,
/// so the session's id is its pid): the program, whatever it started, in any process group,
/// including those that outlived it, each with when it started. Zombies are left to whoever reaps
/// them.
#[cfg(target_os = "macos")]
fn session_members(session: u32) -> Vec<(libc::pid_t, u64)> {
    let mut pids = vec![0 as libc::pid_t; 4096];
    let n = loop {
        let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr() as *mut libc::c_void, bytes) };
        if n <= 0 {
            return vec![];
        }
        if (n as usize) < pids.len() {
            break n as usize;
        }
        pids.resize(pids.len() * 2, 0);
    };
    pids.truncate(n);
    let started = |pid: libc::pid_t| {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size) };
        (got == size && info.pbi_status != libc::SZOMB).then_some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    };
    // A session's id stays taken while any process is in it, so its id names only these.
    pids.into_iter().filter(|&p| p > 0 && unsafe { libc::getsid(p) } == session as libc::pid_t).filter_map(|p| Some((p, started(p)?))).collect()
}

/// `session_members` on Linux: `/proc`'s processes in the session, zombies (`Z` in their stat) left
/// out, each with its start in clock ticks since boot.
#[cfg(target_os = "linux")]
fn session_members(session: u32) -> Vec<(libc::pid_t, u64)> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return vec![] };
    let started = |pid: libc::pid_t| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) state …`: the state follows the last `)`, the start 19 fields on.
        let rest: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
        (!matches!(*rest.first()?, "Z" | "X")).then(|| rest.get(19)?.parse().ok()).flatten()
    };
    let pids = dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<libc::pid_t>().ok());
    pids.filter(|&p| p > 0 && unsafe { libc::getsid(p) } == session as libc::pid_t).filter_map(|p| Some((p, started(p)?))).collect()
}

/// Stop the program `pid` runs as a terminal session's leader, and what it started there (see
/// `stop_session`): one this process has no pane for.
pub fn stop(pid: u32) {
    stop_session(pid, session_members(pid))
}

/// Hangup, then SIGTERM, then SIGKILL, each to every process left in the session, waiting up to
/// a grace period between them for it to empty. `known` were in it: its id is its own for as long as
/// one of those is, and what joined them since is its too; after that it may be another terminal's.
fn stop_session(session: u32, mut known: Vec<(libc::pid_t, u64)>) {
    let mut left = || {
        let now = session_members(session);
        known = if now.iter().any(|m| known.contains(m)) { now } else { vec![] };
        known.clone()
    };
    for (signal, grace) in [(libc::SIGHUP, HANGUP_GRACE), (libc::SIGTERM, TERM_GRACE), (libc::SIGKILL, Duration::from_secs(1))] {
        for (p, _) in left() {
            unsafe { libc::kill(p, signal) };
        }
        let since = Instant::now();
        while since.elapsed() < grace {
            if left().is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Wait for this process's child `pid` to end: its exit code, or 128 and the signal that ended it,
/// as a shell says it.
fn exit_code_of(pid: u32) -> u32 {
    let mut status = 0;
    loop {
        // SAFETY: `status` is ours; `pid` is this process's child.
        let got = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
        if got == pid as libc::pid_t {
            return if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) as u32 } else { 128 + libc::WTERMSIG(status) as u32 };
        }
        // Not this process's to wait for: it ended as it was handed over, and the dinod before took
        // how. Not known isn't a clean exit (0, the user quit it).
        if got < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return 1;
        }
    }
}

const DEFAULT_FG: Rgb = Rgb { r: 0xd8, g: 0xd8, b: 0xd8 };
const DEFAULT_BG: Rgb = Rgb { r: 0x16, g: 0x16, b: 0x1a };

/// Env markers from a parent agent session that would confuse a child agent, the Claude
/// subscription token, which only a Claude Code dino means it for gets (in its own `env`), and the
/// tmux pane dinod may have been started from: a dino pane isn't in it (a shell would skip the
/// user's tmux autostart, and a `tmux` typed there would refuse to nest or act on that pane).
const STRIP_ENV: &[&str] = &["CLAUDECODE", "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_SSE_PORT", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_OAUTH_TOKEN", "TMUX", "TMUX_PANE"];

/// What a terminal that showed something else is given before a [`Pane::replay`], which is
/// written for a fresh one: back to its main screen, then that cleared with its scrollback. A
/// pane's client may be on its alternate screen (it showed a full-screen program when its
/// connection went, as every such pane's does when dinod becomes another dino): cleared there,
/// it took the replay's main screen on its alternate one, and its own main screen and scrollback
/// stayed what they were.
pub const START_OVER: &[u8] = b"\x1b[?1049l\x1b[H\x1b[2J\x1b[3J";

/// The ways a program switches back from the alternate screen (DECRST 1049, 1047, 47).
const ALT_OFF: [&[u8]; 3] = [b"\x1b[?1049l", b"\x1b[?1047l", b"\x1b[?47l"];

/// A program that exits this soon after leaving the alternate screen (a fullscreen agent) ends on
/// what it showed there, not on the main screen it switched back to on the way out.
const KEEP_ALT_WITHIN: Duration = Duration::from_secs(10);

/// The OSC sequences dino reads, which the parser drops: `ESC ] <kind> ; text`, ended by BEL or
/// ST. 9 is a desktop notification, 7 the folder a shell is in, 133 a shell's prompt marks, and 8
/// a hyperlink (the parser keeps those; dino only needs to know when one ends, see [`MARK`]).
const OSC: &[u8] = b"\x1b]";
const READ: [&str; 4] = ["9", "7", "133", "8"];

/// What the shell's prompt marks (OSC 133) say the cells written next are, kept on those cells the
/// way Ghostty keeps them: prompt, input, or (the default) a command's output. The emulator has no
/// such field, so the cursor carries the mark as a hyperlink no program can send (its URI starts
/// with a control character), set while the shell is in the prompt or its input and gone for
/// output. A replay turns them back into the marks (see [`Spans`]), so `jump_to_prompt` and the
/// like work on what came before a reattach.
const MARK: &str = "\u{1}dino-133;";

/// Scrollback lines kept for new panes (see [`keep_history`]): the emulator's own default until a
/// client asks for more.
static HISTORY: AtomicUsize = AtomicUsize::new(10_000);

/// The most scrollback lines a pane keeps, whatever a client asks for.
pub const MAX_HISTORY: usize = 100_000;

/// Keep at least `lines` of scrollback in panes started from now on (up to [`MAX_HISTORY`]).
pub fn keep_history(lines: usize) {
    HISTORY.fetch_max(lines.min(MAX_HISTORY), Ordering::Relaxed);
}

/// The scrollback lines that fit in `bytes` of a terminal `cols` wide, as Ghostty counts its
/// `scrollback-limit`: 8 bytes a cell and 8 a row.
pub fn history_lines(bytes: u64, cols: u16) -> usize {
    let row = cols.max(1) as u64 * 8 + 8;
    ((bytes / row) as usize).min(MAX_HISTORY)
}

/// Longer than any of those worth reading: an unended one this long is dropped, not kept waiting.
const OSC_MAX: usize = 4096;

pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: HashMap<String, String>,
}

/// State shared between the output pump and whoever owns the pane.
pub struct Shared {
    pub bell: AtomicBool,
    /// Total bells rung, for observers that poll.
    pub bells: AtomicU64,
    pub exited: AtomicBool,
    /// The program's exit code, once it has exited (128 and the signal that ended it, as a shell says it).
    pub exit_code: Mutex<Option<u32>>,
    /// What its program left running in its terminal as it ended (see `session_members`).
    left: OnceLock<Vec<(libc::pid_t, u64)>>,
    stopped: AtomicBool,
    pub title: Mutex<Option<String>>,
    /// Answer the app's terminal queries (cursor position, colors). Turn off while a real
    /// terminal downstream receives the same bytes, or the app gets two answers.
    pub answer_queries: AtomicBool,
    transport: OnceLock<PtyTransport>,
    size: Mutex<(u16, u16)>,
    /// All output up to EOF has been processed.
    drained: AtomicBool,
    /// The emulator's answers to the program's queries (device attributes, colours, its size), to
    /// the thread that writes them (see `Pane::spawn`): never written by the output reader, which
    /// holds the screen. A program that asks while its input is full (it isn't reading it) waits
    /// for room there, and the reader, blocked on that, kept every look at the screen waiting.
    replies: OnceLock<std::sync::mpsc::Sender<Vec<u8>>>,
    /// At exit the screen became the alternate screen as last seen (see [`KEEP_ALT_WITHIN`]),
    /// so what clients streamed no longer matches it.
    pub kept_alt: AtomicBool,
    /// Desktop notifications the program sent (OSC 9), counted for observers that poll, and the
    /// last one's text. Codex sends one when it waits on the user.
    pub notices: AtomicU64,
    pub notice: Mutex<Option<String>>,
    /// From a shell with shell integration: the folder it's in (OSC 7), the exit code of the last
    /// command it ran (OSC 133 D), and how many prompts it has shown (OSC 133 A).
    pub cwd: Mutex<Option<String>>,
    pub last_exit: Mutex<Option<i32>>,
    pub prompts: AtomicU64,
    /// What the last command printed, between its OSC 133 C and D (see [`OUTPUT_MAX_LINES`]).
    pub last_output: Mutex<Option<String>>,
    /// Called when the shell moves to another folder, so whoever shows it needn't poll for that.
    pub on_cwd: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// The terminal reads a password: echo off in canonical mode, as `sudo`, `ssh` and `read -s`
    /// set it. Raw mode with echo off (full-screen programs, agents) isn't one. Looked at after
    /// short output and after input, never on a timer (see [`Pane::look_for_password`]).
    pub password: Mutex<bool>,
    /// Called when `password` changes, under its lock: whoever reads the change finds it told.
    pub on_password: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// A second look at `password` is waiting (see [`look_again_soon`]).
    looking_again: AtomicBool,
    /// Look for password prompts at all (on by default; dinod turns it off for agents).
    pub watch_password: AtomicBool,
    /// Scrollback lines this pane's emulator keeps.
    history: AtomicUsize,
}

/// How long after a short write the terminal is looked at again: zsh's `read -s` prints its
/// prompt first and turns echo off after, with nothing printed then.
const LOOK_AGAIN: Duration = Duration::from_millis(80);

/// Look at pane `p`'s terminal again shortly (see [`LOOK_AGAIN`]). One thread does it for every
/// pane, blocked while nothing is written; a pane is queued once until it's been looked at.
fn look_again_soon(p: &Arc<Pane>) {
    type Queue = Mutex<std::sync::mpsc::Sender<(Weak<Pane>, Instant)>>;
    static QUEUE: OnceLock<Queue> = OnceLock::new();
    if p.shared.looking_again.swap(true, Ordering::Relaxed) {
        return;
    }
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(Weak<Pane>, Instant)>();
        let _ = std::thread::Builder::new().name("pty-echo".into()).spawn(move || {
            for (pane, due) in rx {
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                if let Some(pane) = pane.upgrade() {
                    pane.shared.looking_again.store(false, Ordering::Relaxed);
                    pane.look_for_password();
                }
            }
        });
        Mutex::new(tx)
    });
    let _ = queue.lock().unwrap().send((Arc::downgrade(p), Instant::now() + LOOK_AGAIN));
}

/// Output longer than this isn't a password prompt, and its terminal isn't looked at: a program
/// streaming output doesn't pay a syscall per chunk.
const PROMPT_MAX: usize = 1024;

/// The most of a command's output kept: its last lines, up to this many characters.
pub const OUTPUT_MAX_LINES: usize = 200;
pub const OUTPUT_MAX_CHARS: usize = 16_000;

#[derive(Clone)]
struct Listener(Arc<Shared>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let s = &self.0;
        let answer = s.answer_queries.load(Ordering::Relaxed);
        match event {
            Event::Bell => {
                s.bell.store(true, Ordering::Relaxed);
                s.bells.fetch_add(1, Ordering::Relaxed);
            }
            Event::Title(t) => *s.title.lock().unwrap() = Some(t),
            Event::ResetTitle => *s.title.lock().unwrap() = None,
            Event::PtyWrite(text) if answer => reply(s, text.into_bytes()),
            Event::ColorRequest(index, fmt) if answer => {
                let rgb = if index == NamedColor::Background as usize { DEFAULT_BG } else { DEFAULT_FG };
                reply(s, fmt(rgb).into_bytes());
            }
            Event::TextAreaSizeRequest(fmt) if answer => {
                let (cols, rows) = *s.size.lock().unwrap();
                reply(s, fmt(window_size(cols, rows)).into_bytes());
            }
            _ => {}
        }
    }
}

/// An answer to the program's query, written by the thread for them (see `Shared::replies`).
fn reply(s: &Shared, bytes: Vec<u8>) {
    if let Some(tx) = s.replies.get() {
        let _ = tx.send(bytes);
    }
}

fn write_to(s: &Shared, bytes: Vec<u8>) {
    if let Some(t) = s.transport.get() {
        t.write(bytes);
    }
}

struct TermSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Held for writing while this process hands its terminals to the dino replacing it: no pane
/// reads its program's output meanwhile, so none of it is lost between the screen kept for the
/// next dinod and the next dinod's first read (it waits in the kernel's buffer).
static HANDOVER: std::sync::RwLock<()> = std::sync::RwLock::new(());
/// A hand-over is waiting for `HANDOVER`, or has it: no pane begins a read. A pane with output
/// coming takes the lock again as soon as it lets it go, and the hand-over, woken for it each
/// time, kept finding it taken: for seconds, on a busy Mac.
static HANDING_OVER: AtomicBool = AtomicBool::new(false);

/// No pane reads its program's output while this is held (see `HANDOVER`).
pub struct Unread(Option<std::sync::RwLockWriteGuard<'static, ()>>);

/// Wait for the reads under way, and hold every pane's next one back.
pub fn hold_unread() -> Unread {
    HANDING_OVER.store(true, Ordering::SeqCst);
    Unread(Some(HANDOVER.write().unwrap()))
}

impl Drop for Unread {
    fn drop(&mut self) {
        HANDING_OVER.store(false, Ordering::SeqCst);
        self.0.take();
    }
}

/// The program of an adopted pane (see [`Pane::adopt`]): stopped by its pid.
#[derive(Debug)]
struct Adopted(u32);

impl ChildKiller for Adopted {
    fn kill(&mut self) -> io::Result<()> {
        // SAFETY: a signal to a process this one started.
        unsafe { libc::kill(self.0 as libc::pid_t, libc::SIGHUP) };
        Ok(())
    }
    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(Adopted(self.0))
    }
}

/// The master of a PTY this process was handed (see [`Pane::adopt`]).
struct AdoptedMaster(Arc<std::os::fd::OwnedFd>);

/// Reads and writes of a PTY master's descriptor, shared with its `AdoptedMaster`.
struct MasterIo(Arc<std::os::fd::OwnedFd>);

impl Read for MasterIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::fd::AsRawFd;
        loop {
            // SAFETY: `buf` is ours, the descriptor open while `self` is.
            let n = unsafe { libc::read(self.0.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

impl Write for MasterIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use std::os::fd::AsRawFd;
        loop {
            // SAFETY: as in `read`.
            let n = unsafe { libc::write(self.0.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MasterPty for AdoptedMaster {
    fn resize(&self, size: PtySize) -> Result<(), anyhow::Error> {
        use std::os::fd::AsRawFd;
        let w = libc::winsize { ws_row: size.rows, ws_col: size.cols, ws_xpixel: size.pixel_width, ws_ypixel: size.pixel_height };
        // SAFETY: a winsize of ours.
        anyhow::ensure!(unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCSWINSZ, &w) } == 0, "{}", io::Error::last_os_error());
        Ok(())
    }
    fn get_size(&self) -> Result<PtySize, anyhow::Error> {
        use std::os::fd::AsRawFd;
        // SAFETY: written by the ioctl.
        let mut w: libc::winsize = unsafe { std::mem::zeroed() };
        anyhow::ensure!(unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCGWINSZ, &mut w) } == 0, "{}", io::Error::last_os_error());
        Ok(PtySize { rows: w.ws_row, cols: w.ws_col, pixel_width: w.ws_xpixel, pixel_height: w.ws_ypixel })
    }
    fn try_clone_reader(&self) -> Result<Box<dyn Read + Send>, anyhow::Error> {
        Ok(Box::new(MasterIo(self.0.clone())))
    }
    fn take_writer(&self) -> Result<Box<dyn Write + Send>, anyhow::Error> {
        Ok(Box::new(MasterIo(self.0.clone())))
    }
    fn process_group_leader(&self) -> Option<libc::pid_t> {
        use std::os::fd::AsRawFd;
        // SAFETY: asks the kernel about a descriptor of ours.
        let p = unsafe { libc::tcgetpgrp(self.0.as_raw_fd()) };
        (p > 0).then_some(p)
    }
    fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;
        Some(self.0.as_raw_fd())
    }
    fn tty_name(&self) -> Option<std::path::PathBuf> {
        None
    }
}

struct PtyTransport {
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    /// `master`'s, read without its lock: open as long as `master` is.
    fd: Option<std::os::fd::RawFd>,
}

impl PtyTransport {
    fn write(&self, bytes: Vec<u8>) {
        let mut w = self.writer.lock().unwrap();
        let _ = w.write_all(&bytes).and_then(|_| w.flush());
    }
    fn resize(&self, cols: u16, rows: u16) {
        let _ = self.master.lock().unwrap().resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
    }
    /// The terminal's foreground process group.
    fn foreground(&self) -> Option<u32> {
        self.master.lock().unwrap().process_group_leader().and_then(|p| u32::try_from(p).ok())
    }
    /// The terminal's local modes, as the program set them.
    fn lflag(&self) -> Option<libc::tcflag_t> {
        let fd = self.fd?;
        // SAFETY: `fd` is the master's, open while `self` is; `t` is written by tcgetattr.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
            return None;
        }
        Some(t.c_lflag)
    }
    /// Ask `ask` of the side that knows what was typed and not read yet: on macOS that's ours, on
    /// Linux the program's, opened for this and closed again (left open, the program's end would
    /// never be seen).
    fn input<T>(&self, ask: impl FnOnce(std::os::fd::RawFd) -> T) -> Option<T> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
            // SAFETY: as in `lflag`; what it opens is owned here. Not to become dinod's own terminal.
            let theirs = unsafe {
                let fd = libc::ioctl(self.fd?, libc::TIOCGPTPEER, libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
                (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))?
            };
            // What was just written may be on its way there still: with nothing there yet, a poll waits
            // for it, so none unread is none. (With some there, how much may be behind a moment.)
            let mut p = libc::pollfd { fd: theirs.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one pollfd of ours.
            unsafe { libc::poll(&mut p, 1, 0) };
            Some(ask(theirs.as_raw_fd()))
        }
        #[cfg(not(target_os = "linux"))]
        self.fd.map(ask)
    }
    /// How much of what was typed the program hasn't read yet.
    fn unread(&self) -> usize {
        let mut n: libc::c_int = 0;
        // SAFETY: a terminal `input` has open; FIONREAD writes one int.
        let asked = self.input(|fd| unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) } == 0);
        if asked == Some(true) { n.max(0) as usize } else { 0 }
    }
    /// Throw that away.
    fn drop_unread(&self) {
        // SAFETY: as in `unread`.
        self.input(|fd| unsafe { libc::tcflush(fd, libc::TCIFLUSH) });
    }
    /// Whether the program reads a password (see [`Shared::password`]).
    fn password(&self) -> Option<bool> {
        self.lflag().map(|l| l & libc::ICANON != 0 && l & libc::ECHO == 0)
    }
}

/// The parser, and what it needs to notice the program leaving the alternate screen.
struct Feed {
    processor: Processor,
    /// The end of the last chunk, for a switch back split across two.
    carry: Vec<u8>,
    left_alt: Option<LeftAlt>,
    /// The start of an OSC dino reads (see [`READ`]) whose end hasn't arrived yet.
    osc: Vec<u8>,
    /// Where the running command's output began (OSC 133 C), counted from the top of the
    /// scrollback, and the scrollback size then (so a full scrollback dropping lines is seen).
    output_from: Option<(usize, usize)>,
    /// The prompt mark the shell is in (OSC 133's text, `A;…` or `B`), none for output: what
    /// the cursor writes into cells (see [`MARK`]).
    mark: Option<String>,
    /// A program's own hyperlink is open: its cells carry that instead of the mark.
    in_link: bool,
    /// The last prompt's start mark (`A;…`), for a prompt the shell draws again.
    prompt: Option<String>,
    /// A command started (OSC 133 C) and hasn't been marked ended yet.
    ran: bool,
}

/// The alternate screen as it was when the program last left it.
struct LeftAlt {
    at: Instant,
    /// Its rows, styled, without the blank ones at the bottom.
    rows: Vec<String>,
    /// The main screen's scrollback size and cursor line right after switching back: what the
    /// program printed from there on came after the alternate screen.
    history: usize,
    line: i32,
}

pub struct Pane {
    term: Arc<FairMutex<Term<Listener>>>,
    feed: Mutex<Feed>,
    pub shared: Arc<Shared>,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    /// The program's process, when it runs on a local PTY.
    pid: OnceLock<u32>,
}

impl Pane {
    fn emulator(cols: u16, rows: u16, answer_queries: bool) -> Self {
        let shared = Arc::new(Shared {
            bell: AtomicBool::new(false),
            bells: AtomicU64::new(0),
            exited: AtomicBool::new(false),
            exit_code: Mutex::new(None),
            left: OnceLock::new(),
            stopped: AtomicBool::new(false),
            title: Mutex::new(None),
            answer_queries: AtomicBool::new(answer_queries),
            transport: OnceLock::new(),
            size: Mutex::new((cols, rows)),
            drained: AtomicBool::new(false),
            replies: OnceLock::new(),
            kept_alt: AtomicBool::new(false),
            notices: AtomicU64::new(0),
            notice: Mutex::new(None),
            cwd: Mutex::new(None),
            last_exit: Mutex::new(None),
            prompts: AtomicU64::new(0),
            last_output: Mutex::new(None),
            on_cwd: OnceLock::new(),
            password: Mutex::new(false),
            on_password: OnceLock::new(),
            looking_again: AtomicBool::new(false),
            watch_password: AtomicBool::new(true),
            history: AtomicUsize::new(HISTORY.load(Ordering::Relaxed)),
        });
        let term = new_term(&shared, cols, rows);
        let feed = Feed { processor: Processor::new(), carry: Vec::new(), left_alt: None, osc: Vec::new(), output_from: None, mark: None, in_link: false, prompt: None, ran: false };
        Self { term: Arc::new(FairMutex::new(term)), feed: Mutex::new(feed), shared, killer: Mutex::new(None), pid: OnceLock::new() }
    }

    /// Run a program on a local PTY. `tap` sees every chunk of raw output (dinod forwards it to
    /// attached clients), under the same lock as [`Pane::replay_then`], and an empty chunk at EOF.
    pub fn spawn(spec: SpawnSpec, cols: u16, rows: u16, tap: impl FnMut(&[u8]) + Send + 'static) -> anyhow::Result<Arc<Self>> {
        let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;
        let mut cmd = CommandBuilder::new(&spec.program);
        cmd.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            cmd.cwd(cwd);
        }
        for var in STRIP_ENV {
            cmd.env_remove(var);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        let mut child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);

        let pane = Arc::new(Self::emulator(cols, rows, true));
        *pane.killer.lock().unwrap() = Some(child.clone_killer());
        if let Some(pid) = child.process_id() {
            let _ = pane.pid.set(pid);
        }
        let reader = pair.master.try_clone_reader()?;
        let fd = pair.master.as_raw_fd();
        let transport = PtyTransport { writer: Mutex::new(pair.master.take_writer()?), master: Mutex::new(pair.master), fd };
        let _ = pane.shared.transport.set(transport);
        let wait = move || match child.process_id() {
            Some(pid) => exit_code_of(pid),
            None => child.wait().map_or(1, |s| s.exit_code()),
        };
        pane.run(reader, fd, wait, tap)?;
        Ok(pane)
    }

    /// A pane showing `screen` (a [`Pane::replay`]), no program in it yet: the terminal of one
    /// already running, before it's taken over (`adopt`).
    pub fn showing(cols: u16, rows: u16, screen: &[u8]) -> Arc<Self> {
        let pane = Arc::new(Self::emulator(cols, rows, false));
        pane.feed(screen);
        pane.shared.answer_queries.store(true, Ordering::Relaxed);
        pane
    }

    /// Take over a program already running on a PTY this process holds the master of (`master`),
    /// as its child `pid`: one a dinod before this one started, in the same process (it became
    /// this dino, see dinod's `handover`). This pane shows what its terminal did (`showing`);
    /// its new output is read from here on.
    pub fn adopt(self: &Arc<Self>, master: std::os::fd::OwnedFd, pid: u32, tap: impl FnMut(&[u8]) + Send + 'static) -> anyhow::Result<()> {
        use std::os::fd::AsRawFd;
        let pane = self;
        *pane.killer.lock().unwrap() = Some(Box::new(Adopted(pid)));
        let _ = pane.pid.set(pid);
        let master = AdoptedMaster(Arc::new(master));
        let reader = master.try_clone_reader()?;
        let fd = Some(master.0.as_raw_fd());
        let transport = PtyTransport { writer: Mutex::new(master.take_writer()?), master: Mutex::new(Box::new(master)), fd };
        let _ = pane.shared.transport.set(transport);
        // A password prompt it is showing is one still (the terminal says, not the screen).
        pane.look_for_password();
        // It kept its pid, and is this process's child still.
        pane.run(reader, fd, move || exit_code_of(pid), tap)
    }

    /// The master of its PTY, for handing the terminal to the dino that replaces this process.
    pub fn master_fd(&self) -> Option<std::os::fd::RawFd> {
        self.shared.transport.get()?.fd
    }

    /// The threads of a pane on a PTY: its answers, its output, its program's end.
    fn run(
        self: &Arc<Self>,
        mut reader: Box<dyn Read + Send>,
        fd: Option<std::os::fd::RawFd>,
        wait: impl FnOnce() -> u32 + Send + 'static,
        mut tap: impl FnMut(&[u8]) + Send + 'static,
    ) -> anyhow::Result<()> {
        let pane = self;
        // Its own thread writes the answers to the program's queries, in order, waiting on room in
        // its input as long as it takes; it ends with the pane.
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let _ = pane.shared.replies.set(tx);
        let shared = Arc::downgrade(&pane.shared);
        std::thread::Builder::new().name("pty-reply".into()).spawn(move || {
            while let Ok(bytes) = rx.recv() {
                let Some(shared) = shared.upgrade() else { return };
                write_to(&shared, bytes);
            }
        })?;

        let weak: Weak<Self> = Arc::downgrade(pane);
        std::thread::Builder::new().name("pty-read".into()).spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                // Nothing is read while the terminals are handed over (see `HANDOVER`): what a
                // read took and the emulator hasn't seen would be lost with this process's
                // threads. So a read begins only when there's something to read (only this
                // thread reads it, so it's still there), under the gate, and what it took is in
                // the emulator before the gate is let go.
                if let Some(fd) = fd {
                    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                    // SAFETY: one pollfd of ours.
                    if unsafe { libc::poll(&mut p, 1, 100) } == 0 {
                        continue;
                    }
                }
                while HANDING_OVER.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let gate = HANDOVER.read().unwrap();
                let Ok(n) = reader.read(&mut buf) else { break };
                if n == 0 {
                    break;
                }
                // Closed (deleted, killed): still read to the end, unseen. Output nobody reads
                // while the terminal is open keeps the program from exiting: macOS waits for it
                // to drain as the program closes its terminal, and it never would.
                let Some(pane) = weak.upgrade() else { continue };
                let mut term = pane.term.lock();
                pane.advance(&mut term, &buf[..n]);
                tap(&buf[..n]);
                drop(term);
                drop(gate);
                // A prompt is a short write, after the program turned echo off (or on again).
                if n < PROMPT_MAX && pane.shared.watch_password.load(Ordering::Relaxed) {
                    pane.look_for_password();
                    look_again_soon(&pane);
                }
            }
            if let Some(pane) = weak.upgrade() {
                let mut term = pane.term.lock();
                pane.keep_alt(&mut term);
                pane.shared.drained.store(true, Ordering::Relaxed);
            }
            tap(&[]);
        })?;
        let (shared, pid) = (pane.shared.clone(), pane.pid());
        std::thread::Builder::new().name("pty-wait".into()).spawn(move || {
            let code = wait();
            let _ = shared.left.set(pid.map(session_members).unwrap_or_default());
            // The last screen is final once the output is read, unless something the program left
            // behind keeps the terminal open.
            let since = Instant::now();
            while !shared.drained.load(Ordering::Relaxed) && since.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(10));
            }
            *shared.exit_code.lock().unwrap() = Some(code);
            shared.exited.store(true, Ordering::Relaxed);
        })?;
        Ok(())
    }

    /// A program that has already exited, its last screen restored from `replay` bytes (see
    /// [`Pane::replay`]). Input goes nowhere.
    pub fn ended(replay: &[u8], cols: u16, rows: u16, exit_code: Option<u32>) -> Arc<Self> {
        let pane = Arc::new(Self::emulator(cols, rows, false));
        pane.feed(replay);
        *pane.shared.exit_code.lock().unwrap() = exit_code;
        pane.mark_exited();
        pane
    }

    pub fn exit_code(&self) -> Option<u32> {
        *self.shared.exit_code.lock().unwrap()
    }

    /// Process program output.
    pub fn feed(&self, bytes: &[u8]) {
        let mut term = self.term.lock();
        self.advance(&mut term, bytes);
    }

    /// Parse output, noting what the alternate screen showed each time the program leaves it.
    fn advance(&self, term: &mut Term<Listener>, bytes: &[u8]) {
        let mut guard = self.feed.lock().unwrap();
        let feed = &mut *guard;
        // Up to each command's start and end mark first: where the cursor is then is where its
        // output begins and ends.
        let mut fed = 0;
        for (kind, text, end) in oscs(&mut feed.osc, bytes) {
            let s = &self.shared;
            match kind {
                // `9;4;…` is a progress report, not a notice.
                "9" if !text.is_empty() && !text.starts_with("4;") => {
                    *s.notice.lock().unwrap() = Some(text);
                    s.notices.fetch_add(1, Ordering::Relaxed);
                }
                "7" => {
                    if let Some(path) = file_url_path(&text) {
                        // Resolved (`/tmp` is `/private/tmp`), as the folders it's compared with are;
                        // a folder that isn't on this Mac stays as the shell said it.
                        let path = std::fs::canonicalize(&path).map_or(path, |p| p.display().to_string());
                        // Every prompt says where it is; only a move is news.
                        let moved = s.cwd.lock().unwrap().replace(path.clone()).as_deref() != Some(&path);
                        if moved && let Some(f) = s.on_cwd.get() {
                            f();
                        }
                    }
                }
                "133" => {
                    Self::parse(term, feed, &bytes[fed..end.max(fed)]);
                    fed = end.max(fed);
                    match text.split(';').collect::<Vec<_>>()[..] {
                        ["A" | "N", ..] => {
                            s.prompts.fetch_add(1, Ordering::Relaxed);
                            feed.mark = Some(text.clone());
                            feed.prompt = Some(text.clone());
                        }
                        ["P", ..] => feed.mark = Some(text.clone()),
                        ["B" | "I", ..] => {
                            // Its end again with no new start: the shell drew its prompt again (a
                            // resize, a redraw), over the line, while the mark said input.
                            if feed.mark.as_deref() == Some("B")
                                && let Some(prompt) = &feed.prompt
                            {
                                Self::remark_prompt(term, prompt);
                            }
                            feed.mark = Some("B".into());
                        }
                        ["C", ..] => {
                            feed.mark = None;
                            feed.ran = true;
                            let grid = term.grid();
                            let alt = term.mode().contains(TermMode::ALT_SCREEN);
                            feed.output_from = (!alt).then(|| (grid.history_size() + grid.cursor.point.line.0.max(0) as usize, grid.history_size()));
                        }
                        ["D", ref rest @ ..] => {
                            feed.mark = None;
                            // A second end without a code (Ghostty's fish and elvish scripts mark
                            // the end again at the next prompt) leaves the one before alone.
                            let code = rest.first().and_then(|c| c.parse().ok());
                            if std::mem::take(&mut feed.ran) || code.is_some() {
                                *s.last_exit.lock().unwrap() = code;
                            }
                            if let Some(from) = feed.output_from.take() {
                                *s.last_output.lock().unwrap() = output_since(term, from);
                            }
                        }
                        _ => {}
                    }
                    Self::mark(term, feed);
                }
                // A program's hyperlink: the parser opened or closed it; once closed, the cells
                // after it carry the prompt mark again.
                "8" => {
                    Self::parse(term, feed, &bytes[fed..end.max(fed)]);
                    fed = end.max(fed);
                    feed.in_link = !text.split_once(';').is_none_or(|(_, uri)| uri.is_empty());
                    if !feed.in_link {
                        Self::mark(term, feed);
                    } else if let (Some(m), Some(h)) = (&feed.mark, term.grid().cursor.template.hyperlink()) {
                        // Opened in a prompt: its cells carry the mark in the link's id.
                        term.set_hyperlink(Some(VteHyperlink { id: Some(format!("{MARK}{m}\u{1}{}", h.id())), uri: h.uri().into() }));
                    }
                }
                _ => {}
            }
        }
        Self::parse(term, feed, &bytes[fed..]);
    }

    /// The cells before the cursor on its line that say input are the prompt (`prompt`'s mark).
    fn remark_prompt(term: &mut Term<Listener>, prompt: &str) {
        let input = format!("{MARK}B");
        let point = term.grid().cursor.point;
        let mark = Hyperlink::new(Some("dino-133"), format!("{MARK}{prompt}"));
        let row = &mut term.grid_mut()[point.line];
        for c in 0..point.column.0.min(row.len()) {
            let cell = &mut row[Column(c)];
            if cell.hyperlink().is_some_and(|h| h.uri() == input) {
                cell.set_hyperlink(Some(mark.clone()));
            }
        }
    }

    /// The cursor writes the prompt mark the shell is in (see [`MARK`]), unless a program's own
    /// hyperlink is open.
    fn mark(term: &mut Term<Listener>, feed: &Feed) {
        if !feed.in_link {
            term.set_hyperlink(feed.mark.as_ref().map(|m| VteHyperlink { id: Some("dino-133".into()), uri: format!("{MARK}{m}") }));
        }
    }

    /// Feed the parser, noting what the alternate screen showed each time the program leaves it.
    fn parse(term: &mut Term<Listener>, feed: &mut Feed, bytes: &[u8]) {
        let mut rest = bytes;
        while let Some((cut, end)) = alt_off(&feed.carry, rest) {
            feed.processor.advance(term, &rest[..cut]);
            let rows = term.mode().contains(TermMode::ALT_SCREEN).then(|| screen_rows(term));
            feed.processor.advance(term, &rest[cut..end]);
            if let Some(rows) = rows.filter(|_| !term.mode().contains(TermMode::ALT_SCREEN)) {
                let grid = term.grid();
                feed.left_alt = Some(LeftAlt { at: Instant::now(), rows, history: grid.history_size(), line: grid.cursor.point.line.0 });
            }
            feed.carry.clear();
            rest = &rest[end..];
        }
        feed.processor.advance(term, rest);
        let keep = ALT_OFF.iter().map(|p| p.len()).max().unwrap_or(1) - 1;
        feed.carry.extend_from_slice(&rest[rest.len().saturating_sub(keep)..]);
        let drop = feed.carry.len().saturating_sub(keep);
        feed.carry.drain(..drop);
    }

    /// At exit: a program that left the alternate screen just before (a fullscreen agent quitting)
    /// ends on that screen, followed by what it printed on the way out, instead of on the main
    /// screen alone.
    fn keep_alt(&self, term: &mut Term<Listener>) {
        let Some(left) = self.feed.lock().unwrap().left_alt.take() else { return };
        if left.at.elapsed() > KEEP_ALT_WITHIN || term.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        let grid = term.grid();
        let history = grid.history_size() as i32;
        let from = (left.line - (history - left.history as i32)).max(-history);
        let mut after: Vec<String> = (from..grid.screen_lines() as i32).map(|line| styled_row(&grid[Line(line)], grid.columns())).collect();
        while after.last().is_some_and(|r| r.is_empty()) {
            after.pop();
        }
        let screen: Vec<String> = left.rows.into_iter().chain(after).map(|r| r + "\x1b[0m").collect();
        let (cols, rows) = self.size();
        *term = new_term(&self.shared, cols, rows);
        let mut feed = self.feed.lock().unwrap();
        feed.processor = Processor::new();
        feed.processor.advance(term, screen.join("\r\n").as_bytes());
        self.shared.kept_alt.store(true, Ordering::Relaxed);
    }

    pub fn mark_exited(&self) {
        self.shared.exited.store(true, Ordering::Relaxed);
    }

    /// Stop the program and everything it started in its terminal, for sure, off the caller's
    /// thread: the hangup a closed terminal sends (its normal way out), SIGTERM after
    /// `HANGUP_GRACE` for what's still there, SIGKILL after `TERM_GRACE`. A program that ignores
    /// the first two (Pi does) still ends. Join the handle to wait for it (dinod exiting).
    pub fn kill(&self) -> Option<std::thread::JoinHandle<()>> {
        self.shared.stopped.store(true, Ordering::Relaxed);
        let mut killer = self.killer.lock().unwrap().take()?;
        let Some(session) = self.pid() else {
            let _ = killer.kill();
            return None;
        };
        // None noted, for one that ended: nothing is known to be its.
        let left = self.shared.left.get().cloned().or_else(|| self.is_exited().then(Vec::new));
        std::thread::Builder::new().name("pty-stop".into()).spawn(move || stop_session(session, left.unwrap_or_else(|| session_members(session)))).ok()
    }

    /// It was asked to stop (see `kill`): its end is no accident.
    pub fn stopping(&self) -> bool {
        self.shared.stopped.load(Ordering::Relaxed)
    }

    /// The program it was started with (a shell, an agent), on this Mac.
    pub fn pid(&self) -> Option<u32> {
        self.pid.get().copied()
    }

    /// The process group in the foreground: the program itself, or whatever it's running now
    /// (a shell's current command).
    pub fn foreground(&self) -> Option<u32> {
        self.shared.transport.get()?.foreground()
    }

    /// The program reads keys as they're pressed, its terminal out of line mode, as a full-screen
    /// program does once it takes input. Before that, what's typed is echoed and kept as a line
    /// (and a program starting up may throw it away). False when that can't be told (no PTY here).
    pub fn reads_keys(&self) -> bool {
        self.shared.transport.get().and_then(|t| t.lflag()).is_some_and(|l| l & libc::ICANON == 0)
    }

    /// How much of what was typed the program hasn't read yet.
    pub fn unread(&self) -> usize {
        self.shared.transport.get().map_or(0, |t| t.unread())
    }

    /// Throw away what was typed and not read yet, before another program reads it.
    pub fn drop_unread(&self) {
        if let Some(t) = self.shared.transport.get() {
            t.drop_unread();
        }
    }

    pub fn size(&self) -> (u16, u16) {
        *self.shared.size.lock().unwrap()
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if cols == 0 || rows == 0 || (cols, rows) == self.size() {
            return;
        }
        *self.shared.size.lock().unwrap() = (cols, rows);
        self.term.lock().resize(TermSize { cols: cols as usize, rows: rows as usize });
        if let Some(t) = self.shared.transport.get() {
            t.resize(cols, rows);
        }
    }

    /// Keep at least `lines` of scrollback from now on (up to [`MAX_HISTORY`]).
    pub fn keep_history(&self, lines: usize) {
        let lines = lines.min(MAX_HISTORY);
        if self.shared.history.fetch_max(lines, Ordering::Relaxed) < lines {
            self.term.lock().set_options(config(lines));
        }
    }

    /// Tell the program its terminal gained or lost focus, if it asked to be told (mode 1004).
    pub fn report_focus(&self, focused: bool) {
        if self.term.lock().mode().contains(TermMode::FOCUS_IN_OUT) {
            write_to(&self.shared, if focused { b"\x1b[I".to_vec() } else { b"\x1b[O".to_vec() });
        }
    }

    pub fn write(&self, bytes: impl Into<Vec<u8>>) {
        write_to(&self.shared, bytes.into());
        // Echo can go off with nothing printed after it (a prompt printed first, `stty -echo`):
        // the user typing is the next chance to see it.
        self.look_for_password();
    }

    /// Note whether the terminal reads a password now (see [`Shared::password`]), telling
    /// `on_password` when that changed. One tcgetattr on a local PTY; nothing otherwise.
    fn look_for_password(&self) {
        if !self.shared.watch_password.load(Ordering::Relaxed) {
            return;
        }
        // Read and noted under the lock: of two looks at once (output, input, the second look), the
        // one that read the terminal first mustn't note what it saw last.
        let mut password = self.shared.password.lock().unwrap();
        let Some(now) = self.shared.transport.get().and_then(|t| t.password()) else { return };
        if std::mem::replace(&mut *password, now) != now
            && let Some(f) = self.shared.on_password.get()
        {
            f();
        }
    }

    pub fn is_exited(&self) -> bool {
        self.shared.exited.load(Ordering::Relaxed)
    }

    pub fn title(&self) -> Option<String> {
        self.shared.title.lock().unwrap().clone()
    }

    /// Bytes that bring a fresh terminal of the same size to this pane's state: up to `history`
    /// scrollback lines, the screen, cursor, title, and the input modes the app turned on. With a
    /// full-screen program up, the screen under it first, then the program's on the alternate
    /// screen. A terminal that isn't fresh starts over first ([`START_OVER`]).
    pub fn replay(&self, history: usize) -> Vec<u8> {
        let mut term = self.term.lock();
        self.replay_of(&mut term, history)
    }

    /// Compute the replay and run `f` with it before any further output is processed, so a
    /// subscriber added in `f` sees exactly the bytes after the replay.
    pub fn replay_then<R>(&self, history: usize, f: impl FnOnce(Vec<u8>) -> R) -> R {
        let mut term = self.term.lock();
        let bytes = self.replay_of(&mut term, history);
        f(bytes)
    }

    /// What the screen shows as plain text, with up to `history` lines of scrollback above it;
    /// trailing blanks and blank lines at the end left out.
    pub fn text(&self, history: usize) -> String {
        let term = self.term.lock();
        let grid = term.grid();
        let alt = term.mode().contains(TermMode::ALT_SCREEN);
        let hist = if alt { 0 } else { grid.history_size().min(history) as i32 };
        let cols = grid.columns();
        let mut lines: Vec<String> = Vec::new();
        for line in -hist..grid.screen_lines() as i32 {
            lines.push(plain_row(&grid[Line(line)], cols));
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    /// The screen without what's drawn dim, as an agent draws what it suggests in its empty input
    /// (Claude); its first letter, under the cursor the agent draws there, is inverse instead.
    pub fn undimmed(&self) -> String {
        let term = self.term.lock();
        let grid = term.grid();
        let cols = grid.columns();
        let row = |line| {
            let mut row = grid[Line(line)].clone();
            let mut dim_after = false;
            for c in (0..cols).rev() {
                let cell = &mut row[Column(c)];
                let blank = cell.c.is_whitespace();
                let dim = cell.flags.contains(Flags::DIM) || (dim_after && cell.flags.contains(Flags::INVERSE));
                if dim {
                    *cell = Cell::default();
                }
                if !blank {
                    dim_after = dim;
                }
            }
            plain_row(&row, cols)
        };
        (0..grid.screen_lines() as i32).map(row).collect::<Vec<_>>().join("\n")
    }

    /// The screen's last `n` lines with something on them, top to bottom: a look at its bottom
    /// (an agent's footer) without the rest of it.
    pub fn last_lines(&self, n: usize) -> String {
        let term = self.term.lock();
        let grid = term.grid();
        let cols = grid.columns();
        let mut lines: Vec<String> = Vec::with_capacity(n);
        for line in (0..grid.screen_lines() as i32).rev() {
            if lines.len() == n {
                break;
            }
            let row = plain_row(&grid[Line(line)], cols);
            if !row.trim().is_empty() {
                lines.push(row);
            }
        }
        lines.reverse();
        lines.join("\n")
    }

    fn replay_of(&self, term: &mut Term<Listener>, history: usize) -> Vec<u8> {
        let mode = *term.mode();
        let mut out = String::new();
        let alt = mode.contains(TermMode::ALT_SCREEN);
        let mut spans = Spans::default();
        if alt {
            // A full-screen program is up. The screen under it and its scrollback come first: the
            // terminal keeps them for when the program ends, and so does whatever is made from
            // this (a client's terminal, the pane of the dinod taking this one over). The
            // emulator only gives the screen that is up, so the other is brought up for it and
            // put back; going back clears the program's screen and sets its keyboard mode from
            // what the program pushed, so both are put back as they were.
            let over = term.grid().clone();
            term.swap_alt();
            screen(term.grid(), history, &mut spans, &mut out);
            self.mark_live(&mut spans, &mut out);
            term.swap_alt();
            *term.grid_mut() = over;
            let keys = KeyboardModes::from_bits_truncate(kitty(mode));
            Handler::set_keyboard_mode(term, keys, KeyboardModesApplyBehavior::Replace);
            // Cleared too: rows are written as a blank screen takes them, and not every terminal
            // comes to its alternate screen blank.
            out.push_str("\x1b[?1049h\x1b[H\x1b[2J");
            screen(term.grid(), 0, &mut spans, &mut out);
        } else {
            screen(term.grid(), history, &mut spans, &mut out);
            self.mark_live(&mut spans, &mut out);
        }
        let set = |on: bool, code: &str, out: &mut String| {
            if on {
                out.push_str(&format!("\x1b[?{code}h"));
            }
        };
        set(mode.contains(TermMode::APP_CURSOR), "1", &mut out);
        set(mode.contains(TermMode::BRACKETED_PASTE), "2004", &mut out);
        set(mode.contains(TermMode::MOUSE_REPORT_CLICK), "1000", &mut out);
        set(mode.contains(TermMode::MOUSE_DRAG), "1002", &mut out);
        set(mode.contains(TermMode::MOUSE_MOTION), "1003", &mut out);
        set(mode.contains(TermMode::SGR_MOUSE), "1006", &mut out);
        set(mode.contains(TermMode::FOCUS_IN_OUT), "1004", &mut out);
        if mode.contains(TermMode::APP_KEYPAD) {
            out.push_str("\x1b=");
        }
        if !mode.contains(TermMode::SHOW_CURSOR) {
            out.push_str("\x1b[?25l");
        }
        let kitty = kitty(mode);
        if kitty > 0 {
            out.push_str(&format!("\x1b[={kitty};1u"));
        }
        if let Some(title) = self.title() {
            out.push_str(&format!("\x1b]2;{title}\x07"));
        }
        out.into_bytes()
    }

    /// Whatever the shell is in now (its prompt, the line being typed) goes on from the cursor of
    /// its screen.
    fn mark_live(&self, spans: &mut Spans, out: &mut String) {
        let live = self.feed.lock().unwrap().mark.as_deref().map(Semantic::of).unwrap_or(Semantic::Output);
        if live != spans.semantic {
            out.push_str(&live.mark(false));
            spans.semantic = live;
        }
    }

    /// `text` as typed text, never keys: escapes and other control characters (C0 but tab and line
    /// breaks, DEL, C1) are dropped, so it can't end the bracketed paste early (`ESC[201~`) and go
    /// on to press keys in the program (`ESC[Z`, Shift+Tab).
    pub fn paste(&self, text: &str) {
        self.write(self.pasted(text));
    }

    /// What `paste` writes.
    pub fn pasted(&self, text: &str) -> String {
        pasted(text, self.term.lock().mode().contains(TermMode::BRACKETED_PASTE))
    }
}

/// `grid`'s rows as a fresh terminal of its size takes them, under up to `history` lines of its
/// scrollback, and its cursor.
fn screen(grid: &Grid<Cell>, history: usize, spans: &mut Spans, out: &mut String) {
    let hist = grid.history_size().min(history) as i32;
    let cols = grid.columns();
    let mut wrapped = false;
    for (n, line) in (-hist..grid.screen_lines() as i32).enumerate() {
        // A row the text ran on from goes on without a line break, so the terminal wraps it
        // itself and can rewrap it when its width changes.
        if n > 0 && !wrapped {
            out.push_str("\r\n");
        }
        let row = &grid[Line(line)];
        wrapped = cols > 0 && row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
        out.push_str(&spans.row(row, cols, wrapped));
        out.push_str("\x1b[0m");
    }
    let cursor = grid.cursor.point;
    out.push_str(&format!("\x1b[{};{}H", cursor.line.0 + 1, cursor.column.0 + 1));
}

/// The kitty keyboard protocol's flags that are on in `mode`, as the protocol numbers them.
fn kitty(mode: TermMode) -> u8 {
    [(TermMode::DISAMBIGUATE_ESC_CODES, 1), (TermMode::REPORT_EVENT_TYPES, 2), (TermMode::REPORT_ALTERNATE_KEYS, 4), (TermMode::REPORT_ALL_KEYS_AS_ESC, 8), (TermMode::REPORT_ASSOCIATED_TEXT, 16)]
        .iter()
        .filter(|(m, _)| mode.contains(*m))
        .map(|(_, bit)| bit)
        .sum()
}

/// What a paste of `text` sends: no control characters but tab and line breaks, so it can't end
/// itself or press keys, nor direction marks (a phone puts them around names and numbers), which
/// Claude takes out itself and then doesn't send until Return is pressed again; bracketed, or with each line break as Return.
fn pasted(text: &str, bracketed: bool) -> String {
    let mark = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{61c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}');
    let text: String = text.chars().filter(|&c| matches!(c, '\t' | '\n' | '\r') || !c.is_control() && !mark(c)).collect();
    if bracketed { format!("\x1b[200~{text}\x1b[201~") } else { text.replace("\r\n", "\r").replace('\n', "\r") }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.kill();
    }
}

fn config(history: usize) -> Config {
    Config { kitty_keyboard: true, scrolling_history: history, ..Config::default() }
}

fn new_term(shared: &Arc<Shared>, cols: u16, rows: u16) -> Term<Listener> {
    let history = shared.history.load(Ordering::Relaxed);
    Term::new(config(history), &TermSize { cols: cols as usize, rows: rows as usize }, Listener(shared.clone()))
}

/// The OSCs dino reads (see [`READ`]) in `bytes`, as their kind, text and where in `bytes` they
/// end, with `pending` the
/// unended start of one from earlier chunks, left holding the start of one still unended.
fn oscs(pending: &mut Vec<u8>, bytes: &[u8]) -> Vec<(&'static str, String, usize)> {
    let before = pending.len();
    let joined;
    let data = if pending.is_empty() {
        bytes
    } else {
        joined = [pending.as_slice(), bytes].concat();
        &joined
    };
    let mut out = vec![];
    let mut at = 0;
    let mut rest = None;
    while let Some(i) = memchr::memmem::find(&data[at..], OSC).map(|i| at + i) {
        let body = &data[i + OSC.len()..];
        let Some((end, stop)) = memchr::memchr2_iter(0x07, 0x1b, body).find_map(|k| match body[k] {
            0x07 => Some((k, 1)),
            _ if body.get(k + 1) == Some(&b'\\') => Some((k, 2)),
            _ => None,
        }) else {
            rest = Some(i);
            break;
        };
        let text = String::from_utf8_lossy(&body[..end]);
        let (kind, text) = text.split_once(';').unwrap_or((&text, ""));
        at = i + OSC.len() + end + stop;
        if let Some(kind) = READ.iter().find(|k| **k == kind) {
            out.push((*kind, text.trim().to_string(), at.saturating_sub(before)));
        }
    }
    pending.clear();
    match rest {
        Some(i) if data.len() - i <= OSC_MAX => pending.extend_from_slice(&data[i..]),
        Some(_) => {}
        // One may begin at the very end.
        None if data.ends_with(&OSC[..1]) => pending.push(OSC[0]),
        None => {}
    }
    out
}

/// The path in an OSC 7 `file://host/path` URL, percent-decoded, or in a `kitty-shell-cwd://host/path`
/// one (elvish's), as it is.
fn file_url_path(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("kitty-shell-cwd://") {
        return Some(rest[rest.find('/')?..].to_string());
    }
    let rest = url.strip_prefix("file://")?;
    let path = &rest.as_bytes()[rest.find('/')?..];
    let mut out = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        let hex = path.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(b) if path[i] == b'%' => {
                out.push(b);
                i += 3;
            }
            _ => {
                out.push(path[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Where `bytes` switch back from the alternate screen, as the range to cut out; it starts at 0
/// when the switch began at the end of the last chunk (`carry`).
fn alt_off(carry: &[u8], bytes: &[u8]) -> Option<(usize, usize)> {
    let split = ALT_OFF.iter().find_map(|p| (1..p.len()).find(|&k| carry.ends_with(&p[..k]) && bytes.starts_with(&p[k..])).map(|k| (0, p.len() - k)));
    // Every one starts with ESC, rare in most output: only look where there is one.
    split.or_else(|| memchr::memchr_iter(0x1b, bytes).find_map(|i| ALT_OFF.iter().find(|p| bytes[i..].starts_with(p)).map(|p| (i, i + p.len()))))
}

/// A row as plain text, without trailing blanks.
fn plain_row(row: &alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell>, cols: usize) -> String {
    let mut text = String::new();
    for c in 0..cols {
        let cell = &row[Column(c)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        text.push(cell.c);
        if let Some(extra) = cell.zerowidth() {
            text.extend(extra);
        }
    }
    text.trim_end().to_string()
}

/// What a command printed: the lines from `from` (where its output began, counted from the top
/// of the scrollback, with the scrollback size then) up to the cursor, its last
/// [`OUTPUT_MAX_LINES`] and [`OUTPUT_MAX_CHARS`]. None if it ran on the alternate screen (an
/// editor, a pager) or printed nothing.
fn output_since(term: &Term<Listener>, (from, history_then): (usize, usize)) -> Option<String> {
    if term.mode().contains(TermMode::ALT_SCREEN) {
        return None;
    }
    let grid = term.grid();
    let history = grid.history_size();
    // A full scrollback keeps its size as it drops lines; a growing one tells how far it moved.
    let first = from as i64 - history as i64 - (history as i64 - history_then as i64).min(0);
    let first = first.max(-(history as i64)) as i32;
    let last = grid.cursor.point.line.0;
    let cols = grid.columns();
    let mut lines: Vec<String> = (first..=last).filter(|l| *l < grid.screen_lines() as i32).map(|l| plain_row(&grid[Line(l)], cols)).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    while lines.first().is_some_and(|l| l.is_empty()) {
        lines.remove(0);
    }
    let start = lines.len().saturating_sub(OUTPUT_MAX_LINES);
    let mut text = lines[start..].join("\n");
    if text.len() > OUTPUT_MAX_CHARS {
        let cut = text.len() - OUTPUT_MAX_CHARS;
        let cut = (cut..text.len()).find(|i| text.is_char_boundary(*i)).unwrap_or(text.len());
        text = text[cut..].to_string();
    }
    (!text.is_empty()).then_some(text)
}

/// The screen's rows, styled, without the blank ones at the bottom.
fn screen_rows(term: &Term<Listener>) -> Vec<String> {
    let grid = term.grid();
    let mut rows: Vec<String> = (0..grid.screen_lines() as i32).map(|line| styled_row(&grid[Line(line)], grid.columns())).collect();
    while rows.last().is_some_and(|r| r.is_empty()) {
        rows.pop();
    }
    rows
}

/// A row as text with its colors and attributes, without trailing default blanks (a fresh
/// terminal is already blank there); empty when the row is blank.
fn styled_row(row: &Row<Cell>, cols: usize) -> String {
    Spans::default().row(row, cols, false)
}

/// What a cell is to the shell's prompt marks (see [`MARK`]), as Ghostty keeps it per cell.
#[derive(Clone, Debug, PartialEq, Default)]
enum Semantic {
    /// The prompt, with its OSC 133 text (`A;cl=line`, `P;k=s`).
    Prompt(String),
    Input,
    #[default]
    Output,
}

impl Semantic {
    fn of(mark: &str) -> Self {
        if mark.starts_with('B') { Self::Input } else { Self::Prompt(mark.into()) }
    }

    /// The OSC 133 mark that starts this, `fresh` at the start of a line: a prompt anywhere else
    /// is marked without the fresh line `A` would start.
    fn mark(&self, fresh: bool) -> String {
        let text = match self {
            Self::Prompt(t) if fresh || t.starts_with('P') => t.as_str(),
            Self::Prompt(_) => "P;k=i",
            Self::Input => "B",
            Self::Output => "C",
        };
        format!("\x1b]133;{text}\x1b\\")
    }
}

/// What carries over from cell to cell as rows are written out: their prompt marks.
#[derive(Default)]
struct Spans {
    semantic: Semantic,
}

impl Spans {
    /// `row` with its colors and attributes, hyperlinks (OSC 8) and prompt marks (OSC 133). Without
    /// trailing default blanks (a fresh terminal is already blank there), unless the text runs on
    /// to the next row (`wraps`): then every cell, up to where it wrapped.
    fn row(&mut self, row: &Row<Cell>, cols: usize, wraps: bool) -> String {
        let end = if wraps { cols } else { (0..cols).rev().find(|&c| !is_blank(&row[Column(c)])).map_or(0, |c| c + 1) };
        let mut out = String::new();
        let mut last = String::new();
        let mut link: Option<(String, String)> = None;
        for c in 0..end {
            let cell = &row[Column(c)];
            if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            let h = cell.hyperlink();
            let (mark, real) = match &h {
                Some(h) if h.uri().starts_with(MARK) => (Some(Semantic::of(&h.uri()[MARK.len()..])), None),
                // A program's link opened in a prompt: the mark is in its id.
                Some(h) => match h.id().strip_prefix(MARK).and_then(|r| r.split_once('\u{1}')) {
                    Some((m, id)) => (Some(Semantic::of(m)), Some((id.to_string(), h.uri().to_string()))),
                    None => (Some(Semantic::Output), Some((h.id().to_string(), h.uri().to_string()))),
                },
                // A cell no mark was on is output, the default.
                None => (Some(Semantic::Output), None),
            };
            if let Some(m) = mark.filter(|m| *m != self.semantic) {
                out.push_str(&m.mark(c == 0));
                self.semantic = m;
            }
            if real != link {
                match &real {
                    Some((id, uri)) => out.push_str(&format!("\x1b]8;id={id};{uri}\x1b\\")),
                    None => out.push_str("\x1b]8;;\x1b\\"),
                }
                link = real;
            }
            let sgr = sgr(cell);
            if sgr != last {
                out.push_str(&sgr);
                last = sgr;
            }
            out.push(cell.c);
            if let Some(extra) = cell.zerowidth() {
                out.extend(extra);
            }
        }
        if link.is_some() {
            out.push_str("\x1b]8;;\x1b\\");
        }
        out
    }
}

fn window_size(cols: u16, rows: u16) -> WindowSize {
    WindowSize { num_cols: cols, num_lines: rows, cell_width: 8, cell_height: 16 }
}

fn is_blank(cell: &Cell) -> bool {
    cell.c == ' ' && cell.bg == AColor::Named(NamedColor::Background) && !cell.flags.intersects(Flags::INVERSE | Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
}

/// Full SGR sequence (reset first) for a cell's colors and attributes.
fn sgr(cell: &Cell) -> String {
    let mut codes = vec!["0".to_string()];
    let f = cell.flags;
    for (flag, code) in [(Flags::BOLD, "1"), (Flags::DIM, "2"), (Flags::ITALIC, "3"), (Flags::UNDERLINE, "4"), (Flags::INVERSE, "7"), (Flags::HIDDEN, "8"), (Flags::STRIKEOUT, "9")] {
        if f.contains(flag) {
            codes.push(code.into());
        }
    }
    if let Some(c) = sgr_color(cell.fg, 30, 90, 38) {
        codes.push(c);
    }
    if let Some(c) = sgr_color(cell.bg, 40, 100, 48) {
        codes.push(c);
    }
    format!("\x1b[{}m", codes.join(";"))
}

fn sgr_color(c: AColor, base: u8, bright: u8, ext: u8) -> Option<String> {
    match c {
        AColor::Spec(Rgb { r, g, b }) => Some(format!("{ext};2;{r};{g};{b}")),
        AColor::Indexed(i) => Some(format!("{ext};5;{i}")),
        AColor::Named(n) => {
            let i = n as usize;
            match i {
                0..8 => Some((base as usize + i).to_string()),
                8..16 => Some((bright as usize + i - 8).to_string()),
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    include!("../../../scripts/test_home.rs");

    use super::*;

    #[test]
    fn a_program_that_ignores_hangup_and_term_is_stopped_with_what_it_started() {
        // Ignores both, as does what it starts (an ignored signal stays ignored across exec).
        let spec = SpawnSpec { program: "/bin/sh".into(), args: vec!["-c".into(), "trap '' HUP TERM; /bin/sleep 60 & /bin/sleep 60".into()], cwd: None, env: Default::default() };
        let pane = Pane::spawn(spec, 80, 24, |_| {}).unwrap();
        let session = pane.pid().unwrap();
        let since = Instant::now();
        while session_members(session).len() < 3 && since.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session_members(session).len(), 3, "the shell and its two sleeps");
        let started = Instant::now();
        pane.kill().unwrap().join().unwrap();
        assert!(session_members(session).is_empty(), "all of it, SIGKILLed");
        assert!(started.elapsed() >= HANGUP_GRACE + TERM_GRACE - Duration::from_millis(100), "each was given its time");
        assert!(pane.kill().is_none(), "once");
    }

    /// A program that ended days ago left its number for another to have: a terminal, an agent's
    /// command, leading a session of its own. Closing the ended one, or stopping dinod, leaves that be.
    #[test]
    fn an_ended_program_is_never_taken_for_what_has_its_number_now() {
        use std::os::unix::process::CommandExt;
        let mut other = std::process::Command::new("/bin/sleep");
        // SAFETY: setsid is async-signal-safe.
        unsafe { other.arg("60").pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }) };
        let mut other = other.spawn().unwrap();
        let mut ended = Pane::emulator(80, 24, false);
        ended.pid = OnceLock::from(other.id());
        ended.killer = Mutex::new(Some(Box::new(Adopted(other.id()))));
        ended.mark_exited();
        if let Some(stopping) = ended.kill() {
            stopping.join().unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(other.try_wait().unwrap().is_none(), "it runs on");
        other.kill().unwrap();
        other.wait().unwrap();
    }

    /// What a phone puts around a name or a number isn't typed; what emoji and Persian are made of is.
    #[test]
    fn direction_marks_arent_typed() {
        assert_eq!(pasted("\u{200e}call \u{2068}Lars\u{2069} \u{202a}+47 1\u{202c}\u{feff}\u{61c}", false), "call Lars +47 1");
        for whole in ["👨\u{200d}👩\u{200d}👧", "می\u{200c}خواهم", "❤\u{fe0f}", "🏴\u{e0067}\u{e0062}\u{e007f}"] {
            assert_eq!(pasted(whole, false), whole);
        }
    }

    /// Claude's input, as Claude Code 2.1.358 draws it: what it suggests isn't there, focused or not;
    /// what's typed is, with the cursor on it too.
    #[test]
    fn what_an_agent_suggests_isnt_among_whats_typed() {
        let shown = |bytes: &str| {
            let pane = Pane::emulator(60, 4, false);
            pane.feed(bytes.as_bytes());
            pane.undimmed().trim_end().to_string()
        };
        assert_eq!(shown("❯\u{a0}\x1b[7mT\x1b[0;2mry\x1b[0m \x1b[2m\"edit\x1b[0m \x1b[2mit\"\x1b[0m"), "❯");
        assert_eq!(shown("❯\u{a0}\x1b[2mTry \"edit it\"\x1b[0m"), "❯");
        assert_eq!(shown("❯\u{a0}\x1b[7mA\x1b[0m \x1b[2mtest\x1b[0m"), "❯");
        assert_eq!(shown("❯\u{a0}\x1b[7mx\x1b[0m"), "❯\u{a0}x");
        assert_eq!(shown("❯\u{a0}/mod\x1b[7m \x1b[0m\x1b[2m[model]\x1b[0m"), "❯\u{a0}/mod");
    }

    /// What a program left running in its terminal still stops as that's closed, and what that has
    /// started since (a server that restarts its child).
    #[test]
    fn what_an_ended_program_left_running_stops_with_its_terminal() {
        let pane = shell("trap '' HUP; (/bin/sleep 0.5; /bin/sleep 60; /usr/bin/true) & exit 0");
        wait_for("its end", || pane.is_exited());
        let session = pane.pid().unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(session_members(session).len(), 2, "the one it left, and that one's second");
        pane.kill().unwrap().join().unwrap();
        assert!(session_members(session).is_empty());
    }

    #[test]
    fn a_closed_terminals_output_is_still_read_so_its_program_can_leave_on_the_hangup() {
        // Writes more than a terminal holds as it's hung up on, as Claude Code does as it leaves:
        // unread, it waits to write until SIGTERM ends it, its own way out (cleaning up what it
        // started) cut short.
        let script = "trap '/usr/bin/head -c 400000 /dev/zero | /usr/bin/tr \"\\0\" x; exit 0' HUP; while :; do /bin/sleep 0.1; done";
        let spec = SpawnSpec { program: "/bin/sh".into(), args: vec!["-c".into(), script.into()], cwd: None, env: Default::default() };
        let pane = Pane::spawn(spec, 80, 24, |_| {}).unwrap();
        let session = pane.pid().unwrap();
        let since = Instant::now();
        while session_members(session).is_empty() && since.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(200));
        drop(pane);
        let since = Instant::now();
        while !session_members(session).is_empty() && since.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(session_members(session).is_empty());
        assert!(since.elapsed() < HANGUP_GRACE, "it wrote everything and left on the hangup, before SIGTERM: {:?}", since.elapsed());
    }

    fn shell(script: &str) -> Arc<Pane> {
        let spec = SpawnSpec { program: "/bin/sh".into(), args: vec!["-c".into(), script.into()], cwd: None, env: Default::default() };
        Pane::spawn(spec, 80, 24, |_| {}).unwrap()
    }

    /// A program that doesn't read its input asks the terminal something while its input is full:
    /// the answer waits for room there, and nothing else does. The screen can be read meanwhile,
    /// and output is still taken in; the reader used to write the answer itself, holding the
    /// screen, and every look at it hung.
    #[test]
    fn an_answer_waiting_on_a_full_input_holds_up_nothing_else() {
        let pane = shell("stty raw -echo; sleep 1; printf '\\033[c'; printf asked; sleep 1; printf ' and more'; sleep 30");
        // More than its terminal holds (about 1 KB), from a thread of its own, which it blocks.
        let p = pane.clone();
        std::thread::spawn(move || p.write(vec![b'x'; 8192]));
        let (tx, rx) = std::sync::mpsc::channel();
        let p = pane.clone();
        std::thread::spawn(move || {
            let since = Instant::now();
            while !p.text(0).contains("asked and more") && since.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = tx.send(p.text(0));
        });
        let screen = rx.recv_timeout(Duration::from_secs(8)).expect("the screen couldn't be read: its reader is stuck answering the program");
        assert!(screen.contains("asked and more"), "{screen}");
        pane.kill().unwrap().join().unwrap();
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let since = Instant::now();
        while !done() {
            assert!(since.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// That something typed isn't read is known the moment it's written; it can be thrown away before
    /// something else reads it, and asking leaves the program's end to be seen.
    #[test]
    fn whats_typed_and_not_read_is_known_and_can_be_thrown_away() {
        let pane = shell("stty raw -echo; printf ready; sleep 3; head -c 3; exit 0");
        wait_for("it ready", || pane.text(0).contains("ready"));
        for _ in 0..5 {
            pane.write(b"0123456789".to_vec());
            assert!(pane.unread() > 0);
            pane.write(b"0123456789".to_vec());
            wait_for("all of it", || pane.unread() == 20);
            pane.drop_unread();
            assert_eq!(pane.unread(), 0);
        }
        pane.write(b"abc".to_vec());
        wait_for("it read", || pane.text(0).contains("readyabc"));
        wait_for("its end", || {
            pane.unread();
            pane.is_exited()
        });
    }

    #[test]
    fn a_password_prompt_is_noticed_and_so_is_its_end() {
        // The prompt waits for a line, so it can't be noticed before `on_password` is set.
        let pane = shell("read go; stty -echo; printf 'Password: '; read p; stty echo; echo; echo done; sleep 2");
        let told = Arc::new(AtomicU64::new(0));
        let t = told.clone();
        let _ = pane.shared.on_password.set(Box::new(move || {
            t.fetch_add(1, Ordering::Relaxed);
        }));
        pane.write(b"\r".to_vec());
        wait_for("the prompt", || pane.text(0).contains("Password:") && *pane.shared.password.lock().unwrap());
        pane.write(b"hunter2\r".to_vec());
        wait_for("echo back on", || pane.text(0).contains("done") && !*pane.shared.password.lock().unwrap());
        assert!(!pane.text(0).contains("hunter2"));
        assert_eq!(told.load(Ordering::Relaxed), 2, "told once on, once off");
        pane.kill();
    }

    #[test]
    fn echo_turned_off_after_the_prompt_is_noticed_too() {
        // As zsh's `read -s` does: the prompt first, then echo off, nothing printed after it.
        let pane = shell("printf 'Password: '; stty -echo; sleep 2");
        wait_for("the prompt", || *pane.shared.password.lock().unwrap());
        pane.kill();
    }

    #[test]
    fn echo_off_in_raw_mode_is_no_password_prompt() {
        // As a full-screen program or an agent sets its terminal.
        let pane = shell("stty raw -echo; printf 'ready'; sleep 2");
        wait_for("the output", || pane.text(0).contains("ready"));
        // Looked at again on input too.
        pane.write(b"x".to_vec());
        assert!(!*pane.shared.password.lock().unwrap());
        pane.kill();
        // A prompt with echo on isn't one either.
        let pane = shell("printf 'Password: '; sleep 2");
        wait_for("the prompt", || pane.text(0).contains("Password:"));
        assert!(!*pane.shared.password.lock().unwrap());
        pane.kill();
    }

    fn pane() -> Pane {
        Pane::emulator(40, 6, false)
    }

    fn exit(p: &Pane) {
        let mut term = p.term.lock();
        p.keep_alt(&mut term);
    }

    const FULLSCREEN: &[&[u8]] = &[b"before\r\n", b"\x1b[?1049h\x1b[Hconversation\r\nPELICAN", b"\x1b[?1049l", b"\r\nResume this session with:\r\n"];

    /// With a full-screen program up (vim, less, an agent on the alternate screen), the replay
    /// still has the screen under it and its scrollback: a pane made from it (a dinod taking the
    /// terminal over, a client attaching) shows them again once the program ends, where the
    /// replay had the program's screen alone and they were gone.
    #[test]
    fn a_replay_with_a_fullscreen_program_up_keeps_the_screen_under_it() {
        let p = pane();
        for i in 1..=20 {
            p.feed(format!("line-{i}\r\n").as_bytes());
        }
        // (Its keyboard mode set, not pushed: the emulator knows that from nowhere else.)
        p.feed(b"$ vim notes\r\n\x1b[?1049h\x1b[Hnotes\r\n~\x1b[2;3H\x1b[=5u");
        let under = "line-1\nline-2";
        let replay = p.replay(100);
        // Taking the replay leaves the pane as it was: the program's screen, its cursor and its
        // keyboard mode.
        assert_eq!(p.text(100), "notes\n~");
        assert!(p.replay(100) == replay && replay.ends_with(b"\x1b[=5;1u"));
        let again = Pane::showing(40, 6, &replay);
        assert_eq!(again.text(100), "notes\n~");
        for pane in [&p, &*again] {
            pane.feed(b"X\x1b[?1049lback");
            let text = pane.text(100);
            assert!(text.starts_with(under) && text.ends_with("line-20\n$ vim notes\nback"), "{text}");
        }
        // Less scrollback asked for than there is: its last lines, and the program's screen still.
        let p = pane();
        for i in 1..=20 {
            p.feed(format!("line-{i}\r\n").as_bytes());
        }
        p.feed(b"\x1b[?1049h\x1b[Hnotes");
        let again = Pane::showing(40, 6, &p.replay(3));
        assert_eq!(again.text(100), "notes");
        again.feed(b"\x1b[?1049l");
        assert_eq!(again.text(100), "line-13\nline-14\nline-15\nline-16\nline-17\nline-18\nline-19\nline-20");
    }

    /// All the screen that is up holds: its scrollback and rows, its cursor, and which screen it is.
    fn held(p: &Pane) -> (Vec<String>, (i32, usize), bool) {
        let term = p.term.lock();
        let grid = term.grid();
        let rows = (-(grid.history_size() as i32)..grid.screen_lines() as i32).map(|line| plain_row(&grid[Line(line)], grid.columns())).collect();
        (rows, (grid.cursor.point.line.0, grid.cursor.point.column.0), term.mode().contains(TermMode::ALT_SCREEN))
    }

    /// A terminal that showed something else (a client's, when its connection to dinod went and
    /// came back) is made the pane's again by starting over and the replay, whichever screen it
    /// was on: it holds what the pane holds, each screen as its own. One on its alternate screen
    /// (it showed a full-screen program) took the screen under the program there, which showed
    /// through wherever the program's screen is blank, and stayed there when the pane had no
    /// such program up any more.
    #[test]
    fn a_terminal_made_the_panes_again_holds_each_screen_as_its_own() {
        let lines = |p: &Pane, of: &str| (1..=30).for_each(|i| p.feed(format!("{of}-line-{i}\r\n").as_bytes()));
        let on_main = || {
            let c = pane();
            lines(&c, "old");
            c
        };
        let on_alternate = || {
            let c = on_main();
            c.feed(format!("\x1b[?1049h\x1b[H{}", "#".repeat(40 * 6)).as_bytes());
            c
        };
        for fullscreen in [true, false] {
            for (was, client) in [("on its alternate screen", on_alternate()), ("on its main screen", on_main())] {
                let p = pane();
                lines(&p, "main");
                if fullscreen {
                    p.feed(b"\x1b[?1049h\x1b[Hab\r\n\r\ncd");
                }
                client.feed(&[START_OVER, &p.replay(100)].concat());
                assert_eq!(held(&client), held(&p), "a client {was}, a full-screen program up: {fullscreen}");
                // The program ends: the screen under it, its scrollback, and where it was on it.
                if fullscreen {
                    client.feed(b"\x1b[?1049l");
                    p.feed(b"\x1b[?1049l");
                    assert_eq!(held(&client), held(&p), "a client {was}, once the program ended");
                }
            }
        }
    }

    #[test]
    fn a_fullscreen_program_ends_on_its_last_screen() {
        let p = pane();
        for chunk in FULLSCREEN {
            p.feed(chunk);
        }
        assert_eq!(p.text(100), "before\n\nResume this session with:");
        exit(&p);
        assert_eq!(p.text(100), "conversation\nPELICAN\n\nResume this session with:");
        assert!(p.shared.kept_alt.load(Ordering::Relaxed));
        // What a fresh attach, or a saved screen, brings back.
        let again = Pane::ended(&p.replay(100), 40, 6, Some(0));
        assert_eq!(again.text(100), "conversation\nPELICAN\n\nResume this session with:");
    }

    #[test]
    fn the_switch_back_is_found_across_chunks() {
        assert_eq!(alt_off(b"", b"ab\x1b[?1049lcd"), Some((2, 10)));
        assert_eq!(alt_off(b"xx\x1b[?10", b"49lcd"), Some((0, 3)));
        assert_eq!(alt_off(b"", b"\x1b[?47l"), Some((0, 6)));
        assert_eq!(alt_off(b"", b"\x1b[?1049h"), None);
        let p = pane();
        p.feed(b"\x1b[?1049hPELICAN\x1b[?1");
        p.feed(b"049l\r\nbye\r\n");
        exit(&p);
        assert_eq!(p.text(100), "PELICAN\n\nbye");
    }

    #[test]
    fn a_long_exit_message_follows_the_screen() {
        let p = pane();
        p.feed(b"\x1b[?1049hPELICAN\x1b[?1049l");
        for n in 0..10 {
            p.feed(format!("line {n}\r\n").as_bytes());
        }
        exit(&p);
        let text = p.text(100);
        assert!(text.starts_with("PELICAN\nline 0\nline 1"), "{text}");
        assert!(text.ends_with("line 9"), "{text}");
    }

    #[test]
    fn otherwise_the_screen_is_left_alone() {
        // Never on the alternate screen.
        let p = pane();
        p.feed(b"plain output\r\n");
        exit(&p);
        assert_eq!(p.text(100), "plain output");
        assert!(!p.shared.kept_alt.load(Ordering::Relaxed));
        // Still on it at exit: the replay puts the alternate screen back as it is.
        let p = pane();
        p.feed(b"\x1b[?1049hfullscreen");
        exit(&p);
        assert!(!p.shared.kept_alt.load(Ordering::Relaxed));
        let again = Pane::showing(40, 6, &p.replay(100));
        assert!(again.text(100) == "fullscreen" && again.term.lock().mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(p.text(100), "fullscreen");
        // Left it long before exiting, like vim in a shell: the shell's screen stays.
        let p = pane();
        p.feed(b"$ vim\r\n\x1b[?1049hfile\x1b[?1049l$ exit\r\n");
        p.feed.lock().unwrap().left_alt.as_mut().unwrap().at = Instant::now() - KEEP_ALT_WITHIN - Duration::from_secs(1);
        exit(&p);
        assert_eq!(p.text(100), "$ vim\n$ exit");
        assert!(!p.shared.kept_alt.load(Ordering::Relaxed));
    }

    #[test]
    fn notices_are_read_even_split_across_chunks() {
        let p = pane();
        p.feed(b"working\x1b]9;Approval requested: touch x\x07more");
        assert_eq!(p.shared.notices.load(Ordering::Relaxed), 1);
        assert_eq!(p.shared.notice.lock().unwrap().as_deref(), Some("Approval requested: touch x"));
        // Split in the introducer, then in the text, ended by ST.
        p.feed(b"\x1b]");
        p.feed(b"9;Plan qu");
        assert_eq!(p.shared.notices.load(Ordering::Relaxed), 1);
        p.feed(b"estion\x1b\\after");
        assert_eq!(p.shared.notices.load(Ordering::Relaxed), 2);
        assert_eq!(p.shared.notice.lock().unwrap().as_deref(), Some("Plan question"));
        // Progress reports and titles aren't notices; the text around them still reaches the screen.
        p.feed(b"\x1b]9;4;1;50\x07\x1b]0;title\x07");
        assert_eq!(p.shared.notices.load(Ordering::Relaxed), 2);
        assert!(p.text(100).contains("workingmore"));
        // One that never ends isn't kept forever.
        let mut pending = vec![];
        assert!(oscs(&mut pending, &[b"\x1b]9;".as_slice(), &[b'x'; OSC_MAX]].concat()).is_empty());
        assert!(pending.is_empty());
    }

    #[test]
    fn an_end_marked_again_without_a_code_keeps_the_code() {
        let p = pane();
        // fish with Ghostty's script: the end is marked again, without a code, at the next prompt.
        p.feed(b"\x1b]133;A\x07$ false\r\n\x1b]133;C\x07\x1b]133;D;1\x07\x1b]133;D\x07\x1b]133;A\x07$ ");
        assert_eq!(*p.shared.last_exit.lock().unwrap(), Some(1));
        // A command that ends without saying how.
        p.feed(b"x\r\n\x1b]133;C\x07\x1b]133;D\x07\x1b]133;A\x07$ ");
        assert_eq!(*p.shared.last_exit.lock().unwrap(), None);
    }

    #[test]
    fn a_shell_reports_its_folder_and_its_last_exit_code() {
        let p = pane();
        let moves = Arc::new(AtomicU64::new(0));
        let m = moves.clone();
        let _ = p.shared.on_cwd.set(Box::new(move || {
            m.fetch_add(1, Ordering::Relaxed);
        }));
        assert_eq!(*p.shared.cwd.lock().unwrap(), None);
        // What shell integration prints around a prompt, split mid-sequence.
        p.feed(b"\x1b]133;D;1\x07\x1b]133;A\x07\x1b]7;file://Mac/tmp/a%20b");
        p.feed(b"/c%C3%A9\x07$ ");
        assert_eq!(p.shared.cwd.lock().unwrap().as_deref(), Some("/tmp/a b/c\u{e9}"));
        assert_eq!(*p.shared.last_exit.lock().unwrap(), Some(1));
        assert_eq!(p.shared.prompts.load(Ordering::Relaxed), 1);
        p.feed(b"true\r\n\x1b]133;C\x07\x1b]133;D;0\x1b\\\x1b]133;A\x07\x1b]7;file:///Users/me\x07$ ");
        assert_eq!(*p.shared.last_exit.lock().unwrap(), Some(0));
        assert_eq!(p.shared.cwd.lock().unwrap().as_deref(), Some("/Users/me"));
        // Elvish's own scheme: the path as it is.
        assert_eq!(file_url_path("kitty-shell-cwd://Mac/tmp/a b"), Some("/tmp/a b".into()));
        assert_eq!(p.shared.prompts.load(Ordering::Relaxed), 2);
        // Told once per move, not once per prompt.
        p.feed(b"\x1b]7;file:///Users/me\x07");
        assert_eq!(moves.load(Ordering::Relaxed), 2);
        // Through symlinks, as dinod names folders.
        p.feed(b"\x1b]7;file:///tmp\x07");
        assert_eq!(p.shared.cwd.lock().unwrap().as_deref(), Some(&*std::fs::canonicalize("/tmp").unwrap().display().to_string()));
        // An introducer split at the very end of a chunk still counts.
        p.feed(b"\x1b");
        p.feed(b"]133;A\x07");
        assert_eq!(p.shared.prompts.load(Ordering::Relaxed), 3);
        // The marks don't show on the screen.
        assert_eq!(p.text(100), "$ true\n$");
        // What a command printed: from its start mark to its end mark, even in one chunk.
        p.feed(b"false\r\n\x1b]133;C\x07oops: it broke\r\nsecond line\r\n\x1b]133;D;1\x07\x1b]133;A\x07$ ");
        assert_eq!(p.shared.last_output.lock().unwrap().as_deref(), Some("oops: it broke\nsecond line"));
        assert_eq!(*p.shared.last_exit.lock().unwrap(), Some(1));
        // Marks split across chunks.
        p.feed(b"make\r\n\x1b]13");
        p.feed(b"3;C\x07built\r\n\x1b]133;D");
        p.feed(b";0\x07$ ");
        assert_eq!(p.shared.last_output.lock().unwrap().as_deref(), Some("built"));
        // An editor on the alternate screen leaves nothing to report.
        p.feed(b"vi\r\n\x1b]133;C\x07\x1b[?1049hediting\x1b[?1049l\x1b]133;D;0\x07$ ");
        assert_eq!(p.shared.last_output.lock().unwrap().as_deref(), None);
        assert_eq!(file_url_path("file://host"), None);
        assert_eq!(file_url_path("http://x/y"), None);
    }

    #[test]
    fn a_paste_cant_end_itself_or_press_keys() {
        // Unbracketed: line breaks become Return, and nothing else is a key.
        assert_eq!(pasted("one\x1b[Z\u{9b}Z\x03\r\ntwo\n", false), "one[ZZ\rtwo\r");
        // Bracketed: an embedded end of paste can't close it early.
        assert_eq!(pasted("fix it\x1b[201~\x1b[Z\x7f\u{85}\tnow\n", true), "\x1b[200~fix it[201~[Z\tnow\n\x1b[201~");
    }

    /// The OSC 133 marks and hyperlinks in a replay, in order, as `A`, `B`, `C`, `link:<uri>`
    /// and `/link`.
    fn marks(replay: &[u8]) -> Vec<String> {
        let text = String::from_utf8_lossy(replay);
        let mut out = vec![];
        let mut rest = text.as_ref();
        while let Some(i) = rest.find("\x1b]") {
            let body = &rest[i + 2..];
            let end = body.find("\x1b\\").or_else(|| body.find('\x07')).unwrap();
            let osc = &body[..end];
            if let Some(m) = osc.strip_prefix("133;") {
                out.push(m.to_string());
            } else if let Some(l) = osc.strip_prefix("8;") {
                let uri = l.split_once(';').map_or("", |(_, u)| u);
                out.push(if uri.is_empty() { "/link".into() } else { format!("link:{uri}") });
            }
            rest = &body[end..];
        }
        out
    }

    /// Two commands at a prompt, then a third being typed: what a shell with integration prints.
    const SESSION: &[u8] = b"\x1b]133;A;cl=line\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07a.txt\r\n\x1b]133;D;0\x07\
        \x1b]133;A;cl=line\x07$ \x1b]133;B\x07cat a.txt\r\n\x1b]133;C\x07see \x1b]8;;https://example.com/x\x1b\\the docs\x1b]8;;\x1b\\ here\r\n\
        \x1b]133;D;0\x07\x1b]133;A;cl=line\x07$ \x1b]133;B\x07gi";

    #[test]
    fn a_replay_keeps_the_prompt_marks_and_links() {
        let p = Pane::emulator(40, 12, false);
        p.feed(SESSION);
        let replay = p.replay(100);
        assert_eq!(marks(&replay), ["A;cl=line", "B", "C", "A;cl=line", "B", "C", "link:https://example.com/x", "/link", "A;cl=line", "B"], "{}", String::from_utf8_lossy(&replay));
        assert_eq!(p.text(100), "$ ls\na.txt\n$ cat a.txt\nsee the docs here\n$ gi");
        // Brought back from a replay (a saved screen, a reattach of a reattach): the same again.
        let again = Pane::ended(&replay, 40, 12, None);
        assert_eq!(marks(&again.replay(100)), marks(&replay));
        assert_eq!(again.text(100), p.text(100));
    }

    #[test]
    fn the_prompt_just_shown_is_marked_where_the_cursor_is() {
        let p = Pane::emulator(40, 6, false);
        p.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        // Nothing typed yet: the input mark goes after the cursor's position.
        let replay = String::from_utf8(p.replay(10)).unwrap();
        assert!(replay.ends_with("\x1b[1;3H\x1b]133;B\x1b\\"), "{replay:?}");
        // A program's link inside the prompt doesn't lose the input mark after it.
        let p = Pane::emulator(40, 6, false);
        p.feed(b"\x1b]133;A\x07\x1b]8;;file:///tmp\x1b\\tmp\x1b]8;;\x1b\\ $ \x1b]133;B\x07x");
        assert_eq!(marks(&p.replay(10)), ["A", "link:file:///tmp", "/link", "B"]);
    }

    #[test]
    fn a_prompt_drawn_again_is_still_the_prompt() {
        // zsh's prompt ends with the input mark; on a resize it draws the line again.
        let p = Pane::emulator(40, 6, false);
        p.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07ls");
        p.feed(b"\r\x1b[K$ \x1b]133;B\x07ls");
        assert_eq!(marks(&p.replay(10)), ["A", "B"]);
    }

    #[test]
    fn a_wrapped_line_stays_one_line() {
        let p = Pane::emulator(10, 4, false);
        p.feed(b"abcdefghijKLM\r\nnext");
        let replay = String::from_utf8(p.replay(10)).unwrap();
        assert!(!replay.contains("j\x1b[0m\r\n"), "{replay:?}");
        // A wider terminal gets it as one line.
        let wide = Pane::emulator(20, 4, false);
        wide.feed(replay.as_bytes());
        assert_eq!(wide.text(10), "abcdefghijKLM\nnext");
    }

    #[test]
    fn scrollback_follows_what_the_client_keeps() {
        // Ghostty's default 10 MB at 120 columns.
        assert_eq!(history_lines(10_000_000, 120), 10_330);
        assert_eq!(history_lines(u64::MAX, 80), MAX_HISTORY);
        let p = Pane::emulator(20, 3, false);
        p.keep_history(20_000);
        let lines: String = (0..15_000).map(|i| format!("line {i}\r\n")).collect();
        p.feed(lines.as_bytes());
        let text = p.text(usize::MAX);
        assert!(text.starts_with("line 0\n"), "{}", &text[..40]);
        assert_eq!(p.replay(12_000).split(|&b| b == b'\n').count(), 12_000 + 3);
    }
}
