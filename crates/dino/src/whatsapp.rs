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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use dino_core::ipc::{Asked, Queued, Request, Response, SessionInfo};
use dino_core::status::{self, Status};
use serde_json::{Value, json};

use crate::client::Control;
use crate::mcp;
use dino_core::whatsapp as wa;

pub const USAGE: &str = "Usage: dino whatsapp [status] | on | off | link | allow <number> | disallow <number> | allowed | unlink | run | tell <text>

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
  tell <text>        for an agent: send the allowed numbers a message, its session's name first.
                     Exits 0 once WhatsApp has taken it, else 1 and says why. At most one a
                     minute and 10 a day for a session, 40 a day in all, 1500 characters each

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
/// A receiver's turn over and saying nothing for this long, or its prompt not in its conversation,
/// said nothing.
const GIVE_UP: Duration = Duration::from_secs(30);
/// Said to whoever wrote a message whose answer can't be found: its prompt never showed, or the
/// receiver was stopped before it said anything to it.
const LOST: &str = "dino couldn't find the answer to one of your messages, so it isn't here. Ask again, or see the whatsapp session in dino.";
/// Said when the receiver has something on its screen only the Mac can answer.
const STUCK_OUT: &str = "What you write waits until that's answered at the Mac. Or send /receiver new for a fresh one that forgets this conversation, then write again.";
/// A question is the user's once it has stood this long: one a hook of theirs answers (a bypass
/// session's permission prompts), or they do at the Mac, isn't.
const STANDS: Duration = Duration::from_secs(10);
/// At most one message about a session this often; one held back goes out when it's up.
const PING_GAP: Duration = Duration::from_secs(60);
/// Characters of an agent's reply in a ping, the end of it.
const REPLY_CHARS: usize = 1500;
/// The receiver's answer goes in messages of up to this many characters, at most this many.
const PART: usize = 1500;
const PARTS: usize = 4;
/// What agents may tell the user (`dino whatsapp tell`): one session at most this often, and this
/// many a day; and all of them together this many a day.
const TELL_GAP: Duration = Duration::from_secs(60);
const TELLS: usize = 10;
const ALL_TELLS: usize = 40;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// One not given to whatspipe this long after it came (it was starting again) isn't sent any more:
/// `tell` gives up after `TELL_WAITS`, whatspipe's own 30 s for a send within it.
const TELL_LATE: Duration = Duration::from_secs(45);
const TELL_WAITS: Duration = Duration::from_secs(90);
/// Sessions `/status` lists.
const LIST_MAX: usize = 40;

pub fn run(args: &[String]) -> anyhow::Result<()> {
    match args.first().map(String::as_str) {
        Some("run") => serve(),
        Some("tell") if args.len() > 1 => tell(&args[1..].join(" ")),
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

/// Where the bot takes what agents tell the user. Only out: nothing reaches a session by it.
fn tell_sock(dir: &Path) -> PathBuf {
    dir.join("tell.sock")
}

/// `dino whatsapp tell`: `text` given to the bot, and whether WhatsApp took it.
fn tell(text: &str) -> anyhow::Result<()> {
    use std::io::Read;
    let mut bot = std::os::unix::net::UnixStream::connect(tell_sock(&dir())).map_err(|_| anyhow::anyhow!("not sent: dino's WhatsApp isn't running (`dino whatsapp` says how it is)"))?;
    let by = std::env::var("DINO_SESSION").unwrap_or_default();
    bot.set_read_timeout(Some(TELL_WAITS))?;
    writeln!(bot, "{}", json!({ "by": by, "text": text }))?;
    let mut said = String::new();
    let _ = bot.read_to_string(&mut said);
    match serde_json::from_str::<Value>(&said) {
        Ok(v) if v["sent"] == true => println!("Sent: WhatsApp has taken it."),
        Ok(v) => anyhow::bail!("not sent: {}", v["why"].as_str().unwrap_or("no reason given")),
        Err(_) => anyhow::bail!("it may not have been sent: dino's WhatsApp ended before it said"),
    }
    Ok(())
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

/// What the bot sends: to one number, to everyone allowed, or to everyone allowed but one; and a
/// part of the receiver's answer to one number, by the `ref` whatspipe says it went (or didn't) by
/// (`Bot::on_sent`, `Bot::on_failed`).
#[derive(Debug, PartialEq)]
pub(crate) enum Out {
    To(String, String),
    Ping(String),
    Others(String, String),
    Part(String, String, String),
}

/// A prompt in the receiver's conversation and what its agent said to it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Reply {
    /// Where the prompt is in its conversation (`Turn::at`): which one it is.
    pub(crate) prompt: u64,
    /// What the prompt says: quoted before what of its answer goes after a later one did.
    pub(crate) asked: String,
    /// The last of what its agent said to it; empty when it said nothing (yet).
    pub(crate) text: String,
    /// Another prompt comes after it: what was said to this one is final.
    pub(crate) next: bool,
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
    /// The prompt of its message `a` (the first at or after `a.at` in the conversation it went
    /// into) and what its agent said to it, whole: the receiver's answer. `None` when there's no
    /// such prompt (yet).
    fn reply(&mut self, s: &SessionInfo, a: &Asked) -> Result<Option<Reply>, Error>;
    /// The receiver `id`'s answer to its message `n` was sent: its `part`, else all of it.
    fn answered(&mut self, id: &str, n: u64, part: Option<u32>) -> Result<(), Error>;
    /// Type `text` into it and submit it, from the user `from`: `None` when it went in now, else
    /// queued in dinod, and why it waits.
    fn message(&mut self, id: &str, text: &str, from: &str) -> Result<Option<(Queued, String)>, Error>;
    /// Drop what's queued for it: how many, and the number of the last queued by then.
    fn cancel(&mut self, id: &str) -> Result<(usize, u64), Error>;
    /// The receiver, started (again) if need be, or a new one: its id.
    fn receiver(&mut self, new: bool) -> Result<String, Error>;
    /// When the first of the user's Claude accounts has room again, as it's said, if none has now.
    fn room(&mut self) -> Option<String>;
}

#[derive(Default)]
pub(crate) struct Bot {
    /// The sessions as last seen, and how each was then: pings are for changes from it.
    sessions: Vec<SessionInfo>,
    seen: HashMap<String, Status>,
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
    /// Pings for questions that still stand, and when they may go: after `STANDS`, and `PING_GAP`
    /// after the one before.
    held: HashMap<String, Instant>,
    /// The receiver, by id, as dinod last said.
    receiver: Option<String>,
    /// Who last wrote to the receiver: what it queued for another session is told to them.
    asker: Option<String>,
    /// The receiver's answers being sent, by its id and message, in order (see `Sending`).
    sending: BTreeMap<(String, u64), Sending>,
    /// Its answers sent or given up on that dinod's state may still list: not sent again.
    finished: HashSet<(String, u64)>,
    /// The receiver's `asked` as last seen, by its id: one gone that it didn't answer, dinod
    /// dropped (another conversation or receiver), said in the log.
    owed: Option<(String, Vec<u64>)>,
    /// Why the receiver's answer waits, as last logged.
    waits: &'static str,
    /// The receiver's turn that's over, its answer not sent yet: what it said at the last look.
    pending: Option<Pending>,
    /// Who keeps this running, said first in `/status`.
    kept: Option<&'static str>,
    /// When whatspipe last said whether a part went; and, while it's being stopped for saying
    /// nothing (`stuck`) and its run hasn't ended, since when (`stopped`).
    heard: Option<Instant>,
    stopping: Option<Instant>,
    /// The receiver's latest message, by its id, that whatspipe said a part of its answer went
    /// for: what of one before it is sent after that says what it answers.
    went: HashMap<String, u64>,
    /// What agents told the user in the last day: which session, and when.
    told: Vec<(String, Instant)>,
}

impl Bot {
    /// A bot keeping what it's told (`muted`) in `dir`, as it was left there.
    pub(crate) fn in_dir(dir: &Path) -> Bot {
        Bot { muted: dir.join("muted").exists(), dir: Some(dir.to_path_buf()), ..Bot::default() }
    }

    fn set_muted(&mut self, on: bool) {
        self.muted = on;
        let Some(mark) = self.dir.as_ref().map(|d| d.join("muted")) else { return };
        let kept = if on { std::fs::write(&mark, "") } else { std::fs::remove_file(&mark).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }) };
        if let Err(e) = kept {
            eprintln!("dino whatsapp: couldn't keep /mute or /unmute for after a restart: {e}");
        }
    }

    /// What the session `by` tells the user, as it's sent; or why it isn't.
    fn tell(&mut self, by: &str, text: &str, now: Instant) -> Result<String, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("there's nothing in it".into());
        }
        if text.chars().count() > PART {
            return Err(format!("it's {} characters, and at most {PART} go", text.chars().count()));
        }
        if self.muted {
            return Err("the user muted messages from WhatsApp (/mute)".into());
        }
        self.told.retain(|(_, t)| now.duration_since(*t) < DAY);
        let own: Vec<Instant> = self.told.iter().filter(|(b, _)| b == by).map(|(_, t)| *t).collect();
        if let Some(ago) = own.last().map(|t| now.duration_since(*t)).filter(|ago| *ago < TELL_GAP) {
            return Err(format!("this session sent one {} s ago, and one a minute goes", ago.as_secs()));
        }
        if own.len() >= TELLS {
            return Err(format!("this session has sent {TELLS} in the last day, the most it may"));
        }
        if self.told.len() >= ALL_TELLS {
            return Err(format!("agents have sent {ALL_TELLS} in the last day, the most they may together"));
        }
        self.told.push((by.into(), now));
        let s = self.sessions.iter().find(|s| s.id == by);
        let named = |t: &Option<String>| t.clone().filter(|t| !t.trim().is_empty());
        let name = s.map_or("An agent on the Mac".into(), |s| named(&s.label).or_else(|| named(&s.title)).unwrap_or_else(|| s.name.clone()));
        Ok(format!("{}: {text}", cut(&name, 60)))
    }

    /// `by`'s last one didn't go: it may try again at once.
    fn untell(&mut self, by: &str) {
        if let Some(i) = self.told.iter().rposition(|(b, _)| b == by) {
            self.told.remove(i);
        }
    }

    /// The answer to a message.
    pub(crate) fn on_message(&mut self, m: &Incoming, now_ms: i64, dino: &mut dyn Dino) -> Vec<Out> {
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
                self.receiver = Some(id.clone());
                self.asker = Some(m.from.clone());
                match dino.message(&id, text, &m.from) {
                    // Its answer is the reply.
                    Ok(None) => vec![],
                    // (As it is now: what it asked a moment ago may be answered.)
                    Ok(Some((_, why))) => match dino.sessions().ok().and_then(|all| all.iter().find(|s| s.id == id).and_then(stuck)) {
                        Some(what) => reply(format!("The receiver can't answer: it's waiting on you at the Mac ({what}). {STUCK_OUT}")),
                        None => reply(format!("Queued: {why}. The receiver gets it once it's ready.")),
                    },
                    Err(Error::Down) => reply("dino isn't running.".into()),
                    Err(Error::Said(why)) if why.starts_with("it may not have arrived") => reply(format!("I{}", &why[1..])),
                    Err(Error::Said(why)) => reply(format!("Not sent: {why}")),
                }
            }
        }
    }

    /// dinod's sessions now: the receiver's answers, pings for others that start waiting on you
    /// (not for their turns ending: one per session per turn was too many), and word of queued
    /// messages that went in.
    pub(crate) fn on_state(&mut self, sessions: Vec<SessionInfo>, now: Instant, now_ms: i64, dino: &mut dyn Dino) -> Vec<Out> {
        let mut out = vec![];
        let first = !self.up;
        self.up = true;
        if let Some(r) = sessions.iter().find(|s| s.receiver) {
            self.receiver = Some(r.id.clone());
        }
        for s in &sessions {
            let now_is = Status::of(s);
            let was = self.seen.insert(s.id.clone(), now_is);
            if self.receiver.as_deref() == Some(s.id.as_str()) {
                self.answer(s, now, &mut out, dino);
            }
            // (The receiver's own limit is the answer to what it was asked, and a menu there closes for
            // the next message.)
            if now_is != Status::NeedsYou || !status::is_agent(s) || (s.receiver && (at_limit(s) || stuck(s).is_none())) {
                self.held.remove(&s.id);
            } else if first {
                continue;
            } else if was.is_some_and(|w| w != Status::NeedsYou) && !self.muted {
                let gap = self.pinged.get(&s.id).map_or(now, |t| *t + PING_GAP);
                self.held.insert(s.id.clone(), gap.max(now + STANDS));
            }
        }
        self.seen.retain(|id, _| sessions.iter().any(|s| &s.id == id));
        self.dropped(&sessions);
        let mut ids: Vec<&String> = self.queued.keys().collect();
        ids.sort();
        for id in ids {
            let (name, waiting) = &self.queued[id];
            let s = sessions.iter().find(|s| &s.id == id);
            let dropped = self.cancelled.get(id).copied().unwrap_or(0);
            for q in waiting.iter().filter(|q| !s.is_some_and(|s| s.queued.iter().any(|o| o.n == q.n))) {
                let sent = !q.given && s.is_some_and(|s| s.queued_sent >= q.n);
                if !sent && !q.given && q.n <= dropped {
                    continue;
                }
                let mine = self.receiver.as_deref() == Some(id.as_str());
                // Sent to the receiver: its answer says so. Sent for the receiver: it said it would be.
                let relayed = self.receiver.is_some() && q.from == self.receiver;
                if sent && (mine || relayed) {
                    continue;
                }
                // From a number, to it; one the receiver relayed (from it), to whoever last wrote to it.
                let to = match q.from.as_deref() {
                    Some(n) if n.starts_with('+') => Some(n.to_string()),
                    Some(r) if self.receiver.as_deref() == Some(r) => self.asker.clone(),
                    _ => continue,
                };
                let text = match s {
                    _ if q.given => format!("{}: {name}'s agent was killed as it got it, or hadn't taken it from its input. dino doesn't send it again.\n\n{}", q.doubt(), q.text),
                    Some(s) if s.queued_sent >= q.n => format!("Sent to {name} now ({}): {}", waited(now_ms, q.at), snippet(&q.text)),
                    // Whole, to be sent again.
                    Some(s) => format!("Not sent, {name}'s agent being gone: it {}.\n\n{}", s.came_back.as_deref().unwrap_or("ended"), q.text),
                    None => format!("Not sent, {name} being gone:\n\n{}", q.text),
                };
                out.push(match to {
                    Some(n) => Out::To(n, text),
                    None => Out::Ping(text),
                });
            }
        }
        self.cancelled.retain(|id, _| sessions.iter().any(|s| &s.id == id));
        self.queued = sessions.iter().filter(|s| !s.queued.is_empty()).map(|s| (s.id.clone(), (shown(s).to_string(), s.queued.clone()))).collect();
        self.sessions = sessions;
        out
    }

    /// dinod went away: when it's back, how things are then is where pings start from.
    pub(crate) fn on_down(&mut self) {
        self.up = false;
        self.held.clear();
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

    /// The receiver's answers, each whole, once, to whoever wrote the message dinod typed in for
    /// it (dinod keeps which, and where its conversation ended then: `SessionInfo::asked`), no
    /// ping about it. Each one's prompt is the first after that place; what was said to it is
    /// final once another prompt or message follows it, or once its turn is over, nothing is out
    /// to its model, and it reads the same `SETTLE` apart: Claude says its turn is over before
    /// its last model call is done and its last words are written. A prompt typed at the Mac
    /// isn't one dinod typed in: its answer stays there.
    fn answer(&mut self, s: &SessionInfo, now: Instant, out: &mut Vec<Out>, dino: &mut dyn Dino) {
        let done = |b: &Self, n: u64| b.finished.contains(&(s.id.clone(), n)) || b.sending.contains_key(&(s.id.clone(), n));
        loop {
            let Some(a) = s.asked.iter().find(|a| !done(self, a.n)).cloned() else {
                self.pending = None;
                return;
            };
            let later = s.asked.iter().find(|b| b.n > a.n).map(|b| b.at);
            let limit = at_limit(s) && later.is_none();
            if !over(s) && !limit && later.is_none() {
                // Still on it: looked at again once dinod says it's over.
                self.pending = None;
                return;
            }
            // Looked at again when it's due (`on_tick`), not at each of dinod's states.
            if later.is_none() && self.pending.as_ref().is_some_and(|p| p.n == a.n && now < p.due()) {
                return;
            }
            // What of an answer before it didn't go goes first, if it goes by its first retry.
            if self.holds(&s.id, a.n, now) {
                if self.waits != HELD {
                    log(&format!("the receiver's answer to message {} waits: {HELD}", a.n));
                    self.waits = HELD;
                }
                self.pending = Some(Pending { n: a.n, text: None, at: now, since: now });
                return;
            }
            // A prompt dino can't find: not looked for past the next message's, nor for longer than
            // `GIVE_UP`. Whoever wrote it is told, not left waiting.
            let r = match dino.reply(s, &a) {
                Err(e) => return self.wait(a.n, None, now, why(&e)),
                Ok(Some(r)) if later.is_some_and(|l| r.prompt >= l) => None,
                Ok(None) if !self.waited(a.n, now) => return self.wait(a.n, None, now, "its prompt isn't in its conversation yet"),
                Ok(r) => r,
            };
            let Some(mut r) = r else {
                log(&format!("the receiver's answer to message {} isn't sent: its prompt isn't in its conversation", a.n));
                out.push(Out::To(a.from.clone(), LOST.into()));
                self.finish(&s.id, a.n, dino);
                continue;
            };
            if !r.next && later.is_none() {
                let pending = self.pending.take().filter(|p| p.n == a.n);
                let since = pending.as_ref().map_or(now, |p| p.since);
                if r.text.is_empty() && now.duration_since(since) < if limit { SETTLE } else { GIVE_UP } {
                    return self.wait(a.n, Some((None, since)), now, "nothing said to its prompt yet");
                }
                if !r.text.is_empty() {
                    match pending {
                        Some(p) if p.text.as_deref() == Some(r.text.as_str()) && now.duration_since(p.at) >= SETTLE => {}
                        Some(p) if p.text.as_deref() == Some(r.text.as_str()) => {
                            self.pending = Some(p);
                            return;
                        }
                        Some(_) => return self.wait(a.n, Some((Some(r.text), since)), now, "what it said changed since the last look"),
                        None => {
                            self.pending = Some(Pending { n: a.n, text: Some(r.text), at: now, since });
                            return;
                        }
                    }
                }
            }
            if limit && !r.next {
                let could = if r.text.is_empty() { "answer" } else { "finish" };
                let said = match dino.room() {
                    Some(at) => format!("The receiver couldn't {could} this: all your Claude accounts are at their limit. The first has room again {at}: send it again then. /status still works."),
                    None => format!("The receiver couldn't {could} this: Claude's usage limit stopped it. Send it again. /status still works."),
                };
                r.text = if r.text.is_empty() { said } else { format!("{}\n\n{said}", r.text) };
            }
            if r.text.is_empty() {
                log(&format!("the receiver said nothing to message {}: no answer sent", a.n));
                out.push(Out::To(a.from.clone(), LOST.into()));
                self.finish(&s.id, a.n, dino);
                continue;
            }
            let parts = parts(&r.text);
            log(&format!("the receiver's answer to message {}: {} characters in {} messages to {}", a.n, r.text.chars().count(), parts.len(), number_end(&a.from)));
            // A bot before this one may have sent some of it.
            let state = (0..parts.len()).map(|i| if a.sent.contains(&(i as u32)) { Went::Sent } else { Went::Owed }).collect();
            let mut sending = Sending { to: a.from.clone(), parts, state, asked: r.asked, ..Sending::default() };
            self.pending = None;
            self.waits = "";
            sending.send(&s.id, a.n, now, out);
            self.sending.insert((s.id.clone(), a.n), sending);
            if self.sending.get(&(s.id.clone(), a.n)).is_some_and(Sending::done) {
                self.finish(&s.id, a.n, dino);
            }
        }
    }

    /// whatspipe sent the part of the receiver's answer `r` names: dinod is told, so a bot started
    /// again doesn't send it again; and once every part has gone, that it's answered.
    pub(crate) fn on_sent(&mut self, r: &str, dino: &mut dyn Dino) {
        let Some((id, n, i)) = part_ref(r) else { return };
        let Some(w) = self.sending.get_mut(&(id.clone(), n)) else { return };
        match w.state.get_mut(i) {
            Some(p) if *p != Went::Sent => *p = Went::Sent,
            _ => return,
        }
        let went = self.went.entry(id.clone()).or_default();
        *went = (*went).max(n);
        if let Err(e) = dino.answered(&id, n, Some(i as u32)) {
            log(&format!("couldn't tell dino part {} of message {n}'s answer was sent: {}", i + 1, why(&e)));
        }
        if w.done() {
            self.finish(&id, n, dino);
        }
    }

    /// Whether the receiver `id`'s answer to message `n` waits for what of one before it didn't
    /// go: until that goes or is first tried again (`RETRY`), not longer.
    fn holds(&self, id: &str, n: u64, now: Instant) -> bool {
        self.sending.iter().any(|((i, m), w)| i == id && *m < n && !w.done() && w.failed.is_some_and(|f| now < f + RETRY[0]))
    }

    /// whatspipe didn't send the part of the receiver's answer `r` names (`why`): what of it hasn't
    /// gone is sent again after `RETRY`, then given up on (still owed: sent when whatspipe is
    /// connected again, or a bot started again sends it). One that sending again can't mend (the
    /// number not allowed, or not one; nothing to send) is given up on for good.
    pub(crate) fn on_failed(&mut self, r: &str, why: &str, now: Instant, dino: &mut dyn Dino) {
        let Some((id, n, i)) = part_ref(r) else { return };
        let Some(w) = self.sending.get_mut(&(id.clone(), n)) else { return };
        match w.state.get_mut(i) {
            Some(p) if *p != Went::Sent => *p = Went::Owed,
            _ => return,
        }
        if hopeless(why) {
            log(&format!("the receiver's answer to message {n} can't be sent ({why}): given up"));
            return self.finish(&id, n, dino);
        }
        if w.again.is_some() || w.tries > RETRY.len() {
            return;
        }
        w.tries += 1;
        w.failed.get_or_insert(now);
        match RETRY.get(w.tries - 1) {
            Some(after) => {
                w.again = Some(now + *after);
                log(&format!("part {} of the receiver's answer to message {n} wasn't sent ({why}): tried again in {}s", i + 1, after.as_secs()));
            }
            None => {
                log(&format!("the receiver's answer to message {n} isn't sent ({why}) after {} tries: it's still owed, and sent when whatspipe is connected again or the bot starts again", w.tries))
            }
        }
    }

    /// whatspipe is connected (again): what of the receiver's answers didn't go is sent now, not
    /// at its next retry, and tried again after each of `RETRY` from here if it fails again.
    pub(crate) fn on_ready(&mut self, now: Instant) -> Vec<Out> {
        let mut out = vec![];
        self.resend(now, &mut out, |w| w.again.is_some() || w.tries > RETRY.len(), true);
        out
    }

    /// What of the receiver's answers `which` takes didn't go, sent again, the earliest first (its
    /// tries counted from none if `afresh`); one a later answer went before says what it answers.
    fn resend(&mut self, now: Instant, out: &mut Vec<Out>, which: impl Fn(&Sending) -> bool, afresh: bool) {
        for ((id, n), w) in self.sending.iter_mut().filter(|(_, w)| which(w)) {
            w.late |= self.went.get(id).is_some_and(|m| m > n);
            w.again = None;
            if afresh {
                w.tries = 0;
            }
            w.send(id, *n, now, out);
        }
    }

    /// Every part of the receiver's answers given to whatspipe and not said to have gone, as not
    /// sent (`why`): its run ended.
    pub(crate) fn on_failed_all(&mut self, why: &str, now: Instant, dino: &mut dyn Dino) {
        self.stopping = None;
        let written = self.sending.iter().flat_map(|((id, n), w)| w.state.iter().enumerate().filter(|(_, p)| matches!(p, Went::Written(_))).map(move |(i, _)| format!("{id}/{n}/{i}")));
        for r in written.collect::<Vec<_>>() {
            self.on_failed(&r, why, now, dino);
        }
    }

    /// The answer to the receiver `id`'s message `n` sent, or given up on: dinod is told.
    fn finish(&mut self, id: &str, n: u64, dino: &mut dyn Dino) {
        if self.pending.as_ref().is_some_and(|p| p.n == n) {
            (self.pending, self.waits) = (None, "");
        }
        self.sending.remove(&(id.to_string(), n));
        self.finished.insert((id.to_string(), n));
        if let Err(e) = dino.answered(id, n, None) {
            log(&format!("couldn't tell dino message {n}'s answer was sent: {}", why(&e)));
        }
    }

    /// What dinod no longer lists of the receiver's `asked` and wasn't answered here: logged, so
    /// an answer that never came is seen in one place.
    fn dropped(&mut self, sessions: &[SessionInfo]) {
        if let Some((id, owed)) = self.owed.take() {
            let now = sessions.iter().find(|s| s.id == id).map_or(&[][..], |s| &s.asked[..]);
            for n in owed.into_iter().filter(|n| !now.iter().any(|a| a.n == *n)) {
                self.sending.remove(&(id.clone(), n));
                if !self.finished.remove(&(id.clone(), n)) {
                    log(&format!("the receiver's answer to message {n} isn't sent: dino dropped it (the receiver is in another conversation, or another receiver)"));
                }
            }
        }
        let r = self.receiver.as_ref().and_then(|r| sessions.iter().find(|s| &s.id == r));
        self.owed = r.map(|r| (r.id.clone(), r.asked.iter().map(|a| a.n).collect()));
    }

    /// Whether the receiver's answer to message `n` has waited `GIVE_UP` with nothing to read.
    fn waited(&self, n: u64, now: Instant) -> bool {
        self.pending.as_ref().is_some_and(|p| p.n == n && now.duration_since(p.since) >= GIVE_UP)
    }

    /// The receiver's answer to message `n` waits, `why` (logged once for each reason in a row),
    /// and is looked at again in `SETTLE`: what it said then, and since when.
    fn wait(&mut self, n: u64, said: Option<(Option<String>, Instant)>, now: Instant, why: &'static str) {
        if self.waits != why {
            log(&format!("the receiver's answer to message {n} waits: {why}"));
            self.waits = why;
        }
        let (text, since) = said.unwrap_or_else(|| (None, self.pending.as_ref().filter(|p| p.n == n).map_or(now, |p| p.since)));
        self.pending = Some(Pending { n, text, at: now, since });
    }

    /// Held pings that are due: about the session as it is now.
    pub(crate) fn on_tick(&mut self, now: Instant, dino: &mut dyn Dino) -> Vec<Out> {
        let due: Vec<String> = self.held.iter().filter(|(_, t)| **t <= now).map(|(id, _)| id.clone()).collect();
        let mut out = vec![];
        // Parts of the receiver's answers not sent, tried again.
        self.resend(now, &mut out, |w| w.again.is_some_and(|t| t <= now), false);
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
            let stuck = if s.receiver { format!("\n\nIt can't answer you. {STUCK_OUT}") } else { String::new() };
            out.push(Out::Ping(format!("{}{stuck}", about(&s, dino))));
            self.pinged.insert(id, now);
        }
        out
    }

    /// When the next held ping may go.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        let stuck = match self.stopping {
            Some(since) => Some(since + ENDS),
            None => self.waiting_since().map(|t| t + STUCK),
        };
        self.held.values().copied().chain(self.pending.as_ref().map(Pending::due)).chain(self.sending.values().filter_map(|w| w.again)).chain(stuck).min()
    }

    /// whatspipe answered for a part of the receiver's answers (`sent` or `error`): it isn't stuck.
    pub(crate) fn heard(&mut self, now: Instant) {
        self.heard = Some(now);
    }

    /// Since when whatspipe has said nothing of the parts given to it: since the oldest of them
    /// went to it, or it last said something of one, whichever is later.
    fn waiting_since(&self) -> Option<Instant> {
        let oldest = self.sending.values().flat_map(|w| &w.state).filter_map(|p| if let Went::Written(at) = p { Some(*at) } else { None }).min()?;
        Some(self.heard.map_or(oldest, |h| h.max(oldest)))
    }

    /// Whether whatspipe is stuck: it has said nothing of the parts given to it for `STUCK` (each
    /// send of its gives up in 30 s). Said once, and logged: it's to be stopped, so its run ends
    /// and what it didn't say went is sent again when it's ready again (`on_failed_all`,
    /// `on_ready`).
    pub(crate) fn stuck(&mut self, now: Instant) -> bool {
        if self.stopping.is_some() || self.waiting_since().is_none_or(|t| now < t + STUCK) {
            return false;
        }
        log(&format!("whatspipe hasn't said for {}s whether the receiver's answers went: it's stopped and started again, and what didn't go is sent again", STUCK.as_secs()));
        self.stopping = Some(now);
        true
    }

    /// whatspipe, stuck, has ended (`stop`): its run ends with its output, else `ENDS` from now.
    pub(crate) fn stopped(&mut self, now: Instant) {
        if self.stopping.is_some() {
            self.stopping = Some(now);
        }
    }

    /// Whether the run of a whatspipe stopped for being stuck is over though its output hasn't
    /// ended (something else holds it open): its process is gone, so nothing more comes from it.
    pub(crate) fn run_over(&self, now: Instant) -> bool {
        self.stopping.is_some_and(|since| now >= since + ENDS)
    }
}

/// Whether a session's turn is over: done or idle, or waiting on its subagents, nothing out to its
/// model, and dino not about to have it go on with that turn (its own message, numbered 0).
fn over(s: &SessionInfo) -> bool {
    let waits = s.activity.as_deref().is_some_and(|a| a.starts_with("waiting:"));
    (waits || matches!(Status::of(s), Status::Done | Status::Idle)) && s.in_flight == 0 && s.queued.first().is_none_or(|q| q.n > 0)
}

/// Whether a session's turn ended at the usage limit of every account there is for it: its last call
/// was refused for it, and nothing's on its way (Claude may have opened its menu about that).
fn at_limit(s: &SessionInfo) -> bool {
    let ended = matches!(Status::of(s), Status::Done | Status::Idle) || status::needs(s).is_some();
    ended && s.in_flight == 0 && s.error.as_deref().is_some_and(|e| e.starts_with("429"))
}

/// What the receiver waits on that only the Mac can answer: a question, not a menu, which dinod
/// closes for the next message.
fn stuck(s: &SessionInfo) -> Option<String> {
    status::needs(s).filter(|what| *what != "A menu is open in Claude").map(String::from)
}

/// A part of the receiver's answer not sent is tried again after each of these, then given up on.
const RETRY: [Duration; 3] = [Duration::from_secs(30), Duration::from_secs(120), Duration::from_secs(600)];

/// whatspipe saying nothing this long of a part given to it is stuck (see `Bot::stuck`).
const STUCK: Duration = Duration::from_secs(120);

/// How long after a stuck whatspipe has ended its run waits for its output to end.
const ENDS: Duration = Duration::from_secs(5);

/// Why the receiver's answer waits while one before it hasn't all gone.
const HELD: &str = "what of the answer before it didn't go is tried again first";

/// Where a part of the receiver's answer is: to send (not yet, or whatspipe said it didn't go or
/// stopped before saying), given to this whatspipe run and not said to have gone yet (not sent
/// again: it may yet go), or gone.
#[derive(Clone, Copy, PartialEq)]
enum Went {
    Owed,
    /// When.
    Written(Instant),
    Sent,
}

/// The receiver's answer being sent: to whom, its parts, where each is (`Went`), and what
/// was asked; how often sending what hasn't failed, when it first did, and when that's tried
/// again; and whether a later answer went before what of it hadn't.
#[derive(Default)]
struct Sending {
    to: String,
    parts: Vec<String>,
    state: Vec<Went>,
    asked: String,
    tries: usize,
    failed: Option<Instant>,
    again: Option<Instant>,
    late: bool,
}

impl Sending {
    /// What of the receiver `id`'s answer to message `n` is to send, sent; after a later answer,
    /// with what it answers.
    fn send(&mut self, id: &str, n: u64, now: Instant, out: &mut Vec<Out>) {
        for (i, (part, p)) in self.parts.iter().zip(&mut self.state).enumerate().filter(|(_, (_, p))| **p == Went::Owed) {
            let text = if self.late { format!("Late, to {}:\n{part}", snippet(&self.asked)) } else { part.clone() };
            out.push(Out::Part(self.to.clone(), text, format!("{id}/{n}/{i}")));
            *p = Went::Written(now);
        }
    }

    /// Every part has gone.
    fn done(&self) -> bool {
        self.state.iter().all(|p| *p == Went::Sent)
    }
}

/// whatspipe's errors that sending again can't mend: the number not allowed, or not one in
/// international form; nothing to send.
fn hopeless(why: &str) -> bool {
    why.ends_with("isn't on the allowlist") || why == "no text" || why.contains("isn't a phone number") || why.contains("in international form")
}

/// The receiver's id, message and part a part's `ref` names.
fn part_ref(r: &str) -> Option<(String, u64, usize)> {
    let mut it = r.rsplitn(3, '/');
    let (i, n, id) = (it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?);
    Some((id.to_string(), n, i))
}

/// The receiver's answer not sent yet (see `Bot::answer`).
struct Pending {
    /// Which of the receiver's `asked` it answers.
    n: u64,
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
    #[cfg(test)]
    tests::LOGGED.with(|l| l.borrow_mut().push(what.to_string()));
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
    mcp::pick(sessions, key).map_err(|many| {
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

    fn reply(&mut self, s: &SessionInfo, a: &Asked) -> Result<Option<Reply>, Error> {
        Ok(self.conversation(s, a.conversation.as_deref())?.and_then(|turns| reply_in(&turns, a.at)))
    }

    fn answered(&mut self, id: &str, n: u64, part: Option<u32>) -> Result<(), Error> {
        match self.ask(&Request::Answered { id: id.into(), n, part })? {
            Response::Ok => Ok(()),
            _ => Err(unexpected()),
        }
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
            Response::Created { id, .. } => Ok(id),
            _ => Err(unexpected()),
        }
    }

    fn room(&mut self) -> Option<String> {
        let status = Request::ClaudeAccounts { action: "status".into(), account: None, value: None, order: vec![] };
        let Ok(Response::ClaudeAccounts { accounts }) = self.ask(&status) else { return None };
        let able: Vec<_> = accounts.accounts.iter().filter(|a| !a.signed_out && !a.turned_off).collect();
        // (Out of the receiver's one model is out for it: another with room would have answered.)
        if able.iter().any(|a| !a.spent && a.model_limit.is_none()) {
            return None;
        }
        able.iter().filter_map(|a| a.resets_at).min().map(crate::automations::when)
    }
}

impl Dinod {
    /// Its agent's latest reply, from its conversation, when dinod can read it on this Mac.
    fn said(&mut self, s: &SessionInfo) -> Option<String> {
        let agent = s.agent().to_string();
        let conversation = s.conversation.clone().filter(|c| !c.is_empty() && s.host.is_none())?;
        let Ok(Response::Conversation { page }) = self.ask(&Request::Conversation { agent, session_id: conversation, before: None }) else { return None };
        page.turns.iter().rev().find(|t| t.role == "assistant" && !t.text.trim().is_empty()).map(|t| t.text.trim().to_string())
    }

    /// The latest part of its conversation `id` (else the one it's on), Claude's each turn with
    /// where it is in the file. `None` when dinod has none to read: not written yet, or its file
    /// couldn't be read.
    fn conversation(&mut self, s: &SessionInfo, id: Option<&str>) -> Result<Option<Vec<dino_core::history::Turn>>, Error> {
        let agent = s.agent().to_string();
        let Some(conversation) = id.map(str::to_string).or_else(|| s.conversation.clone()).filter(|c| !c.is_empty() && s.host.is_none()) else { return Ok(None) };
        match self.ask(&Request::Conversation { agent, session_id: conversation, before: None }) {
            Ok(Response::Conversation { page }) => Ok(Some(page.turns)),
            Err(Error::Said(why)) if why.starts_with("no transcript") => Ok(None),
            Err(e) => Err(e),
            Ok(_) => Err(unexpected()),
        }
    }
}

/// The first prompt at or after byte `from` and the last of what was said to it, before the next
/// prompt, or before a subagent's report had it say more. Several text blocks of one message (one line of its file, one `at`) are one prompt.
fn reply_in(turns: &[dino_core::history::Turn], from: u64) -> Option<Reply> {
    let k = turns.iter().position(|t| t.role == "user" && t.at.is_some_and(|at| at >= from))?;
    let at = turns[k].at?;
    let speaks = |t: &dino_core::history::Turn| t.role == "assistant" && !t.text.trim().is_empty();
    let answered = turns[k..].iter().position(speaks);
    let ends = |i: usize, t: &dino_core::history::Turn| t.role == "user" && t.at.is_some_and(|other| other != at) || t.reported && answered.is_some_and(|a| a < i);
    let to = turns[k..].iter().enumerate().position(|(i, t)| ends(i, t)).map(|i| k + i);
    let said = &turns[k..to.unwrap_or(turns.len())];
    let text = said.iter().rev().find(|t| speaks(t)).map_or(String::new(), |t| t.text.trim().to_string());
    Some(Reply { prompt: at, asked: turns[k].text.trim().to_string(), text, next: to.is_some() })
}

// ---- Running it. ----

enum Event {
    /// A line whatspipe wrote, from its `n`th run.
    Line(u64, String),
    /// Its `n`th run's output ended.
    Ended(u64),
    State(Vec<SessionInfo>),
    Down,
    Tell(Tell),
}

/// What the session `by` tells the user, and its `dino whatsapp tell`, waiting to hear.
struct Tell {
    by: String,
    text: String,
    from: std::os::unix::net::UnixStream,
    at: Instant,
}

impl Tell {
    /// It's told whether it went, or why not.
    fn hear(mut self, went: Result<(), &str>) {
        if let Err(why) = went {
            log(&format!("not told for session {:?}: {why}", self.by));
        }
        let _ = writeln!(self.from, "{}", went.map_or_else(|why| json!({ "sent": false, "why": why }), |()| json!({ "sent": true })));
    }
}

/// What agents tell the user, from `tell_sock`. Only this bot is there to listen (`only_one`).
fn listen(dir: &Path, tx: mpsc::Sender<Event>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = tell_sock(dir);
    if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e);
    }
    let sock = std::os::unix::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    std::thread::spawn(move || {
        for from in sock.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                use std::io::Read;
                let _ = from.set_read_timeout(Some(Duration::from_secs(5)));
                let mut line = String::new();
                let read = BufReader::new((&from).take(64 * 1024)).read_line(&mut line);
                let Some(v) = read.ok().and_then(|_| serde_json::from_str::<Value>(&line).ok()) else { return };
                let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
                let _ = tx.send(Event::Tell(Tell { by: s("by"), text: s("text"), from, at: Instant::now() }));
            });
        }
    });
    Ok(())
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
    if let Err(e) = listen(&dir, tx.clone()) {
        eprintln!("dino whatsapp: agents can't use `dino whatsapp tell`: {e}");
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
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let mut stdin: Box<dyn Write> = Box::new(stdin);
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
        // Given to whatspipe, by number, and not said to have gone or not: to how many numbers
        // still, and whether it went to any.
        let mut telling: HashMap<u64, (Tell, usize, bool)> = HashMap::new();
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
                Some(Event::Tell(t)) if t.at.elapsed() > TELL_LATE => {
                    t.hear(Err("WhatsApp wasn't connected"));
                    vec![]
                }
                Some(Event::Tell(t)) => {
                    match bot.tell(&t.by, &t.text, now) {
                        Err(why) => t.hear(Err(&why)),
                        Ok(text) => {
                            let to = allowed(&whatspipe, &dir);
                            sent += 1;
                            for (i, to) in to.iter().enumerate() {
                                log(&format!("told {} for session {:?}: {} characters", number_end(to), t.by, text.chars().count()));
                                let _ = writeln!(stdin, "{}", json!({ "type": "send", "to": to, "text": text, "ref": format!("tell-{sent}-{i}") }));
                            }
                            if to.is_empty() {
                                bot.untell(&t.by);
                                t.hear(Err("no number is allowed"));
                            } else {
                                telling.insert(sent, (t, to.len(), false));
                            }
                        }
                    }
                    vec![]
                }
                Some(Event::Ended(n)) if n == run => {
                    // What it hadn't said went by then never will.
                    bot.on_failed_all("whatspipe stopped", now, &mut dino);
                    break;
                }
                Some(Event::Line(n, line)) if n == run => match serde_json::from_str::<Value>(&line) {
                    Err(_) => {
                        eprintln!("dino whatsapp: whatspipe said something that isn't JSON: {line}");
                        vec![]
                    }
                    Ok(v) if matches!(v["type"].as_str(), Some("sent" | "error")) && tell_ref(&v).is_some() => {
                        let n = tell_ref(&v).unwrap_or_default();
                        if let Some((t, left, went)) = telling.remove(&n) {
                            let (left, went) = (left - 1, went || v["type"] == "sent");
                            if left > 0 {
                                telling.insert(n, (t, left, went));
                            } else if went {
                                t.hear(Ok(()));
                            } else {
                                bot.untell(&t.by);
                                t.hear(Err(v["message"].as_str().unwrap_or("WhatsApp didn't take it")));
                            }
                        }
                        vec![]
                    }
                    Ok(v) => match v["type"].as_str().unwrap_or_default() {
                        "ready" => {
                            println!("Linked as {}. Answering the allowed numbers; Ctrl-C stops.", v["me"].as_str().unwrap_or("?"));
                            bot.on_ready(now)
                        }
                        "connected" => {
                            println!("Connected to WhatsApp.");
                            bot.on_ready(now)
                        }
                        "disconnected" => {
                            println!("Disconnected from WhatsApp; whatspipe connects again by itself.");
                            vec![]
                        }
                        "unlinked" => {
                            unlinked = true;
                            vec![]
                        }
                        "sent" => {
                            bot.heard(now);
                            bot.on_sent(v["ref"].as_str().unwrap_or_default(), &mut dino);
                            vec![]
                        }
                        "error" => {
                            bot.heard(now);
                            let why = v["message"].as_str().unwrap_or("no reason given");
                            match v["ref"].as_str().filter(|r| part_ref(r).is_some()) {
                                Some(r) => bot.on_failed(r, why, now, &mut dino),
                                None => eprintln!("dino whatsapp: a message wasn't sent: {why}"),
                            }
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
                    },
                },
                // From a run that's over.
                Some(_) => vec![],
            };
            let mut everyone: Option<Vec<String>> = None;
            for out in outs {
                let (to, text) = match out {
                    Out::Part(to, text, r) => {
                        log(&format!("sent to {}: {} characters", number_end(&to), text.chars().count()));
                        let _ = writeln!(stdin, "{}", json!({ "type": "send", "to": to, "text": text, "ref": r }));
                        continue;
                    }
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
            // Stopped, its run ends with its output (`Event::Ended`): what it said before that is
            // handled first, so a part that went just before isn't sent again; what it didn't
            // say went is sent again when the next is ready.
            if bot.stuck(Instant::now()) {
                if let Err(e) = stop(&mut child, STOP_GRACE) {
                    eprintln!("dino whatsapp: couldn't stop whatspipe: {e}");
                }
                bot.stopped(Instant::now());
                stdin = Box::new(std::io::sink());
            }
            // Stopped and gone, its output still open: once what came is handled (dinod's state
            // included, which can hold an answer), what it didn't say went is sent again.
            if bot.run_over(Instant::now()) {
                bot.on_failed_all("whatspipe stopped", Instant::now(), &mut dino);
                break;
            }
        }
        for (t, _, _) in telling.into_values() {
            bot.untell(&t.by);
            t.hear(Err("dino's connection to WhatsApp stopped before it said; it may have gone"));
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

/// Which of what agents told the user whatspipe says this of (`tell-<number>-<which number to>`).
fn tell_ref(v: &Value) -> Option<u64> {
    v["ref"].as_str()?.strip_prefix("tell-")?.split_once('-')?.0.parse().ok()
}

/// How long whatspipe has to end once asked to (SIGTERM) before it's made to (SIGKILL).
const STOP_GRACE: Duration = Duration::from_secs(3);

/// `child` stopped: asked to (SIGTERM), then made to (SIGKILL) if it hasn't ended `grace` later.
fn stop(child: &mut std::process::Child, grace: Duration) -> std::io::Result<std::process::ExitStatus> {
    // SAFETY: a signal to a process this owns and hasn't waited for, so its id isn't reused.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let until = Instant::now() + grace;
    while Instant::now() < until {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.kill()?;
    child.wait()
}

/// Who pings go to: the numbers whatspipe allows, as it says now.
fn allowed(whatspipe: &Path, dir: &Path) -> Vec<String> {
    let out = Command::new(whatspipe).arg("--dir").arg(dir).arg("allowed").stdin(Stdio::null()).stderr(Stdio::null()).output();
    out.map(|o| numbers(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// What the bot logged, in this test.
        pub(super) static LOGGED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(vec![]) };
    }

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
        /// The number of the last message typed into the receiver for someone.
        owed: u64,
        /// dinod can't read its conversation.
        unreadable: bool,
        /// When the first account has room again, all being at their limit.
        room: Option<String>,
    }

    impl Dino for Fake {
        fn sessions(&mut self) -> Result<Vec<SessionInfo>, Error> {
            if self.down { Err(Error::Down) } else { Ok(self.sessions.clone()) }
        }
        fn latest(&mut self, s: &SessionInfo) -> Result<String, Error> {
            Ok(format!("latest of {}", s.name))
        }
        /// Its `k`th prompt is at byte `k * 100`.
        fn reply(&mut self, _: &SessionInfo, a: &Asked) -> Result<Option<Reply>, Error> {
            if self.down {
                return Err(Error::Down);
            }
            let k = a.at.div_ceil(100).max(1);
            if k > self.prompts || self.unreadable {
                return Ok(None);
            }
            let text = if k == self.prompts { self.answer.clone() } else { self.said[k as usize - 1].clone() };
            Ok(Some(Reply { prompt: k * 100, asked: format!("prompt {k}"), text, next: k < self.prompts }))
        }
        fn answered(&mut self, id: &str, n: u64, part: Option<u32>) -> Result<(), Error> {
            for s in self.sessions.iter_mut().filter(|s| s.id == id) {
                match part {
                    Some(p) => s.asked.iter_mut().filter(|a| a.n == n).for_each(|a| a.sent.push(p)),
                    None => s.asked.retain(|a| a.n != n),
                }
            }
            Ok(())
        }
        fn message(&mut self, id: &str, text: &str, from: &str) -> Result<Option<(Queued, String)>, Error> {
            if self.down {
                return Err(Error::Down);
            }
            let s = self.sessions.iter_mut().find(|s| s.id == id).unwrap();
            if s.activity.as_deref() == Some("done") && s.queued.is_empty() {
                self.typed(id, text, Some(from));
                return Ok(None);
            }
            self.last += 1;
            let n = self.last;
            let q = Queued { n, text: text.into(), from: Some(from.into()), at: (NOW_MS - 3 * 60_000) as u64, given: false };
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
        fn room(&mut self) -> Option<String> {
            self.room.clone()
        }
    }

    impl Fake {
        /// dinod typing in the first message queued for session `i`.
        fn deliver(&mut self, i: usize) {
            let s = &mut self.sessions[i];
            let q = s.queued.remove(0);
            s.queued_sent = q.n;
            let id = s.id.clone();
            self.typed(&id, &q.text, q.from.as_deref());
        }

        /// dinod typing `text` into session `id`; into the receiver for someone, owing them its
        /// answer: its prompt comes after its last.
        fn typed(&mut self, id: &str, text: &str, from: Option<&str>) {
            self.sent.push((id.into(), text.into()));
            let at = self.prompts * 100 + 1;
            let s = self.sessions.iter_mut().find(|s| s.id == id).unwrap();
            if let Some(from) = from.filter(|_| s.receiver) {
                self.owed += 1;
                s.asked.push(Asked { n: self.owed, from: from.into(), at, conversation: None, sent: vec![] });
            }
        }

        fn receiver_at(&self) -> usize {
            self.sessions.iter().position(|s| s.receiver).unwrap()
        }

        /// The receiver's next prompt in its conversation: a turn begins.
        fn turn(&mut self) {
            // What it said to the one before is all it said to it.
            let said = std::mem::take(&mut self.answer);
            if self.prompts > 0 {
                self.said.push(said);
            }
            self.prompts += 1;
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
        let out = bot.on_state(fake.sessions.clone(), at, NOW_MS, fake);
        sent(bot, fake, out)
    }

    fn tick(bot: &mut Bot, fake: &mut Fake, at: Instant) -> Vec<Out> {
        let out = bot.on_tick(at, fake);
        sent(bot, fake, out)
    }

    /// What the bot sends, each part of an answer said to have gone, as whatspipe says.
    fn sent(bot: &mut Bot, fake: &mut Fake, out: Vec<Out>) -> Vec<Out> {
        out.into_iter()
            .map(|o| match o {
                Out::Part(to, text, r) => {
                    bot.on_sent(&r, fake);
                    Out::To(to, text)
                }
                o => o,
            })
            .collect()
    }

    /// Every account at its limit: whoever wrote is told so and until when, at once, whether Claude
    /// opened its menu about it or not, and gets no ping about that menu; what it had said goes too.
    #[test]
    fn at_the_usage_limit_whoever_wrote_is_told() {
        let mut fake = Fake { room: Some("tomorrow 06:00".into()), ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        state(&mut bot, &mut fake, t0);
        for (n, (ends, said)) in [("needs:A menu is open in Claude", ""), ("done", ""), ("needs:A menu is open in Claude", "Looking.")].into_iter().enumerate() {
            let from0 = n as u64 * 100;
            assert!(from(&mut bot, &mut fake, ME, "all out?", NOW_MS).is_empty());
            let r = fake.receiver_at();
            fake.turn();
            fake.sessions[r].activity = Some("working".into());
            assert!(state(&mut bot, &mut fake, at(from0 + 1)).is_empty());
            fake.sessions[r].activity = Some(ends.into());
            fake.sessions[r].error = Some("429 This request would exceed your account's rate limit.".into());
            fake.answer = said.into();
            assert!(state(&mut bot, &mut fake, at(from0 + 2)).is_empty(), "its next call may be on its way");
            let out = tick(&mut bot, &mut fake, at(from0 + 3));
            let [Out::To(to, text)] = out.as_slice() else { panic!("{out:?}") };
            assert!(to == ME && text.starts_with(said) && text.contains("at their limit") && text.contains("tomorrow 06:00"), "{text}");
            assert!(tick(&mut bot, &mut fake, at(from0 + 60)).is_empty(), "no ping, and once");
            (fake.sessions[r].activity, fake.sessions[r].error) = (Some("done".into()), None);
            state(&mut bot, &mut fake, at(from0 + 61));
        }
        // A menu there is no ping, nor "can't answer": the next message closes it.
        let r = fake.receiver_at();
        fake.sessions[r].activity = Some("needs:A menu is open in Claude".into());
        state(&mut bot, &mut fake, at(350));
        assert!(tick(&mut bot, &mut fake, at(361)).is_empty());
        fake.sessions[r].activity = Some("done".into());
        state(&mut bot, &mut fake, at(362));
        // Asking something only the Mac can answer, it says so, and the way out from the phone.
        fake.sessions[r].activity = Some("needs:Bash".into());
        state(&mut bot, &mut fake, at(400));
        assert!(matches!(tick(&mut bot, &mut fake, at(411)).as_slice(), [Out::Ping(t)] if t.contains("/receiver new")));
        let said = says(&mut bot, &mut fake, "hello?");
        assert!(said.starts_with("The receiver can't answer: it's waiting on you at the Mac (Bash)") && said.contains("/receiver new"), "{said}");
    }

    /// What an agent tells the user says which session it is, and a flood of it doesn't go.
    #[test]
    fn an_agent_tells_the_user_by_its_sessions_name_and_not_too_often() {
        let mut fake = Fake { sessions: vec![SessionInfo { label: Some("uptime".into()), ..session("9", "shell-6", "claude", Some("working")) }], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        state(&mut bot, &mut fake, t0);
        assert_eq!(bot.tell("9", " the release is held \n", t0), Ok("uptime: the release is held".into()));
        assert_eq!(bot.tell("", "hi", t0), Ok("An agent on the Mac: hi".into()));
        assert!(bot.tell("9", "again", at(30)).unwrap_err().contains("30 s ago"));
        // One WhatsApp didn't take doesn't count.
        bot.untell("9");
        assert!(bot.tell("9", "again", at(31)).is_ok());
        assert!(bot.tell("9", " ", at(200)).is_err() && bot.tell("9", &"é".repeat(PART + 1), at(200)).is_err());
        assert!(bot.tell("9", &"é".repeat(PART), at(200)).is_ok());
        let more = (4..40).filter(|n| bot.tell("9", "x", at(n * 100)).is_ok()).count();
        assert_eq!(more + 2, TELLS);
        let all = (0..60).filter(|n| bot.tell(&format!("s{n}"), "x", at(5000)).is_ok()).count();
        assert_eq!(all + TELLS + 1, ALL_TELLS);
        assert!(bot.tell("9", "a day on", at(5000) + DAY).is_ok());
        assert!(says(&mut bot, &mut fake, "/mute").starts_with("Muted"));
        assert!(bot.tell("9", "x", at(5100) + DAY).unwrap_err().contains("muted"));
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
        // A new message's answer saying the same: sent, it's a new answer. One saying nothing:
        // that, once it's said nothing for a while.
        let ask = |bot: &mut Bot, fake: &mut Fake, text: &str| assert!(from(bot, fake, ME, text, NOW_MS).is_empty());
        ask(&mut bot, &mut fake, "and now?");
        assert_eq!(fake.answers(&mut bot, "claude is done: the tests pass.", t0), [Out::To(ME.into(), "claude is done: the tests pass.".into())]);
        ask(&mut bot, &mut fake, "anything?");
        assert!(fake.answers(&mut bot, "", t0).is_empty());
        assert_eq!(tick(&mut bot, &mut fake, t0 + GIVE_UP), [Out::To(ME.into(), LOST.into())]);
        assert_eq!(bot.next_due(), None);
        // A turn over between two of dinod's states, never seen working.
        let at = fake.receiver_at();
        ask(&mut bot, &mut fake, "quick?");
        fake.turn();
        fake.answer = "quick".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(ME.into(), "quick".into())]);
        assert!(state(&mut bot, &mut fake, t0 + SETTLE * 2).is_empty(), "once");
        // One seen only asking, then done: answered when it's done.
        ask(&mut bot, &mut fake, "ask first");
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
        ask(&mut bot, &mut fake, "check the sessions");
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
        assert_eq!(tick(&mut bot, &mut fake, t0 + SETTLE * 6), [Out::To(ME.into(), "claude is done.".into())]);
        assert_eq!(bot.next_due(), None);
        // What it said changing between two looks: the later, once it holds.
        ask(&mut bot, &mut fake, "all quiet?");
        fake.turn();
        fake.answer = "Checking…".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.answer = "all quiet.".into();
        assert!(tick(&mut bot, &mut fake, t0 + SETTLE).is_empty());
        assert_eq!(tick(&mut bot, &mut fake, t0 + SETTLE * 2), [Out::To(ME.into(), "all quiet.".into())]);
        // Another number writes: the answer goes there.
        assert!(from(&mut bot, &mut fake, OTHER, "and now?", NOW_MS).is_empty());
        let long = format!("{}\n\n{}", "a".repeat(1000), "b".repeat(1000));
        assert_eq!(fake.answers(&mut bot, &long, t0), [Out::To(OTHER.into(), "a".repeat(1000)), Out::To(OTHER.into(), "b".repeat(1000))]);
        // Two numbers writing: each answer goes to whoever sent its message, as dinod says, not
        // to whoever wrote last.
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
        // dinod gone and back: answered as before.
        bot.on_down();
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "after", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "after the restart", t0), [Out::To(ME.into(), "after the restart".into())]);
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
        assert!(tick(&mut bot, &mut fake, ms(2000)).is_empty());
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
        fake.sessions[1].queued = vec![Queued { n: 1, text: "x".into(), from: None, at: 0, given: false }];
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

    /// What the receiver queued for another session: whoever last wrote to it hears if it won't go
    /// in, not that it did (the receiver said it would); nobody of what was dropped with /cancel.
    #[test]
    fn what_the_receiver_queued_is_told_when_it_wont_go_in() {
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
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        // A bot started again, not knowing who asked: everyone allowed.
        let mut bot = Bot::default();
        fake.sessions[0].activity = Some("working".into());
        fake.message("1", "and lint", &r).unwrap();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.deliver(0);
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        // Dropped with /cancel: not news. Ended with one waiting: told.
        fake.message("1", "dropped", &r).unwrap();
        state(&mut bot, &mut fake, t0);
        assert_eq!(says(&mut bot, &mut fake, "/cancel api"), "Dropped the message waiting for api.");
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.message("1", "never", &r).unwrap();
        state(&mut bot, &mut fake, t0);
        fake.sessions[0].queued.clear();
        fake.sessions[0].exited = true;
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::Ping("Not sent, api's agent being gone: it ended.\n\nnever".into())]);
        // Queued by someone else (another agent's client, no number): not the bot's to tell.
        fake.sessions[0].exited = false;
        fake.message("1", "x", "someone").unwrap();
        state(&mut bot, &mut fake, t0);
        fake.deliver(0);
        assert!(state(&mut bot, &mut fake, t0).is_empty());
    }

    /// A message whose agent died in its shell and isn't coming back by itself: whoever sent it hears
    /// once that it wasn't sent, and why, with the whole of it to send again.
    #[test]
    fn a_message_to_an_agent_that_is_gone_is_told() {
        let mut fake = Fake { sessions: vec![session("1", "shell-1", "shell", Some("working"))], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let long = "run the tests ".repeat(20);
        fake.message("1", &long, ME).unwrap();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.sessions[0].came_back = Some("was killed by signal 9 at 16:34; its command didn't start it again: see its shell, then choose Resume Agent".into());
        assert!(state(&mut bot, &mut fake, t0).is_empty(), "queued still");
        fake.sessions[0].queued.clear();
        let told = state(&mut bot, &mut fake, t0);
        assert!(matches!(told.as_slice(), [Out::To(n, t)] if n == ME && t.starts_with("Not sent, shell-1's agent being gone: it was killed by signal 9") && t.ends_with(&long)), "{told:?}");
        assert!(state(&mut bot, &mut fake, t0).is_empty(), "once");
    }

    /// One given as its agent was killed, that may have got there or not: whoever sent it hears that
    /// once, whole, not that it was sent; /cancel, which drops what waits, doesn't keep it from them.
    #[test]
    fn a_message_that_may_not_have_arrived_is_told() {
        let mut fake = Fake { sessions: vec![session("1", "api", "claude", Some("done"))], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let given = |n: u64, text: &str| Queued { n, text: text.into(), from: Some(ME.into()), at: 0, given: true };
        fake.sessions[0].queued = vec![given(4, "run the tests"), given(5, "!make")];
        fake.sessions[0].queued_sent = 5;
        fake.last = 5;
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        bot.cancelled.insert("1".into(), 5);
        fake.sessions[0].queued.clear();
        let told = state(&mut bot, &mut fake, t0);
        let say = |what: &str, text: &str| Out::To(ME.into(), format!("{what}: api's agent was killed as it got it, or hadn't taken it from its input. dino doesn't send it again.\n\n{text}"));
        assert_eq!(told, [say("This may not have arrived", "run the tests"), say("This may not have run to its end", "!make")]);
        assert!(state(&mut bot, &mut fake, t0).is_empty(), "once");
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
        fake.sessions[0].activity = Some("working".into());
        assert!(state(&mut bot, &mut fake, at(1)).is_empty());
        fake.sessions[0].activity = Some("done".into());
        // Waiting on you, but answered at once (by a hook of yours): not news, though it asks
        // again and again.
        for s in 0..8 {
            fake.sessions[0].activity = Some("needs:Run: ls?".into());
            assert!(state(&mut bot, &mut fake, t0 + Duration::from_millis(2000 + s * 1000)).is_empty());
            fake.sessions[0].activity = Some("working".into());
            assert!(state(&mut bot, &mut fake, t0 + Duration::from_millis(2060 + s * 1000)).is_empty());
        }
        assert_eq!(bot.next_due(), None);
        // Still waiting on you after a while: one ping, once.
        fake.sessions[0].activity = Some("needs:Run: ls?".into());
        assert!(state(&mut bot, &mut fake, at(20)).is_empty());
        assert_eq!(bot.next_due(), Some(at(20) + STANDS));
        assert!(tick(&mut bot, &mut fake, at(29)).is_empty());
        assert_eq!(tick(&mut bot, &mut fake, at(30)), [Out::Ping("claude · needs you: Run: ls? · app\n\nlatest of claude".into())]);
        assert!(state(&mut bot, &mut fake, at(31)).is_empty(), "once");
        // Again within the minute: held, and sent when it's up if it's still waiting, as it is then.
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(40));
        fake.sessions[0].activity = Some("needs:Run: rm?".into());
        assert!(state(&mut bot, &mut fake, at(50)).is_empty());
        assert_eq!(bot.next_due(), Some(at(30) + PING_GAP));
        assert!(tick(&mut bot, &mut fake, at(89)).is_empty());
        assert_eq!(tick(&mut bot, &mut fake, at(90)), [Out::Ping("claude · needs you: Run: rm? · app\n\nlatest of claude".into())]);
        assert_eq!(bot.next_due(), None);
        // One held back that was answered at the Mac by then isn't sent.
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(91));
        fake.sessions[0].activity = Some("needs:Bash".into());
        assert!(state(&mut bot, &mut fake, at(92)).is_empty());
        fake.sessions[0].activity = Some("done".into());
        assert!(state(&mut bot, &mut fake, at(93)).is_empty());
        assert_eq!(bot.next_due(), None);
        assert!(tick(&mut bot, &mut fake, at(160)).is_empty());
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
        assert!(tick(&mut bot, &mut fake, at(400)).is_empty());
        fake.sessions[1].activity = Some("working".into());
        state(&mut bot, &mut fake, at(400));
        fake.sessions[1].activity = Some("needs:Bash".into());
        assert!(state(&mut bot, &mut fake, at(401)).is_empty());
        assert_eq!(tick(&mut bot, &mut fake, at(411)), [Out::Ping("asks · needs you: Bash · app\n\nlatest of asks".into())]);
        // The receiver's own turns are its answers, not pings; its asking for something is.
        assert!(from(&mut bot, &mut fake, ME, "again?", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "again", at(500)), [Out::To(ME.into(), "again".into())]);
        let r = fake.receiver_at();
        fake.sessions[r].activity = Some("needs:Bash".into());
        assert!(state(&mut bot, &mut fake, at(600)).is_empty());
        assert!(matches!(tick(&mut bot, &mut fake, at(610)).as_slice(), [Out::Ping(t)] if t.starts_with("whatsapp · needs you")));

        // dinod gone and back: how things are then is the start again.
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(700));
        fake.sessions[0].activity = Some("needs:Bash".into());
        assert!(state(&mut bot, &mut fake, at(701)).is_empty());
        bot.on_down();
        assert_eq!(bot.next_due(), None);
        assert!(state(&mut bot, &mut fake, at(800)).is_empty());
        assert!(state(&mut bot, &mut fake, at(801)).is_empty());
    }

    /// The receiver killed as it answered: what it had said by then isn't its answer, dino having
    /// it go on once it's back.
    #[test]
    fn an_answer_cut_off_isnt_over_until_its_gone_on_with() {
        let mut s = session("1", "claude", "claude", Some("done"));
        assert!(over(&s));
        s.queued = vec![Queued { n: 0, text: "From dino: this agent was killed".into(), from: Some(ME.into()), at: 0, given: false }];
        assert!(!over(&s));
        s.queued[0].n = 1;
        assert!(over(&s), "one of the user's waits for it to be");
        s.activity = Some("waiting:2 agents".into());
        assert!(over(&s), "its own turn, not its subagents'");
        s.in_flight = 1;
        assert!(!over(&s));
    }

    /// A Claude typed into a shell that asked and was quit: the shell isn't waiting on anyone.
    #[test]
    fn an_agent_quit_while_it_asks_isnt_messaged() {
        let mut fake = Fake { sessions: vec![session("1", "claude", "claude", Some("working"))], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        fake.sessions[0].activity = Some("needs:Bash".into());
        state(&mut bot, &mut fake, t0);
        assert!(bot.next_due().is_some());
        fake.sessions[0] = session("1", "shell-1", "shell", None);
        assert!(state(&mut bot, &mut fake, t0 + Duration::from_secs(2)).is_empty());
        assert!(tick(&mut bot, &mut fake, t0 + STANDS).is_empty());
    }

    /// Only what dinod typed into the receiver for someone is answered on WhatsApp: not what
    /// was in its conversation before (dino updated to this), nor a prompt typed at the Mac.
    #[test]
    fn only_what_was_written_on_whatsapp_is_answered_there() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        fake.receiver(false).unwrap();
        for a in ["answer 1", "answer 2"] {
            fake.turn();
            fake.answer = a.into();
        }
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert!(from(&mut bot, &mut fake, ME, "new", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "the new answer", t0), [Out::To(ME.into(), "the new answer".into())]);
        assert!(fake.answers(&mut bot, "typed at the Mac", t0).is_empty());
        assert_eq!(bot.next_due(), None);
    }

    /// A bot started again (dino updated, the bot restarted) answers what's owed: the turn the
    /// receiver is on, whose prompt may not be written yet, though it saw it working only once
    /// or never saw it over; and an answer the bot before was letting settle.
    #[test]
    fn a_bot_started_again_answers_what_is_owed() {
        let t0 = Instant::now();
        let mut fake = Fake::default();
        fake.receiver(false).unwrap();
        fake.turn();
        fake.answer = "an old answer".into();
        // Typed in by dinod, its prompt not written yet.
        fake.sessions[0].activity = Some("working".into());
        fake.typed("r1", "Q", Some(ME));
        let mut bot = Bot::default();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.turn();
        fake.sessions[0].activity = Some("done".into());
        fake.answer = "answer Q".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(ME.into(), "answer Q".into())]);

        // On Q0; Q1, from another number, queued; Q0 over and Q1 typed in between two states.
        fake.typed("r1", "Q0", Some(ME));
        fake.turn();
        fake.sessions[0].activity = Some("working".into());
        fake.last = 1;
        fake.sessions[0].queued = vec![Queued { n: 1, text: "Q1".into(), from: Some(OTHER.into()), at: (NOW_MS - 1000) as u64, given: false }];
        let mut bot = Bot::default();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.answer = "answer Q0".into();
        fake.deliver(0);
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::To(ME.into(), "answer Q0".into())], "final: the next went in");
        fake.turn();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.sessions[0].activity = Some("done".into());
        fake.answer = "answer Q1".into();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        // Stopped as it settles; the next sees the turn already over.
        let mut bot = Bot::default();
        assert!(state(&mut bot, &mut fake, t0 + SETTLE).is_empty());
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE * 2), [Out::To(OTHER.into(), "answer Q1".into())]);
        // And the next has nothing to send.
        let mut bot = Bot::default();
        assert!(state(&mut bot, &mut fake, t0 + SETTLE * 3).is_empty());
        assert_eq!(bot.next_due(), None);
    }

    /// dinod is told an answer was sent part by part, as whatspipe says each went: a bot stopped
    /// before all have sends only those that hadn't; one whose sending failed sends what didn't go
    /// again after 30 s, 2 min and 10 min, then gives up (still owed); one that went after one
    /// that didn't doesn't make it sent.
    #[test]
    fn an_answer_is_owed_until_every_part_has_gone() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let parts = |out: &[Out]| out.iter().map(|o| if let Out::Part(_, t, r) = o { (t.chars().next().unwrap(), r.clone()) } else { panic!("{o:?}") }).collect::<Vec<_>>();
        let long = format!("{}\n\n{}\n\n{}", "a".repeat(1000), "b".repeat(1000), "c".repeat(1000));
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "hi", NOW_MS).is_empty());
        fake.turn();
        fake.answer = long.clone();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        let out = bot.on_state(fake.sessions.clone(), t0 + SETTLE, NOW_MS, &mut fake);
        assert_eq!(parts(&out), [('a', "r1/1/0".into()), ('b', "r1/1/1".into()), ('c', "r1/1/2".into())]);
        // The first went, the second didn't, the third did.
        bot.on_sent("r1/1/0", &mut fake);
        bot.on_failed("r1/1/1", "disconnected", t0, &mut fake);
        bot.on_sent("r1/1/2", &mut fake);
        assert_eq!(fake.sessions[0].asked[0].sent, [0, 2], "not answered: a part didn't go");
        assert!(bot.on_state(fake.sessions.clone(), t0 + SETTLE * 2, NOW_MS, &mut fake).is_empty(), "not sent again meanwhile");
        assert!(bot.on_tick(t0 + Duration::from_secs(29), &mut fake).is_empty());
        let mut at = t0;
        for (i, wait) in RETRY.iter().enumerate() {
            at += *wait;
            assert_eq!(bot.next_due(), Some(at), "try {i}");
            assert_eq!(parts(&bot.on_tick(at, &mut fake)), [('b', "r1/1/1".into())], "only what didn't go");
            bot.on_failed("r1/1/1", "disconnected", at, &mut fake);
        }
        assert_eq!(bot.next_due(), None, "given up");
        let logged = LOGGED.with(|l| l.borrow().clone());
        assert!(logged.iter().any(|l| l.contains("isn't sent (disconnected) after 4 tries")), "{logged:?}");
        // Still owed: a bot started again sends only the part that didn't go, and once it has,
        // it's answered.
        let mut bot = Bot::default();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        let out = bot.on_state(fake.sessions.clone(), t0 + SETTLE, NOW_MS, &mut fake);
        assert_eq!(parts(&out), [('b', "r1/1/1".into())]);
        bot.on_sent("r1/1/1", &mut fake);
        assert!(fake.sessions[0].asked.is_empty());
        // whatspipe ending with a part not said to have gone: sent again with the next.
        assert!(from(&mut bot, &mut fake, ME, "again", NOW_MS).is_empty());
        fake.turn();
        fake.answer = "once more".into();
        state(&mut bot, &mut fake, t0);
        assert_eq!(parts(&bot.on_state(fake.sessions.clone(), t0 + SETTLE, NOW_MS, &mut fake)), [('o', "r1/2/0".into())]);
        bot.on_failed_all("whatspipe stopped", t0 + SETTLE, &mut fake);
        assert_eq!(parts(&bot.on_tick(t0 + SETTLE + RETRY[0], &mut fake)), [('o', "r1/2/0".into())]);
    }

    /// The receiver's answers to `bot`'s parts, as whatspipe is asked to send them.
    fn parts_of(out: &[Out]) -> Vec<(String, String)> {
        out.iter().map(|o| if let Out::Part(_, t, r) = o { (t.clone(), r.clone()) } else { panic!("{o:?}") }).collect()
    }

    /// The bot's ticks, each when it's due, until it sends something: that, and when.
    fn ticks(bot: &mut Bot, fake: &mut Fake, until: Instant) -> (Vec<Out>, Instant) {
        while let Some(at) = bot.next_due().filter(|at| *at <= until) {
            let out = bot.on_tick(at, fake);
            if !out.is_empty() {
                return (out, at);
            }
        }
        (vec![], until)
    }

    /// Message `text` typed into the receiver and answered `answer`: its turn over, not sent yet.
    fn asks(bot: &mut Bot, fake: &mut Fake, text: &str, answer: &str, at: Instant) {
        assert!(from(bot, fake, ME, text, NOW_MS).is_empty());
        fake.turn();
        fake.answer = answer.into();
        assert!(bot.on_state(fake.sessions.clone(), at, NOW_MS, fake).is_empty());
    }

    /// An answer after one whose part didn't go waits for that part to go, but not past its first
    /// retry: then it goes, and what of the one before goes after it says what it answers.
    #[test]
    fn a_later_answer_waits_for_what_didnt_go_of_the_one_before() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        asks(&mut bot, &mut fake, "first", "one", t0);
        assert_eq!(parts_of(&bot.on_state(fake.sessions.clone(), t0 + SETTLE, NOW_MS, &mut fake)), [("one".into(), "r1/1/0".into())]);
        let t1 = t0 + SETTLE;
        bot.on_failed("r1/1/0", "websocket not connected", t1, &mut fake);
        asks(&mut bot, &mut fake, "second", "two", t1);
        assert!(bot.on_state(fake.sessions.clone(), t1 + SETTLE, NOW_MS, &mut fake).is_empty(), "held: the one before didn't go");
        assert!(ticks(&mut bot, &mut fake, t1 + Duration::from_secs(10)).0.is_empty(), "still held");
        // The part goes (whatspipe connected again): the next answer goes, as it is.
        assert_eq!(parts_of(&bot.on_ready(t1)), [("one".into(), "r1/1/0".into())]);
        bot.on_sent("r1/1/0", &mut fake);
        let (out, at) = ticks(&mut bot, &mut fake, t1 + Duration::from_secs(20));
        assert_eq!(parts_of(&out), [("two".into(), "r1/2/0".into())]);
        bot.on_sent("r1/2/0", &mut fake);

        // Not gone by its first retry: the next goes then, after it; and what of it goes later says
        // what it answers.
        asks(&mut bot, &mut fake, "third", "three", at);
        assert_eq!(parts_of(&bot.on_state(fake.sessions.clone(), at + SETTLE, NOW_MS, &mut fake)), [("three".into(), "r1/3/0".into())]);
        let t2 = at + SETTLE;
        bot.on_failed("r1/3/0", "websocket not connected", t2, &mut fake);
        asks(&mut bot, &mut fake, "fourth", "four", t2);
        let (out, at) = ticks(&mut bot, &mut fake, t2 + RETRY[0] * 2);
        assert_eq!(at, t2 + RETRY[0], "held until the first retry");
        assert_eq!(parts_of(&out), [("three".into(), "r1/3/0".into())], "tried again first, as it is");
        let (out, at) = ticks(&mut bot, &mut fake, t2 + RETRY[0] + Duration::from_secs(5));
        assert_eq!(parts_of(&out), [("four".into(), "r1/4/0".into())], "not held past it");
        bot.on_sent("r1/4/0", &mut fake);
        bot.on_failed("r1/3/0", "websocket not connected", at, &mut fake);
        let (out, _) = ticks(&mut bot, &mut fake, at + RETRY[1]);
        assert_eq!(parts_of(&out), [("Late, to \"prompt 3\":\nthree".into(), "r1/3/0".into())]);
        bot.on_sent("r1/3/0", &mut fake);
        assert!(fake.sessions[0].asked.is_empty(), "all answered");
    }

    /// What didn't go is sent again as soon as whatspipe is connected again, given up on or not,
    /// and given up on once, said once in the log however often whatspipe stops after; what can
    /// never go (a number not allowed) is given up on for good at once: not owed any more.
    #[test]
    fn what_didnt_go_is_sent_when_whatsapp_is_back_and_given_up_on_once() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let gave_up = || LOGGED.with(|l| l.borrow().iter().filter(|l| l.contains("isn't sent (") && l.contains(" tries")).count());
        state(&mut bot, &mut fake, t0);
        asks(&mut bot, &mut fake, "hi", "hello", t0);
        let hello = vec![("hello".to_string(), "r1/1/0".to_string())];
        assert_eq!(parts_of(&bot.on_state(fake.sessions.clone(), t0 + SETTLE, NOW_MS, &mut fake)), hello);
        let mut at = t0 + SETTLE;
        bot.on_failed("r1/1/0", "websocket not connected", at, &mut fake);
        at += Duration::from_secs(5);
        assert_eq!(parts_of(&bot.on_ready(at)), hello, "connected again: sent now, not in 30 s");
        assert_eq!(bot.next_due(), Some(at + STUCK), "and not again unless it fails, or whatspipe says nothing of it");
        // Fails each time it's tried, its retries from the start again, until it's given up on;
        // whatspipe stopping after doesn't say so again.
        bot.on_failed("r1/1/0", "websocket not connected", at, &mut fake);
        assert_eq!(bot.next_due(), Some(at + RETRY[0]));
        while let Some(due) = bot.next_due() {
            at = due;
            assert_eq!(parts_of(&bot.on_tick(at, &mut fake)), hello);
            bot.on_failed("r1/1/0", "websocket not connected", at, &mut fake);
        }
        assert_eq!(gave_up(), 1);
        for _ in 0..3 {
            bot.on_failed_all("whatspipe stopped", at, &mut fake);
        }
        assert_eq!(gave_up(), 1, "said once");
        assert_eq!(bot.next_due(), None);
        // Given up on, and whatspipe is back: sent then.
        assert_eq!(parts_of(&bot.on_ready(at)), hello);
        bot.on_sent("r1/1/0", &mut fake);
        assert!(fake.sessions[0].asked.is_empty());

        // Not allowed: given up on at once, and dinod told it's done with.
        asks(&mut bot, &mut fake, "again", "bye", at);
        assert_eq!(parts_of(&bot.on_state(fake.sessions.clone(), at + SETTLE, NOW_MS, &mut fake)), [("bye".into(), "r1/2/0".into())]);
        bot.on_failed("r1/2/0", "+4712345678 isn't on the allowlist", at + SETTLE, &mut fake);
        assert!(fake.sessions[0].asked.is_empty(), "not owed any more");
        assert_eq!(bot.next_due(), None, "not tried again");
        assert!(bot.on_ready(at).is_empty());
        assert!(LOGGED.with(|l| l.borrow().iter().any(|l| l.contains("message 2 can't be sent (+4712345678 isn't on the allowlist): given up"))));
    }

    /// Parts given to whatspipe behind one that didn't go may still go: only the one whatspipe said
    /// didn't, and those its run ended with, are sent again, so none arrives twice.
    #[test]
    fn parts_still_with_whatspipe_arent_sent_again() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let refs = |out: &[Out]| parts_of(out).into_iter().map(|(_, r)| r).collect::<Vec<_>>();
        state(&mut bot, &mut fake, t0);
        let long = format!("{}\n\n{}\n\n{}", "a".repeat(1000), "b".repeat(1000), "c".repeat(1000));
        asks(&mut bot, &mut fake, "hi", &long, t0);
        assert_eq!(refs(&bot.on_state(fake.sessions.clone(), t0 + SETTLE, NOW_MS, &mut fake)), ["r1/1/0", "r1/1/1", "r1/1/2"]);
        let at = t0 + SETTLE;
        bot.on_failed("r1/1/0", "websocket not connected", at, &mut fake);
        assert_eq!(refs(&bot.on_ready(at)), ["r1/1/0"], "connected again: only what didn't go");
        bot.on_failed("r1/1/0", "websocket not connected", at, &mut fake);
        bot.on_failed("r1/1/2", "websocket not connected", at, &mut fake);
        assert_eq!(refs(&bot.on_ready(at)), ["r1/1/0", "r1/1/2"], "each that didn't go");
        bot.on_failed("r1/1/0", "websocket not connected", at, &mut fake);
        assert_eq!(refs(&bot.on_tick(at + RETRY[0], &mut fake)), ["r1/1/0"], "its retry: the same");
        bot.on_sent("r1/1/1", &mut fake);
        // whatspipe stopped: what it had and didn't say went goes again with the next.
        bot.on_failed_all("whatspipe stopped", at + RETRY[0], &mut fake);
        assert_eq!(refs(&bot.on_ready(at + RETRY[0])), ["r1/1/0", "r1/1/2"]);
        bot.on_sent("r1/1/0", &mut fake);
        bot.on_sent("r1/1/2", &mut fake);
        assert!(fake.sessions[0].asked.is_empty());
    }

    /// whatspipe saying nothing of the parts given to it for 2 minutes (each of its sends gives up
    /// in 30 s) is stuck: said once, in the log, to be stopped; its run ending makes what it
    /// didn't say went to send again, and that's sent when it's ready again. Saying something of
    /// one, as it works through them, isn't stuck.
    #[test]
    fn a_whatspipe_that_says_nothing_is_stopped() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        let refs = |out: &[Out]| parts_of(out).into_iter().map(|(_, r)| r).collect::<Vec<_>>();
        state(&mut bot, &mut fake, t0);
        let long = format!("{}\n\n{}\n\n{}", "a".repeat(1000), "b".repeat(1000), "c".repeat(1000));
        asks(&mut bot, &mut fake, "hi", &long, t0);
        let at = t0 + SETTLE;
        assert_eq!(refs(&bot.on_state(fake.sessions.clone(), at, NOW_MS, &mut fake)).len(), 3);
        asks(&mut bot, &mut fake, "and?", "more", at);
        assert_eq!(refs(&bot.on_state(fake.sessions.clone(), at + SETTLE, NOW_MS, &mut fake)), ["r1/2/0"], "not held: nothing failed");
        // The first went a minute in: from then on, 2 minutes.
        bot.heard(at + Duration::from_secs(60));
        bot.on_sent("r1/1/0", &mut fake);
        assert!(!bot.stuck(at + STUCK), "it said something a minute ago");
        let stuck = at + Duration::from_secs(60) + STUCK;
        assert_eq!(bot.next_due(), Some(stuck));
        assert!(bot.on_tick(stuck, &mut fake).is_empty());
        assert!(bot.stuck(stuck));
        assert!(!bot.stuck(stuck + STUCK), "said once");
        // Ended 3 s later; its output, held open, never ends: its run is over 5 s after that.
        let ended = stuck + STOP_GRACE;
        bot.stopped(ended);
        assert_eq!(bot.next_due(), Some(ended + ENDS), "only when its run is over");
        assert!(!bot.run_over(ended + ENDS - Duration::from_millis(1)));
        assert!(bot.run_over(ended + ENDS));
        let logged = LOGGED.with(|l| l.borrow().iter().filter(|l| l.contains("whatspipe hasn't said for 120s")).count());
        assert_eq!(logged, 1);
        // Its run ends; the next is ready: the parts it said nothing of go, in order, as they are
        // (none went after them).
        bot.on_failed_all("whatspipe stopped", stuck, &mut fake);
        let again = bot.on_ready(stuck + SETTLE);
        assert_eq!(refs(&again), ["r1/1/1", "r1/1/2", "r1/2/0"]);
        assert!(parts_of(&again).iter().all(|(t, _)| !t.starts_with("Late")), "{again:?}");
        assert_eq!(bot.next_due(), Some(stuck + SETTLE + STUCK), "and watched again");
        bot.on_sent("r1/2/0", &mut fake);
        bot.on_sent("r1/1/1", &mut fake);
        bot.on_sent("r1/1/2", &mut fake);
        assert!(fake.sessions[0].asked.is_empty());
        assert_eq!(bot.next_due(), None);
    }

    /// whatspipe is asked to stop and given a moment to before it's made to: one that ends when
    /// asked ends then, by itself; one that doesn't is killed once the moment's up.
    #[test]
    fn whatspipe_is_asked_to_stop_before_its_made_to() {
        use std::os::unix::process::ExitStatusExt;
        let sh = |script: &str| Command::new("/bin/sh").args(["-c", script]).stdout(Stdio::piped()).spawn().unwrap();
        let mut polite = sh("trap 'echo bye; exit 0' TERM; echo up; while :; do sleep 0.05; done");
        let mut out = BufReader::new(polite.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        let t = Instant::now();
        let status = stop(&mut polite, Duration::from_secs(3)).unwrap();
        assert_eq!(status.code(), Some(0), "ended by itself: {status:?}");
        assert!(t.elapsed() < Duration::from_secs(2));
        line.clear();
        out.read_line(&mut line).unwrap();
        assert_eq!(line, "bye\n");
        let mut stubborn = sh("trap '' TERM; echo up; while :; do sleep 0.05; done");
        let mut out = BufReader::new(stubborn.stdout.take().unwrap());
        line.clear();
        out.read_line(&mut line).unwrap();
        let t = Instant::now();
        let status = stop(&mut stubborn, Duration::from_millis(500)).unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(t.elapsed() >= Duration::from_millis(500));
    }

    /// An answer dinod stops owing that the bot didn't send (the receiver in another conversation,
    /// or another receiver) is said in the bot's log, as one it gave up on is.
    #[test]
    fn a_dropped_answer_is_logged() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "first", NOW_MS).is_empty());
        assert_eq!(fake.answers(&mut bot, "one", t0).len(), 1);
        assert!(from(&mut bot, &mut fake, ME, "second", NOW_MS).is_empty());
        state(&mut bot, &mut fake, t0);
        fake.sessions[0].asked.clear();
        state(&mut bot, &mut fake, t0);
        let logged = LOGGED.with(|l| l.borrow().clone());
        let dropped: Vec<&String> = logged.iter().filter(|l| l.contains("dino dropped it")).collect();
        assert!(dropped.len() == 1 && dropped[0].contains("message 2 "), "{logged:?}");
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

    /// A message whose prompt never shows in the receiver's conversation as one (dino reads text
    /// starting with `<` as Claude Code's own, where Claude doesn't say who typed it) isn't looked
    /// for forever: not past the next one's prompt, nor for longer than `GIVE_UP`; its writer is
    /// told. One it can't read just now is looked at again.
    #[test]
    fn a_prompt_that_never_shows_is_given_up_on() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "<hi>", NOW_MS).is_empty());
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(bot.next_due(), Some(t0 + SETTLE));
        assert!(tick(&mut bot, &mut fake, t0 + SETTLE).is_empty());
        assert_eq!(tick(&mut bot, &mut fake, t0 + GIVE_UP + SETTLE), [Out::To(ME.into(), LOST.into())]);
        assert_eq!(bot.next_due(), None, "given up");
        assert!(fake.sessions[0].asked.is_empty(), "dinod told");
        // Another that never shows, and one after it that does: given up at once.
        assert!(from(&mut bot, &mut fake, ME, "<again>", NOW_MS).is_empty());
        assert!(from(&mut bot, &mut fake, OTHER, "hello?", NOW_MS).is_empty());
        fake.turn();
        fake.answer = "hello".into();
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::To(ME.into(), LOST.into())]);
        assert_eq!(state(&mut bot, &mut fake, t0 + SETTLE), [Out::To(OTHER.into(), "hello".into())]);
        // Unreadable for a while: looked at again, then answered.
        assert!(from(&mut bot, &mut fake, ME, "and now?", NOW_MS).is_empty());
        fake.turn();
        fake.answer = "now".into();
        fake.unreadable = true;
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert!(tick(&mut bot, &mut fake, t0 + SETTLE * 5).is_empty());
        fake.unreadable = false;
        assert!(tick(&mut bot, &mut fake, t0 + SETTLE * 6).is_empty());
        assert_eq!(tick(&mut bot, &mut fake, t0 + SETTLE * 7), [Out::To(ME.into(), "now".into())]);
    }

    /// The receiver killed or stopped before it answered: whoever wrote is told, once it's clear
    /// that nothing more comes; not while dino has it go on, which answers them still.
    #[test]
    fn an_answer_that_never_comes_is_told_of() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        assert!(from(&mut bot, &mut fake, ME, "look into it", NOW_MS).is_empty());
        fake.turn();
        // Killed, and about to be told to go on.
        fake.sessions[0].queued = vec![Queued { n: 0, text: "From dino: this agent was killed".into(), from: Some(ME.into()), at: 0, given: false }];
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert!(tick(&mut bot, &mut fake, t0 + GIVE_UP * 2).is_empty());
        assert_eq!(fake.sessions[0].asked.len(), 1, "owed still");
        // It isn't, after all (killed again in the same turn): nothing is said to it any more.
        fake.sessions[0].queued.clear();
        let t1 = t0 + GIVE_UP * 2;
        assert!(state(&mut bot, &mut fake, t1).is_empty());
        assert_eq!(tick(&mut bot, &mut fake, t1 + GIVE_UP + SETTLE), [Out::To(ME.into(), LOST.into())]);
        assert!(fake.sessions[0].asked.is_empty(), "dinod told");
        // Two waiting: which one isn't said, "your last" would be wrong.
        assert!(LOST.contains("one of your messages"));
    }

    /// The prompt at or after a place, its blocks one prompt, and what was said to it.
    #[test]
    fn one_message_in_several_blocks_is_one_prompt() {
        let t = |role: &str, text: &str, at: u64| dino_core::history::Turn { role: role.into(), text: text.into(), at: Some(at), reported: false };
        let turns = [t("user", "look at this", 10), t("user", "and this", 10), t("assistant", "looked", 20), t("user", "next", 30)];
        assert_eq!(reply_in(&turns, 0), Some(Reply { prompt: 10, asked: "look at this".into(), text: "looked".into(), next: true }));
        assert_eq!(reply_in(&turns, 10).map(|r| r.prompt), Some(10));
        assert_eq!(reply_in(&turns, 11).map(|r| (r.prompt, r.next)), Some((30, false)));
        assert_eq!(reply_in(&turns, 31), None);
        // What it says once its subagents report isn't said to that, unless it's all it says.
        let on = |text: &str, at: u64| dino_core::history::Turn { reported: true, ..t("assistant", text, at) };
        let looks = [t("user", "look at this", 10), t("assistant", "two agents are on it", 20), on("one is done", 30)];
        assert_eq!(reply_in(&looks, 0).map(|r| (r.text, r.next)), Some(("two agents are on it".into(), true)));
        assert_eq!(reply_in(&[looks[0].clone(), looks[2].clone()], 0).map(|r| (r.text, r.next)), Some(("one is done".into(), false)));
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
            state(bot, fake, t0 + Duration::from_secs(at + 1));
            tick(bot, fake, t0 + Duration::from_secs(at + 1) + STANDS)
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
