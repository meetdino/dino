//! An agent typed by hand into a dino shell (`claude`, `codex` at its prompt) is that session's
//! agent while it runs, as one dino started is: dinod follows its status, mode, model,
//! conversation, tasks and forks by the same code, the shell's session standing for it (see
//! `Session::agent_now`). Nothing is added to the agent for it: Claude reports through the hooks a
//! dino shell's `claude` gets anyway (`dino-agents.*`), Codex through its own record. However it
//! comes to be started again, that's in its shell, by its command typed at the shell's prompt
//! (`bring_back`): killed or resumed, in the shell it ran in, with what that has; after dinod
//! restarted or an unarchive, in the new one. When it exits, the shell is a plain shell again, which
//! has its conversation to go on with.
//!
//! Settings → Agents' "Show agents started in a shell in the sidebar", and a shell's Keep as
//! Terminal, leave it a plain program: dino doesn't follow it.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use dino_core::agent::{Agent, SETTINGS_IN_PLACE, agent};
use dino_core::controls::{self, Controls};
use dino_core::found::{self, FoundSession};
use dino_core::settings::Settings;

use super::{Daemon, STOPPING, Session, conversation_of, keeps_terminal, killed, mode, runner, save, say};

/// An agent typed into a shell, as kept: what it takes to start it there again.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub(crate) struct Typed {
    /// The agent, by id ("claude").
    pub agent: String,
    /// Its conversation, once it has one.
    #[serde(default)]
    pub conversation: Option<String>,
    /// The flags it was typed with that carry over (see `Agent::portable_flags`).
    #[serde(default)]
    pub args: Vec<String>,
    /// What it runs with: its mode and model as it says they are, or as chosen in dino since.
    #[serde(default)]
    pub controls: Controls,
    /// Where it runs.
    #[serde(default)]
    pub cwd: Option<String>,
    /// The config folder of its own it runs with (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`), whose account
    /// and conversations are its. Nothing else of its environment is kept: that can hold keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<(String, String)>,
}

/// An agent that was typed into a shell and has gone, until it's there again or the shell is a plain
/// one (which it is: `Session::was`): first its shell says how it ended, then, having died or being
/// asked for, its command is typed.
#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Back {
    /// The agent (`Session::was`), only as it's handed over: a dino before this one reads it here,
    /// and can't read the rest without.
    #[serde(default)]
    pub agent: Option<Typed>,
    /// How many prompts the shell had drawn as it went, or was asked for: at the next one its shell
    /// says how it ended, and its command is typed.
    pub prompts: u64,
    #[serde(skip, default = "Instant::now")]
    pub at: Instant,
    /// How long it had run, until its shell has said how it ended (see `killed`): until then it
    /// isn't on its way.
    pub ran: Option<Duration>,
    /// How it died, when that's why it's on its way (see `SessionInfo::came_back`).
    pub died: Option<String>,
    /// That cut a turn off, which it's told to go on with.
    #[serde(default)]
    pub cut: bool,
    /// Its command is typed: its process is all that's waited for.
    pub typed: bool,
}

/// Whether agents typed into shell `id` are followed, as the settings and its Keep as Terminal say.
pub(crate) fn followed(settings: &Settings, id: &str) -> bool {
    settings.machine.shell_integration && settings.machine.shell_agents && !keeps_terminal(id)
}

impl Session {
    /// The agent typed into this shell, while it runs there and dino follows it (see
    /// `watch_shells`); while dino starts it again, what it will be (no process yet).
    pub(crate) fn typed(&self) -> Option<FoundSession> {
        if self.agent_id != "shell" {
            return None;
        }
        let found = self.inside.lock().unwrap().found.clone();
        found.or_else(|| self.coming().map(|t| t.starting()))
    }

    /// The agent on its way back to this shell.
    fn coming(&self) -> Option<Typed> {
        let coming = self.back.lock().unwrap().as_ref().is_some_and(|b| b.ran.is_none());
        self.was.lock().unwrap().clone().filter(|_| coming)
    }

    /// The same, or gone a moment ago, its shell still to say how; or there still, for all a dinod
    /// that has just taken over knows.
    pub(crate) fn leaving(&self) -> Option<Typed> {
        self.was.lock().unwrap().clone().filter(|_| self.agent_id == "shell" && !self.pane.is_exited() && may_come_back(self))
    }

    /// The agent this session runs: its own, or the one typed into it.
    pub(crate) fn agent_now(&self) -> String {
        self.typed().map_or_else(|| self.agent_id.clone(), |f| f.agent)
    }

    /// Its agent's adapter; none for a plain shell.
    pub(crate) fn adapter(&self) -> Option<&'static dyn Agent> {
        agent(&self.agent_now())
    }

    /// Its agent's process: the session's own program, or the agent typed into its shell.
    pub(crate) fn agent_pid(&self) -> Option<u32> {
        if self.agent_id == "shell" { self.typed()?.pid } else { self.pane.pid() }
    }

    /// Have the shell let go of what stands at its prompt, and draw another, as Ctrl-C there does.
    /// The signal itself: a program killed outright leaves a terminal where that key sends none.
    pub(crate) fn new_prompt(&self) {
        if let Some(pid) = self.pane.pid().filter(|pid| self.pane.foreground() == Some(*pid)) {
            // SAFETY: a plain signal, to the shell's own process group.
            unsafe { libc::kill(-(pid as i32), libc::SIGINT) };
        }
    }

    /// Its agent keeps a record of what it does (Claude's session file), and hasn't one: it's
    /// starting, or on its way out.
    pub(crate) fn no_word(&self) -> bool {
        self.host.is_none() && self.adapter().zip(self.agent_pid()).is_some_and(|(a, pid)| a.starting(pid))
    }

    /// The arguments its agent was started with: dino's, or the flags typed with it.
    pub(crate) fn agent_args(&self) -> Vec<String> {
        self.typed().map_or_else(|| self.args.clone(), |f| f.args)
    }

    /// The controls its agent was started with: dino's, or what the flags typed with it say.
    pub(crate) fn launched_controls(&self) -> Controls {
        self.coming().map(|t| t.controls).or_else(|| self.typed().map(|f| controls::from_args(&f.agent, &f.args))).unwrap_or_else(|| self.controls.clone())
    }

    /// The launcher its agent starts with: the session's, or the typed agent's own.
    pub(crate) fn agent_launcher(&self) -> String {
        self.typed().map_or_else(|| self.launcher.clone(), |f| f.agent)
    }

    /// Where its agent runs: where dino started it, or the folder the typed one runs in.
    pub(crate) fn agent_cwd(&self) -> PathBuf {
        let Some(f) = self.typed() else { return self.cwd.clone() };
        let here = || self.pane.shared.cwd.lock().unwrap().clone();
        f.cwd.or_else(here).map_or_else(|| self.cwd.clone(), PathBuf::from)
    }

    /// What chose its agent's account: what dino started it with, or the typed one's own
    /// environment (see `agent::account_env`).
    pub(crate) fn agent_account(&self) -> Vec<(String, String)> {
        match self.typed() {
            Some(f) => f.pid.map(|pid| super::account_of(&f.agent, pid)).unwrap_or_default(),
            None => self.account.clone(),
        }
    }
}

/// What it takes to start `s`'s typed agent again: its conversation, the flags it was typed with
/// and the controls it runs with now. Reads its screen (see `mode::current`): never call it
/// holding a lock of `s`'s.
pub(crate) fn saved(d: &Daemon, s: &Session) -> Option<Typed> {
    if let Some(t) = s.coming() {
        return Some(t);
    }
    let f = s.typed()?;
    if s.pane.is_exited() || s.host.is_some() {
        return None;
    }
    let known = s.agent_session.lock().unwrap().clone();
    let conversation = known.or_else(|| Some(f.session_id.clone()).filter(|c| !c.is_empty())).or_else(|| conversation_of(s));
    let t = Typed { conversation, controls: mode::current(d, s), cwd: f.cwd.clone(), config: config_of(&f), args: once(f.args), agent: f.agent };
    if t.conversation.is_some() {
        *s.was.lock().unwrap() = Some(t.clone());
    }
    Some(t)
}

/// The config folder `f` was given in its environment, unless it's what every shell of dino's has.
fn config_of(f: &FoundSession) -> Option<(String, String)> {
    let own = |k: &str, v: &str| ["CLAUDE_CONFIG_DIR", "CODEX_HOME"].contains(&k) && std::env::var(k).ok().as_deref() != Some(v);
    super::account_of(&f.agent, f.pid?).into_iter().find(|(k, v)| own(k, v))
}

/// `args` with each flag there once: a function of the user's named for the agent adds its own to
/// what's typed, those from the time before among it.
fn once(args: Vec<String>) -> Vec<String> {
    let mut flags: Vec<Vec<String>> = vec![];
    for a in args {
        match flags.last_mut() {
            Some(last) if !a.starts_with('-') => last.push(a),
            _ => flags.push(vec![a]),
        }
    }
    let first = |i: &usize| !flags[..*i].contains(&flags[*i]);
    (0..flags.len()).filter(first).flat_map(|i| flags[i].clone()).collect()
}

impl Typed {
    /// As its session's agent until its process is there.
    fn starting(&self) -> FoundSession {
        FoundSession {
            status: Some("starting".into()),
            terminal: Some("dino".into()),
            cwd: self.cwd.clone(),
            args: self.args.clone(),
            ..dino_core::found::running_as(&self.agent, self.conversation.as_deref().unwrap_or_default(), None)
        }
    }
}

/// `t` was on a conversation dino couldn't tell: its agent names its own from its start, and none
/// was found for it (a run of it that isn't a conversation, a record dino can't read). Typed
/// again without one it would be a new, empty conversation where the one it was on had been.
fn lost(t: &Typed) -> bool {
    t.conversation.is_none() && agent(&t.agent).is_some_and(|a| a.names_its_conversation() && a.view(&t.args).is_none())
}

/// What starts `t` at a shell's prompt, as a person would type it: its command, the flags it was
/// typed with (a prompt among them was its first message, given once) and its controls, on its
/// conversation. One showing conversations that run elsewhere (see `Agent::view`) is typed as it
/// was: nothing of it is this shell's to resume or to set. None for one that's `lost`. `shell` is the
/// shell's program: csh, for one, takes no `NAME=value` before a command.
pub(crate) fn command_line(d: &Daemon, shell: &str, t: &Typed) -> Option<String> {
    let a = agent(&t.agent)?;
    let bin = dino_core::KNOWN_AGENTS.iter().find(|k| k.id == t.agent)?.bin;
    let config = t.config.as_ref().map(|(k, v)| format!("{k}={} ", dino_core::ssh::quote(v))).unwrap_or_default();
    // The user's own value, from their shell's startup file, wins.
    let in_full = a.in_full().filter(|_| t.conversation.is_some()).map(|(k, v)| match shell.rsplit('/').next() {
        Some("zsh" | "bash" | "sh" | "dash" | "ksh") => format!("{k}=${{{k}:-{v}}} "),
        Some("fish" | "nu") => format!("{k}={v} "),
        _ => String::new(),
    });
    let config = config + &in_full.unwrap_or_default();
    let line = |words: Vec<String>| config.clone() + &std::iter::once(bin.to_string()).chain(words).map(|w| dino_core::ssh::quote(&w)).collect::<Vec<_>>().join(" ");
    if let Some(view) = a.view(&t.args) {
        return Some(line(view));
    }
    if lost(t) || t.args.iter().any(|a| a == SETTINGS_IN_PLACE) {
        return None;
    }
    let args = a.launch_prompt(&t.args).map_or_else(|| t.args.clone(), |(rest, _)| rest);
    let args = controls::without(&t.agent, &args, &t.controls);
    let args = if t.conversation.is_some() { a.flags_on_resume(&args) } else { args };
    let (before, after) = t.conversation.as_deref().map(|c| a.resume_args(c)).unwrap_or_default();
    let set = controls::args(&t.agent, &t.controls, &d.knobs(&t.agent, true));
    Some(line(before.into_iter().chain(args).chain(set).chain(after).collect()))
}

/// Have `t` back in shell `s`, having `died` if that's why (and whether that cut a turn off): its
/// command is typed at the first prompt the shell draws after it had drawn `prompts` (see `watch`).
/// One that's `lost` isn't: said in its terminal.
pub(crate) fn bring_back(d: &Daemon, s: &Session, t: Typed, prompts: u64, died: Option<(String, bool)>) {
    if command_line(d, "", &t).is_none() {
        let why = if lost(&t) { "it found no conversation of its to resume" } else { "its settings were on its command line, which dino doesn't keep: they may hold keys" };
        eprintln!("{} dinod: session {}: {} isn't started again in its shell: {why}", super::stamp(), s.id, t.agent);
        return killed::gone_for_good(d, s, &t.agent, format!("was running here; dino didn't start it again: {why}"));
    }
    if let Some((_, dir)) = t.config.as_ref().filter(|(k, _)| k == "CLAUDE_CONFIG_DIR") {
        dino_core::claude_config::note(std::path::Path::new(dir));
    }
    *s.agent_session.lock().unwrap() = t.conversation.clone();
    *s.was.lock().unwrap() = Some(t);
    let (died, cut) = died.unzip();
    *s.back.lock().unwrap() = Some(Back { agent: None, prompts, at: Instant::now(), ran: None, died, cut: cut == Some(true), typed: false });
    save(d);
}

/// Shell `s` says when it draws a prompt: dino's shell integration is loaded into it.
pub(crate) fn marks(d: &Daemon, s: &Session) -> bool {
    let m = Settings::load().machine;
    m.shell_integration && d.launcher(&s.launcher).is_some_and(|l| super::shell::marks(&l.program, &m.shell_integration_mode))
}

/// One look at the agents on their way back to their shells. However long a shell takes to draw its
/// prompt (asking you something as it starts, say), and whatever runs the conversation meanwhile
/// (see `runner`), it's waited for. One the user types in first is theirs, and so is one whose
/// command came to nothing: a plain shell, with the conversation still to resume.
pub(crate) fn watch(d: &Daemon) {
    let shells: Vec<Arc<Session>> = d.sessions.lock().unwrap().iter().filter(|s| s.coming().is_some()).cloned().collect();
    for s in shells {
        let (Some(t), Some(b)) = (s.coming(), s.back.lock().unwrap().clone()) else { continue };
        let drawn = s.pane.shared.prompts.load(Ordering::Relaxed);
        let quiet = |ms| s.last_write.lock().unwrap().is_none_or(|t| t.elapsed() > Duration::from_millis(ms));
        let in_front = s.pane.foreground().is_none_or(|fg| Some(fg) == s.pane.pid());
        // A shell that marks no prompts (`sh`) is at one when it has said nothing for a while.
        let next = in_front && if drawn == 0 && !marks(d, &s) { quiet(5000) } else { drawn > b.prompts && quiet(300) };
        let user = *s.typed.lock().unwrap();
        let over = if b.typed { next } else { user.is_some_and(|t| t > b.at) };
        if over || s.pane.is_exited() {
            let how = b.died.map(|how| how + "; ").unwrap_or_default();
            if b.typed && !s.pane.is_exited() {
                killed::gone_for_good(d, &s, &t.agent, format!("{how}its command didn't start it again: see its shell, then choose Resume Agent"));
            }
            *s.back.lock().unwrap() = None;
            left(d, &s);
            super::bump(d);
            continue;
        }
        // Not as dinod ends: the next one types it then (see `handover`).
        let Ok(_on) = super::handover::ENDING.try_lock() else { return };
        if !next || STOPPING.load(Ordering::SeqCst) || (b.died.is_some() && b.at.elapsed() < killed::WAIT) {
            continue;
        }
        let there = t.conversation.as_deref().and_then(|c| runner::elsewhere(d, &t.agent, c, &s.id));
        let Some(line) = command_line(d, &d.launcher(&s.launcher).map(|l| l.program).unwrap_or_default(), &t).filter(|_| there.is_none()) else { continue };
        eprintln!("{} dinod: session {}: {} starts again in its shell", super::stamp(), s.id, t.agent);
        if let Some(how) = &b.died {
            say(&s, &format!("{} {how}; starting it again", t.agent));
        }
        *s.back.lock().unwrap() = Some(Back { prompts: drawn, typed: true, ..b });
        // What was typed there as it died, before dino saw that, isn't part of it (Ctrl-U).
        s.pane.write(b"\x15".to_vec());
        type_command(&s, &line);
    }
}

/// Type `line` at `s`'s shell prompt and press Return: as keys, never a paste. A program killed
/// outright leaves its terminal marking pastes, and a shell that knows no such marks (macOS's own
/// bash) runs them with the line.
fn type_command(s: &Session, line: &str) {
    // As a key, a tab would complete the word it's in.
    let line = line.replace('\t', "'$'\\t''").replace('\n', "'$'\\n''");
    s.pane.write(line.chars().filter(|c| !c.is_control()).collect::<String>());
    std::thread::sleep(Duration::from_millis(150));
    s.pane.write(b"\r".to_vec());
}

/// The agent of `s` is there to read what's typed: one typed into its shell, its process alive and
/// in front at this moment, not when dinod last looked.
pub(crate) fn reads(s: &Session) -> bool {
    if s.agent_id != "shell" {
        return !s.pane.is_exited();
    }
    let (fg, pid) = {
        let i = s.inside.lock().unwrap();
        (i.fg, i.found.as_ref().and_then(|f| f.pid))
    };
    let alive = |pid: u32| dino_core::procinfo::process(pid).is_some_and(|p| dino_core::procinfo::alive(pid, p.started_us));
    fg.is_some() && s.pane.foreground() == fg && pid.is_some_and(alive)
}

/// What to say of agent `t` of shell `s` when it's there still, though not in front (Ctrl-Z, or a
/// signal that stops a program); it may not be the only one there. (Disowned, it can't be had back.)
pub(crate) fn suspended(s: &Session, t: &Typed) -> Option<String> {
    let there = |f: &FoundSession| f.agent == t.agent && (f.session_id.is_empty() || Some(&f.session_id) == t.conversation.as_ref());
    let pid = dino_core::procinfo::tree(s.pane.pid()?).into_iter().skip(1).filter_map(|(p, _)| found::inside(p)).find(there)?.pid?;
    Some(format!("is suspended in its shell (process {pid}): type fg there to go on with it, or end it and choose Resume Agent"))
}

/// `s`'s typed agent is on its way back to its shell, or may be: how it left isn't known yet, or
/// a dinod that has just taken over hasn't looked at its shell yet.
pub(crate) fn may_come_back(s: &Session) -> bool {
    let looked = {
        let i = s.inside.lock().unwrap();
        i.fg.is_some() || i.before.is_some()
    };
    !looked || s.back.lock().unwrap().is_some()
}

/// `s`'s typed agent has gone: what dino followed of it goes too, and the shell is a plain shell.
pub(crate) fn left(d: &Daemon, s: &Session) {
    d.proxy.stats.agent_left(&s.id);
    // On its way back, it's on its conversation still.
    let back = s.coming().and_then(|t| t.conversation);
    *s.agent_session.lock().unwrap() = back;
    *s.mode_seen.lock().unwrap() = mode::Seen::default();
    *s.rollout.lock().unwrap() = Default::default();
    *s.log.lock().unwrap() = Default::default();
    *s.asked.lock().unwrap() = None;
    // What was half typed in it went with it.
    *s.draft.lock().unwrap() = Default::default();
    *s.moving_to.lock().unwrap() = None;
    *s.forked_from.lock().unwrap() = None;
    s.fork_pending.store(false, Ordering::Relaxed);
    s.servers.lock().unwrap().clear();
    save(d);
}

/// `s`'s typed agent `f`, just seen: its conversation, when it names one dino doesn't know yet
/// (agents dino follows the record of move it on themselves, see `fork::follow`, `codex`); and,
/// typed through the shell's `claude` (`dino-agents.*`), that it reports its turns to this session,
/// as one dino started does: known before its first hook, so a call that fails as it starts (its
/// quota probe, rate limited) isn't taken for a failed turn.
pub(crate) fn seen(d: &Daemon, s: &Session, f: &FoundSession) {
    let Some(pid) = f.pid else { return };
    if !d.proxy.stats.session(&s.id).hooked && hooked_here(s, pid) {
        d.proxy.stats.reports_turns(&s.id);
    }
    if f.session_id.is_empty() {
        return;
    }
    let mut known = s.agent_session.lock().unwrap();
    if known.is_none() {
        *known = Some(f.session_id.clone());
    }
}

/// Agent process `pid` was started with this shell's hooks (`--settings <its agent settings>`).
fn hooked_here(s: &Session, pid: u32) -> bool {
    let ours = super::shell_agent_settings(&s.id).display().to_string();
    dino_core::procinfo::args_and_env(pid).is_some_and(|(args, _)| args.windows(2).any(|w| w[0] == "--settings" && w[1] == ours))
}
