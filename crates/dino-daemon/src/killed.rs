//! An agent that dies with nobody asking it to (a signal to its process, a crash) comes back on
//! its conversation by itself, with a line in its terminal saying what happened. On 2026-12-23 a
//! stray `pkill` ended nearly every agent on a Mac at once: each session just showed as ended.
//!
//! Never one the user ended (`/exit`, ⌃C) or dino did (closed, archived, restarted, dinod
//! stopping): those leave with code 0, or dino had begun stopping them. And not for good: one that
//! keeps dying is left ended, saying so.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use dino_core::agent::agent;
use dino_core::controls;
use dino_core::found::FoundSession;

use super::{Daemon, STOPPING, Session, bump, headless, keep_screen, restart_saying, runner, save, say, stamp, typed};

/// How long dino waits before it starts one again. A Mac shutting down, or its user logging out,
/// ends every program within moments, dinod among them: nothing is started into that, and the
/// session, saved as running, comes back with the next dinod.
const WAIT: Duration = Duration::from_secs(2);

/// One that died this many times within `WINDOW` is left as it is.
const MOST: usize = 3;
const WINDOW: Duration = Duration::from_secs(600);

/// An agent that failed without a signal this soon after it started never got going (not signed
/// in, a flag it doesn't take): starting it again would only fail again.
const GOT_GOING: Duration = Duration::from_secs(10);

/// The user typing to it this shortly before it failed without a signal may have ended it.
const TYPED: Duration = Duration::from_secs(3);

/// How a session's agent died.
#[derive(Clone)]
pub(crate) struct Died {
    at: Instant,
    /// When, on the clock, and how: "was killed by a signal (SIGTERM) at 16:34".
    how: String,
    /// Left ended: it died too often, or couldn't be started again.
    given_up: bool,
}

/// The signal exit code `code` says ended a program, as a shell gives it (128 and its number). Not
/// those the user's own keys send (⌃C, ⌃\), nor ⌃Z's, whose program is only suspended.
fn signal(code: u32) -> Option<String> {
    let name = match code.checked_sub(128)? as i32 {
        libc::SIGHUP => "SIGHUP",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGTERM => "SIGTERM",
        _ => return None,
    };
    Some(name.into())
}

/// What `agent` died of, by its exit `code`, having run for `ran`, the user last typing to it
/// `typed` ago; `None` when it was ended on purpose, as far as dino can tell.
fn died_of(agent: &str, code: u32, ran: Duration, typed: Option<Duration>) -> Option<String> {
    if let Some(s) = signal(code) {
        return Some(format!("was killed by a signal ({s})"));
    }
    // Codex ends with 1 on SIGTERM, as it does on a failure of its own. Other agents' codes for a
    // plain quit aren't known: only a signal counts for them.
    let failed = (1..128).contains(&code) && ["claude", "codex"].contains(&agent.trim_end_matches("-free"));
    (failed && ran >= GOT_GOING && typed.is_none_or(|t| t > TYPED)).then(|| format!("stopped with an error (code {code})"))
}

fn note(d: &Daemon, id: &str, how: String) -> Died {
    let mut deaths = d.deaths.lock().unwrap();
    let mine = deaths.entry(id.to_string()).or_default();
    mine.retain(|t| t.elapsed() < WINDOW);
    let given_up = mine.len() >= MOST;
    if !given_up {
        mine.push(Instant::now());
    }
    let at = stamp();
    let mut how = format!("{how} at {}", at.get(11..16).unwrap_or(&at));
    if given_up {
        how += &format!("; it died {} times within 10 minutes, so dino left it", MOST + 1);
    }
    Died { at: Instant::now(), how, given_up }
}

/// Session `s`'s agent (one dino started) died: noted the first time it's asked after it did.
fn died(d: &Daemon, s: &Session) -> Option<Died> {
    let mut died = s.died.lock().unwrap();
    if died.is_none()
        && s.agent_id != "shell"
        && s.host.is_none()
        // A run that answers one prompt and leaves had its prompt once: it's shown as failed.
        && !headless(&s.agent_id, &s.args, false, None)
        // One that ended under a dinod before this one has no program here.
        && s.pane.pid().is_some()
        && s.pane.is_exited()
        && !s.pane.stopping()
        && !runner::ended_by_dino(d, s.pane.pid())
        && !s.replaced.load(Ordering::Relaxed)
        && s.agent_session.lock().unwrap().is_some()
    {
        let typed = s.typed.lock().unwrap().map(|t| t.elapsed());
        let how = died_of(&s.agent_id, s.pane.exit_code().unwrap_or(0), s.since.elapsed(), typed)?;
        *died = Some(note(d, &s.id, how));
    }
    died.clone()
}

/// `s`'s agent died, and dino is about to start it again.
pub(crate) fn comes_back(d: &Daemon, s: &Session) -> bool {
    died(d, s).is_some_and(|x| !x.given_up)
}

/// What a client is told of `s`'s agent, which died and is left ended.
pub(crate) fn left(s: &Session) -> String {
    s.died.lock().unwrap().as_ref().map(|x| x.how.clone()).unwrap_or_default()
}

/// An agent typed into a shell that isn't running any more: kept until the shell says how it
/// ended, to be typed again if it died.
pub(crate) struct Gone {
    pub typed: typed::Typed,
    /// How long it ran.
    pub ran: Duration,
    /// How many prompts the shell had drawn while it ran: one more, and its exit code is known.
    pub prompts: u64,
    pub at: Instant,
    pub died: Option<Died>,
}

/// How long a shell has to draw its prompt after its agent went, and say how that ended.
const SAYS_WITHIN: Duration = Duration::from_secs(5);

/// Agent `f` typed into shell `s`, there since `since` with `prompts` prompts drawn before it, has
/// gone. Asked before what dino followed of it is let go.
pub(crate) fn left_shell(d: &Daemon, s: &Session, f: &FoundSession, since: Instant, prompts: u64) {
    let conversation = s.agent_session.lock().unwrap().clone().or_else(|| Some(f.session_id.clone()).filter(|c| !c.is_empty()));
    let Some(conversation) = conversation.filter(|_| !runner::ended_by_dino(d, f.pid) && agent(&f.agent).is_some_and(|a| a.view(&f.args).is_none())) else { return };
    // As it was last saved, its mode and model with it; else as it was typed.
    let last = s.typed_last.lock().unwrap().take().filter(|t| t.conversation.as_deref() == Some(&conversation));
    let typed = last.unwrap_or_else(|| typed::Typed {
        agent: f.agent.clone(),
        conversation: Some(conversation),
        args: f.args.clone(),
        controls: controls::from_args(&f.agent, &f.args),
        cwd: f.cwd.clone(),
        title: f.title.clone(),
    });
    *s.typed_gone.lock().unwrap() = Some(Gone { typed, ran: since.elapsed(), prompts, at: Instant::now(), died: None });
}

/// The agent typed into `s` that died and is about to be typed again, for `typed::saved`.
pub(crate) fn typed_back(s: &Session) -> Option<typed::Typed> {
    s.typed_gone.lock().unwrap().as_ref().filter(|g| g.died.is_some()).map(|g| g.typed.clone())
}

/// One look at the agent that was typed into shell `s` and has gone.
fn in_shell(d: &Daemon, s: &Arc<Session>) {
    let mut held = s.typed_gone.lock().unwrap();
    let Some(gone) = held.as_mut() else { return };
    // Nothing to go by until its shell has drawn its prompt, which says how it ended.
    if gone.died.is_none() && s.pane.shared.prompts.load(Ordering::Relaxed) == gone.prompts && gone.at.elapsed() <= SAYS_WITHIN {
        return;
    }
    // Something else runs there, or the user is typing: the shell is theirs again.
    if s.pane.is_exited() || s.pane.foreground() != s.pane.pid() || s.typed.lock().unwrap().is_some_and(|t| t > gone.at) {
        *held = None;
        return;
    }
    if gone.died.is_none() {
        if s.pane.shared.prompts.load(Ordering::Relaxed) == gone.prompts {
            *held = None;
            return;
        }
        let code = s.pane.shared.last_exit.lock().unwrap().unwrap_or(0) as u32;
        let typed = s.typed.lock().unwrap().map(|t| gone.at.saturating_duration_since(t));
        let Some(how) = died_of(&gone.typed.agent, code, gone.ran, typed) else {
            *held = None;
            return;
        };
        let x = note(d, &s.id, how);
        if x.given_up {
            say(s, &format!("{} {}", gone.typed.agent, x.how));
            *held = None;
            return;
        }
        gone.died = Some(x);
        // Kept with its shell from now: dinod may be ending too (see `WAIT`).
        drop(held);
        save(d);
        return;
    }
    let Some(x) = gone.died.clone().filter(|x| x.at.elapsed() >= WAIT && !STOPPING.load(Ordering::SeqCst)) else { return };
    let t = gone.typed.clone();
    *held = None;
    drop(held);
    eprintln!("{} dinod: session {}: {} {}; typing it again in its shell", stamp(), s.id, t.agent, x.how);
    let back = format!("{}; resumed", x.how);
    say(s, &format!("{} {back}", t.agent));
    *s.came_back.lock().unwrap() = Some((back, Instant::now()));
    typed::resume(d, s, t, true);
}

/// One look at the agents that died: each started again once its wait is over.
pub(crate) fn watch(d: &Daemon) {
    let sessions: Vec<Arc<Session>> = d.sessions.lock().unwrap().iter().filter(|s| !s.replaced.load(Ordering::Relaxed)).cloned().collect();
    for s in sessions {
        if s.agent_id == "shell" {
            in_shell(d, &s);
            continue;
        }
        let Some(x) = died(d, &s).filter(|x| !x.given_up && x.at.elapsed() >= WAIT) else { continue };
        if STOPPING.load(Ordering::SeqCst) {
            return;
        }
        eprintln!("{} dinod: session {}: {} {}; starting it again on its conversation", stamp(), s.id, s.agent_id, x.how);
        keep_screen(d, &s);
        let label = d.launcher(&s.launcher).map_or_else(|| s.launcher.clone(), |l| l.label);
        // In its terminal, and with the session: a full-screen agent's own screen covers the first.
        let back = format!("{}; resumed", x.how);
        if let Err(e) = restart_saying(d, &s.id, Some(format!("{label} {back}")), Some(back), |_| {}) {
            eprintln!("{} dinod: session {}: {e}", stamp(), s.id);
            // Kept as ended, with what it said.
            if let Some(x) = s.died.lock().unwrap().as_mut() {
                x.given_up = true;
            }
            bump(d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_agent_nobody_ended_died() {
        let (long, ago) = (Duration::from_secs(600), Some(Duration::from_secs(60)));
        let of = |agent, code| died_of(agent, code, long, ago);
        assert_eq!(of("claude", 143).as_deref(), Some("was killed by a signal (SIGTERM)"));
        assert_eq!(of("pi", 137).as_deref(), Some("was killed by a signal (SIGKILL)"));
        assert_eq!(of("codex", 1).as_deref(), Some("stopped with an error (code 1)"), "Codex's way out on SIGTERM");
        // The user quit it (/exit, ⌃C) or suspended it (⌃Z), or it's an agent whose codes aren't known.
        for (agent, code) in [("claude", 0), ("codex", 0), ("claude", 130), ("claude", 128 + libc::SIGTSTP as u32), ("pi", 1)] {
            assert_eq!(of(agent, code), None, "{agent} {code}");
        }
        // It never got going; the user was typing to it.
        assert_eq!(died_of("claude", 1, Duration::from_secs(2), None), None);
        assert_eq!(died_of("codex", 1, long, Some(Duration::from_secs(1))), None);
        assert!(died_of("claude", 143, Duration::from_secs(2), Some(Duration::ZERO)).is_some(), "a signal is one whenever it comes");
    }
}
