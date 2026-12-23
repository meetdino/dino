//! `dino whatsapp`: talk to your agents from WhatsApp, where a plane's free Wi-Fi lets nothing else
//! through.
//!
//! WhatsApp itself is `whatspipe`, a program of its own (GPL, so never linked into dino): it links a
//! WhatsApp account, a spare number kept for this, and turns it into JSON lines on its stdin and
//! stdout, passing on only messages from the numbers it allows. `dino whatsapp run` runs it and
//! passes those messages to one Claude session dinod keeps for it, the receiver
//! (`Request::Receiver`), and the receiver's answers back; the receiver checks on and messages the
//! other sessions with dino's tools. A few commands starting with `/` are the bot's own, and it
//! says itself when another session starts waiting on you. The other subcommands are whatspipe's own,
//! run on dino's folder for it (`$DINO_HOME/whatsapp`). Messages that wait for an agent's turn to
//! end wait in dinod (`Request::UserMessage`), so they outlive this.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use dino_core::ipc::{Queued, Request, Response, SessionInfo};
use dino_core::status::{self, Status};
use serde_json::{Value, json};

use crate::client::Control;
use crate::mcp::{self, Match};
use dino_core::whatsapp as wa;

pub const USAGE: &str = "Usage: dino whatsapp [status] | on | off | link | allow <number> | disallow <number> | allowed | unlink | run

Talk to your agents from WhatsApp, through a spare number linked to dino. While it's linked, dino
keeps it running (`dino whatsapp run`) for as long as dino runs, until turned off. After the Mac
restarts, it's back once dino is opened or a dino command runs.

  status             whether dino keeps it running, and how it is (also with no command)
  on, off            keep it running, or stop it and don't (kept across restarts)
  link               link the spare number: scan the code with its phone (WhatsApp → Linked devices)
  allow <number>     let that number use it, in international form (+4712345678): your own
  disallow <number>  stop letting it
  allowed            list the numbers allowed
  unlink             unlink the spare number from dino
  run                pass the allowed numbers' messages to the receiver, a Claude session that
                     checks on and messages your other sessions, and tell them when one starts
                     waiting on them, until stopped (Ctrl-C); what dino runs while it's on

On WhatsApp, send `/help` for what it answers. It needs whatspipe (`go install
github.com/larstalian/whatspipe@latest`, or DINO_WHATSPIPE set to where it is). What to know before
using it: https://github.com/meetdino/dino/blob/main/docs/whatsapp.md";

const INSTALL: &str = "dino whatsapp needs whatspipe, a separate program that connects to WhatsApp. Install it with Go:
  go install github.com/larstalian/whatspipe@latest
or set DINO_WHATSPIPE to where it is.";

/// What the bot answers `/help` with.
const HELP: &str = "dino, on WhatsApp: anything you write goes to the receiver, a Claude session that checks on, messages and starts your other sessions, and answers here.
/status — your sessions: waiting on you, working, idle
/cancel <name> — drop what's waiting to be sent to it
/mute, /unmute — messages when a session starts waiting on you
/receiver new — a fresh receiver, its conversation forgotten";

/// A message older than this when it arrives isn't carried out: it was meant for then.
const LATE_MS: i64 = 10 * 60 * 1000;
/// The receiver's answer is sent once it reads the same this long apart (see `Bot::answer`).
const SETTLE: Duration = Duration::from_secs(1);
/// Messages to the receiver whose senders are kept, the latest.
const ASKED_KEPT: usize = 50;
/// The receiver as a bot first saw it working (see `Bot::start`).
#[derive(Debug)]
struct Seen {
    id: String,
    /// Its latest prompt then; `None` when its conversation couldn't be read.
    latest: Option<Option<u64>>,
    /// When (ms since the epoch), and who dinod said sent what it was on.
    at_ms: i64,
    by: Option<String>,
}

/// Nor for longer than this (ms).
const ASKED_FOR_MS: i64 = 60 * 60 * 1000;
/// Typed into the receiver this recently (ms) and not in its conversation yet: still being written.
const JUST_TYPED_MS: i64 = 60 * 1000;
/// A receiver's turn over and saying nothing for this long said nothing.
const GIVE_UP: Duration = Duration::from_secs(30);
/// At most one message about a session this often; one held back goes out when it's up.
const PING_GAP: Duration = Duration::from_secs(60);
/// Characters of an agent's reply in a ping, the end of it.
const REPLY_CHARS: usize = 1500;
/// The receiver's answer goes in messages of up to this many characters, at most this many.
const PART: usize = 1500;
const PARTS: usize = 4;
/// Sessions `/status` lists.
const LIST_MAX: usize = 40;

pub fn run(args: &[String]) -> anyhow::Result<()> {
    match args.first().map(String::as_str) {
        Some("run") => serve(),
        None | Some("status") => keeping(None),
        Some("on") => keeping(Some(true)),
        Some("off") => keeping(Some(false)),
        Some("link" | "allow" | "disallow" | "allowed" | "unlink") => {
            // Linking and unlinking use the device store the bot dino keeps runs on: it's
            // stopped, and none started, until they're done (and a link is complete).
            let pausing = matches!(args[0].as_str(), "link" | "unlink");
            let whatspipe = whatspipe()?;
            let held = if pausing { Some(pause()?) } else { None };
            let status = Command::new(whatspipe).arg("--dir").arg(dir()).args(args).status();
            if let Some(held) = held {
                unpause(held)?;
            }
            let status = status?;
            // Unlinked: the receiver speaks for nobody any more (if dinod is running; it's told
            // again when the bot sees the unlink).
            if status.success() && args[0] == "unlink" {
                let _ = Dinod::default().ask(&Request::ReceiverOff);
            }
            std::process::exit(status.code().unwrap_or(1));
        }
        _ => anyhow::bail!("{USAGE}"),
    }
}

/// whatspipe's folder for dino: the linked account's keys and the numbers allowed.
fn dir() -> PathBuf {
    wa::dir()
}

/// While `link` or `unlink` runs, the bot dinod keeps is stopped and none started: its mark held,
/// then dinod told to look, which answers once its bot is stopped. Held until `unpause`, or this
/// process ends, Ctrl-C included.
fn pause() -> anyhow::Result<std::fs::File> {
    let held = match wa::pause(&dir()) {
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => anyhow::bail!("another dino whatsapp link or unlink is running"),
        held => held?,
    };
    let _ = Dinod::default().ask(&Request::WhatsApp { on: None });
    Ok(held)
}

/// Done: the mark goes, and dinod is told (if it's running, it starts a bot now; else as it starts).
fn unpause(held: std::fs::File) -> anyhow::Result<()> {
    if let Err(e) = std::fs::remove_file(wa::pause_mark(&dir()))
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    drop(held);
    let _ = Dinod::default().ask(&Request::WhatsApp { on: None });
    Ok(())
}

/// `dino whatsapp on`/`off`/`status`: dinod keeps the bot running; with dinod not running, only
/// what it'll do once it is.
fn keeping(on: Option<bool>) -> anyhow::Result<()> {
    match Dinod::default().ask(&Request::WhatsApp { on }) {
        Ok(Response::Text { text }) => println!("{text}"),
        Ok(_) => anyhow::bail!("dinod gave an answer this dino doesn't know"),
        Err(Error::Said(why)) => anyhow::bail!("{why}"),
        Err(Error::Down) => {
            let dir = dir();
            let mark = wa::off_mark(&dir);
            match on {
                Some(true) => {
                    if let Err(e) = std::fs::remove_file(&mark)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(e.into());
                    }
                }
                Some(false) => {
                    std::fs::create_dir_all(&dir)?;
                    std::fs::write(&mark, b"")?;
                }
                None => {}
            }
            let how = if !wa::linked(&dir) {
                "WhatsApp isn't linked: `dino whatsapp link` links it"
            } else if mark.exists() {
                "Off: dino won't run it"
            } else {
                "On: dino runs it once it's running"
            };
            println!("{how}. dino isn't running now.");
        }
    }
    Ok(())
}

/// The end of `dino whatsapp run` when starting it again won't help, as dinod tells it apart.
fn end(code: i32, why: &str) -> ! {
    eprintln!("dino whatsapp: {why}");
    std::process::exit(code)
}

/// Run by dinod: once dinod isn't its parent any more, it ends, whatspipe with it, rather than run
/// on beside the bot the next dinod starts. dinod crashed (it left no mark of being stopped on
/// purpose, as `dino stop` does): it's started again first, through launchd as a dino command
/// would, so WhatsApp comes back with it.
fn ends_with_dinod(owner: libc::pid_t) {
    std::thread::spawn(move || {
        loop {
            // SAFETY: plain queries of this process.
            if unsafe { libc::getppid() } != owner {
                if dino_core::stopped_mark().exists() {
                    eprintln!("dino whatsapp: dinod was stopped; it ends with it");
                } else {
                    eprintln!("dino whatsapp: the dinod that ran it is gone; starting dino again, which starts this again");
                    if let Err(e) = Control::open() {
                        eprintln!("dino whatsapp: dino didn't start: {e}");
                    }
                }
                // Its process group, whatspipe in it, when dinod made it one's leader.
                if unsafe { libc::getpgrp() == libc::getpid() } {
                    unsafe { libc::kill(0, libc::SIGTERM) };
                }
                std::process::exit(0);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// `$DINO_WHATSPIPE`, else `whatspipe` on the PATH, else where `go install` puts it (which needn't be on
/// the PATH).
fn whatspipe() -> anyhow::Result<PathBuf> {
    if let Some(p) = std::env::var_os("DINO_WHATSPIPE").filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        anyhow::ensure!(p.is_file(), "DINO_WHATSPIPE is {}, which isn't there.\n{INSTALL}", p.display());
        return Ok(p);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let go = |var: &str| std::env::var_os(var).filter(|p| !p.is_empty()).map(PathBuf::from);
    let dirs = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
    let more = [go("GOBIN"), go("GOPATH").map(|p| p.join("bin")), home.map(|h| h.join("go/bin"))];
    dirs.into_iter().chain(more.into_iter().flatten()).map(|d| d.join("whatspipe")).find(|p| is_executable(p)).ok_or_else(|| anyhow::anyhow!("{INSTALL}"))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

// ---- What the bot says and does, apart from WhatsApp and dinod. ----

/// What a message asks: anything not starting with `/` is for the receiver.
#[derive(Debug, PartialEq)]
enum Ask<'a> {
    Nothing,
    Say(&'a str),
    Status,
    Help,
    Mute,
    Unmute,
    Cancel(&'a str),
    NewReceiver,
    Unknown(&'a str),
}

fn parse(text: &str) -> Ask<'_> {
    let t = text.trim();
    if t.is_empty() {
        return Ask::Nothing;
    }
    let Some(command) = t.strip_prefix('/') else { return Ask::Say(t) };
    let (word, rest) = command.split_once(char::is_whitespace).map_or((command, ""), |(w, r)| (w, r.trim()));
    match (word.to_lowercase().as_str(), rest.to_lowercase().as_str()) {
        ("status" | "ls" | "?", "") => Ask::Status,
        ("help" | "h", _) => Ask::Help,
        ("mute", "") => Ask::Mute,
        ("unmute", "") => Ask::Unmute,
        ("cancel", r) if !r.is_empty() => Ask::Cancel(rest),
        ("receiver", "new") => Ask::NewReceiver,
        _ => Ask::Unknown(t),
    }
}

/// A message from WhatsApp, as whatspipe passes it on.
#[derive(Debug, Clone, Default)]
pub(crate) struct Incoming {
    pub id: String,
    pub from: String,
    pub text: String,
    /// When it was sent, in ms since the epoch.
    pub time_ms: Option<i64>,
    /// "image", "video", "document": the text is its caption.
    pub media: Option<String>,
}

impl Incoming {
    fn parse(v: &Value) -> Incoming {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        Incoming {
            id: s("id"),
            from: s("from"),
            text: s("text"),
            time_ms: v["time"].as_str().and_then(dino_core::usage::parse_time),
            media: v["media"].as_str().filter(|m| !m.is_empty()).map(Into::into),
        }
    }
}

/// What the bot sends: to one number, to everyone allowed, or to everyone allowed but one.
#[derive(Debug, PartialEq)]
pub(crate) enum Out {
    To(String, String),
    Ping(String),
    Others(String, String),
}

/// A prompt in the receiver's conversation and what its agent said to it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Reply {
    /// Where the prompt is in its conversation (`Turn::at`): which one it is.
    pub(crate) prompt: u64,
    /// The last of what its agent said to it; empty when it said nothing (yet).
    pub(crate) text: String,
    /// Another prompt comes after it: what was said to this one is final.
    pub(crate) next: bool,
    /// The prompt itself: whose message it was.
    pub(crate) asked: String,
}

#[derive(Debug)]
pub(crate) enum Error {
    /// dinod isn't running.
    Down,
    /// dinod said no, and why.
    Said(String),
}

/// What the bot needs from dinod.
pub(crate) trait Dino {
    fn sessions(&mut self) -> Result<Vec<SessionInfo>, Error>;
    /// The end of its agent's latest reply, or of its screen: for a ping.
    fn latest(&mut self, s: &SessionInfo) -> Result<String, Error>;
    /// The first prompt in its conversation after the one at byte `after` (from its start when
    /// `None`) and what its agent said to it, whole: the receiver's answer. `None` when there's
    /// no such prompt yet.
    fn reply(&mut self, s: &SessionInfo, after: Option<u64>) -> Result<Option<Reply>, Error>;
    /// The prompts in its conversation (the part dinod reads), oldest first: where each is, and
    /// what it says. `None` when dinod has no conversation of it to read (not written yet, or
    /// its file couldn't be read).
    fn prompts(&mut self, s: &SessionInfo) -> Result<Option<Vec<(u64, String)>>, Error>;
    /// Type `text` into it and submit it, from the user `from`: `None` when it went in now, else
    /// queued in dinod, and why it waits.
    fn message(&mut self, id: &str, text: &str, from: &str) -> Result<Option<(Queued, String)>, Error>;
    /// Drop what's queued for it: how many, and the number of the last queued by then.
    fn cancel(&mut self, id: &str) -> Result<(usize, u64), Error>;
    /// The receiver, started (again) if need be, or a new one: its id.
    fn receiver(&mut self, new: bool) -> Result<String, Error>;
}

#[derive(Default)]
pub(crate) struct Bot {
    /// The sessions as last seen, and how each was then: pings are for changes from it.
    sessions: Vec<SessionInfo>,
    seen: HashMap<String, Status>,
    /// Sessions whose agent has said it's on a turn since they were last told about, or whose turn
    /// count went up: a turn's end is only one dino saw start, not an agent going quiet after
    /// drawing its screen.
    turned: HashSet<String>,
    /// Each session's turn count as last seen: a turn short enough to start and end between two
    /// of dinod's states (the receiver's often are) is only seen in its count going up.
    turns_seen: HashMap<String, u64>,
    /// Whether dinod's state has been seen since the bot started or dinod came back: the first
    /// is how things are, nothing to ping about.
    up: bool,
    /// What dinod had queued for each session, by its name then, as last seen: whoever sent one is
    /// told when it goes in, or that it won't. Only from dinod's states, which come in order (an
    /// answer to the bot may be newer than the state after it).
    queued: HashMap<String, (String, Vec<Queued>)>,
    /// Each session's messages up to this number were dropped with `cancel`: not news.
    cancelled: HashMap<String, u64>,
    muted: bool,
    /// The folder `muted` is kept in (a `muted` file there), so it outlives the bot: an update
    /// or restart doesn't unmute it.
    dir: Option<PathBuf>,
    pinged: HashMap<String, Instant>,
    /// Pings held back by `PING_GAP`, and when they may go.
    held: HashMap<String, Instant>,
    /// The receiver, by id, as dinod last said.
    receiver: Option<String>,
    /// Who last wrote to the receiver: its answer goes to them when dinod doesn't say whose
    /// message started its turn (to everyone allowed, before anyone has).
    asker: Option<String>,
    /// Where the receiver's answers have got to: its id, its conversation, and where in that the
    /// last prompt answered is (`None`: none yet). Each prompt after it is answered once, in
    /// turn, however many came meanwhile. A receiver or conversation first seen (dino updated,
    /// `/clear`) starts after its latest prompt the bot didn't type in (see `Bot::start`).
    answered: Option<Answered>,
    /// Why the receiver's answer waits, as last logged.
    waits: &'static str,
    /// What was written to the receiver lately and isn't answered yet, oldest first, by whom, and
    /// when (ms): its answer to each goes to them. Kept in `dir` (`asked`) so a bot started again
    /// knows what it typed in that's still to be answered.
    asked_by: std::collections::VecDeque<(String, String, i64)>,
    /// The time (ms since the epoch) as last told.
    clock_ms: i64,
    /// The receiver was working when this bot first saw it, and its latest prompt then (`None`:
    /// its conversation couldn't be read): where its answers start is found once that turn is
    /// over and its prompt surely written (see `start`).
    seen_working: Option<Seen>,
    /// Looking, as it starts, for prompts after where its answers had got to: none is no wait.
    rechecking: bool,
    /// The receiver's turn that's over, its answer not sent yet: what it said at the last look.
    pending: Option<Pending>,
    /// Who keeps this running, said first in `/status`.
    kept: Option<&'static str>,
}

impl Bot {
    /// A bot keeping what it's told (`muted`) and where the receiver's answers have got to
    /// (`answered`) in `dir`, as it was left there.
    pub(crate) fn in_dir(dir: &Path) -> Bot {
        let answered = std::fs::read_to_string(dir.join("answered")).ok().and_then(|t| {
            let mut words = t.split_whitespace();
            let (id, conversation, at) = (words.next()?, words.next()?, words.next()?);
            let maybe = |w: &str| (w != "-").then(|| w.to_string());
            Some(Answered { id: id.to_string(), conversation: maybe(conversation), at: maybe(at).map(|a| a.parse()).transpose().ok()? })
        });
        let asked_by = std::fs::read(dir.join("asked")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Bot { muted: dir.join("muted").exists(), answered, asked_by, dir: Some(dir.to_path_buf()), ..Bot::default() }
    }

    /// Where the receiver's answers have got to, kept in `dir` (an `answered` file) so a bot
    /// started again (an update, a restart) goes on from there rather than from the latest prompt.
    fn set_answered(&mut self, s: &SessionInfo, at: Option<u64>) {
        let a = Answered { id: s.id.clone(), conversation: s.conversation.clone().filter(|c| !c.is_empty()), at };
        let line = format!("{} {} {}\n", a.id, a.conversation.as_deref().unwrap_or("-"), a.at.map_or("-".into(), |a| a.to_string()));
        self.answered = Some(a);
        if let Some(dir) = &self.dir
            && let Err(e) = std::fs::write(dir.join("answered"), line)
        {
            log(&format!("couldn't keep where the receiver's answers have got to: {e}"));
        }
    }

    /// `text` from `from` typed into the receiver (or about to be): its answer goes to them.
    fn asked(&mut self, text: &str, from: &str, at_ms: i64) {
        let now = self.clock_ms;
        self.asked_by.retain(|(.., at)| now - *at < ASKED_FOR_MS);
        self.asked_by.push_back((text.trim().to_string(), from.to_string(), at_ms));
        while self.asked_by.len() > ASKED_KEPT {
            self.asked_by.pop_front();
        }
        self.keep_asked();
    }

    /// `asked_by`, kept in `dir`: private, it's what you wrote.
    fn keep_asked(&self) {
        let Some(dir) = &self.dir else { return };
        let write = || -> std::io::Result<()> {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(dir.join("asked"))?;
            f.write_all(&serde_json::to_vec(&self.asked_by).unwrap_or_default())
        };
        if let Err(e) = write() {
            log(&format!("couldn't keep what was written to the receiver: {e}"));
        }
    }

    fn set_muted(&mut self, on: bool) {
        self.muted = on;
        let Some(mark) = self.dir.as_ref().map(|d| d.join("muted")) else { return };
        let kept = if on { std::fs::write(&mark, "") } else { std::fs::remove_file(&mark).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }) };
        if let Err(e) = kept {
            eprintln!("dino whatsapp: couldn't keep /mute or /unmute for after a restart: {e}");
        }
    }

    /// The answer to a message.
    pub(crate) fn on_message(&mut self, m: &Incoming, now_ms: i64, dino: &mut dyn Dino) -> Vec<Out> {
        self.clock_ms = now_ms;
        let reply = |text: String| vec![Out::To(m.from.clone(), text)];
        if m.media.is_some() {
            return reply("dino reads text only: send that again without the picture or file.".into());
        }
        let late = m.time_ms.map(|t| now_ms - t).filter(|&ago| ago > LATE_MS);
        let said = |e: Error| match e {
            Error::Down => "dino isn't running.".to_string(),
            Error::Said(why) => format!("dino said: {why}"),
        };
        match parse(&m.text) {
            Ask::Nothing => vec![],
            Ask::Help => reply(HELP.into()),
            Ask::Unknown(what) => reply(format!("There's no {what}: /help lists what there is. Anything not starting with / goes to the receiver.")),
            Ask::Mute => {
                self.set_muted(true);
                self.held.clear();
                reply("Muted: no messages when a session starts waiting on you, until you send /unmute (it stays muted if dino restarts). The receiver still answers.".into())
            }
            Ask::Unmute => {
                self.set_muted(false);
                reply("Unmuted: I'll message you when a session starts waiting on you.".into())
            }
            Ask::Status => reply(match (dino.sessions().map_or_else(said, |s| list(&s)), self.kept) {
                (list, Some(kept)) => format!("{kept}\n\n{list}"),
                (list, None) => list,
            }),
            Ask::Say(..) | Ask::Cancel(..) | Ask::NewReceiver if late.is_some() => {
                reply(format!("That arrived {} minutes after you sent it, so it wasn't carried out. Send it again if you still want it.", late.unwrap_or_default() / 60_000))
            }
            Ask::Cancel(key) => reply(match dino.sessions() {
                Err(e) => said(e),
                Ok(sessions) => match which(&sessions, key) {
                    Err(no) => no,
                    Ok(s) => match dino.cancel(&s.id) {
                        Err(e) => said(e),
                        Ok((n, upto)) => {
                            // Dropped on purpose: nobody's told they weren't sent.
                            self.cancelled.insert(s.id.clone(), upto);
                            match n {
                                0 => format!("Nothing was waiting for {}.", shown(s)),
                                1 => format!("Dropped the message waiting for {}.", shown(s)),
                                n => format!("Dropped the {n} messages waiting for {}.", shown(s)),
                            }
                        }
                    },
                },
            }),
            Ask::NewReceiver => reply(match dino.receiver(true) {
                Ok(id) => {
                    // Where its answers start is found as for any receiver first seen.
                    self.answered = None;
                    self.receiver = Some(id);
                    self.pending = None;
                    "Started a new receiver: it remembers nothing of the last one's conversation.".into()
                }
                Err(e) => format!("No new receiver. {}", said(e)),
            }),
            Ask::Say(text) => {
                let id = match dino.receiver(false) {
                    Ok(id) => id,
                    Err(e) => return reply(format!("Not sent. {}", said(e))),
                };
                // A receiver or conversation not seen before (dino updated, a new one): its answers
                // start after its latest prompt, found before this one goes in.
                let r = dino.sessions().ok().and_then(|all| all.into_iter().find(|s| s.id == id));
                let found_later = |b: &Self, r: &SessionInfo| !over(r) && b.seen_working.as_ref().is_some_and(|w| w.id == r.id);
                if let Some(r) = r.filter(|r| !self.answering(r) && !found_later(self, r)) {
                    match dino.prompts(&r) {
                        Ok(Some(prompts)) => self.start(&r, &prompts),
                        // Nothing written yet, by one that's had no turn: a receiver just started.
                        Ok(None) if r.turns == 0 => self.start(&r, &[]),
                        // Found once it can be read (see `answer`).
                        Ok(None) => {}
                        Err(e) => return reply(format!("Not sent: dino couldn't read the receiver's conversation ({}).", why(&e))),
                    }
                }
                self.receiver = Some(id.clone());
                self.asker = Some(m.from.clone());
                self.asked(text, &m.from, now_ms);
                match dino.message(&id, text, &m.from) {
                    // Its answer is the reply.
                    Ok(None) => vec![],
                    Ok(Some((_, why))) => reply(format!("Queued: {why}. The receiver gets it once it's ready.")),
                    Err(Error::Down) => reply("dino isn't running.".into()),
                    Err(Error::Said(why)) => reply(format!("Not sent: {why}")),
                }
            }
        }
    }

    /// dinod's sessions now: the receiver's answers, pings for others that start waiting on you
    /// (not for their turns ending: one per session per turn was too many), and word of queued
    /// messages that went in.
    pub(crate) fn on_state(&mut self, sessions: Vec<SessionInfo>, now: Instant, now_ms: i64, dino: &mut dyn Dino) -> Vec<Out> {
        self.clock_ms = now_ms;
        let mut out = vec![];
        let first = !self.up;
        self.up = true;
        if let Some(r) = sessions.iter().find(|s| s.receiver) {
            self.receiver = Some(r.id.clone());
        }
        for s in &sessions {
            let now_is = Status::of(s);
            let was = self.seen.insert(s.id.clone(), now_is);
            // Its count up since the last state: a turn began, whether or not it was seen working.
            let rose = self.turns_seen.insert(s.id.clone(), s.turns).is_some_and(|before| s.turns > before);
            if rose || s.activity.as_deref().is_some_and(|a| a == "working" || a.starts_with("waiting:")) {
                self.turned.insert(s.id.clone());
            }
            // The receiver as this bot starts (dino updated, the bot restarted): what it's on, and
            // what it finished meanwhile, are still answered.
            if first && self.receiver.as_deref() == Some(s.id.as_str()) {
                if !over(s) && !self.answering(s) {
                    let latest = dino.prompts(s).ok().flatten().map(|p| p.last().map(|p| p.0));
                    let by = s.messaged_from.clone().filter(|f| f.starts_with('+'));
                    self.seen_working = Some(Seen { id: s.id.clone(), latest, at_ms: now_ms, by });
                }
                if self.answering(s) && !self.turned.contains(&s.id) {
                    self.turned.insert(s.id.clone());
                    self.rechecking = true;
                }
                self.answer(s, now, &mut out, dino);
            }
            if first || !status::is_agent(s) {
                continue;
            }
            let asks = now_is == Status::NeedsYou && was.is_some_and(|w| w != Status::NeedsYou);
            if self.receiver.as_deref() == Some(s.id.as_str()) {
                self.answer(s, now, &mut out, dino);
            } else if over(s) {
                self.turned.remove(&s.id);
            }
            if asks {
                self.ping(s, now, &mut out, dino);
            }
        }
        self.seen.retain(|id, _| sessions.iter().any(|s| &s.id == id));
        self.turned.retain(|id| sessions.iter().any(|s| &s.id == id));
        self.turns_seen.retain(|id, _| sessions.iter().any(|s| &s.id == id));
        let mut typed_in = vec![];
        let mut ids: Vec<&String> = self.queued.keys().collect();
        ids.sort();
        for id in ids {
            let (name, waiting) = &self.queued[id];
            let s = sessions.iter().find(|s| &s.id == id);
            let dropped = self.cancelled.get(id).copied().unwrap_or(0);
            for q in waiting.iter().filter(|q| !s.is_some_and(|s| s.queued.iter().any(|o| o.n == q.n))) {
                let sent = s.is_some_and(|s| s.queued_sent >= q.n);
                if !sent && q.n <= dropped {
                    continue;
                }
                let mine = self.receiver.as_deref() == Some(id.as_str());
                // Sent to the receiver: its answer says so, to whoever wrote it.
                if sent && mine {
                    if let Some(from) = q.from.as_deref().filter(|f| f.starts_with('+'))
                        && !self.asked_by.iter().any(|(text, f, _)| *text == q.text.trim() && f == from)
                    {
                        typed_in.push((q.text.clone(), from.to_string(), now_ms));
                    }
                    continue;
                }
                // From a number, to it; one the receiver relayed (from it), to whoever last wrote to it.
                let to = match q.from.as_deref() {
                    Some(n) if n.starts_with('+') => Some(n.to_string()),
                    Some(r) if self.receiver.as_deref() == Some(r) => self.asker.clone(),
                    _ => continue,
                };
                let text = match s {
                    Some(s) if s.queued_sent >= q.n => format!("Sent to {name} now ({}): {}", waited(now_ms, q.at), snippet(&q.text)),
                    Some(s) if s.exited => format!("{name} ended, so this wasn't sent: {}", snippet(&q.text)),
                    Some(_) => format!("This was dropped before it went to {name}: {}", snippet(&q.text)),
                    None => format!("{name} is gone, so this wasn't sent: {}", snippet(&q.text)),
                };
                out.push(match to {
                    Some(n) => Out::To(n, text),
                    None => Out::Ping(text),
                });
            }
        }
        for (text, from, at) in typed_in {
            self.asked(&text, &from, at);
        }
        self.cancelled.retain(|id, _| sessions.iter().any(|s| &s.id == id));
        self.queued = sessions.iter().filter(|s| !s.queued.is_empty()).map(|s| (s.id.clone(), (shown(s).to_string(), s.queued.clone()))).collect();
        self.sessions = sessions;
        out
    }

    /// dinod went away: when it's back, how things are then is where pings start from.
    pub(crate) fn on_down(&mut self) {
        self.up = false;
        self.turned.clear();
        self.turns_seen.clear();
        // dinod's turn counts may start again from 0.
        // Where its answers have got to stays: a conversation's places outlive dinod.
        self.pending = None;
    }

    /// whatspipe stopped passing on `number`'s messages: its WhatsApp identity changed (reinstalled,
    /// or a new phone), so it may not be who it was. The other numbers are told.
    pub(crate) fn on_identity_changed(&self, number: &str) -> Vec<Out> {
        vec![Out::Others(
            number.to_string(),
            format!("WhatsApp says {number}'s security code changed (WhatsApp reinstalled, or a new phone?), so dino ignores it until `dino whatsapp allow {number}` is run on the Mac again."),
        )]
    }

    /// The receiver's answers, each whole, once, to whoever sent what started its turn (no ping
    /// about it): for each prompt after the last answered, what it said to that one, once another
    /// prompt follows it (then it's final), or once its turn is over, nothing out to its model,
    /// and it reads the same `SETTLE` apart. Claude says its turn is over before its last model
    /// call is done and its last words are written; and the next message can go in a moment
    /// later. Read by its own prompt, neither takes an answer from it.
    fn answer(&mut self, s: &SessionInfo, now: Instant, out: &mut Vec<Out>, dino: &mut dyn Dino) {
        if !self.turned.contains(&s.id) {
            return;
        }
        if !self.answering(s) {
            // Working since first seen: what it's on may not be written yet.
            if !over(s) && self.seen_working.as_ref().is_some_and(|w| w.id == s.id) {
                self.pending = None;
                return;
            }
            match dino.prompts(s) {
                Ok(Some(prompts)) => self.start(s, &prompts),
                // Not readable: looked at again, rather than taken as having no prompt.
                Ok(None) => return self.wait(s, None, now, "its conversation can't be read yet"),
                Err(e) => return self.wait(s, None, now, why(&e)),
            }
        }
        let mut after = self.answered.as_ref().and_then(|a| a.at);
        let rechecking = std::mem::take(&mut self.rechecking);
        loop {
            let r = match dino.reply(s, after) {
                Err(e) => return self.wait(s, None, now, why(&e)),
                // Nothing it finished while no bot ran.
                Ok(None) if rechecking => {
                    self.turned.remove(&s.id);
                    return;
                }
                // A prompt dino doesn't read as one (starting with `<`, `[Image` or `Caveat:`, as
                // Claude Code's own notes do) never shows: bounded, so it isn't looked for forever.
                Ok(None) if over(s) => return self.wait(s, None, now, "its prompt isn't in its conversation yet"),
                Ok(None) => {
                    self.pending = None;
                    return;
                }
                Ok(Some(r)) => r,
            };
            if !r.next {
                if !over(s) {
                    // Still on it: looked at again once dinod says it's over.
                    self.pending = None;
                    return;
                }
                let pending = self.pending.take().filter(|p| p.prompt == Some(r.prompt));
                let since = pending.as_ref().map_or(now, |p| p.since);
                if r.text.is_empty() && now.duration_since(since) < GIVE_UP {
                    return self.wait(s, Some((r.prompt, None, since)), now, "nothing said to its prompt yet");
                }
                if !r.text.is_empty() {
                    match pending {
                        Some(p) if p.text.as_deref() == Some(r.text.as_str()) && now.duration_since(p.at) >= SETTLE => {}
                        Some(p) if p.text.as_deref() == Some(r.text.as_str()) => {
                            self.pending = Some(p);
                            return;
                        }
                        Some(_) => return self.wait(s, Some((r.prompt, Some(r.text), since)), now, "what it said changed since the last look"),
                        None => {
                            self.pending = Some(Pending { prompt: Some(r.prompt), text: Some(r.text), at: now, since });
                            return;
                        }
                    }
                }
            }
            self.pending = None;
            self.waits = "";
            self.set_answered(s, Some(r.prompt));
            after = Some(r.prompt);
            if r.text.is_empty() {
                log(&format!("the receiver said nothing to its prompt at byte {}: no answer sent", r.prompt));
            } else {
                // Whoever sent its prompt; else whoever dinod says sent what started its turn.
                // The oldest of the same words not answered yet: two numbers can write the same.
                let sender = self.asked_by.iter().position(|(text, ..)| *text == r.asked).and_then(|i| self.asked_by.remove(i)).map(|(_, from, _)| from);
                self.keep_asked();
                let to = sender.or_else(|| s.messaged_from.clone().filter(|f| f.starts_with('+'))).or_else(|| self.asker.clone());
                let parts = parts(&r.text);
                let whom = to.as_deref().map_or("everyone allowed".into(), number_end);
                log(&format!("the receiver's answer to its prompt at byte {}: {} characters in {} messages to {whom}", r.prompt, r.text.chars().count(), parts.len()));
                for part in parts {
                    out.push(match &to {
                        Some(to) => Out::To(to.clone(), part),
                        None => Out::Ping(part),
                    });
                }
            }
            if !r.next {
                self.turned.remove(&s.id);
                return;
            }
        }
    }

    /// Whether where the receiver's answers have got to is known for this receiver and conversation.
    fn answering(&self, s: &SessionInfo) -> bool {
        self.answered.as_ref().is_some_and(|a| a.id == s.id && a.conversation == s.conversation.clone().filter(|c| !c.is_empty()))
    }

    /// A receiver or conversation first seen: its answers start after its latest prompt but those
    /// the bot typed in and hasn't had answered (the newest ones), so nothing said before it is
    /// sent again, and nothing it was just sent is missed.
    /// Working when first seen (a bot started again mid-turn), the prompt it was on is answered
    /// too: the first after its latest prompt then that the bot didn't type in since (that one
    /// wasn't written yet), else that latest one.
    fn start(&mut self, s: &SessionInfo, prompts: &[(u64, String)]) {
        let mut mine = self.asked_by.clone();
        let mut from = prompts.len();
        while from > 0 {
            let Some(i) = mine.iter().position(|(text, ..)| *text == prompts[from - 1].1) else { break };
            mine.remove(i);
            from -= 1;
        }
        let seen = self.seen_working.take().filter(|w| w.id == s.id);
        if let Some(Seen { latest: Some(latest), at_ms, by, .. }) = &seen {
            let after = prompts.iter().position(|p| latest.is_none_or(|l| p.0 > l)).unwrap_or(prompts.len());
            let mut since: Vec<&String> = self.asked_by.iter().filter(|(.., at)| at >= at_ms).map(|(text, ..)| text).collect();
            let typed_since = |text: &String, since: &mut Vec<&String>| since.iter().position(|t| *t == text).map(|i| since.remove(i)).is_some();
            let on = prompts[after..].iter().position(|p| !typed_since(&p.1, &mut since)).map(|i| after + i);
            from = on.or_else(|| prompts.iter().position(|p| Some(p.0) == *latest)).unwrap_or(after);
            if let Some(by) = by.clone().filter(|_| from < prompts.len() && !self.asked_by.iter().any(|(text, ..)| *text == prompts[from].1)) {
                let (text, now) = (prompts[from].1.clone(), self.clock_ms);
                self.asked(&text, &by, now);
            }
            return self.started(s, prompts, from);
        }
        let writing = mine.iter().any(|(.., at)| self.clock_ms - *at < JUST_TYPED_MS);
        if from == prompts.len() && from > 0 && (!over(s) || seen.is_some()) && !writing {
            from -= 1;
            // Its answer goes to whoever dinod says sent what started this turn.
            if let Some(by) = s.messaged_from.clone().filter(|f| f.starts_with('+')) {
                let (text, now) = (prompts[from].1.clone(), self.clock_ms);
                self.asked(&text, &by, now);
            }
        }
        self.started(s, prompts, from);
    }

    /// Its answers start at `prompts[from]`.
    fn started(&mut self, s: &SessionInfo, prompts: &[(u64, String)], from: usize) {
        let at = from.checked_sub(1).map(|i| prompts[i].0);
        log(&format!("the receiver's answers start after its prompt at byte {} of its conversation", at.map_or("(none)".into(), |a| a.to_string())));
        self.pending = None;
        self.set_answered(s, at);
    }

    /// The receiver's answer waits, `why` (logged once for each reason in a row), and is looked at
    /// again in `SETTLE`: on the prompt at `prompt`, what it said then, since when.
    fn wait(&mut self, s: &SessionInfo, prompt: Option<(u64, Option<String>, Instant)>, now: Instant, why: &'static str) {
        if prompt.is_none() && self.pending.as_ref().is_some_and(|p| now.duration_since(p.since) >= GIVE_UP) {
            log(&format!("the receiver's answer to its turn {} isn't sent: {why} after {}s", s.turns, GIVE_UP.as_secs()));
            self.pending = None;
            self.waits = "";
            self.turned.remove(&s.id);
            return;
        }
        if self.waits != why {
            log(&format!("the receiver's answer to its turn {} waits: {why}", s.turns));
            self.waits = why;
        }
        let (prompt, text, since) = match prompt {
            Some((p, text, since)) => (Some(p), text, since),
            None => (None, None, self.pending.as_ref().map_or(now, |p| p.since)),
        };
        self.pending = Some(Pending { prompt, text, at: now, since });
    }

    fn ping(&mut self, s: &SessionInfo, now: Instant, out: &mut Vec<Out>, dino: &mut dyn Dino) {
        if self.muted {
            return;
        }
        match self.pinged.get(&s.id) {
            Some(t) if now.duration_since(*t) < PING_GAP => {
                self.held.entry(s.id.clone()).or_insert(*t + PING_GAP);
            }
            _ => {
                out.push(Out::Ping(about(s, dino)));
                self.pinged.insert(s.id.clone(), now);
                self.held.remove(&s.id);
            }
        }
    }

    /// Held pings whose minute is up: about the session as it is now, if it's still waiting on you
    /// (answered at the Mac meanwhile, it's not news).
    pub(crate) fn on_tick(&mut self, now: Instant, dino: &mut dyn Dino) -> Vec<Out> {
        let due: Vec<String> = self.held.iter().filter(|(_, t)| **t <= now).map(|(id, _)| id.clone()).collect();
        let mut out = vec![];
        // The receiver's answer, looked at again.
        if self.pending.as_ref().is_some_and(|p| p.due() <= now) {
            match self.receiver.clone().and_then(|r| self.sessions.iter().find(|s| s.id == r).cloned()) {
                Some(r) => self.answer(&r, now, &mut out, dino),
                None => self.pending = None,
            }
        }
        for id in due {
            self.held.remove(&id);
            let Some(s) = self.sessions.iter().find(|s| s.id == id).cloned() else { continue };
            if self.muted || s.exited || Status::of(&s) != Status::NeedsYou {
                continue;
            }
            out.push(Out::Ping(about(&s, dino)));
            self.pinged.insert(id, now);
        }
        out
    }

    /// When the next held ping may go.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.held.values().copied().chain(self.pending.as_ref().map(Pending::due)).min()
    }
}

/// Whether a session's turn is over: done or idle, and nothing out to its model.
fn over(s: &SessionInfo) -> bool {
    matches!(Status::of(s), Status::Done | Status::Idle) && s.in_flight == 0
}

/// Where the receiver's answers have got to (see `Bot::answered`).
#[derive(Clone, Debug, PartialEq)]
struct Answered {
    id: String,
    conversation: Option<String>,
    at: Option<u64>,
}

/// The receiver's answer not sent yet (see `Bot::answer`).
struct Pending {
    /// Where its prompt is, when it's been read.
    prompt: Option<u64>,
    /// What it said at the last look, and when that was.
    text: Option<String>,
    at: Instant,
    /// When it was first seen over.
    since: Instant,
}

/// Why the receiver's answer couldn't be read, in a few words.
fn why(e: &Error) -> &'static str {
    match e {
        Error::Down => "dino isn't running",
        Error::Said(_) => "its conversation couldn't be read",
    }
}

impl Pending {
    /// When to look again.
    fn due(&self) -> Instant {
        self.at + SETTLE
    }
}

/// What the bot logs (to `bot.log` when dino keeps it running), with the time.
fn log(what: &str) {
    eprintln!("{} dino whatsapp: {what}", crate::out::iso(crate::out::now()));
}

/// A number as the log shows it: its last 4 digits.
fn number_end(n: &str) -> String {
    format!("…{}", &n[n.len().saturating_sub(4)..])
}

/// A reply in WhatsApp messages: whole, in parts of up to `PART` characters split where a
/// paragraph, line, sentence or word ends, at most `PARTS` of them (the last then says it's cut).
fn parts(text: &str) -> Vec<String> {
    let mut rest = text.trim();
    let mut out = vec![];
    while !rest.is_empty() {
        let Some((limit, _)) = rest.char_indices().nth(PART) else {
            out.push(rest.to_string());
            break;
        };
        if out.len() + 1 == PARTS {
            out.push(format!("{}…\n(cut: the rest is in the whatsapp session on the Mac)", cut(rest, PART - 60).trim_end_matches('…')));
            break;
        }
        let head = &rest[..limit];
        let at = [head.rfind("\n\n"), head.rfind('\n'), head.rfind(". ").map(|i| i + 1), head.rfind(' ')].into_iter().flatten().find(|&i| i > limit / 2).unwrap_or(limit);
        out.push(rest[..at].trim_end().to_string());
        rest = rest[at..].trim_start();
    }
    out
}

/// How long a message waited, from `at` (ms) to `now_ms`.
fn waited(now_ms: i64, at: u64) -> String {
    match (now_ms - at as i64).max(0) / 60_000 {
        0 => "waited under a minute".into(),
        1 => "waited 1 min".into(),
        n => format!("waited {n} min"),
    }
}

/// A ping's words: how it is, and what it said last.
fn about(s: &SessionInfo, dino: &mut dyn Dino) -> String {
    match dino.latest(s) {
        Ok(text) if !text.is_empty() => format!("{}\n\n{text}", line(s)),
        _ => line(s),
    }
}

/// The session `key` names in full (by name or id), or what to say instead: never another whose
/// name starts the same (the one meant may be gone).
fn which<'a>(sessions: &'a [SessionInfo], key: &str) -> Result<&'a SessionInfo, String> {
    mcp::pick(sessions, key, Match { labels: true, prefixes: false }).map_err(|many| {
        if !many.is_empty() {
            let names: Vec<String> = many.iter().map(|s| if many.iter().filter(|o| shown(o) == shown(s)).count() > 1 { format!("{} ({})", shown(s), s.id) } else { shown(s).to_string() }).collect();
            return format!("{key:?} could be {}. Which one?", names.join(", "));
        }
        if sessions.is_empty() {
            return format!("No session {key:?}.");
        }
        let mut names: Vec<&str> = sessions.iter().map(shown).collect();
        names.truncate(LIST_MAX);
        format!("No session {key:?}. Sessions: {}.", names.join(", "))
    })
}

/// The sessions, one line each: waiting on you first, then working, then idle.
fn list(sessions: &[SessionInfo]) -> String {
    if sessions.is_empty() {
        return "No sessions.".into();
    }
    let mut all: Vec<&SessionInfo> = sessions.iter().collect();
    all.sort_by_key(|s| Status::of(s));
    let mut lines: Vec<String> = all.iter().take(LIST_MAX).map(|s| line(s)).collect();
    if all.len() > LIST_MAX {
        lines.push(format!("… and {} more", all.len() - LIST_MAX));
    }
    lines.join("\n")
}

/// What the user calls a session: the name they gave it, else dino's.
fn shown(s: &SessionInfo) -> &str {
    s.label.as_deref().filter(|l| !l.trim().is_empty()).unwrap_or(&s.name)
}

/// One session in a line: its name, where it's at, what it's on, and what waits for it.
fn line(s: &SessionInfo) -> String {
    let st = Status::of(s);
    let at = match (st, status::needs(s)) {
        (Status::NeedsYou, Some(what)) if !what.is_empty() => format!("needs you: {}", cut(what, 80)),
        _ => st.label().to_lowercase(),
    };
    let folder = Path::new(&s.cwd).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    let name = shown(s);
    let on = s.title.as_deref().map(str::trim).filter(|t| !t.is_empty() && *t != name).map_or(folder, |t| cut(t, 60));
    let mut out = if on.is_empty() { format!("{name} · {at}") } else { format!("{name} · {at} · {on}") };
    if !s.queued.is_empty() {
        out.push_str(&format!(" · {} queued", s.queued.len()));
    }
    if s.unsent {
        out.push_str(" · unsent text at the Mac");
    }
    out
}

/// `text`'s first `n` characters.
fn cut(text: &str, n: usize) -> String {
    match text.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

/// `text`'s last `n` characters: an agent's conclusion, the bottom of a screen.
fn last(text: &str, n: usize) -> String {
    let text = text.trim();
    let count = text.chars().count();
    if count <= n {
        return text.to_string();
    }
    let (i, _) = text.char_indices().nth(count - n).unwrap();
    format!("…{}", &text[i..])
}

/// A message quoted back, short.
fn snippet(text: &str) -> String {
    format!("\"{}\"", cut(text, 60))
}

/// The numbers in what `whatspipe allowed` prints.
fn numbers(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for word in text.split(|c: char| c.is_whitespace() || c == ',') {
        let w = word.trim_matches(|c: char| !(c.is_ascii_digit() || c == '+'));
        if let Some(digits) = w.strip_prefix('+')
            && (7..=15).contains(&digits.len())
            && digits.bytes().all(|b| b.is_ascii_digit())
            && !out.iter().any(|n| n == w)
        {
            out.push(w.to_string());
        }
    }
    out
}

// ---- dinod, over its socket. ----

/// Never starts dinod: when it isn't running, the bot says so.
#[derive(Default)]
struct Dinod(Option<Control>);

impl Dinod {
    fn ask(&mut self, req: &Request) -> Result<Response, Error> {
        // Once more on a new connection: dinod may have become another dino (an update) since.
        for _ in 0..2 {
            if self.0.is_none() {
                self.0 = Some(Control::open_existing().map_err(|_| Error::Down)?);
            }
            match self.0.as_mut().unwrap().request(req) {
                Ok(Response::Error { message }) => return Err(Error::Said(message)),
                Ok(r) => return Ok(r),
                Err(_) => self.0 = None,
            }
        }
        Err(Error::Down)
    }
}

fn unexpected() -> Error {
    Error::Said("an answer it didn't expect".into())
}

impl Dino for Dinod {
    fn sessions(&mut self) -> Result<Vec<SessionInfo>, Error> {
        match self.ask(&Request::State)? {
            Response::State { sessions, .. } => Ok(sessions),
            _ => Err(unexpected()),
        }
    }

    fn latest(&mut self, s: &SessionInfo) -> Result<String, Error> {
        if let Some(text) = self.said(s) {
            return Ok(last(&text, REPLY_CHARS));
        }
        match self.ask(&Request::ReadSession { id: s.id.clone(), lines: Some(40) })? {
            Response::Text { text } => {
                let screen = text.split_once("## Screen now\n").map_or(text.as_str(), |(_, s)| s);
                let screen: Vec<&str> = screen.lines().map(str::trim_end).collect();
                Ok(last(&screen.join("\n"), REPLY_CHARS))
            }
            _ => Err(unexpected()),
        }
    }

    fn reply(&mut self, s: &SessionInfo, after: Option<u64>) -> Result<Option<Reply>, Error> {
        Ok(self.conversation(s)?.and_then(|turns| reply_in(&turns, after)))
    }

    fn prompts(&mut self, s: &SessionInfo) -> Result<Option<Vec<(u64, String)>>, Error> {
        Ok(self.conversation(s)?.map(|turns| prompts_in(&turns).into_iter().map(|(at, _, asked)| (at, asked)).collect()))
    }

    fn message(&mut self, id: &str, text: &str, from: &str) -> Result<Option<(Queued, String)>, Error> {
        match self.ask(&Request::UserMessage { id: id.into(), text: text.into(), from: Some(from.into()) })? {
            Response::Ok => Ok(None),
            Response::Queued { queued, why } => Ok(Some((queued, why))),
            _ => Err(unexpected()),
        }
    }

    fn cancel(&mut self, id: &str) -> Result<(usize, u64), Error> {
        match self.ask(&Request::CancelQueued { id: id.into() })? {
            Response::Cancelled { count, upto } => Ok((count, upto)),
            _ => Err(unexpected()),
        }
    }

    fn receiver(&mut self, new: bool) -> Result<String, Error> {
        match self.ask(&Request::Receiver { new })? {
            Response::Created { id } => Ok(id),
            _ => Err(unexpected()),
        }
    }
}

impl Dinod {
    /// Its agent's latest reply, from its conversation, when dinod can read it on this Mac.
    fn said(&mut self, s: &SessionInfo) -> Option<String> {
        let agent = s.inside.as_ref().map_or(s.agent_id.clone(), |f| f.agent.clone());
        let conversation = s.conversation.clone().filter(|c| !c.is_empty() && s.host.is_none())?;
        let Ok(Response::Conversation { page }) = self.ask(&Request::Conversation { agent, session_id: conversation, before: None }) else { return None };
        page.turns.iter().rev().find(|t| t.role == "assistant" && !t.text.trim().is_empty()).map(|t| t.text.trim().to_string())
    }

    /// The latest part of its conversation (Claude's, each turn with where it is in the file).
    /// `None` when dinod has none to read: not written yet, or its file couldn't be read.
    fn conversation(&mut self, s: &SessionInfo) -> Result<Option<Vec<dino_core::history::Turn>>, Error> {
        let agent = s.inside.as_ref().map_or(s.agent_id.clone(), |f| f.agent.clone());
        let Some(conversation) = s.conversation.clone().filter(|c| !c.is_empty() && s.host.is_none()) else { return Ok(None) };
        match self.ask(&Request::Conversation { agent, session_id: conversation, before: None }) {
            Ok(Response::Conversation { page }) => Ok(Some(page.turns)),
            Err(Error::Said(why)) if why.starts_with("no transcript") => Ok(None),
            Err(e) => Err(e),
            Ok(_) => Err(unexpected()),
        }
    }
}

/// The prompts in a conversation, oldest first: where each is, the index of its turn, and what it
/// says. Several text blocks of one message (one line of its file, one `at`) are one prompt.
fn prompts_in(turns: &[dino_core::history::Turn]) -> Vec<(u64, usize, String)> {
    let mut out: Vec<(u64, usize, String)> = vec![];
    for (i, t) in turns.iter().enumerate() {
        let Some(at) = t.at.filter(|_| t.role == "user") else { continue };
        match out.last_mut() {
            Some((last, _, text)) if *last == at => {
                text.push_str("\n\n");
                text.push_str(t.text.trim());
            }
            _ => out.push((at, i, t.text.trim().to_string())),
        }
    }
    out
}

/// The first prompt after the one at byte `after` (from the start when `None`) and the last of
/// what was said to it, before the next prompt.
fn reply_in(turns: &[dino_core::history::Turn], after: Option<u64>) -> Option<Reply> {
    let prompts = prompts_in(turns);
    let k = prompts.iter().position(|(at, ..)| after.is_none_or(|a| *at > a))?;
    let (at, from, asked) = prompts[k].clone();
    let to = prompts.get(k + 1).map(|(_, i, _)| *i);
    let said = &turns[from + 1..to.unwrap_or(turns.len())];
    let text = said.iter().rev().find(|t| t.role == "assistant" && !t.text.trim().is_empty()).map_or(String::new(), |t| t.text.trim().to_string());
    Some(Reply { prompt: at, text, next: to.is_some(), asked })
}

// ---- Running it. ----

enum Event {
    /// A line whatspipe wrote, from its `n`th run.
    Line(u64, String),
    /// Its `n`th run's output ended.
    Ended(u64),
    State(Vec<SessionInfo>),
    Down,
}

/// dinod's state each time it changes (`StateChange`, nothing asked over and over), or that it
/// isn't running, looked for again every couple of seconds.
fn watch(tx: mpsc::Sender<Event>) {
    loop {
        if let Ok(mut c) = Control::open_existing() {
            let mut seen = None;
            while let Ok(Response::State { sessions, version, .. }) = c.request(&Request::StateChange { seen }) {
                seen = version;
                if tx.send(Event::State(sessions)).is_err() {
                    return;
                }
            }
        }
        if tx.send(Event::Down).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// One `dino whatsapp run` at a time: two would each run whatspipe on the one linked account, and
/// WhatsApp would keep taking it from one for the other. Held for as long as the file is open.
fn only_one(dir: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let path = dir.join("run.lock");
    let mut lock = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).mode(0o600).open(&path)?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let pid = std::fs::read_to_string(&path).unwrap_or_default();
        let pid = pid.trim();
        let by = if pid.is_empty() { String::new() } else { format!(" (process {pid})") };
        end(wa::ANOTHER, &format!("dino whatsapp run is running already{by}: one at a time answers WhatsApp."));
    }
    lock.set_len(0)?;
    writeln!(lock, "{}", std::process::id())?;
    Ok(lock)
}

fn serve() -> anyhow::Result<()> {
    // Run by dinod, and which one: not passed on to the dinod it may start, or what that runs.
    let owner = std::env::var(wa::OWNER).ok().and_then(|p| p.parse::<libc::pid_t>().ok());
    // SAFETY: before this starts any thread.
    unsafe { std::env::remove_var(wa::OWNER) };
    if let Some(owner) = owner {
        ends_with_dinod(owner);
    }
    let whatspipe = whatspipe()?;
    let dir = dir();
    let _lock = only_one(&dir)?;
    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        std::thread::spawn(move || watch(tx));
    }
    let kept = if owner.is_some() {
        "dino keeps this running; `dino whatsapp off` on the Mac stops it."
    } else {
        "This runs by hand on the Mac and stops with it; `dino whatsapp on` there has dino keep it running."
    };
    let mut bot = Bot { kept: Some(kept), ..Bot::in_dir(&dir) };
    let mut dino = Dinod::default();
    // Ready before the first message, if dinod is running; else the first message starts it.
    match dino.receiver(false) {
        Ok(id) => println!("The receiver is session {id} (named whatsapp)."),
        Err(Error::Down) => println!("dinod isn't running: the receiver starts with the first message once it is."),
        Err(Error::Said(why)) => eprintln!("dino whatsapp: no receiver yet: {why}"),
    }
    let mut backoff = Duration::from_secs(1);
    let mut sent = 0u64;
    let now_ms = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    for run in 1u64.. {
        let mut child = Command::new(&whatspipe)
            .arg("--dir")
            .arg(&dir)
            .arg("run")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| anyhow::anyhow!("couldn't run {}: {e}\n{INSTALL}", whatspipe.display()))?;
        let (mut stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        {
            let tx = tx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if tx.send(Event::Line(run, line)).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Event::Ended(run));
            });
        }
        let started = Instant::now();
        let mut unlinked = false;
        loop {
            let event = match bot.next_due() {
                Some(due) => match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    Ok(e) => Some(e),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(e) => Some(e),
                    Err(_) => break,
                },
            };
            let now = Instant::now();
            let outs = match event {
                None => bot.on_tick(now, &mut dino),
                Some(Event::State(sessions)) => bot.on_state(sessions, now, now_ms(), &mut dino),
                Some(Event::Down) => {
                    bot.on_down();
                    vec![]
                }
                Some(Event::Ended(n)) if n == run => break,
                Some(Event::Line(n, line)) if n == run => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        eprintln!("dino whatsapp: whatspipe said something that isn't JSON: {line}");
                        continue;
                    };
                    match v["type"].as_str().unwrap_or_default() {
                        "ready" => {
                            println!("Linked as {}. Answering the allowed numbers; Ctrl-C stops.", v["me"].as_str().unwrap_or("?"));
                            vec![]
                        }
                        "connected" => {
                            println!("Connected to WhatsApp.");
                            vec![]
                        }
                        "disconnected" => {
                            println!("Disconnected from WhatsApp; whatspipe connects again by itself.");
                            vec![]
                        }
                        "unlinked" => {
                            unlinked = true;
                            vec![]
                        }
                        "error" => {
                            eprintln!("dino whatsapp: a message wasn't sent: {}", v["message"].as_str().unwrap_or("no reason given"));
                            vec![]
                        }
                        "identity_changed" => {
                            let number = v["from"].as_str().unwrap_or("?");
                            eprintln!("dino whatsapp: {number}'s WhatsApp identity changed: its messages are ignored until `dino whatsapp allow {number}` is run again.");
                            bot.on_identity_changed(number)
                        }
                        "message" => {
                            let m = Incoming::parse(&v);
                            let outs = bot.on_message(&m, now_ms(), &mut dino);
                            let _ = writeln!(stdin, "{}", json!({ "type": "read", "id": m.id, "from": m.from }));
                            outs
                        }
                        // What a newer whatspipe says that this doesn't know.
                        _ => vec![],
                    }
                }
                // From a run that's over.
                Some(_) => vec![],
            };
            let mut everyone: Option<Vec<String>> = None;
            for out in outs {
                let (to, text) = match out {
                    Out::To(to, text) => (vec![to], text),
                    Out::Ping(text) => (everyone.get_or_insert_with(|| allowed(&whatspipe, &dir)).clone(), text),
                    Out::Others(but, text) => (everyone.get_or_insert_with(|| allowed(&whatspipe, &dir)).iter().filter(|n| **n != but).cloned().collect(), text),
                };
                for to in to {
                    sent += 1;
                    log(&format!("sent to {}: {} characters", number_end(&to), text.chars().count()));
                    let _ = writeln!(stdin, "{}", json!({ "type": "send", "to": to, "text": text, "ref": sent.to_string() }));
                }
            }
            let _ = stdin.flush();
        }
        drop(stdin);
        let code = child.wait()?.code();
        if unlinked || code == Some(3) {
            // Its messages are an agent's again: nobody's at the phone end to speak for.
            let _ = dino.ask(&Request::ReceiverOff);
            end(wa::UNLINKED, "WhatsApp unlinked dino (from the phone, or it logged dino out). `dino whatsapp link` links it again.");
        }
        if code == Some(2) {
            end(wa::NOT_LINKED, "No WhatsApp account is linked yet: `dino whatsapp link` links one.");
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        eprintln!("dino whatsapp: whatspipe stopped ({}); starting it again in {}s.", code.map_or("killed".into(), |c| format!("exit {c}")), backoff.as_secs());
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
    Ok(())
}

/// Who pings go to: the numbers whatspipe allows, as it says now.
fn allowed(whatspipe: &Path, dir: &Path) -> Vec<String> {
    let out = Command::new(whatspipe).arg("--dir").arg(dir).arg("allowed").stdin(Stdio::null()).stderr(Stdio::null()).output();
    out.map(|o| numbers(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_parse_into_what_they_ask() {
        assert_eq!(parse("  "), Ask::Nothing);
        // Anything not starting with / is for the receiver, the old commands too.
        for t in ["?", "status", "claude: run the tests", "cancel claude", "help", "mute", "new claude ~/x: go"] {
            assert_eq!(parse(t), Ask::Say(t), "{t}");
        }
        assert_eq!(parse("  how's the login fix? "), Ask::Say("how's the login fix?"));
        for t in ["/status", "/STATUS", "/ls", "/?", " /status "] {
            assert_eq!(parse(t), Ask::Status, "{t}");
        }
        assert_eq!(parse("/help"), Ask::Help);
        assert_eq!(parse("/Help me"), Ask::Help);
        assert_eq!(parse("/mute"), Ask::Mute);
        assert_eq!(parse("/UNMUTE"), Ask::Unmute);
        assert_eq!(parse("/cancel  Login fix"), Ask::Cancel("Login fix"));
        assert_eq!(parse("/receiver new"), Ask::NewReceiver);
        assert_eq!(parse("/Receiver NEW"), Ask::NewReceiver);
        for t in ["/cancel", "/receiver", "/receiver old", "/mute now", "/start claude", "/"] {
            assert_eq!(parse(t), Ask::Unknown(t), "{t}");
        }
    }

    #[test]
    fn helpers() {
        assert_eq!(cut("abcdef", 3), "abc…");
        assert_eq!(cut("abc", 3), "abc");
        assert_eq!(last("  abcdef ", 3), "…def");
        assert_eq!(last("æøå", 3), "æøå");
        assert_eq!(numbers("+4712345678\n+46 70 123\nAllowed: +4798765432, +4712345678\n"), ["+4712345678", "+4798765432"]);
        assert_eq!(numbers("nobody is allowed"), Vec::<String>::new());
        assert_eq!(waited(NOW_MS, (NOW_MS - 30_000) as u64), "waited under a minute");
        assert_eq!(waited(NOW_MS, (NOW_MS - 3 * 60_000 - 5) as u64), "waited 3 min");
    }

    /// A long answer goes whole, in parts split where a paragraph, line, sentence or word ends,
    /// never more than `PARTS` of them.
    #[test]
    fn long_answers_are_split_not_cut() {
        assert_eq!(parts("  short  "), ["short"]);
        assert!(parts(" \n ").is_empty());
        let para = "word ".repeat(200).trim_end().to_string() + "."; // 1000 characters
        let text = format!("{para}\n\n{para}\n\n{para}");
        let got = parts(&text);
        assert_eq!(got, [para.clone(), para.clone(), para.clone()], "at the paragraphs");
        // No paragraphs: at a sentence, else a word.
        let sentences = "This is one sentence. ".repeat(100);
        let got = parts(&sentences);
        assert!(got.len() == 2 && got.iter().all(|p| p.chars().count() <= PART && p.ends_with("sentence.")), "{got:?}");
        assert_eq!(got.join(" "), sentences.trim());
        let words = "abcdefghi ".repeat(200);
        let got = parts(&words);
        assert!(got.iter().all(|p| p.chars().count() <= PART && p.ends_with('i')), "{got:?}");
        assert_eq!(got.join(" "), words.trim());
        // One long word: cut at the limit, on a character's edge.
        let got = parts(&"ø".repeat(2000));
        assert_eq!(got.iter().map(|p| p.chars().count()).collect::<Vec<_>>(), [PART, 500]);
        // Too long for `PARTS`: the last says where the rest is.
        let got = parts(&"x ".repeat(5000));
        assert_eq!(got.len(), PARTS);
        assert!(got.iter().all(|p| p.chars().count() <= PART), "{got:?}");
        assert!(got[PARTS - 1].ends_with("(cut: the rest is in the whatsapp session on the Mac)"));
    }

    /// dinod as a test has it: a message goes in when its session's `activity` is "done", else
    /// it's queued there. The receiver is session "r", named whatsapp, started with the first ask.
    #[derive(Default)]
    struct Fake {
        sessions: Vec<SessionInfo>,
        down: bool,
        sent: Vec<(String, String)>,
        /// The number of the last message queued.
        last: u64,
        /// Receivers started, and started again.
        started: u32,
        resumed: u32,
        /// What the receiver said to its latest prompt, and to the ones before; how many it's had.
        answer: String,
        said: Vec<String>,
        prompts: u64,
        /// Each prompt: the last message typed into it by then.
        asked: Vec<String>,
        /// dinod can't read its conversation.
        unreadable: bool,
    }

    impl Dino for Fake {
        fn sessions(&mut self) -> Result<Vec<SessionInfo>, Error> {
            if self.down { Err(Error::Down) } else { Ok(self.sessions.clone()) }
        }
        fn latest(&mut self, s: &SessionInfo) -> Result<String, Error> {
            Ok(format!("latest of {}", s.name))
        }
        /// Its `k`th prompt is at byte `k * 100`.
        fn reply(&mut self, _: &SessionInfo, after: Option<u64>) -> Result<Option<Reply>, Error> {
            if self.down {
                return Err(Error::Down);
            }
            let k = after.map_or(1, |a| a / 100 + 1);
            if k > self.prompts {
                return Ok(None);
            }
            let text = if k == self.prompts { self.answer.clone() } else { self.said[k as usize - 1].clone() };
            Ok(Some(Reply { prompt: k * 100, text, next: k < self.prompts, asked: self.asked[k as usize - 1].clone() }))
        }
        fn prompts(&mut self, _: &SessionInfo) -> Result<Option<Vec<(u64, String)>>, Error> {
            if self.unreadable {
                return Ok(None);
            }
            Ok(Some((1..=self.prompts).map(|k| (k * 100, self.asked[k as usize - 1].clone())).collect()))
        }
        fn message(&mut self, id: &str, text: &str, from: &str) -> Result<Option<(Queued, String)>, Error> {
            if self.down {
                return Err(Error::Down);
            }
            let s = self.sessions.iter_mut().find(|s| s.id == id).unwrap();
            if s.activity.as_deref() == Some("done") && s.queued.is_empty() {
                s.messaged_from = Some(from.into());
                self.sent.push((id.into(), text.into()));
                return Ok(None);
            }
            self.last += 1;
            let n = self.last;
            let q = Queued { n, text: text.into(), from: Some(from.into()), at: (NOW_MS - 3 * 60_000) as u64 };
            s.queued.push(q.clone());
            Ok(Some((q, format!("{} is working", s.name))))
        }
        fn cancel(&mut self, id: &str) -> Result<(usize, u64), Error> {
            let s = self.sessions.iter_mut().find(|s| s.id == id).unwrap();
            Ok((std::mem::take(&mut s.queued).len(), self.last))
        }
        fn receiver(&mut self, new: bool) -> Result<String, Error> {
            if self.down {
                return Err(Error::Down);
            }
            match self.sessions.iter_mut().find(|s| s.receiver) {
                Some(s) if !new => {
                    if s.exited {
                        s.exited = false;
                        self.resumed += 1;
                    }
                    return Ok(s.id.clone());
                }
                Some(s) => s.receiver = false,
                None => {}
            }
            self.started += 1;
            let id = format!("r{}", self.started);
            self.sessions.push(SessionInfo { receiver: true, label: Some("whatsapp".into()), ..session(&id, "claude-9", "claude", Some("done")) });
            Ok(id)
        }
    }

    impl Fake {
        /// dinod typing in the first message queued for session `i`.
        fn deliver(&mut self, i: usize) {
            let s = &mut self.sessions[i];
            let q = s.queued.remove(0);
            s.queued_sent = q.n;
            s.messaged_from = q.from;
            self.sent.push((s.id.clone(), q.text));
        }

        fn receiver_at(&self) -> usize {
            self.sessions.iter().position(|s| s.receiver).unwrap()
        }

        /// The receiver given its next prompt: a turn begins.
        fn turn(&mut self) {
            let r = self.receiver_at();
            self.sessions[r].turns += 1;
            // What it said to the one before is all it said to it.
            let said = std::mem::take(&mut self.answer);
            if self.prompts > 0 {
                self.said.push(said);
            }
            self.prompts += 1;
            let id = &self.sessions[r].id;
            self.asked.push(self.sent.iter().rev().find(|(to, _)| to == id).map_or(String::new(), |(_, t)| t.clone()));
        }

        /// The receiver on a new turn, and done with `answer`.
        fn answers(&mut self, bot: &mut Bot, answer: &str, at: Instant) -> Vec<Out> {
            let r = self.receiver_at();
            self.turn();
            self.sessions[r].activity = Some("working".into());
            assert!(state(bot, self, at).is_empty(), "nothing while it works");
            self.sessions[r].activity = Some("done".into());
            self.answer = answer.into();
            let now = state(bot, self, at);
            assert!(now.is_empty() || answer.is_empty(), "sent once it reads the same a moment later: {now:?}");
            state(bot, self, at + SETTLE)
        }
    }

    const ME: &str = "+4712345678";
    const OTHER: &str = "+4799999999";
    const NOW_MS: i64 = 1_800_000_000_000;

    fn session(id: &str, name: &str, agent: &str, activity: Option<&str>) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            name: name.into(),
            agent_id: agent.into(),
            activity: activity.map(Into::into),
            output_ms_ago: Some(60_000),
            cwd: "/Users/me/code/app".into(),
            ..Default::default()
        }
    }

    fn says(bot: &mut Bot, fake: &mut Fake, text: &str) -> String {
        says_at(bot, fake, text, NOW_MS)
    }

    fn says_at(bot: &mut Bot, fake: &mut Fake, text: &str, sent_ms: i64) -> String {
        let out = from(bot, fake, ME, text, sent_ms);
        match out.as_slice() {
            [Out::To(to, text)] if to == ME => text.clone(),
            other => panic!("{other:?}"),
        }
    }

    fn from(bot: &mut Bot, fake: &mut Fake, number: &str, text: &str, sent_ms: i64) -> Vec<Out> {
        let m = Incoming { id: "m".into(), from: number.into(), text: text.into(), time_ms: Some(sent_ms), media: None };
        bot.on_message(&m, NOW_MS, fake)
    }

    fn state(bot: &mut Bot, fake: &mut Fake, at: Instant) -> Vec<Out> {
        bot.on_state(fake.sessions.clone(), at, NOW_MS, fake)
    }

    /// Plain text goes to the receiver, started if there's none and started again if it ended;
    /// its answer comes back to whoever wrote, whole, once, with no ping about it.
    #[test]
    fn what_you_write_goes_to_the_receiver_and_its_answer_comes_back() {
        let mut fake = Fake { sessions: vec![session("1", "claude", "claude", Some("done"))], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "how's claude doing?", NOW_MS).is_empty(), "read receipts say it went");
        assert_eq!(fake.started, 1);
        let r = fake.sessions[fake.receiver_at()].id.clone();
        assert_eq!(fake.sent, [(r.clone(), "how's claude doing?".to_string())]);
        assert_eq!(fake.answers(&mut bot, "claude is done: the tests pass.", t0), [Out::To(ME.into(), "claude is done: the tests pass.".into())]);
        // The same turn's end seen again (back to work after a permission): not sent again.
        let at = fake.receiver_at();
        fake.sessions[at].activity = Some("working".into());
        state(&mut bot, &mut fake, t0);
        fake.sessions[at].activity = Some("done".into());
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        // A new turn saying the same: sent, it's a new answer. One saying nothing: nothing.
        assert_eq!(fake.answers(&mut bot, "claude is done: the tests pass.", t0), [Out::To(ME.into(), "claude is done: the tests pass.".into())]);
        assert!(fake.answers(&mut bot, "", t0).is_empty());
        // A turn over between two of dinod's states, never seen working: its count says it was.
        let at = fake.receiver_at();
        fake.turn();
        fake.answer = "quick".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(ME.into(), "quick".into())]);
        assert!(state(&mut bot, &mut fake, t0 + SETTLE * 2).is_empty(), "once");
        // One seen only asking, then done: answered when it's done.
        fake.turn();
        fake.sessions[at].activity = Some("needs:Bash".into());
        fake.answer = "asked first".into();
        state(&mut bot, &mut fake, t0);
        fake.sessions[at].activity = Some("done".into());
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(ME.into(), "asked first".into())]);
        // Claude says its turn is over before its last model call is done and its last words are
        // in its conversation (a turn with tools, as dinod's state showed it live): what it said
        // before its last tool isn't the answer, nor is nothing, and the real one isn't dropped.
        fake.turn();
        fake.sessions[at].in_flight = 1;
        fake.answer = "Let me check the sessions.".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert!(state(&mut bot, &mut fake, t0 + SETTLE * 3).is_empty(), "still calling its model");
        assert_eq!(bot.next_due(), None, "nothing to look at again until dinod says so");
        fake.sessions[at].in_flight = 0;
        fake.answer = "".into();
        assert!(state(&mut bot, &mut fake, t0 + SETTLE * 4).is_empty(), "nothing said yet");
        assert_eq!(bot.next_due(), Some(t0 + SETTLE * 5), "looked at again a moment later");
        fake.answer = "claude is done.".into();
        assert!(state(&mut bot, &mut fake, t0 + SETTLE * 5).is_empty());
        // Looked at again a moment later by the bot itself, dinod saying nothing new.
        assert_eq!(bot.next_due(), Some(t0 + SETTLE * 6));
        assert_eq!(bot.on_tick(t0 + SETTLE * 6, &mut fake), [Out::To(ME.into(), "claude is done.".into())]);
        assert_eq!(bot.next_due(), None);
        // What it said changing between two looks: the later, once it holds.
        fake.turn();
        fake.answer = "Checking…".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.answer = "all quiet.".into();
        assert!(bot.on_tick(t0 + SETTLE, &mut fake).is_empty());
        assert_eq!(bot.on_tick(t0 + SETTLE * 2, &mut fake), [Out::To(ME.into(), "all quiet.".into())]);
        // Another number writes: the answer goes there.
        assert!(from(&mut bot, &mut fake, OTHER, "and now?", NOW_MS).is_empty());
        let long = format!("{}\n\n{}", "a".repeat(1000), "b".repeat(1000));
        assert_eq!(fake.answers(&mut bot, &long, t0), [Out::To(OTHER.into(), "a".repeat(1000)), Out::To(OTHER.into(), "b".repeat(1000))]);
        // Two numbers writing: each answer goes to whoever sent what started its turn, as dinod
        // says, not to whoever wrote last.
        let at = fake.receiver_at();
        assert!(from(&mut bot, &mut fake, ME, "first", NOW_MS).is_empty());
        fake.sessions[at].activity = Some("working".into());
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, OTHER, "second", NOW_MS)[0] == Out::To(OTHER.into(), "Queued: claude-9 is working. The receiver gets it once it's ready.".into()));
        fake.turn();
        fake.sessions[at].activity = Some("done".into());
        fake.answer = "to the first".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(ME.into(), "to the first".into())]);
        fake.deliver(at);
        assert_eq!(fake.answers(&mut bot, "to the second", t0), [Out::To(OTHER.into(), "to the second".into())]);
        // dinod gone and back afresh: its turn counts start again, and an answer whose turn has a
        // number answered before is still sent.
        bot.on_down();
        let turns = fake.sessions[at].turns;
        fake.sessions[at].turns = turns - 1;
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "after", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "after the restart", t0), [Out::To(ME.into(), "after the restart".into())], "turn {turns} again");
        // While it works, what's written waits in dinod.
        let at = fake.receiver_at();
        fake.sessions[at].activity = Some("working".into());
        assert_eq!(says(&mut bot, &mut fake, "also check codex"), "Queued: claude-9 is working. The receiver gets it once it's ready.");
        state(&mut bot, &mut fake, t0);
        fake.sessions[at].activity = Some("done".into());
        fake.deliver(at);
        // Its answer is the word that it went in.
        assert_eq!(fake.answers(&mut bot, "codex is idle.", t0), [Out::To(ME.into(), "codex is idle.".into())]);
        // Ended: started again where it was, the conversation kept.
        fake.sessions[at].exited = true;
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "still there?", NOW_MS).is_empty());
        assert_eq!((fake.started, fake.resumed), (1, 1));
        assert_eq!(fake.sent.last().unwrap(), &(r.clone(), "still there?".to_string()));
        // /receiver new: another one, which gets what's written from then on.
        assert!(says(&mut bot, &mut fake, "/receiver new").starts_with("Started a new receiver"));
        assert_eq!(fake.started, 2);
        assert!(from(&mut bot, &mut fake, ME, "hi", NOW_MS).is_empty());
        let (to, _) = fake.sent.last().unwrap();
        assert!(to != &r && fake.sessions.iter().any(|s| &s.id == to && s.receiver));
        // dinod not running.
        fake.down = true;
        assert_eq!(says(&mut bot, &mut fake, "hi"), "Not sent. dino isn't running.");
    }

    /// The next message going in while the receiver's answer settles (dinod types a queued one
    /// once it's ready; or someone writes again) takes nothing from it: each prompt's answer is
    /// read by its own prompt, sent once the next prompt shows it's final, to whoever sent it.
    #[test]
    fn an_answer_isnt_lost_to_the_next_message() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "first", NOW_MS).is_empty());
        let r = fake.receiver_at();
        fake.turn();
        fake.answer = "answer A".into();
        assert!(state(&mut bot, &mut fake, ms(0)).is_empty(), "settling");
        // The next one goes in half a second later, from another number.
        assert!(from(&mut bot, &mut fake, OTHER, "second", NOW_MS).is_empty());
        fake.turn();
        fake.sessions[r].activity = Some("working".into());
        assert_eq!(state(&mut bot, &mut fake, ms(500)), [Out::To(ME.into(), "answer A".into())], "final: another prompt came after it");
        assert!(bot.on_tick(ms(2000), &mut fake).is_empty());
        fake.sessions[r].activity = Some("done".into());
        fake.answer = "answer B".into();
        assert!(state(&mut bot, &mut fake, ms(3000)).is_empty());
        assert_eq!(state(&mut bot, &mut fake, ms(4000)), [Out::To(OTHER.into(), "answer B".into())]);
        assert!(state(&mut bot, &mut fake, ms(5000)).is_empty(), "each once");
        // Both in before the bot looks: both answered, in turn, each to its sender.
        assert!(from(&mut bot, &mut fake, ME, "third", NOW_MS).is_empty());
        fake.turn();
        fake.answer = "answer C".into();
        assert!(from(&mut bot, &mut fake, OTHER, "fourth", NOW_MS).is_empty());
        fake.turn();
        fake.answer = "answer D".into();
        assert_eq!(state(&mut bot, &mut fake, ms(6000)), [Out::To(ME.into(), "answer C".into())]);
        assert_eq!(state(&mut bot, &mut fake, ms(7000)), [Out::To(OTHER.into(), "answer D".into())]);
    }

    /// The bot's own commands start with /: the list, dropping what waits, mute, help.
    #[test]
    fn slash_commands_are_the_bots_own() {
        let mut fake = Fake {
            sessions: vec![
                session("1", "idle-one", "claude", Some("done")),
                session("2", "busy", "codex", Some("working")),
                session("3", "asks", "claude", Some("needs:Run: rm -rf build?")),
                session("4", "zsh", "shell", None),
            ],
            ..Default::default()
        };
        fake.sessions[1].queued = vec![Queued { n: 1, text: "x".into(), from: None, at: 0 }];
        fake.sessions[0].unsent = true;
        let mut bot = Bot::default();
        assert_eq!(
            says(&mut bot, &mut fake, "/status"),
            "asks · needs you: Run: rm -rf build? · app\nbusy · working · app · 1 queued\nidle-one · done · app · unsent text at the Mac\nzsh · idle · app"
        );
        assert_eq!(fake.started, 0, "the bot's own: no receiver");
        assert!(says(&mut bot, &mut fake, "/help").contains("/cancel <name>"));
        assert!(says(&mut bot, &mut fake, "/start x").starts_with("There's no /start x: /help"));
        // /cancel takes a whole name, label or id.
        fake.last = 1;
        assert_eq!(says(&mut bot, &mut fake, "/cancel bus"), "No session \"bus\". Sessions: idle-one, busy, asks, zsh.");
        assert_eq!(says(&mut bot, &mut fake, "/cancel BUSY"), "Dropped the message waiting for busy.");
        assert_eq!(says(&mut bot, &mut fake, "/cancel 2"), "Nothing was waiting for busy.");
        fake.down = true;
        assert_eq!(says(&mut bot, &mut fake, "/status"), "dino isn't running.");
    }

    /// What the receiver queued for another session: whoever last wrote to it hears when it goes
    /// in, or that it won't; nobody hears of what was dropped with /cancel.
    #[test]
    fn what_the_receiver_queued_is_told_when_it_goes_in() {
        let mut fake = Fake { sessions: vec![session("1", "api", "claude", Some("working"))], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "tell api to run the tests", NOW_MS).is_empty());
        let r = fake.sessions[fake.receiver_at()].id.clone();
        // The receiver sends it on (dinod queues it, from the receiver).
        assert!(fake.message("1", "run the tests", &r).unwrap().is_some());
        assert!(fake.answers(&mut bot, "Queued for api: it's working.", t0).len() == 1);
        fake.sessions[0].activity = Some("done".into());
        fake.deliver(0);
        let out = state(&mut bot, &mut fake, t0);
        assert!(out.contains(&Out::To(ME.into(), "Sent to api now (waited 3 min): \"run the tests\"".into())), "{out:?}");
        // A bot started again, not knowing who asked: everyone allowed.
        let mut bot = Bot::default();
        fake.sessions[0].activity = Some("working".into());
        fake.message("1", "and lint", &r).unwrap();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.deliver(0);
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::Ping("Sent to api now (waited 3 min): \"and lint\"".into())]);
        // Dropped with /cancel: not news. Ended with one waiting: told.
        fake.message("1", "dropped", &r).unwrap();
        state(&mut bot, &mut fake, t0);
        assert_eq!(says(&mut bot, &mut fake, "/cancel api"), "Dropped the message waiting for api.");
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.message("1", "never", &r).unwrap();
        state(&mut bot, &mut fake, t0);
        fake.sessions[0].queued.clear();
        fake.sessions[0].exited = true;
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::Ping("api ended, so this wasn't sent: \"never\"".into())]);
        // Queued by someone else (another agent's client, no number): not the bot's to tell.
        fake.sessions[0].exited = false;
        fake.message("1", "x", "someone").unwrap();
        state(&mut bot, &mut fake, t0);
        fake.deliver(0);
        assert!(state(&mut bot, &mut fake, t0).is_empty());
    }

    #[test]
    fn late_messages_are_not_carried_out() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let late = NOW_MS - 11 * 60_000;
        let no = "That arrived 11 minutes after you sent it, so it wasn't carried out. Send it again if you still want it.";
        for t in ["tell claude to push", "/cancel claude", "/receiver new"] {
            assert_eq!(says_at(&mut bot, &mut fake, t, late), no, "{t}");
        }
        assert!(fake.sent.is_empty() && fake.started == 0);
        // Looking is fine.
        assert_eq!(says_at(&mut bot, &mut fake, "/status", late), "No sessions.");
        // Nine minutes is in time.
        assert!(from(&mut bot, &mut fake, ME, "tell claude to push", NOW_MS - 9 * 60_000).is_empty());
        assert_eq!(fake.sent.len(), 1);
        // A caption isn't a message.
        let m = Incoming { from: ME.into(), text: "look".into(), media: Some("image".into()), ..Default::default() };
        assert!(matches!(bot.on_message(&m, NOW_MS, &mut fake).as_slice(), [Out::To(_, t)] if t.contains("text only")));
    }

    #[test]
    fn a_changed_identity_is_told_to_the_other_numbers() {
        let bot = Bot::default();
        let out = bot.on_identity_changed("+4799999999");
        assert!(matches!(out.as_slice(), [Out::Others(but, t)] if but == "+4799999999" && t.contains("dino whatsapp allow +4799999999")), "{out:?}");
    }

    #[test]
    fn pings_only_when_a_session_starts_waiting_on_you_at_most_once_a_minute() {
        let mut fake =
            Fake { sessions: vec![session("1", "claude", "claude", Some("working")), session("2", "asks", "claude", Some("needs:Bash")), session("3", "zsh", "shell", None)], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // How things are at the start: nothing to say.
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert!(state(&mut bot, &mut fake, t0).is_empty(), "nor when nothing changed");
        // A shell's command ending isn't news.
        fake.sessions[2].output_ms_ago = Some(100);
        state(&mut bot, &mut fake, t0);
        fake.sessions[2].output_ms_ago = Some(60_000);
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        // Nor an agent drawing its screen before its first turn, gone quiet.
        fake.sessions.push(session("4", "starting", "codex", None));
        fake.sessions[3].output_ms_ago = Some(100);
        state(&mut bot, &mut fake, t0);
        fake.sessions[3].output_ms_ago = Some(60_000);
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.sessions.pop();

        // A turn ending isn't news (one a session a turn was too many), nor one too short to be
        // seen working.
        fake.sessions[0].activity = Some("done".into());
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.sessions[0].turns += 1;
        assert!(state(&mut bot, &mut fake, at(1)).is_empty());
        // Starting to wait on you: one ping, once.
        fake.sessions[0].activity = Some("needs:Run: ls?".into());
        assert_eq!(state(&mut bot, &mut fake, at(2)), [Out::Ping("claude · needs you: Run: ls? · app\n\nlatest of claude".into())]);
        assert!(state(&mut bot, &mut fake, at(3)).is_empty(), "once");
        // Again within the minute: held, and sent when it's up if it's still waiting, as it is then.
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(10));
        fake.sessions[0].activity = Some("needs:Run: rm?".into());
        assert!(state(&mut bot, &mut fake, at(20)).is_empty());
        assert_eq!(bot.next_due(), Some(at(2) + PING_GAP));
        assert!(bot.on_tick(at(59), &mut fake).is_empty());
        assert_eq!(bot.on_tick(at(62), &mut fake), [Out::Ping("claude · needs you: Run: rm? · app\n\nlatest of claude".into())]);
        assert_eq!(bot.next_due(), None);
        // One held back that was answered at the Mac by then isn't sent.
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(63));
        fake.sessions[0].activity = Some("needs:Bash".into());
        assert!(state(&mut bot, &mut fake, at(64)).is_empty());
        fake.sessions[0].activity = Some("done".into());
        assert!(state(&mut bot, &mut fake, at(65)).is_empty());
        assert!(bot.on_tick(at(130), &mut fake).is_empty());
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(202));

        // Muted: nothing, nothing saved up for after; the receiver still answers.
        assert!(says(&mut bot, &mut fake, "/mute").starts_with("Muted"));
        fake.sessions[1].activity = Some("working".into());
        state(&mut bot, &mut fake, at(200));
        fake.sessions[1].activity = Some("needs:Bash".into());
        assert!(state(&mut bot, &mut fake, at(300)).is_empty());
        assert!(from(&mut bot, &mut fake, ME, "hi", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "hello", at(300)), [Out::To(ME.into(), "hello".into())]);
        assert!(says(&mut bot, &mut fake, "/unmute").starts_with("Unmuted"));
        assert!(bot.on_tick(at(400), &mut fake).is_empty());
        fake.sessions[1].activity = Some("working".into());
        state(&mut bot, &mut fake, at(400));
        fake.sessions[1].activity = Some("needs:Bash".into());
        assert_eq!(state(&mut bot, &mut fake, at(401)), [Out::Ping("asks · needs you: Bash · app\n\nlatest of asks".into())]);
        // The receiver's own turns are its answers, not pings; its asking for something is.
        assert_eq!(fake.answers(&mut bot, "again", at(500)), [Out::To(ME.into(), "again".into())]);
        let r = fake.receiver_at();
        fake.sessions[r].activity = Some("needs:Bash".into());
        assert!(matches!(state(&mut bot, &mut fake, at(600)).as_slice(), [Out::Ping(t)] if t.starts_with("whatsapp · needs you")));

        // dinod gone and back: how things are then is the start again.
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(700));
        bot.on_down();
        fake.sessions[0].activity = Some("needs:Bash".into());
        assert!(state(&mut bot, &mut fake, at(800)).is_empty());
        assert!(state(&mut bot, &mut fake, at(801)).is_empty());
    }

    /// A receiver whose answers the bot hasn't kept a place for (dino updated to this, its file
    /// gone): the first message to it gets its own answer, not every one before it again.
    #[test]
    fn an_old_receiver_isnt_answered_again() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        fake.receiver(false).unwrap();
        for (q, a) in [("old1", "answer 1"), ("old2", "answer 2"), ("old3", "answer 3")] {
            fake.sent.push((fake.sessions[0].id.clone(), q.into()));
            fake.turn();
            fake.answer = a.into();
        }
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "new", NOW_MS).is_empty());
        // Even with its words kept otherwise in its conversation than they were typed.
        fake.sent.last_mut().unwrap().1 = "new, as Claude keeps it".into();
        assert_eq!(fake.answers(&mut bot, "the new answer", t0), [Out::To(ME.into(), "the new answer".into())]);
    }

    /// A bot started again while the receiver works (dino updated in place) answers that turn,
    /// though it didn't type it in itself; and the one dinod had queued after it.
    #[test]
    fn a_bot_started_again_mid_turn_answers_it() {
        // (a) The bot before typed in "Q"; the receiver works on it.
        let mut fake = Fake::default();
        fake.receiver(false).unwrap();
        fake.sent.push(("r1".into(), "Q".into()));
        fake.turn();
        fake.sessions[0].messaged_from = Some(ME.into());
        fake.sessions[0].activity = Some("working".into());
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.sessions[0].activity = Some("done".into());
        fake.answer = "answer Q".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(ME.into(), "answer Q".into())]);

        // (b) It works on Q0; Q1, from another number, waits in dinod.
        let mut fake = Fake::default();
        fake.receiver(false).unwrap();
        fake.sent.push(("r1".into(), "Q0".into()));
        fake.turn();
        fake.sessions[0].messaged_from = Some(ME.into());
        fake.sessions[0].activity = Some("working".into());
        fake.last = 1;
        fake.sessions[0].queued = vec![Queued { n: 1, text: "Q1".into(), from: Some(OTHER.into()), at: (NOW_MS - 1000) as u64 }];
        let mut bot = Bot::default();
        state(&mut bot, &mut fake, t0);
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.sessions[0].activity = Some("done".into());
        fake.answer = "answer Q0".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        // dinod types Q1 in at once.
        fake.deliver(0);
        fake.turn();
        fake.sessions[0].activity = Some("working".into());
        assert_eq!(state(&mut bot, &mut fake, t0 + Duration::from_millis(300)), [Out::To(ME.into(), "answer Q0".into())]);
        fake.sessions[0].activity = Some("done".into());
        fake.answer = "answer Q1".into();
        assert!(state(&mut bot, &mut fake, t0 + SETTLE).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE * 2), [Out::To(OTHER.into(), "answer Q1".into())]);
    }

    /// Who wrote what's still to be answered outlives the bot (kept privately in its folder): each
    /// answer still goes to its sender after a restart.
    #[test]
    fn who_wrote_what_outlives_the_bot() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dino-wa-asked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut fake = Fake::default();
        let t0 = Instant::now();
        let mut bot = Bot::in_dir(&dir);
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "mine", NOW_MS).is_empty());
        state(&mut bot, &mut fake, t0);
        fake.turn();
        fake.answer = "for you".into();
        assert!(from(&mut bot, &mut fake, OTHER, "theirs", NOW_MS).is_empty());
        fake.turn();
        fake.answer = "for them".into();
        assert_eq!(std::fs::metadata(dir.join("asked")).unwrap().permissions().mode() & 0o777, 0o600);
        // Started again before either is answered.
        let mut bot = Bot::in_dir(&dir);
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::To(ME.into(), "for you".into())]);
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(OTHER.into(), "for them".into())]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A conversation dinod can't read just now isn't taken as one with no prompts: once it can,
    /// only what's new is answered.
    #[test]
    fn an_unreadable_conversation_isnt_taken_as_empty() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        fake.receiver(false).unwrap();
        for (q, a) in [("old1", "answer 1"), ("old2", "answer 2"), ("old3", "answer 3")] {
            fake.sent.push(("r1".into(), q.into()));
            fake.turn();
            fake.answer = a.into();
        }
        state(&mut bot, &mut fake, t0);
        fake.unreadable = true;
        assert!(from(&mut bot, &mut fake, ME, "new", NOW_MS).is_empty());
        fake.turn();
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, t0);
        fake.sessions[0].activity = Some("done".into());
        fake.answer = "the new answer".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.unreadable = false;
        assert!(state(&mut bot, &mut fake, t0 + SETTLE).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE * 2), [Out::To(ME.into(), "the new answer".into())]);
    }

    /// The same words from two numbers: each gets the answer to its own.
    #[test]
    fn the_same_words_from_two_numbers_are_each_answered_to_their_sender() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "status?", NOW_MS).is_empty());
        state(&mut bot, &mut fake, t0);
        fake.turn();
        fake.answer = "for you".into();
        assert!(from(&mut bot, &mut fake, OTHER, "status?", NOW_MS).is_empty());
        fake.turn();
        fake.answer = "for the other".into();
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::To(ME.into(), "for you".into())]);
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(OTHER.into(), "for the other".into())]);
    }

    /// The receiver in a new conversation (`/clear`): its answers go on from there, its places
    /// being another file's; what was typed into it is answered.
    #[test]
    fn a_new_conversation_is_answered_from_its_own_start() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        for q in ["one", "two", "three"] {
            assert!(from(&mut bot, &mut fake, ME, q, NOW_MS).is_empty());
            assert_eq!(fake.answers(&mut bot, &format!("to {q}"), t0).len(), 1);
        }
        let r = fake.receiver_at();
        fake.sessions[r].conversation = Some("after-clear".into());
        (fake.prompts, fake.said, fake.asked, fake.answer) = (0, vec![], vec![], String::new());
        assert!(from(&mut bot, &mut fake, ME, "fresh", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "fresh answer", t0), [Out::To(ME.into(), "fresh answer".into())]);
    }

    /// A turn whose prompt never shows in its conversation as one (dino reads text starting with
    /// `<` as Claude Code's own) isn't looked for forever.
    #[test]
    fn a_prompt_that_never_shows_is_given_up_on() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "hi", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "hello", t0).len(), 1);
        let r = fake.receiver_at();
        fake.sessions[r].turns += 1;
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(bot.next_due(), Some(t0 + SETTLE));
        assert!(bot.on_tick(t0 + SETTLE, &mut fake).is_empty());
        assert!(bot.on_tick(t0 + GIVE_UP + SETTLE, &mut fake).is_empty());
        assert_eq!(bot.next_due(), None, "given up");
        // The next prompt that shows is answered.
        assert!(from(&mut bot, &mut fake, ME, "again", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "hello again", t0), [Out::To(ME.into(), "hello again".into())]);
    }

    /// Several text blocks of one message are one prompt, not one each.
    #[test]
    fn one_message_in_several_blocks_is_one_prompt() {
        let t = |role: &str, text: &str, at: u64| dino_core::history::Turn { role: role.into(), text: text.into(), at: Some(at) };
        let turns = [t("user", "look at this", 10), t("user", "and this", 10), t("assistant", "looked", 20), t("user", "next", 30)];
        assert_eq!(reply_in(&turns, None), Some(Reply { prompt: 10, text: "looked".into(), next: true, asked: "look at this\n\nand this".into() }));
        assert_eq!(reply_in(&turns, Some(10)).map(|r| (r.prompt, r.next)), Some((30, false)));
    }

    /// A bot started again (an update, a restart) mid-turn answers that turn: where the
    /// receiver's answers had got to outlives it.
    #[test]
    fn a_bot_started_again_goes_on_where_its_answers_had_got_to() {
        let dir = std::env::temp_dir().join(format!("dino-wa-answered-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut fake = Fake::default();
        let t0 = Instant::now();
        let mut bot = Bot::in_dir(&dir);
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "first", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "one", t0), [Out::To(ME.into(), "one".into())]);
        // Restarted while it works on the next.
        assert!(from(&mut bot, &mut fake, ME, "second", NOW_MS).is_empty());
        let r = fake.receiver_at();
        fake.turn();
        fake.sessions[r].activity = Some("working".into());
        let mut bot = Bot::in_dir(&dir);
        state(&mut bot, &mut fake, t0);
        state(&mut bot, &mut fake, t0);
        fake.sessions[r].activity = Some("done".into());
        fake.answer = "two".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(ME.into(), "two".into())]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A bot that saw the receiver working only once (its first look) still answers what it was
    /// on, and the one dinod had queued after it.
    #[test]
    fn a_bot_that_saw_one_working_state_answers_that_turn() {
        // Its conversation read at that look, or only once the turn is over.
        for unreadable in [false, true] {
            let mut fake = Fake::default();
            fake.receiver(false).unwrap();
            fake.sent.push(("r1".into(), "Q0".into()));
            fake.turn();
            fake.sessions[0].messaged_from = Some(ME.into());
            fake.sessions[0].activity = Some("working".into());
            fake.last = 1;
            fake.sessions[0].queued = vec![Queued { n: 1, text: "Q1".into(), from: Some(OTHER.into()), at: (NOW_MS - 1000) as u64 }];
            fake.unreadable = unreadable;
            let mut bot = Bot::default();
            let t0 = Instant::now();
            assert!(state(&mut bot, &mut fake, t0).is_empty());
            fake.unreadable = false;
            fake.sessions[0].activity = Some("done".into());
            fake.answer = "answer Q0".into();
            assert!(state(&mut bot, &mut fake, t0).is_empty());
            fake.deliver(0);
            fake.turn();
            fake.sessions[0].activity = Some("working".into());
            assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(ME.into(), "answer Q0".into())], "{unreadable}");
            fake.sessions[0].activity = Some("done".into());
            fake.answer = "answer Q1".into();
            assert!(state(&mut bot, &mut fake, t0 + SETTLE).is_empty());
            assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE * 2), [Out::To(OTHER.into(), "answer Q1".into())]);
        }
    }

    /// A bot started with nothing saved, as a message goes in that isn't written to the receiver's
    /// conversation yet: only that message's answer is sent, not the one to the prompt before it.
    #[test]
    fn a_bot_started_as_a_message_goes_in_answers_only_it() {
        let mut fake = Fake::default();
        fake.receiver(false).unwrap();
        for (q, a) in [("old1", "answer 1"), ("old2", "answer 2")] {
            fake.sent.push(("r1".into(), q.into()));
            fake.turn();
            fake.answer = a.into();
        }
        // Typed in by dinod (not this bot); working, its prompt not written yet.
        fake.sent.push(("r1".into(), "new".into()));
        fake.sessions[0].messaged_from = Some(ME.into());
        fake.sessions[0].activity = Some("working".into());
        let mut bot = Bot::default();
        let t0 = Instant::now();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.turn();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.sessions[0].activity = Some("done".into());
        fake.answer = "the new answer".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(ME.into(), "the new answer".into())]);
        assert!(state(&mut bot, &mut fake, t0 + SETTLE * 2).is_empty());

        // Typed in by the bot before (kept in its folder), not written yet: the same.
        let dir = std::env::temp_dir().join(format!("dino-wa-typed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("asked"), serde_json::to_vec(&[("newer", OTHER, NOW_MS - 5000)]).unwrap()).unwrap();
        fake.sent.push(("r1".into(), "newer".into()));
        fake.sessions[0].activity = Some("working".into());
        let mut bot = Bot::in_dir(&dir);
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.turn();
        fake.answer = "the newer answer".into();
        fake.sessions[0].activity = Some("done".into());
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(OTHER.into(), "the newer answer".into())]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A bot that never sees the turn it found going on end (dinod types the next message in at
    /// once): that turn's answer is still sent, then the next's.
    #[test]
    fn a_turn_found_going_on_is_answered_though_the_next_follows_at_once() {
        let mut fake = Fake::default();
        fake.receiver(false).unwrap();
        fake.sent.push(("r1".into(), "Q0".into()));
        fake.turn();
        fake.sessions[0].messaged_from = Some(ME.into());
        fake.sessions[0].activity = Some("working".into());
        fake.last = 1;
        fake.sessions[0].queued = vec![Queued { n: 1, text: "Q1".into(), from: Some(OTHER.into()), at: (NOW_MS - 1000) as u64 }];
        let mut bot = Bot::default();
        let t0 = Instant::now();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.answer = "answer Q0".into();
        fake.deliver(0);
        fake.turn();
        assert!(state(&mut bot, &mut fake, t0).is_empty(), "on Q1 now");
        fake.sessions[0].activity = Some("done".into());
        fake.answer = "answer Q1".into();
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::To(ME.into(), "answer Q0".into())]);
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(OTHER.into(), "answer Q1".into())]);
    }

    /// A bot stopped while it let an answer settle (dinod starting it again on a new build): the
    /// next, which sees the turn already over and no count rise, still sends it; and one that
    /// starts with nothing new to answer waits for nothing.
    #[test]
    fn a_bot_started_again_as_an_answer_settles_sends_it() {
        let dir = std::env::temp_dir().join(format!("dino-wa-settle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut fake = Fake::default();
        let t0 = Instant::now();
        let mut bot = Bot::in_dir(&dir);
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "first", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "one", t0), [Out::To(ME.into(), "one".into())]);
        // A new bot, nothing new: no wait, nothing sent.
        let mut bot = Bot::in_dir(&dir);
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert!(bot.pending.is_none() && bot.turned.is_empty());
        assert!(from(&mut bot, &mut fake, OTHER, "second", NOW_MS).is_empty());
        let r = fake.receiver_at();
        fake.turn();
        fake.sessions[r].activity = Some("working".into());
        state(&mut bot, &mut fake, t0);
        fake.sessions[r].activity = Some("done".into());
        fake.answer = "two".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty(), "settling");
        // Stopped there; the next sees it over.
        let mut bot = Bot::in_dir(&dir);
        assert!(state(&mut bot, &mut fake, t0 + SETTLE).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE * 2), [Out::To(OTHER.into(), "two".into())]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// /mute outlives the bot: one started again (an update, a restart) is still muted, until
    /// /unmute, which outlives it too.
    #[test]
    fn mute_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("dino-wa-mute-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut fake = Fake { sessions: vec![session("1", "claude", "claude", Some("working"))], ..Default::default() };
        let t0 = Instant::now();
        let asks = |bot: &mut Bot, fake: &mut Fake, at: u64| {
            fake.sessions[0].activity = Some("working".into());
            state(bot, fake, t0 + Duration::from_secs(at));
            fake.sessions[0].activity = Some("needs:Bash".into());
            state(bot, fake, t0 + Duration::from_secs(at + 1))
        };
        let mut bot = Bot::in_dir(&dir);
        state(&mut bot, &mut fake, t0);
        assert!(says(&mut bot, &mut fake, "/mute").starts_with("Muted"));
        let mut bot = Bot::in_dir(&dir);
        state(&mut bot, &mut fake, t0);
        assert!(asks(&mut bot, &mut fake, 100).is_empty(), "still muted");
        assert!(says(&mut bot, &mut fake, "/unmute").starts_with("Unmuted"));
        let mut bot = Bot::in_dir(&dir);
        state(&mut bot, &mut fake, t0);
        assert_eq!(asks(&mut bot, &mut fake, 200).len(), 1, "unmuted");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
