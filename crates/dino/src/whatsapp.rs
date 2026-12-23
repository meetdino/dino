//! `dino whatsapp`: check on your agents and message them from WhatsApp, where a plane's free
//! Wi-Fi lets nothing else through.
//!
//! WhatsApp itself is `whatspipe`, a program of its own (GPL, so never linked into dino): it links a
//! WhatsApp account, a spare number kept for this, and turns it into JSON lines on its stdin and
//! stdout, passing on only messages from the numbers it allows. `dino whatsapp run` runs it and
//! answers those messages from dinod's sessions; the other commands are whatspipe's own, run on
//! dino's folder for it (`$DINO_HOME/whatsapp`). Messages that wait for an agent's turn to end
//! wait in dinod (`Request::UserMessage`), so they outlive this.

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

pub const USAGE: &str = "Usage: dino whatsapp link | allow <number> | disallow <number> | allowed | unlink | run

Check on your agents and message them from WhatsApp, through a spare number linked to dino.

  link               link the spare number: scan the code with its phone (WhatsApp → Linked devices)
  allow <number>     let that number use it, in international form (+4712345678): your own
  disallow <number>  stop letting it
  allowed            list the numbers allowed
  unlink             unlink the spare number from dino
  run                answer the allowed numbers, and tell them when an agent is done or needs
                     them, until stopped (Ctrl-C)

On WhatsApp, send `help` for what it answers. It needs whatspipe (`go install
github.com/larstalian/whatspipe@latest`, or DINO_WHATSPIPE set to where it is). What to know before
using it: https://github.com/meetdino/dino/blob/main/docs/whatsapp.md";

const INSTALL: &str = "dino whatsapp needs whatspipe, a separate program that connects to WhatsApp. Install it with Go:
  go install github.com/larstalian/whatspipe@latest
or set DINO_WHATSPIPE to where it is.";

/// What the bot answers `help` with.
const HELP: &str = "dino, on WhatsApp:
? — your sessions: waiting on you, working, idle
<name> — its latest reply (its first letters do)
<name>: <text> — send it that, now or once it's ready (its whole name or id)
cancel <name> — drop what's waiting to be sent to it
new <agent> <folder>: <prompt> — start an agent there
mute / unmute — messages when one is done or needs you";

/// A message older than this when it arrives isn't carried out: it was meant for then.
const LATE_MS: i64 = 10 * 60 * 1000;
/// At most one message about a session this often; one held back goes out when it's up.
const PING_GAP: Duration = Duration::from_secs(60);
/// Characters of an agent's reply sent, the end of it.
const REPLY_CHARS: usize = 1500;
/// Sessions `?` lists.
const LIST_MAX: usize = 40;
/// Reading a session: its name's first letters do. Sending to one or dropping what waits for it:
/// only its whole name, so a message never goes to another whose name starts the same (the one
/// meant may be gone).
const READ: Match = Match { labels: true, prefixes: true };
const SEND: Match = Match { labels: true, prefixes: false };

pub fn run(args: &[String]) -> anyhow::Result<()> {
    match args.first().map(String::as_str) {
        Some("run") => serve(),
        Some("link" | "allow" | "disallow" | "allowed" | "unlink") => {
            let status = Command::new(whatspipe()?).arg("--dir").arg(dir()).args(args).status()?;
            std::process::exit(status.code().unwrap_or(1));
        }
        _ => anyhow::bail!("{USAGE}"),
    }
}

/// whatspipe's folder for dino: the linked account's keys and the numbers allowed.
fn dir() -> PathBuf {
    dino_core::config_dir().join("whatsapp")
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

/// What a message asks.
#[derive(Debug, PartialEq)]
enum Ask<'a> {
    Nothing,
    List,
    Help,
    Mute,
    Unmute,
    Read(&'a str),
    Send(&'a str, &'a str),
    Cancel(&'a str),
    New {
        agent: &'a str,
        folder: &'a str,
        prompt: &'a str,
    },
    /// `new` without all it needs.
    NewUsage,
}

fn parse(text: &str) -> Ask<'_> {
    let t = text.trim();
    match t.to_lowercase().as_str() {
        "" => return Ask::Nothing,
        "?" | "ls" | "status" => return Ask::List,
        "help" | "/help" | "h" => return Ask::Help,
        "mute" => return Ask::Mute,
        "unmute" => return Ask::Unmute,
        _ => {}
    }
    let word = |w: &str| t.split_once(char::is_whitespace).filter(|(first, _)| first.eq_ignore_ascii_case(w)).map(|(_, rest)| rest.trim());
    if let Some(name) = word("cancel").filter(|n| !n.contains(':') && !n.is_empty()) {
        return Ask::Cancel(name);
    }
    let Some((head, body)) = t.split_once(':') else { return Ask::Read(t) };
    let (head, body) = (head.trim(), body.trim());
    if let Some((first, rest)) = head.split_once(char::is_whitespace)
        && first.eq_ignore_ascii_case("new")
    {
        return match rest.trim().split_once(char::is_whitespace) {
            Some((agent, folder)) if !body.is_empty() => Ask::New { agent, folder: folder.trim(), prompt: body },
            _ => Ask::NewUsage,
        };
    }
    if body.is_empty() { Ask::Read(head) } else { Ask::Send(head, body) }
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
    /// Its agent's latest reply, or the bottom of its screen.
    fn latest(&mut self, s: &SessionInfo) -> Result<String, Error>;
    /// Type `text` into it and submit it, from the user `from`: `None` when it went in now, else
    /// queued in dinod, and why it waits.
    fn message(&mut self, id: &str, text: &str, from: &str) -> Result<Option<(Queued, String)>, Error>;
    /// Drop what's queued for it: how many, and the number of the last queued by then.
    fn cancel(&mut self, id: &str) -> Result<(usize, u64), Error>;
    /// Start `agent` in `folder` with its first message; its id.
    fn start(&mut self, agent: &str, folder: &str, prompt: &str) -> Result<String, Error>;
}

#[derive(Default)]
pub(crate) struct Bot {
    /// The sessions as last seen, and how each was then: pings are for changes from it.
    sessions: Vec<SessionInfo>,
    seen: HashMap<String, Status>,
    /// Sessions whose agent has said it's on a turn since they were last told about: a turn's end
    /// is only one dino saw start, not an agent going quiet after drawing its screen.
    turned: HashSet<String>,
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
    pinged: HashMap<String, Instant>,
    /// Pings held back by `PING_GAP`, and when they may go.
    held: HashMap<String, Instant>,
}

impl Bot {
    /// The answer to a message.
    pub(crate) fn on_message(&mut self, m: &Incoming, now_ms: i64, dino: &mut dyn Dino) -> Vec<Out> {
        let reply = |text: String| vec![Out::To(m.from.clone(), text)];
        if m.media.is_some() {
            return reply("dino reads text only: send that again without the picture or file.".into());
        }
        let late = m.time_ms.map(|t| now_ms - t).filter(|&ago| ago > LATE_MS);
        let late_reply = |ago: i64| reply(format!("That arrived {} minutes after you sent it, so it wasn't carried out. Send it again if you still want it.", ago / 60_000));
        let said = |e: Error| match e {
            Error::Down => "dino isn't running.".to_string(),
            Error::Said(why) => format!("dino said: {why}"),
        };
        match parse(&m.text) {
            Ask::Nothing => vec![],
            Ask::Help => reply(HELP.into()),
            Ask::NewUsage => reply("To start one: new <agent> <folder>: <what to do>, like new claude ~/code/app: fix the login".into()),
            Ask::Mute => {
                self.muted = true;
                self.held.clear();
                reply("Muted: no messages when sessions are done or need you, until you send unmute.".into())
            }
            Ask::Unmute => {
                self.muted = false;
                reply("Unmuted: I'll message you when a session is done or needs you.".into())
            }
            Ask::List => reply(dino.sessions().map_or_else(said, |s| list(&s))),
            Ask::Read(key) => reply(match dino.sessions() {
                Err(e) => said(e),
                Ok(sessions) => match which(&sessions, key, READ) {
                    Err(no) => no,
                    Ok(s) => match dino.latest(s) {
                        Ok(text) => format!("{}\n\n{text}", line(s)),
                        Err(e) => format!("{}\n\n{}", line(s), said(e)),
                    },
                },
            }),
            Ask::Cancel(key) => reply(match dino.sessions() {
                Err(e) => said(e),
                Ok(sessions) => match which(&sessions, key, SEND) {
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
            Ask::Send(..) | Ask::New { .. } if late.is_some() => late_reply(late.unwrap_or_default()),
            Ask::Send(key, text) => reply(match dino.sessions() {
                Err(e) => said(e),
                Ok(sessions) => match which(&sessions, key, SEND) {
                    Err(no) => no,
                    Ok(s) => self.send(s, text, &m.from, dino),
                },
            }),
            Ask::New { agent, folder, prompt } => {
                if agent.eq_ignore_ascii_case("shell") {
                    return reply("dino whatsapp starts agents, not shells.".into());
                }
                reply(match dino.start(&agent.to_lowercase(), &expand(folder), prompt) {
                    Err(e) => format!("Not started. {}", said(e)),
                    Ok(id) => {
                        let name = dino.sessions().ok().and_then(|all| all.into_iter().find(|s| s.id == id)).map_or(id, |s| shown(&s).to_string());
                        format!("Started {name}.{}", self.promise())
                    }
                })
            }
        }
    }

    /// Send `text` to `s`: dinod types it in now, or once it's ready for it.
    fn send(&mut self, s: &SessionInfo, text: &str, from: &str, dino: &mut dyn Dino) -> String {
        let name = shown(s);
        if s.agent_id == "shell" {
            return format!("{name} is a shell: dino whatsapp only messages agents.");
        }
        if s.exited {
            return format!("{name} has exited: not sent.");
        }
        match dino.message(&s.id, text, from) {
            Ok(None) => format!("Sent to {name}.{}", self.promise()),
            Ok(Some((_, why))) => format!("Queued: {why}. I'll send it once {name} is ready, and tell you."),
            Err(Error::Down) => "dino isn't running.".into(),
            Err(Error::Said(why)) => format!("Not sent: {why}"),
        }
    }

    /// What's said once a session is on something: that it'll be told when it's done, unless muted.
    fn promise(&self) -> &'static str {
        if self.muted { "" } else { " I'll message you when it's done." }
    }

    /// dinod's sessions now: pings for what changed, and word of queued messages that went in.
    pub(crate) fn on_state(&mut self, sessions: Vec<SessionInfo>, now: Instant, now_ms: i64, dino: &mut dyn Dino) -> Vec<Out> {
        let mut out = vec![];
        let first = !self.up;
        self.up = true;
        for s in &sessions {
            let now_is = Status::of(s);
            let was = self.seen.insert(s.id.clone(), now_is);
            if s.activity.as_deref().is_some_and(|a| a == "working" || a.starts_with("waiting:")) {
                self.turned.insert(s.id.clone());
            }
            if first || !status::is_agent(s) {
                continue;
            }
            let ended = matches!(now_is, Status::Done | Status::Idle) && self.turned.remove(&s.id);
            let asks = now_is == Status::NeedsYou && was.is_some_and(|w| w != Status::NeedsYou);
            if ended || asks {
                self.ping(s, now, &mut out, dino);
            }
        }
        self.seen.retain(|id, _| sessions.iter().any(|s| &s.id == id));
        self.turned.retain(|id| sessions.iter().any(|s| &s.id == id));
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
                let Some(to) = q.from.clone() else { continue };
                let text = match s {
                    Some(s) if s.queued_sent >= q.n => format!("Sent to {name} now ({}): {}", waited(now_ms, q.at), snippet(&q.text)),
                    Some(s) if s.exited => format!("{name} ended, so this wasn't sent: {}", snippet(&q.text)),
                    Some(_) => format!("This was dropped before it went to {name}: {}", snippet(&q.text)),
                    None => format!("{name} is gone, so this wasn't sent: {}", snippet(&q.text)),
                };
                out.push(Out::To(to, text));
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
        self.turned.clear();
    }

    /// whatspipe stopped passing on `number`'s messages: its WhatsApp identity changed (reinstalled,
    /// or a new phone), so it may not be who it was. The other numbers are told.
    pub(crate) fn on_identity_changed(&self, number: &str) -> Vec<Out> {
        vec![Out::Others(
            number.to_string(),
            format!("WhatsApp says {number}'s security code changed (WhatsApp reinstalled, or a new phone?), so dino ignores it until `dino whatsapp allow {number}` is run on the Mac again."),
        )]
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

    /// Held pings whose minute is up: about the session as it is now, unless it's working again
    /// (its next turn's end pings).
    pub(crate) fn on_tick(&mut self, now: Instant, dino: &mut dyn Dino) -> Vec<Out> {
        let due: Vec<String> = self.held.iter().filter(|(_, t)| **t <= now).map(|(id, _)| id.clone()).collect();
        let mut out = vec![];
        for id in due {
            self.held.remove(&id);
            let Some(s) = self.sessions.iter().find(|s| s.id == id).cloned() else { continue };
            if self.muted || s.exited || Status::of(&s) == Status::Working {
                continue;
            }
            out.push(Out::Ping(about(&s, dino)));
            self.pinged.insert(id, now);
        }
        out
    }

    /// When the next held ping may go.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.held.values().min().copied()
    }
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

/// The session `key` names, as `how` matches, or what to say instead.
fn which<'a>(sessions: &'a [SessionInfo], key: &str, how: Match) -> Result<&'a SessionInfo, String> {
    mcp::pick(sessions, key, how).map_err(|many| {
        if !many.is_empty() {
            let names: Vec<String> = many.iter().map(|s| if many.iter().filter(|o| shown(o) == shown(s)).count() > 1 { format!("{} ({})", shown(s), s.id) } else { shown(s).to_string() }).collect();
            return format!("{key:?} could be {}. Which one?", names.join(", "));
        }
        if how.prefixes || sessions.is_empty() {
            return format!("No session {key:?}. Send ? for the list.");
        }
        let mut names: Vec<&str> = sessions.iter().map(shown).collect();
        names.truncate(LIST_MAX);
        format!("No session {key:?}, so nothing was sent. Sessions: {}.", names.join(", "))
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

/// `~` and a folder relative to home, as typed on a phone.
fn expand(folder: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match folder {
        "~" => home,
        f if f.starts_with("~/") => format!("{home}{}", &f[1..]),
        f if f.starts_with('/') => f.to_string(),
        f => format!("{home}/{f}"),
    }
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
        // Its conversation, when dinod can read it on this Mac.
        let agent = s.inside.as_ref().map_or(s.agent_id.clone(), |f| f.agent.clone());
        if let Some(conversation) = s.conversation.clone().filter(|c| !c.is_empty() && s.host.is_none())
            && let Ok(Response::Conversation { page }) = self.ask(&Request::Conversation { agent, session_id: conversation, before: None })
            && let Some(t) = page.turns.iter().rev().find(|t| t.role == "assistant" && !t.text.trim().is_empty())
        {
            return Ok(last(&t.text, REPLY_CHARS));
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

    fn start(&mut self, agent: &str, folder: &str, prompt: &str) -> Result<String, Error> {
        let req = Request::Start { launcher: agent.into(), cwd: Some(folder.into()), prompt: Some(prompt.into()), worktree: false, by: None };
        match self.ask(&req)? {
            Response::Created { id } => Ok(id),
            _ => Err(unexpected()),
        }
    }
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
        anyhow::bail!("dino whatsapp run is running already{by}: one at a time answers WhatsApp.");
    }
    lock.set_len(0)?;
    writeln!(lock, "{}", std::process::id())?;
    Ok(lock)
}

fn serve() -> anyhow::Result<()> {
    let whatspipe = whatspipe()?;
    let dir = dir();
    let _lock = only_one(&dir)?;
    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        std::thread::spawn(move || watch(tx));
    }
    let mut bot = Bot::default();
    let mut dino = Dinod::default();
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
                    let _ = writeln!(stdin, "{}", json!({ "type": "send", "to": to, "text": text, "ref": sent.to_string() }));
                }
            }
            let _ = stdin.flush();
        }
        drop(stdin);
        let code = child.wait()?.code();
        if unlinked || code == Some(3) {
            anyhow::bail!("WhatsApp unlinked dino (from the phone, or it logged dino out). `dino whatsapp link` links it again.");
        }
        if code == Some(2) {
            anyhow::bail!("No WhatsApp account is linked yet: `dino whatsapp link` links one.");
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
        for t in ["?", "ls", "LS", "Status", " ? "] {
            assert_eq!(parse(t), Ask::List, "{t}");
        }
        assert_eq!(parse("Help"), Ask::Help);
        assert_eq!(parse("MUTE"), Ask::Mute);
        assert_eq!(parse("unmute"), Ask::Unmute);
        assert_eq!(parse("Claude-2"), Ask::Read("Claude-2"));
        assert_eq!(parse("claude:"), Ask::Read("claude"));
        assert_eq!(parse("claude: run the tests: all of them"), Ask::Send("claude", "run the tests: all of them"));
        assert_eq!(parse("login fix :  go on "), Ask::Send("login fix", "go on"));
        assert_eq!(parse("Cancel  login fix"), Ask::Cancel("login fix"));
        assert_eq!(parse("cancel"), Ask::Read("cancel"));
        assert_eq!(parse("cancel: it"), Ask::Send("cancel", "it"));
        assert_eq!(parse("new claude ~/code/my app: fix the login"), Ask::New { agent: "claude", folder: "~/code/my app", prompt: "fix the login" });
        assert_eq!(parse("New codex /tmp: hi"), Ask::New { agent: "codex", folder: "/tmp", prompt: "hi" });
        assert_eq!(parse("new claude: fix it"), Ask::NewUsage);
        assert_eq!(parse("new claude ~/x:"), Ask::NewUsage);
    }

    #[test]
    fn helpers() {
        assert_eq!(cut("abcdef", 3), "abc…");
        assert_eq!(cut("abc", 3), "abc");
        assert_eq!(last("  abcdef ", 3), "…def");
        assert_eq!(last("æøå", 3), "æøå");
        assert_eq!(numbers("+4712345678\n+46 70 123\nAllowed: +4798765432, +4712345678\n"), ["+4712345678", "+4798765432"]);
        assert_eq!(numbers("nobody is allowed"), Vec::<String>::new());
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand("~/code"), format!("{home}/code"));
        assert_eq!(expand("code"), format!("{home}/code"));
        assert_eq!(expand("/tmp"), "/tmp");
        assert_eq!(waited(NOW_MS, (NOW_MS - 30_000) as u64), "waited under a minute");
        assert_eq!(waited(NOW_MS, (NOW_MS - 3 * 60_000 - 5) as u64), "waited 3 min");
    }

    /// dinod as a test has it: a message goes in when its session's `activity` is "done", else
    /// it's queued there.
    #[derive(Default)]
    struct Fake {
        sessions: Vec<SessionInfo>,
        down: bool,
        sent: Vec<(String, String)>,
        started: Vec<(String, String, String)>,
        /// The number of the last message queued.
        last: u64,
    }

    impl Dino for Fake {
        fn sessions(&mut self) -> Result<Vec<SessionInfo>, Error> {
            if self.down { Err(Error::Down) } else { Ok(self.sessions.clone()) }
        }
        fn latest(&mut self, s: &SessionInfo) -> Result<String, Error> {
            Ok(format!("latest of {}", s.name))
        }
        fn message(&mut self, id: &str, text: &str, from: &str) -> Result<Option<(Queued, String)>, Error> {
            if self.down {
                return Err(Error::Down);
            }
            let s = self.sessions.iter_mut().find(|s| s.id == id).unwrap();
            if s.activity.as_deref() == Some("done") && s.queued.is_empty() {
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
        fn start(&mut self, agent: &str, folder: &str, prompt: &str) -> Result<String, Error> {
            self.started.push((agent.into(), folder.into(), prompt.into()));
            self.sessions.push(session("n1", "fresh", "claude", None));
            Ok("n1".into())
        }
    }

    impl Fake {
        /// dinod typing in the first message queued for session `i`.
        fn deliver(&mut self, i: usize) {
            let s = &mut self.sessions[i];
            let q = s.queued.remove(0);
            s.queued_sent = q.n;
            self.sent.push((s.id.clone(), q.text));
        }
    }

    const ME: &str = "+4712345678";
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
        let m = Incoming { id: "m".into(), from: ME.into(), text: text.into(), time_ms: Some(sent_ms), media: None };
        let out = bot.on_message(&m, NOW_MS, fake);
        match out.as_slice() {
            [Out::To(to, text)] if to == ME => text.clone(),
            other => panic!("{other:?}"),
        }
    }

    fn state(bot: &mut Bot, fake: &mut Fake, at: Instant) -> Vec<Out> {
        bot.on_state(fake.sessions.clone(), at, NOW_MS, fake)
    }

    #[test]
    fn lists_reads_and_matches_names() {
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
        assert_eq!(says(&mut bot, &mut fake, "?"), "asks · needs you: Run: rm -rf build? · app\nbusy · working · app · 1 queued\nidle-one · done · app · unsent text at the Mac\nzsh · idle · app");
        assert_eq!(says(&mut bot, &mut fake, "BUS"), "busy · working · app · 1 queued\n\nlatest of busy");
        assert_eq!(says(&mut bot, &mut fake, "nope"), "No session \"nope\". Send ? for the list.");
        fake.sessions.push(session("5", "busy-2", "claude", None));
        assert_eq!(says(&mut bot, &mut fake, "bu"), "\"bu\" could be busy, busy-2. Which one?");
        assert_eq!(says(&mut bot, &mut fake, "busy"), "busy · working · app · 1 queued\n\nlatest of busy", "the exact name");
        fake.down = true;
        assert_eq!(says(&mut bot, &mut fake, "?"), "dino isn't running.");
        assert_eq!(says(&mut bot, &mut fake, "busy: hi"), "dino isn't running.");
        assert!(says(&mut bot, &mut fake, "help").contains("<name>: <text>"));
    }

    /// A message only goes to the session it names in full: with `claude` gone, `claude: …` isn't
    /// sent to `claude-2`.
    #[test]
    fn a_message_goes_only_to_the_session_named_in_full() {
        let mut fake = Fake { sessions: vec![session("2", "claude-2", "claude", Some("done")), session("3", "codex", "codex", Some("done"))], ..Default::default() };
        fake.sessions[0].label = Some("Login fix".into());
        let mut bot = Bot::default();
        assert_eq!(says(&mut bot, &mut fake, "claude: force-push it"), "No session \"claude\", so nothing was sent. Sessions: Login fix, codex.");
        assert_eq!(says(&mut bot, &mut fake, "cod: hi"), "No session \"cod\", so nothing was sent. Sessions: Login fix, codex.");
        assert_eq!(says(&mut bot, &mut fake, "cancel cod"), "No session \"cod\", so nothing was sent. Sessions: Login fix, codex.");
        assert!(fake.sent.is_empty());
        // Reads take the start of a name.
        assert!(says(&mut bot, &mut fake, "claude").starts_with("Login fix · done"));
        // Its whole name, label or id, in any case.
        for key in ["CLAUDE-2", "login fix", "2"] {
            assert!(says(&mut bot, &mut fake, &format!("{key}: hi")).starts_with("Sent to Login fix."), "{key}");
        }
        assert_eq!(fake.sent.len(), 3);
    }

    /// dinod queues what can't go in now; whoever sent it hears when it does, or that it won't,
    /// a restarted bot too.
    #[test]
    fn queued_messages_are_told_when_they_go_in() {
        let mut fake = Fake { sessions: vec![session("1", "claude", "claude", Some("done")), session("2", "zsh", "shell", None)], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        state(&mut bot, &mut fake, t0);
        assert_eq!(says(&mut bot, &mut fake, "claude: first"), "Sent to claude. I'll message you when it's done.");
        assert_eq!(says(&mut bot, &mut fake, "zsh: ls"), "zsh is a shell: dino whatsapp only messages agents.");
        fake.sessions[0].activity = Some("working".into());
        assert_eq!(says(&mut bot, &mut fake, "claude: second"), "Queued: claude is working. I'll send it once claude is ready, and tell you.");
        assert_eq!(says(&mut bot, &mut fake, "claude: third"), "Queued: claude is working. I'll send it once claude is ready, and tell you.");
        assert!(state(&mut bot, &mut fake, t0).is_empty(), "still waiting");
        // dinod types the second in.
        fake.sessions[0].activity = Some("done".into());
        fake.deliver(0);
        let out = state(&mut bot, &mut fake, t0);
        assert!(out.contains(&Out::To(ME.into(), "Sent to claude now (waited 3 min): \"second\"".into())), "{out:?}");
        // A bot started again meanwhile still tells of the third.
        let mut bot = Bot::default();
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        fake.deliver(0);
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::To(ME.into(), "Sent to claude now (waited 3 min): \"third\"".into())]);

        // Cancelled: dropped, and not told of, even after a state from before it.
        fake.sessions[0].activity = Some("working".into());
        let before = fake.sessions.clone();
        says(&mut bot, &mut fake, "claude: fourth");
        // A state from before an answer to the bot, come after it: nothing's lost.
        assert!(bot.on_state(before.clone(), t0, NOW_MS, &mut fake).is_empty());
        state(&mut bot, &mut fake, t0);
        says(&mut bot, &mut fake, "claude: four and a half");
        let with_both = fake.sessions.clone();
        assert_eq!(says(&mut bot, &mut fake, "cancel Claude"), "Dropped the 2 messages waiting for claude.");
        assert!(bot.on_state(with_both, t0, NOW_MS, &mut fake).is_empty());
        assert!(state(&mut bot, &mut fake, t0).is_empty());
        assert_eq!(says(&mut bot, &mut fake, "cancel claude"), "Nothing was waiting for claude.");
        // The session ending, or gone, with one waiting: told it wasn't sent.
        says(&mut bot, &mut fake, "claude: fifth");
        state(&mut bot, &mut fake, t0);
        fake.sessions[0].queued.clear();
        fake.sessions[0].exited = true;
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::To(ME.into(), "claude ended, so this wasn't sent: \"fifth\"".into())]);
        assert_eq!(says(&mut bot, &mut fake, "claude: sixth"), "claude has exited: not sent.");
        fake.sessions[0].exited = false;
        says(&mut bot, &mut fake, "claude: seventh");
        state(&mut bot, &mut fake, t0);
        fake.sessions.remove(0);
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::To(ME.into(), "claude is gone, so this wasn't sent: \"seventh\"".into())]);
        assert_eq!(fake.sent.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(), ["first", "second", "third"]);
    }

    #[test]
    fn late_messages_are_not_carried_out_but_reads_are_answered() {
        let mut fake = Fake { sessions: vec![session("1", "claude", "claude", Some("done"))], ..Default::default() };
        let mut bot = Bot::default();
        let late = NOW_MS - 11 * 60_000;
        assert_eq!(says_at(&mut bot, &mut fake, "claude: do it", late), "That arrived 11 minutes after you sent it, so it wasn't carried out. Send it again if you still want it.");
        assert!(says_at(&mut bot, &mut fake, "new claude ~/x: go", late).contains("wasn't carried out"));
        assert!(fake.sent.is_empty() && fake.started.is_empty());
        assert_eq!(says_at(&mut bot, &mut fake, "claude", late), "claude · done · app\n\nlatest of claude");
        assert!(says_at(&mut bot, &mut fake, "?", late).starts_with("claude · done"));
        // Nine minutes is in time.
        assert!(says_at(&mut bot, &mut fake, "claude: do it", NOW_MS - 9 * 60_000).starts_with("Sent to claude"));
        // A caption isn't a message.
        let m = Incoming { from: ME.into(), text: "claude: look".into(), media: Some("image".into()), ..Default::default() };
        assert!(matches!(bot.on_message(&m, NOW_MS, &mut fake).as_slice(), [Out::To(_, t)] if t.contains("text only")));
    }

    #[test]
    fn new_starts_an_agent_but_not_a_shell() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        assert_eq!(says(&mut bot, &mut fake, "new Claude /tmp/app: fix the login"), "Started fresh. I'll message you when it's done.");
        assert_eq!(fake.started, [("claude".to_string(), "/tmp/app".to_string(), "fix the login".to_string())]);
        assert_eq!(says(&mut bot, &mut fake, "new shell /tmp: ls"), "dino whatsapp starts agents, not shells.");
        assert!(says(&mut bot, &mut fake, "new claude: x").starts_with("To start one"));
    }

    #[test]
    fn a_changed_identity_is_told_to_the_other_numbers() {
        let bot = Bot::default();
        let out = bot.on_identity_changed("+4799999999");
        assert!(matches!(out.as_slice(), [Out::Others(but, t)] if but == "+4799999999" && t.contains("dino whatsapp allow +4799999999")), "{out:?}");
    }

    #[test]
    fn pings_when_a_turn_ends_or_it_waits_on_you_at_most_once_a_minute() {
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

        // A turn already on at the start, over.
        fake.sessions[0].activity = Some("done".into());
        assert_eq!(state(&mut bot, &mut fake, t0), [Out::Ping("claude · done · app\n\nlatest of claude".into())]);
        assert!(state(&mut bot, &mut fake, at(1)).is_empty(), "once");
        // Again within the minute: held, and sent when it's up, as it is then.
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(10));
        fake.sessions[0].activity = Some("needs:Run: ls?".into());
        assert!(state(&mut bot, &mut fake, at(20)).is_empty());
        assert_eq!(bot.next_due(), Some(t0 + PING_GAP));
        assert!(bot.on_tick(at(59), &mut fake).is_empty());
        fake.sessions[0].activity = Some("done".into());
        state(&mut bot, &mut fake, at(59));
        assert_eq!(bot.on_tick(t0 + PING_GAP, &mut fake), [Out::Ping("claude · done · app\n\nlatest of claude".into())]);
        assert_eq!(bot.next_due(), None);
        // One held back that's working again by then isn't sent: its turn's end will be.
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(61));
        fake.sessions[0].activity = Some("done".into());
        state(&mut bot, &mut fake, at(62));
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(63));
        assert!(bot.on_tick(at(120), &mut fake).is_empty());

        // Muted: nothing, nothing saved up for after, nothing promised.
        assert!(says(&mut bot, &mut fake, "mute").starts_with("Muted"));
        fake.sessions.push(session("4", "other", "codex", Some("done")));
        assert_eq!(says(&mut bot, &mut fake, "other: go"), "Sent to other.");
        fake.sessions.pop();
        fake.sessions[1].activity = Some("working".into());
        state(&mut bot, &mut fake, at(200));
        fake.sessions[1].activity = Some("needs:Bash".into());
        assert!(state(&mut bot, &mut fake, at(300)).is_empty());
        assert!(says(&mut bot, &mut fake, "unmute").starts_with("Unmuted"));
        assert!(bot.on_tick(at(400), &mut fake).is_empty());
        fake.sessions[1].activity = Some("working".into());
        state(&mut bot, &mut fake, at(400));
        fake.sessions[1].activity = Some("needs:Bash".into());
        assert_eq!(state(&mut bot, &mut fake, at(401)), [Out::Ping("asks · needs you: Bash · app\n\nlatest of asks".into())]);

        // dinod gone and back: how things are then is the start again.
        fake.sessions[0].activity = Some("working".into());
        state(&mut bot, &mut fake, at(500));
        bot.on_down();
        fake.sessions[0].activity = Some("done".into());
        assert!(state(&mut bot, &mut fake, at(600)).is_empty());
        assert!(state(&mut bot, &mut fake, at(601)).is_empty());
    }
}
