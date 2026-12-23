//! Sessions seeing and driving each other, through `dino mcp`: start one, read one, message one.
//! Also the side chat, which reads a session through the same tools.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use dino_core::ipc::{self, LauncherInfo};
use dino_proxy::Activity;

use crate::schedule::check_trust;
use crate::{Daemon, Launch, Session, idle, save, send_input, spawn, spawn_in_worktree, stats, work_dir};

/// Screen lines `read_session` gives by default, and at most.
const SCREEN_LINES: u32 = 60;
const MAX_SCREEN_LINES: u32 = 400;
/// Characters of conversation `read_session` gives.
const CONVERSATION_BUDGET: usize = 12_000;

/// For Claude: `--mcp-config` that gives it dino's tools, and the settings (already in `args`, from
/// the proxy wiring) extended so the tools that only look don't ask.
pub(crate) fn wire_claude(id: &str, args: &mut Vec<String>) {
    let Ok(dino) = std::env::current_exe() else { return };
    if let Some(i) = args.iter().position(|a| a == "--settings")
        && let Some(mut v) = args.get(i + 1).and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
    {
        v["permissions"]["allow"] = serde_json::json!(dino_core::mcp::READ_TOOLS);
        args[i + 1] = v.to_string();
    }
    // `--mcp-config` takes several values: it goes before the flags that follow it, never last.
    args.splice(0..0, ["--mcp-config".to_string(), dino_core::mcp::config(&dino, Some(id), false)]);
}

pub(crate) fn find(d: &Daemon, id: &str) -> anyhow::Result<Arc<Session>> {
    d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned().ok_or_else(|| anyhow::anyhow!("no session {id}"))
}

/// A new session for session `by`'s agent. Claude isn't started where it would ask whether to
/// trust the folder: the agent asking can't answer that for the user. Nor is a shell: its
/// commands would run with none of the checks an agent asks the user through.
pub(crate) fn start(d: &Daemon, launcher: &str, cwd: Option<String>, prompt: Option<String>, worktree: bool, by: Option<String>) -> anyhow::Result<String> {
    let l: LauncherInfo = d.allowed_launcher(launcher)?;
    anyhow::ensure!(l.agent_id != "shell", "an agent can't start a shell session: its commands would run without asking the user. Start an agent instead");
    // Where the asking session is, when no folder is given.
    let cwd = cwd.or_else(|| by.as_deref().and_then(|b| find(d, b).ok()).filter(|s| s.host.is_none()).map(|s| s.cwd.display().to_string()));
    let dir = work_dir(cwd.as_deref());
    anyhow::ensure!(dir.is_dir(), "{} isn't a folder", dir.display());
    check_trust(&l, &dir, worktree)?;
    let prompt = prompt.map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
    let launch = Launch { prompt, started_by: by, ..Launch::new(&l.short, vec![], Some(dir.display().to_string())) };
    let id = if worktree { spawn_in_worktree(d, launch)? } else { spawn(d, launch)? };
    save(d);
    Ok(id)
}

/// What session `id` has been doing: its conversation when dino can read it, then its screen.
pub(crate) fn read(d: &Daemon, id: &str, lines: Option<u32>) -> anyhow::Result<String> {
    let s = find(d, id)?;
    let mut out = format!("{} ({}), {} in {}\n", s.name, s.agent_id, status(d, &s), s.cwd.display());
    let name_of = |id: &str| find(d, id).map_or_else(|_| format!("session {id} (gone)"), |o| o.name.clone());
    if let Some(by) = &s.started_by {
        out.push_str(&format!("Started by {}'s agent\n", name_of(by)));
    }
    if let Some(by) = s.messaged_by.lock().unwrap().clone() {
        out.push_str(&format!("Last messaged by {}'s agent\n", name_of(&by)));
    }
    let session = s.agent_session.lock().unwrap().clone();
    let conversation = session.zip(s.adapter()).and_then(|(u, a)| a.tail(&u, CONVERSATION_BUDGET));
    if let Some(c) = conversation {
        out.push_str(&format!("\n## Conversation (latest last)\n{c}\n"));
    }
    let lines = lines.unwrap_or(SCREEN_LINES).clamp(1, MAX_SCREEN_LINES) as usize;
    let screen = s.pane.text(lines);
    let screen: Vec<&str> = screen.lines().collect();
    out.push_str(&format!("\n## Screen now\n{}", screen[screen.len().saturating_sub(lines)..].join("\n")));
    Ok(out)
}

/// One word or phrase for where a session is at, as agents are told.
pub(crate) fn status(d: &Daemon, s: &Session) -> String {
    if s.pane.is_exited() {
        return "exited".into();
    }
    match stats(d, s).activity {
        Some(Activity::NeedsPermission(what)) => format!("waiting on the user ({what})"),
        _ if idle(d, s) => "idle".into(),
        Some(Activity::Working) => "working".into(),
        _ => "busy".into(),
    }
}

/// Send `text` to session `id` as a message from session `by`'s agent, if it's ready for one.
pub(crate) fn message(d: &Daemon, id: &str, text: &str, by: Option<String>) -> anyhow::Result<()> {
    let s = find(d, id)?;
    anyhow::ensure!(by.as_deref() != Some(id), "that's this session; message another one");
    check(d, &s, text, false)?;
    if let Some(why) = not_ready(d, &s) {
        anyhow::bail!("{why}; message it once that's over");
    }
    *s.messaged_by.lock().unwrap() = by;
    send_input(&s, text.trim(), true);
    Ok(())
}

/// What the user calls session `s`: the name they gave it, else dino's.
fn called(s: &Session) -> String {
    s.label.lock().unwrap().clone().filter(|l| !l.trim().is_empty()).unwrap_or_else(|| s.name.clone())
}

/// Whether session `s` takes a message from the user (`user`) or another session's agent at all.
fn check(d: &Daemon, s: &Session, text: &str, user: bool) -> anyhow::Result<()> {
    anyhow::ensure!(!text.trim().is_empty(), "the message is empty");
    anyhow::ensure!(!s.pane.is_exited(), "{} has exited", called(s));
    // Its mode as dino started it, as the agent says it is now (Claude's Shift+Tab), and as
    // it's about to become.
    let now = super::mode::now(s, d.proxy.stats.session(&s.id).agent_mode.as_deref());
    let pending = s.pending.lock().unwrap().as_ref().and_then(|c| c.mode.clone());
    check_messageable(&called(s), &s.agent_id, &[s.controls.mode.as_deref(), now.as_deref(), pending.as_deref()], user)
}

/// Why session `s` can't take a message this moment, if it can't: typed into a permission prompt
/// or mid-turn, it would answer the wrong question; while someone types into it, or after what
/// they typed and haven't sent, it would join their words and be sent with them.
fn not_ready(d: &Daemon, s: &Session) -> Option<String> {
    if !idle(d, s) {
        return Some(format!("{} is {}", called(s), status(d, s)));
    }
    if s.attached.load(Ordering::Relaxed) > 0 && s.poked.lock().unwrap().is_some_and(|t| t.elapsed() < USER_TYPING) {
        return Some(format!("someone is typing in {}", called(s)));
    }
    if s.draft.lock().unwrap().unsent() {
        return Some(format!("there's unsent text in {}'s input", called(s)));
    }
    None
}

/// Only an agent can be messaged, not a shell, which would run the message as a command. Another
/// session's agent may only message one that still asks the user before acting, not one in bypass
/// mode (`modes`); the user, any.
fn check_messageable(name: &str, agent_id: &str, modes: &[Option<&str>], user: bool) -> anyhow::Result<()> {
    if user {
        anyhow::ensure!(agent_id != "shell", "{name} is a shell: only agents take messages");
        return Ok(());
    }
    anyhow::ensure!(agent_id != "shell", "{name} is a shell: another session's agent can't type commands into it");
    anyhow::ensure!(!modes.contains(&Some("bypass")), "{name} is in bypass mode, running whatever it's told without asking: another session's agent can't message it");
    Ok(())
}

/// Recent enough a keystroke that the user may be mid-sentence.
const USER_TYPING: std::time::Duration = std::time::Duration::from_secs(5);

/// A session's messages from the user waiting for its turn to end, kept in `queued.json` so they
/// outlive a client that leaves and dinod's own restarts.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Queue {
    pub(crate) items: VecDeque<ipc::Queued>,
    /// The `n` of the last one typed in.
    pub(crate) sent: u64,
    /// The `n` of the last one queued: numbers aren't used again, dropped ones' neither.
    #[serde(default)]
    pub(crate) last: u64,
    /// The last message typed in, until the agent is seen taking it: the next waits for that.
    #[serde(skip)]
    handed: Option<Handed>,
}

#[derive(Clone)]
struct Handed {
    at: Instant,
    /// Its model calls and turns by then.
    requests: u64,
    turns: u64,
}

fn queues_path(home: &Path) -> PathBuf {
    home.join("queued.json")
}

pub(crate) fn load_queues(home: &Path) -> HashMap<String, Queue> {
    std::fs::read(queues_path(home)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Written whole through a rename, private: they're the user's words.
fn save_queues(home: &Path, queues: &HashMap<String, Queue>) {
    use std::os::unix::fs::OpenOptionsExt;
    let kept: HashMap<&String, &Queue> = queues.iter().filter(|(_, q)| !q.items.is_empty() || q.sent > 0).collect();
    let tmp = home.join(".queued.json.tmp");
    let wrote = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp).and_then(|mut f| {
        use std::io::Write;
        f.write_all(&serde_json::to_vec(&kept).unwrap_or_default())
    });
    if let Err(e) = wrote.and_then(|()| std::fs::rename(&tmp, queues_path(home))) {
        eprintln!("dinod: couldn't keep the queued messages: {e}");
    }
}

/// Type `text` into `s` and submit it, for the user, and wait for it to be taken.
fn hand(d: &Daemon, s: &Session, q: &mut Queue, text: &str) {
    *s.messaged_by.lock().unwrap() = None;
    send_input(s, text, true);
    let st = d.proxy.stats.session(&s.id);
    q.handed = Some(Handed { at: Instant::now(), requests: st.requests, turns: st.turns });
}

/// The agent has started on what was typed in at `h`: a turn began since (its hooks or its record
/// say so, however short it was), it called its model, or it wrote something.
fn taken(d: &Daemon, s: &Session, h: &Handed) -> bool {
    let st = d.proxy.stats.session(&s.id);
    st.turns > h.turns || st.in_flight > 0 || st.requests > h.requests || s.last_output.lock().unwrap().is_some_and(|t| t > h.at)
}

/// A message from the user to session `id`: typed in now when it's ready for one (`None`), else
/// queued, and why it waits. `from` is kept with it, as the client names who sent it.
pub(crate) fn user_message(d: &Daemon, id: &str, text: &str, from: Option<String>) -> anyhow::Result<Option<(ipc::Queued, String)>> {
    let s = find(d, id)?;
    check(d, &s, text, true)?;
    let text = text.trim();
    let mut queues = d.queues.lock().unwrap();
    let q = queues.entry(s.id.clone()).or_default();
    if q.handed.as_ref().is_some_and(|h| taken(d, &s, h)) {
        q.handed = None;
    }
    let why = match q.items.len() {
        0 if q.handed.is_some() => Some(format!("{} hasn't started on the last message yet", called(&s))),
        0 => not_ready(d, &s),
        1 => Some("a message before it waits too".to_string()),
        n => Some(format!("{n} messages before it wait too")),
    };
    let Some(why) = why else {
        hand(d, &s, q, text);
        return Ok(None);
    };
    let n = q.last.max(q.sent) + 1;
    q.last = n;
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_millis() as u64);
    let queued = ipc::Queued { n, text: text.to_string(), from, at };
    q.items.push_back(queued.clone());
    save_queues(&d.home, &queues);
    Ok(Some((queued, why)))
}

/// Each session's next queued message typed in, once it's ready for one and has taken the one
/// before. Dropped when the session ends or is gone.
pub(crate) fn deliver(d: &Daemon) {
    let mut queues = d.queues.lock().unwrap();
    if queues.values().all(|q| q.items.is_empty()) {
        return;
    }
    let sessions = d.sessions.lock().unwrap().clone();
    let mut changed = false;
    for (id, q) in queues.iter_mut().filter(|(_, q)| !q.items.is_empty()) {
        let Some(s) = sessions.iter().find(|s| &s.id == id).filter(|s| !s.pane.is_exited()) else {
            q.items.clear();
            changed = true;
            continue;
        };
        if let Some(h) = &q.handed {
            if !taken(d, s, h) {
                continue;
            }
            q.handed = None;
        }
        if not_ready(d, s).is_some() {
            continue;
        }
        let m = q.items.pop_front().unwrap();
        hand(d, s, q, &m.text);
        q.sent = m.n;
        changed = true;
    }
    if changed {
        save_queues(&d.home, &queues);
    }
}

/// Drop session `id`'s queued messages: how many, and the `n` of the last queued by then.
pub(crate) fn cancel(d: &Daemon, id: &str) -> (usize, u64) {
    let mut queues = d.queues.lock().unwrap();
    let Some(q) = queues.get_mut(id) else { return (0, 0) };
    let (count, upto) = (std::mem::take(&mut q.items).len(), q.last.max(q.sent));
    if count > 0 {
        save_queues(&d.home, &queues);
    }
    (count, upto)
}

/// What the user has typed into a session's input since they last sent it (Enter), as near as
/// their keys tell: a message typed in now would join it, and be sent with it.
#[derive(Default)]
pub(crate) struct Draft {
    chars: usize,
    /// Inside a bracketed paste: Enter there is text.
    pasting: bool,
}

impl Draft {
    pub(crate) fn unsent(&self) -> bool {
        self.chars > 0
    }

    /// Keys a client typed. Enter, Ctrl-C and Ctrl-U empty the input; Backspace takes a character
    /// back; what's unknown (a word deleted with Alt-Backspace, the cursor moved) is left as is, so
    /// a draft is never missed, only, now and then, one is seen that's gone.
    pub(crate) fn typed(&mut self, keys: &[u8]) {
        let mut i = 0;
        while i < keys.len() {
            let b = keys[i];
            i += 1;
            match b {
                0x1b if keys.get(i) == Some(&b'[') => {
                    let start = i + 1;
                    let end = keys[start.min(keys.len())..].iter().position(|c| (0x40..=0x7e).contains(c)).map_or(keys.len(), |p| start + p);
                    self.csi(&keys[start.min(end)..end], keys.get(end).copied());
                    i = end + 1;
                }
                // Alt and a key.
                0x1b => i += 1,
                _ if self.pasting => self.chars += usize::from(b & 0xC0 != 0x80),
                b'\r' | b'\n' | 0x03 | 0x15 => self.chars = 0,
                0x7f | 0x08 => self.chars = self.chars.saturating_sub(1),
                // Other control keys, and the rest of a character's UTF-8.
                _ if b < 0x20 || b & 0xC0 == 0x80 => {}
                _ => self.chars += 1,
            }
        }
    }

    /// A control sequence: a bracketed paste's start or end, or a key as the kitty keyboard
    /// protocol sends it (`13u` Enter, `127u` Backspace, `99;5u` Ctrl-C).
    fn csi(&mut self, params: &[u8], end: Option<u8>) {
        match (params, end) {
            (b"200", Some(b'~')) => self.pasting = true,
            (b"201", Some(b'~')) => self.pasting = false,
            (_, Some(b'u')) if !self.pasting => {
                let params = std::str::from_utf8(params).unwrap_or_default();
                let mut parts = params.split(';').map(|p| p.split(':').next().and_then(|n| n.parse::<u32>().ok()));
                let key = parts.next().flatten().unwrap_or(0);
                let mods = parts.next().flatten().unwrap_or(1).saturating_sub(1);
                let ctrl = mods & 4 != 0;
                match key {
                    13 => self.chars = 0,
                    127 | 8 => self.chars = self.chars.saturating_sub(1),
                    99 | 117 if ctrl => self.chars = 0,
                    32.. if mods & !1 == 0 => self.chars += 1,
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// Side chat: answer `question` about session `id`.
pub(crate) fn ask(d: &Daemon, id: &str, question: &str) -> anyhow::Result<String> {
    anyhow::ensure!(!question.trim().is_empty(), "ask a question");
    let s = find(d, id)?;
    let dino = std::env::current_exe()?;
    let about = dino_core::ask::About { id: &s.id, name: &s.name, agent: &s.agent_id, cwd: &s.cwd };
    dino_core::ask::run(&ask_key(id), &about, question.trim(), &dino)
}

/// Asks and reviews share the runner; their keys mustn't collide.
pub(crate) fn ask_key(id: &str) -> String {
    format!("ask:{id}")
}

pub(crate) fn ipc_result(r: anyhow::Result<()>) -> ipc::Response {
    match r {
        Ok(()) => ipc::Response::Ok,
        Err(e) => ipc::Response::Error { message: e.to_string() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_agents_that_still_ask_can_be_messaged() {
        assert!(check_messageable("claude", "claude", &[Some("ask"), None, None], false).is_ok());
        assert!(check_messageable("codex", "codex", &[None, None, None], false).is_ok());
        assert!(check_messageable("zsh", "shell", &[None, None, None], false).is_err());
        // Set by dino, switched to in the agent, or about to be.
        for i in 0..3 {
            let mut modes = [Some("ask"), None, None];
            modes[i] = Some("bypass");
            let e = check_messageable("claude", "claude", &modes, false).unwrap_err().to_string();
            assert!(e.contains("bypass"), "{e}");
        }
    }

    #[test]
    fn a_draft_is_what_was_typed_and_not_sent() {
        let typed = |keys: &[&[u8]]| {
            let mut d = Draft::default();
            for k in keys {
                d.typed(k);
            }
            d.unsent()
        };
        assert!(!typed(&[]));
        assert!(typed(&[b"please delete the old"]));
        assert!(!typed(&[b"run it\r"]));
        assert!(typed(&[b"run it\r", b"and"]));
        // Typed and taken back, or cleared.
        assert!(!typed(&[b"ab", b"\x7f\x7f"]));
        assert!(!typed(&[b"abc\x03"]));
        assert!(!typed(&[b"abc", b"\x15"]));
        // Arrows, focus reports, mouse: no text.
        assert!(!typed(&[b"\x1b[A\x1b[B\x1b[I\x1b[O\x1b[<0;10;5M"]));
        // A paste, Enter in it included, is text until Enter after it.
        assert!(typed(&[b"\x1b[200~line one\rline two\x1b[201~"]));
        assert!(!typed(&[b"\x1b[200~line one\rline two\x1b[201~", b"\r"]));
        // Non-ASCII counts once a character: one Backspace takes it back.
        assert!(!typed(&["ø".as_bytes(), b"\x7f"]));
        // The kitty keyboard protocol's keys.
        assert!(typed(&[b"\x1b[97u"]));
        assert!(!typed(&[b"\x1b[97u\x1b[13u"]));
        assert!(!typed(&[b"\x1b[97u\x1b[127u"]));
        assert!(!typed(&[b"ab\x1b[99;5u"]));
        assert!(!typed(&[b"\x1b[97;5u"]), "Ctrl-A types nothing");
        // Alt-Backspace: a word gone, how long unknown; still a draft rather than none.
        assert!(typed(&[b"one two", b"\x1b\x7f"]));
    }

    /// The user messages any agent, bypass mode too, as at its terminal; still never a shell.
    #[test]
    fn the_user_messages_any_agent_but_not_a_shell() {
        for i in 0..3 {
            let mut modes = [Some("ask"), None, None];
            modes[i] = Some("bypass");
            assert!(check_messageable("claude", "claude", &modes, true).is_ok());
        }
        assert!(check_messageable("codex", "codex", &[None, None, None], true).is_ok());
        let e = check_messageable("zsh", "shell", &[None, None, None], true).unwrap_err().to_string();
        assert!(e.contains("is a shell"), "{e}");
    }
}
