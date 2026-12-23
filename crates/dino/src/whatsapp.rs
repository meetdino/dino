//! `dino whatsapp`: check on your agents and message them from WhatsApp, where a plane's free
//! Wi-Fi lets nothing else through.
//!
//! WhatsApp itself is `wapipe`, a program of its own (GPL, so never linked into dino): it links a
//! WhatsApp account, a spare number kept for this, and turns it into JSON lines on its stdin and
//! stdout, passing on only messages from the numbers it allows. `dino whatsapp run` runs it and
//! answers those messages from dinod's sessions; the other commands are wapipe's own, run on
//! dino's folder for it (`$DINO_HOME/whatsapp`).

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use dino_core::ipc::{Request, Response, SessionInfo};
use dino_core::status::{self, Status};
use serde_json::{Value, json};

use crate::client::Control;
use crate::mcp;

pub const USAGE: &str = "Usage: dino whatsapp link | allow <number> | disallow <number> | allowed | unlink | run

Check on your agents and message them from WhatsApp, through a spare number linked to dino.

  link               link the spare number: scan the code with its phone (WhatsApp → Linked devices)
  allow <number>     let that number use it, in international form (+4712345678): your own
  disallow <number>  stop letting it
  allowed            list the numbers allowed
  unlink             unlink the spare number from dino
  run                answer the allowed numbers, and tell them when an agent is done or needs
                     them, until stopped (Ctrl-C)

On WhatsApp, send `help` for what it answers. It needs wapipe (`go install
github.com/larstalian/wapipe@latest`, or DINO_WAPIPE set to where it is). What to know before
using it: https://github.com/meetdino/dino/blob/main/docs/whatsapp.md";

const INSTALL: &str = "dino whatsapp needs wapipe, a separate program that connects to WhatsApp. Install it with Go:
  go install github.com/larstalian/wapipe@latest
or set DINO_WAPIPE to where it is.";

/// What the bot answers `help` with.
const HELP: &str = "dino, on WhatsApp:
? — your sessions: waiting on you, working, idle
<name> — its latest reply
<name>: <text> — send it that (now, or once it's done)
new <agent> <folder>: <prompt> — start an agent there
mute / unmute — messages when one is done or needs you
A name can be its first letters, in any case.";

/// A message older than this when it arrives isn't carried out: it was meant for then.
const LATE_MS: i64 = 10 * 60 * 1000;
/// At most one message about a session this often; one held back goes out when it's up.
const PING_GAP: Duration = Duration::from_secs(60);
/// After handing a queued message over, the next waits until the agent has started on it, or this.
const SETTLE: Duration = Duration::from_secs(10);
/// Characters of an agent's reply sent, the end of it.
const REPLY_CHARS: usize = 1500;
/// Sessions `?` lists.
const LIST_MAX: usize = 40;

pub fn run(args: &[String]) -> anyhow::Result<()> {
    match args.first().map(String::as_str) {
        Some("run") => serve(),
        Some("link" | "allow" | "disallow" | "allowed" | "unlink") => {
            let status = Command::new(wapipe()?).arg("--dir").arg(dir()).args(args).status()?;
            std::process::exit(status.code().unwrap_or(1));
        }
        _ => anyhow::bail!("{USAGE}"),
    }
}

/// wapipe's folder for dino: the linked account's keys and the numbers allowed.
fn dir() -> PathBuf {
    dino_core::config_dir().join("whatsapp")
}

/// `$DINO_WAPIPE`, else `wapipe` on the PATH, else where `go install` puts it (which needn't be on
/// the PATH).
fn wapipe() -> anyhow::Result<PathBuf> {
    if let Some(p) = std::env::var_os("DINO_WAPIPE").filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        anyhow::ensure!(p.is_file(), "DINO_WAPIPE is {}, which isn't there.\n{INSTALL}", p.display());
        return Ok(p);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let go = |var: &str| std::env::var_os(var).filter(|p| !p.is_empty()).map(PathBuf::from);
    let dirs = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
    let more = [go("GOBIN"), go("GOPATH").map(|p| p.join("bin")), home.map(|h| h.join("go/bin"))];
    dirs.into_iter().chain(more.into_iter().flatten()).map(|d| d.join("wapipe")).find(|p| is_executable(p)).ok_or_else(|| anyhow::anyhow!("{INSTALL}"))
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

/// A message from WhatsApp, as wapipe passes it on.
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

/// What the bot sends: a reply to one number, or a ping to everyone allowed.
#[derive(Debug, PartialEq)]
pub(crate) enum Out {
    To(String, String),
    Ping(String),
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
    /// Type `text` into it and submit it, from the user.
    fn message(&mut self, id: &str, text: &str) -> Result<(), Error>;
    /// Start `agent` in `folder` with its first message; its id.
    fn start(&mut self, agent: &str, folder: &str, prompt: &str) -> Result<String, Error>;
}

/// A message waiting for its session to be between turns.
struct Queued {
    text: String,
    from: String,
    name: String,
}

#[derive(Default)]
pub(crate) struct Bot {
    /// The sessions as last seen, and what each was then: pings are for changes from it.
    sessions: Vec<SessionInfo>,
    seen: HashMap<String, Status>,
    /// Whether dinod's state has been seen since the bot started or dinod came back: the first
    /// is how things are, nothing to ping about.
    up: bool,
    queues: HashMap<String, VecDeque<Queued>>,
    /// When a message was handed to a session, until it's seen working on it.
    handed: HashMap<String, Instant>,
    muted: bool,
    pinged: HashMap<String, Instant>,
    /// Pings held back by `PING_GAP`, and when they may go.
    held: HashMap<String, Instant>,
}

impl Bot {
    /// The answer to a message.
    pub(crate) fn on_message(&mut self, m: &Incoming, now_ms: i64, now: Instant, dino: &mut dyn Dino) -> Vec<Out> {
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
                Ok(sessions) => match which(&sessions, key) {
                    Err(no) => no,
                    Ok(s) => match dino.latest(s) {
                        Ok(text) => format!("{}\n\n{text}", line(s)),
                        Err(e) => format!("{}\n\n{}", line(s), said(e)),
                    },
                },
            }),
            Ask::Send(..) | Ask::New { .. } if late.is_some() => late_reply(late.unwrap_or_default()),
            Ask::Send(key, text) => reply(match dino.sessions() {
                Err(e) => said(e),
                Ok(sessions) => match which(&sessions, key) {
                    Err(no) => no,
                    Ok(s) => self.send(s, text, &m.from, now, dino),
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

    /// Send `text` to `s` now if it's between turns, else once it is.
    fn send(&mut self, s: &SessionInfo, text: &str, from: &str, now: Instant, dino: &mut dyn Dino) -> String {
        if s.agent_id == "shell" {
            return format!("{} is a shell: dino whatsapp only messages agents.", shown(s));
        }
        if s.exited {
            return format!("{} has exited: not sent.", shown(s));
        }
        let waiting = self.queues.get(&s.id).map_or(0, VecDeque::len);
        if waiting == 0 && self.takes_one(s, now) {
            match dino.message(&s.id, text) {
                Ok(()) => {
                    self.handed.insert(s.id.clone(), now);
                    return format!("Sent to {}.{}", shown(s), self.promise());
                }
                Err(Error::Down) => return "dino isn't running.".into(),
                // Not between turns after all (it just started one, someone's typing): queued.
                Err(Error::Said(_)) => {}
            }
        }
        self.queues.entry(s.id.clone()).or_default().push_back(Queued { text: text.into(), from: from.into(), name: shown(s).into() });
        let before = if waiting > 0 { format!(" ({waiting} before it)") } else { String::new() };
        format!("Queued{before}; I'll send it when {} is done.", shown(s))
    }

    /// What's said once a session is on something: that it'll be told when it's done, unless muted.
    fn promise(&self) -> &'static str {
        if self.muted { "" } else { " I'll message you when it's done." }
    }

    /// Between turns, as dinod has it, and not still about to start on the last message handed over.
    fn takes_one(&self, s: &SessionInfo, now: Instant) -> bool {
        mcp::status(s) == "idle" && self.handed.get(&s.id).is_none_or(|t| now.duration_since(*t) > SETTLE)
    }

    /// dinod's sessions now: pings for what changed, and queued messages handed over.
    pub(crate) fn on_state(&mut self, sessions: Vec<SessionInfo>, now: Instant, dino: &mut dyn Dino) -> Vec<Out> {
        let mut out = vec![];
        let first = !self.up;
        self.up = true;
        for s in &sessions {
            let now_is = Status::of(s);
            let was = self.seen.insert(s.id.clone(), now_is);
            if now_is == Status::Working {
                self.handed.remove(&s.id);
            }
            if !first && status::is_agent(s) && pings(was, now_is) {
                self.ping(s, now, &mut out, dino);
            }
        }
        self.seen.retain(|id, _| sessions.iter().any(|s| &s.id == id));
        self.sessions = sessions;
        let mut ids: Vec<String> = self.queues.keys().cloned().collect();
        ids.sort();
        for id in ids {
            let Some(s) = self.sessions.iter().find(|s| s.id == id).cloned() else {
                for q in self.queues.remove(&id).unwrap_or_default() {
                    out.push(Out::To(q.from, format!("{} is gone, so this wasn't sent: {}", q.name, snippet(&q.text))));
                }
                continue;
            };
            if s.exited {
                for q in self.queues.remove(&id).unwrap_or_default() {
                    out.push(Out::To(q.from, format!("{} exited, so this wasn't sent: {}", q.name, snippet(&q.text))));
                }
                continue;
            }
            if !self.takes_one(&s, now) {
                continue;
            }
            let queue = self.queues.get_mut(&id).unwrap();
            let q = queue.pop_front().unwrap();
            match dino.message(&id, &q.text) {
                Ok(()) => {
                    self.handed.insert(id.clone(), now);
                    out.push(Out::To(q.from, format!("Sent to {} now: {}", shown(&s), snippet(&q.text))));
                }
                // Not yet after all: tried again with the next state.
                Err(_) => queue.push_front(q),
            }
            if queue.is_empty() {
                self.queues.remove(&id);
            }
        }
        out
    }

    /// dinod went away: when it's back, how things are then is where pings start from.
    pub(crate) fn on_down(&mut self) {
        self.up = false;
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

/// A turn ended, or it started waiting on you.
fn pings(was: Option<Status>, now: Status) -> bool {
    match (was, now) {
        (Some(Status::Working), Status::Done | Status::Idle) => true,
        (Some(was), Status::NeedsYou) => was != Status::NeedsYou,
        _ => false,
    }
}

/// A ping's words: how it is, and what it said last.
fn about(s: &SessionInfo, dino: &mut dyn Dino) -> String {
    match dino.latest(s) {
        Ok(text) if !text.is_empty() => format!("{}\n\n{text}", line(s)),
        _ => line(s),
    }
}

/// The session `key` names, or what to say instead.
fn which<'a>(sessions: &'a [SessionInfo], key: &str) -> Result<&'a SessionInfo, String> {
    mcp::pick(sessions, key).map_err(|many| {
        if many.is_empty() {
            format!("No session {key:?}. Send ? for the list.")
        } else {
            let names: Vec<String> = many.iter().map(|s| if many.iter().filter(|o| shown(o) == shown(s)).count() > 1 { format!("{} ({})", shown(s), s.id) } else { shown(s).to_string() }).collect();
            format!("{key:?} could be {}. Which one?", names.join(", "))
        }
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

/// One session in a line: its name, where it's at, and what it's on.
fn line(s: &SessionInfo) -> String {
    let st = Status::of(s);
    let at = match (st, status::needs(s)) {
        (Status::NeedsYou, Some(what)) if !what.is_empty() => format!("needs you: {}", cut(what, 80)),
        _ => st.label().to_lowercase(),
    };
    let folder = Path::new(&s.cwd).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    let name = shown(s);
    let on = s.title.as_deref().map(str::trim).filter(|t| !t.is_empty() && *t != name).map_or(folder, |t| cut(t, 60));
    if on.is_empty() { format!("{name} · {at}") } else { format!("{name} · {at} · {on}") }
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

/// The numbers in what `wapipe allowed` prints.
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

impl Dino for Dinod {
    fn sessions(&mut self) -> Result<Vec<SessionInfo>, Error> {
        match self.ask(&Request::State)? {
            Response::State { sessions, .. } => Ok(sessions),
            _ => Err(Error::Said("an answer it didn't expect".into())),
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
            _ => Err(Error::Said("an answer it didn't expect".into())),
        }
    }

    fn message(&mut self, id: &str, text: &str) -> Result<(), Error> {
        self.ask(&Request::UserMessage { id: id.into(), text: text.into() }).map(drop)
    }

    fn start(&mut self, agent: &str, folder: &str, prompt: &str) -> Result<String, Error> {
        let req = Request::Start { launcher: agent.into(), cwd: Some(folder.into()), prompt: Some(prompt.into()), worktree: false, by: None };
        match self.ask(&req)? {
            Response::Created { id } => Ok(id),
            _ => Err(Error::Said("an answer it didn't expect".into())),
        }
    }
}

// ---- Running it. ----

enum Event {
    /// A line wapipe wrote, from its `n`th run.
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

fn serve() -> anyhow::Result<()> {
    let wapipe = wapipe()?;
    let dir = dir();
    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        std::thread::spawn(move || watch(tx));
    }
    let mut bot = Bot::default();
    let mut dino = Dinod::default();
    let mut backoff = Duration::from_secs(1);
    let mut sent = 0u64;
    for run in 1u64.. {
        let mut child = Command::new(&wapipe)
            .arg("--dir")
            .arg(&dir)
            .arg("run")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| anyhow::anyhow!("couldn't run {}: {e}\n{INSTALL}", wapipe.display()))?;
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
                Some(Event::State(sessions)) => bot.on_state(sessions, now, &mut dino),
                Some(Event::Down) => {
                    bot.on_down();
                    vec![]
                }
                Some(Event::Ended(n)) if n == run => break,
                Some(Event::Line(n, line)) if n == run => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        eprintln!("dino whatsapp: wapipe said something that isn't JSON: {line}");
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
                            println!("Disconnected from WhatsApp; wapipe connects again by itself.");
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
                        "message" => {
                            let m = Incoming::parse(&v);
                            let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
                            let outs = bot.on_message(&m, now_ms, now, &mut dino);
                            let _ = writeln!(stdin, "{}", json!({ "type": "read", "id": m.id, "from": m.from }));
                            outs
                        }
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
                    Out::Ping(text) => (everyone.get_or_insert_with(|| allowed(&wapipe, &dir)).clone(), text),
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
        eprintln!("dino whatsapp: wapipe stopped ({}); starting it again in {}s.", code.map_or("killed".into(), |c| format!("exit {c}")), backoff.as_secs());
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
    Ok(())
}

/// Who pings go to: the numbers wapipe allows, as it says now.
fn allowed(wapipe: &Path, dir: &Path) -> Vec<String> {
    let out = Command::new(wapipe).arg("--dir").arg(dir).arg("allowed").stdin(Stdio::null()).stderr(Stdio::null()).output();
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
    }

    /// dinod as a test has it.
    #[derive(Default)]
    struct Fake {
        sessions: Vec<SessionInfo>,
        down: bool,
        /// Messages handed over, and refusals to give.
        sent: Vec<(String, String)>,
        refuse: Option<String>,
        started: Vec<(String, String, String)>,
    }

    impl Dino for Fake {
        fn sessions(&mut self) -> Result<Vec<SessionInfo>, Error> {
            if self.down { Err(Error::Down) } else { Ok(self.sessions.clone()) }
        }
        fn latest(&mut self, s: &SessionInfo) -> Result<String, Error> {
            Ok(format!("latest of {}", s.name))
        }
        fn message(&mut self, id: &str, text: &str) -> Result<(), Error> {
            if self.down {
                return Err(Error::Down);
            }
            if let Some(why) = &self.refuse {
                return Err(Error::Said(why.clone()));
            }
            self.sent.push((id.into(), text.into()));
            Ok(())
        }
        fn start(&mut self, agent: &str, folder: &str, prompt: &str) -> Result<String, Error> {
            self.started.push((agent.into(), folder.into(), prompt.into()));
            let s = session("n1", "fresh", "claude", None);
            self.sessions.push(s);
            Ok("n1".into())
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

    fn says(bot: &mut Bot, fake: &mut Fake, text: &str, now: Instant) -> String {
        says_at(bot, fake, text, NOW_MS, now)
    }

    fn says_at(bot: &mut Bot, fake: &mut Fake, text: &str, sent_ms: i64, now: Instant) -> String {
        let m = Incoming { id: "m".into(), from: ME.into(), text: text.into(), time_ms: Some(sent_ms), media: None };
        let out = bot.on_message(&m, NOW_MS, now, fake);
        match out.as_slice() {
            [Out::To(to, text)] if to == ME => text.clone(),
            other => panic!("{other:?}"),
        }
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
        let mut bot = Bot::default();
        let now = Instant::now();
        assert_eq!(says(&mut bot, &mut fake, "?", now), "asks · needs you: Run: rm -rf build? · app\nbusy · working · app\nidle-one · done · app\nzsh · idle · app");
        assert_eq!(says(&mut bot, &mut fake, "BUS", now), "busy · working · app\n\nlatest of busy");
        assert_eq!(says(&mut bot, &mut fake, "nope", now), "No session \"nope\". Send ? for the list.");
        fake.sessions.push(session("5", "busy-2", "claude", None));
        assert_eq!(says(&mut bot, &mut fake, "bu", now), "\"bu\" could be busy, busy-2. Which one?");
        assert_eq!(says(&mut bot, &mut fake, "busy", now), "busy · working · app\n\nlatest of busy", "the exact name");
        fake.down = true;
        assert_eq!(says(&mut bot, &mut fake, "?", now), "dino isn't running.");
        assert_eq!(says(&mut bot, &mut fake, "busy: hi", now), "dino isn't running.");
        assert!(says(&mut bot, &mut fake, "help", now).contains("<name>: <text>"));
    }

    #[test]
    fn a_message_goes_now_between_turns_else_once_its_turn_is_over_in_order() {
        let mut fake = Fake { sessions: vec![session("1", "claude", "claude", Some("done")), session("2", "zsh", "shell", None)], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        bot.on_state(fake.sessions.clone(), t0, &mut fake);
        assert_eq!(says(&mut bot, &mut fake, "claude: first", t0), "Sent to claude. I'll message you when it's done.");
        assert_eq!(fake.sent, [("1".to_string(), "first".to_string())]);
        assert_eq!(says(&mut bot, &mut fake, "zsh: ls", t0), "zsh is a shell: dino whatsapp only messages agents.");

        // Working on it: the next two wait, in order.
        fake.sessions[0].activity = Some("working".into());
        assert!(bot.on_state(fake.sessions.clone(), t0, &mut fake).is_empty());
        assert_eq!(says(&mut bot, &mut fake, "Claude: second", t0), "Queued; I'll send it when claude is done.");
        assert_eq!(says(&mut bot, &mut fake, "cl: third", t0), "Queued (1 before it); I'll send it when claude is done.");
        assert_eq!(fake.sent.len(), 1);

        // Its turn over: the second goes, with a word to whoever sent it, and the ping.
        fake.sessions[0].activity = Some("done".into());
        let out = bot.on_state(fake.sessions.clone(), t0, &mut fake);
        assert_eq!(out, [Out::Ping("claude · done · app\n\nlatest of claude".into()), Out::To(ME.into(), "Sent to claude now: \"second\"".into())]);
        assert_eq!(fake.sent.last().unwrap().1, "second");
        // Not the third while it hasn't started on the second.
        assert!(bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(1), &mut fake).is_empty());
        fake.sessions[0].activity = Some("working".into());
        bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(2), &mut fake);
        fake.sessions[0].activity = Some("done".into());
        // Refused by dinod (someone typing into it): kept for the next look.
        fake.refuse = Some("the user is typing in claude; try again shortly".into());
        let out = bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(90), &mut fake);
        assert!(matches!(out.as_slice(), [Out::Ping(_)]), "{out:?}");
        fake.refuse = None;
        let out = bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(91), &mut fake);
        assert_eq!(out, [Out::To(ME.into(), "Sent to claude now: \"third\"".into())]);
        assert_eq!(fake.sent.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(), ["first", "second", "third"]);

        // Waiting on a permission: queued too.
        fake.sessions[0].activity = Some("needs:Bash".into());
        bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(200), &mut fake);
        assert_eq!(says(&mut bot, &mut fake, "claude: fourth", t0), "Queued; I'll send it when claude is done.");
        // Dinod refusing what looked idle: queued rather than lost.
        fake.sessions.push(session("3", "codex", "codex", Some("done")));
        fake.refuse = Some("codex is busy; message it once it's idle".into());
        assert_eq!(says(&mut bot, &mut fake, "codex: hi", t0), "Queued; I'll send it when codex is done.");
        fake.refuse = None;
        // Gone or exited meanwhile: said so, not sent.
        fake.sessions[0].exited = true;
        fake.sessions.retain(|s| s.id != "3");
        let mut out = bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(300), &mut fake);
        out.sort_by_key(|o| format!("{o:?}"));
        assert_eq!(out, [Out::To(ME.into(), "claude exited, so this wasn't sent: \"fourth\"".into()), Out::To(ME.into(), "codex is gone, so this wasn't sent: \"hi\"".into())]);
        assert_eq!(says(&mut bot, &mut fake, "claude: fifth", t0), "claude has exited: not sent.");
    }

    #[test]
    fn late_messages_are_not_carried_out_but_reads_are_answered() {
        let mut fake = Fake { sessions: vec![session("1", "claude", "claude", Some("done"))], ..Default::default() };
        let mut bot = Bot::default();
        let now = Instant::now();
        let late = NOW_MS - 11 * 60_000;
        assert_eq!(says_at(&mut bot, &mut fake, "claude: do it", late, now), "That arrived 11 minutes after you sent it, so it wasn't carried out. Send it again if you still want it.");
        assert!(says_at(&mut bot, &mut fake, "new claude ~/x: go", late, now).contains("wasn't carried out"));
        assert!(fake.sent.is_empty() && fake.started.is_empty());
        assert_eq!(says_at(&mut bot, &mut fake, "claude", late, now), "claude · done · app\n\nlatest of claude");
        assert!(says_at(&mut bot, &mut fake, "?", late, now).starts_with("claude · done"));
        // Nine minutes is in time.
        assert!(says_at(&mut bot, &mut fake, "claude: do it", NOW_MS - 9 * 60_000, now).starts_with("Sent to claude"));
        // A caption isn't a message.
        let m = Incoming { from: ME.into(), text: "claude: look".into(), media: Some("image".into()), ..Default::default() };
        assert!(matches!(bot.on_message(&m, NOW_MS, now, &mut fake).as_slice(), [Out::To(_, t)] if t.contains("text only")));
    }

    #[test]
    fn new_starts_an_agent_but_not_a_shell() {
        let mut fake = Fake::default();
        let mut bot = Bot::default();
        let now = Instant::now();
        assert_eq!(says(&mut bot, &mut fake, "new Claude /tmp/app: fix the login", now), "Started fresh. I'll message you when it's done.");
        assert_eq!(fake.started, [("claude".to_string(), "/tmp/app".to_string(), "fix the login".to_string())]);
        assert_eq!(says(&mut bot, &mut fake, "new shell /tmp: ls", now), "dino whatsapp starts agents, not shells.");
        assert!(says(&mut bot, &mut fake, "new claude: x", now).starts_with("To start one"));
    }

    #[test]
    fn pings_when_a_turn_ends_or_it_waits_on_you_at_most_once_a_minute() {
        let mut fake =
            Fake { sessions: vec![session("1", "claude", "claude", Some("working")), session("2", "asks", "claude", Some("needs:Bash")), session("3", "zsh", "shell", None)], ..Default::default() };
        let mut bot = Bot::default();
        let t0 = Instant::now();
        // How things are at the start: nothing to say.
        assert!(bot.on_state(fake.sessions.clone(), t0, &mut fake).is_empty());
        assert!(bot.on_state(fake.sessions.clone(), t0, &mut fake).is_empty(), "nor when nothing changed");
        // A shell's command ending isn't news.
        fake.sessions[2].output_ms_ago = Some(100);
        bot.on_state(fake.sessions.clone(), t0, &mut fake);
        fake.sessions[2].output_ms_ago = Some(60_000);
        assert!(bot.on_state(fake.sessions.clone(), t0, &mut fake).is_empty());

        fake.sessions[0].activity = Some("done".into());
        assert_eq!(bot.on_state(fake.sessions.clone(), t0, &mut fake), [Out::Ping("claude · done · app\n\nlatest of claude".into())]);
        // Again within the minute: held, and sent when it's up, as it is then.
        fake.sessions[0].activity = Some("working".into());
        bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(10), &mut fake);
        fake.sessions[0].activity = Some("needs:Run: ls?".into());
        assert!(bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(20), &mut fake).is_empty());
        assert_eq!(bot.next_due(), Some(t0 + PING_GAP));
        assert!(bot.on_tick(t0 + Duration::from_secs(59), &mut fake).is_empty());
        fake.sessions[0].activity = Some("done".into());
        bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(59), &mut fake);
        assert_eq!(bot.on_tick(t0 + PING_GAP, &mut fake), [Out::Ping("claude · done · app\n\nlatest of claude".into())]);
        assert_eq!(bot.next_due(), None);
        // One held back that's working again by then isn't sent: its turn's end will be.
        fake.sessions[0].activity = Some("working".into());
        bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(61), &mut fake);
        fake.sessions[0].activity = Some("done".into());
        bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(62), &mut fake);
        fake.sessions[0].activity = Some("working".into());
        bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(63), &mut fake);
        assert!(bot.on_tick(t0 + Duration::from_secs(120), &mut fake).is_empty());

        // Muted: nothing, and nothing saved up for after, or promised.
        assert!(says(&mut bot, &mut fake, "mute", t0).starts_with("Muted"));
        fake.sessions.push(session("4", "other", "codex", Some("done")));
        assert_eq!(says(&mut bot, &mut fake, "other: go", t0), "Sent to other.");
        fake.sessions.pop();
        fake.sessions[1].activity = Some("done".into());
        bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(200), &mut fake);
        fake.sessions[1].activity = Some("needs:Bash".into());
        assert!(bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(300), &mut fake).is_empty());
        assert!(says(&mut bot, &mut fake, "unmute", t0).starts_with("Unmuted"));
        assert!(bot.on_tick(t0 + Duration::from_secs(400), &mut fake).is_empty());
        fake.sessions[1].activity = Some("working".into());
        bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(400), &mut fake);
        fake.sessions[1].activity = Some("needs:Bash".into());
        assert_eq!(bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(401), &mut fake), [Out::Ping("asks · needs you: Bash · app\n\nlatest of asks".into())]);

        // dinod gone and back: how things are then is the start again.
        bot.on_down();
        fake.sessions[0].activity = Some("done".into());
        assert!(bot.on_state(fake.sessions.clone(), t0 + Duration::from_secs(500), &mut fake).is_empty());
    }
}
