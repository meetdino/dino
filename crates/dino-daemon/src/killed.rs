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
use dino_proxy::Activity;

use super::{Daemon, STOPPING, Session, bump, headless, keep_screen, peers, restart_saying, runner, say, stamp, stats, typed};

/// How long dino waits before it starts one again. A Mac shutting down, or its user logging out,
/// ends every program within moments, dinod among them: nothing is started into that, and the
/// session, saved as running, comes back with the next dinod.
pub(crate) const WAIT: Duration = Duration::from_secs(2);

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
    /// When, on the clock, and how: "was killed by signal 15 at 16:34".
    how: String,
    /// That cut a turn off.
    cut: bool,
    /// Left ended: it died too often, or couldn't be started again.
    given_up: bool,
}

/// The signal exit code `code` says ended a program, as a shell gives it (128 and its number). Not
/// those the user's own keys send (⌃C, ⌃\).
fn signal(code: u32) -> Option<i32> {
    let n = i32::try_from(code).ok()? - 128;
    ((1..32).contains(&n) && ![libc::SIGINT, libc::SIGQUIT].contains(&n)).then_some(n)
}

/// What `agent` died of, by its exit `code`, having run for `ran`, the user last typing to it
/// `typed` ago; `None` when it was ended on purpose, as far as dino can tell.
fn died_of(agent: &str, code: u32, ran: Duration, typed: Option<Duration>) -> Option<String> {
    if let Some(s) = signal(code) {
        return Some(format!("was killed by signal {s}"));
    }
    // Codex ends with 1 on SIGTERM, as it does on a failure of its own. Other agents' codes for a
    // plain quit aren't known: only a signal counts for them.
    let failed = (1..128).contains(&code) && ["claude", "codex"].contains(&agent.trim_end_matches("-free"));
    (failed && ran >= GOT_GOING && typed.is_none_or(|t| t > TYPED)).then(|| format!("stopped with an error (code {code})"))
}

fn note(d: &Daemon, id: &str, how: String, cut: bool) -> Died {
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
    Died { at: Instant::now(), how, cut, given_up }
}

/// How long ago at most a model call was dropped for that to have been its agent's end.
const HUNG_UP: Duration = Duration::from_secs(10);

/// Whether `s`'s agent, just gone, was at work on a turn, as its hooks said last: not asking, unless
/// that was answered since. Asked before what they said is let go.
pub(crate) fn on_a_turn(d: &Daemon, s: &Session) -> bool {
    let st = d.proxy.stats.session(&s.id);
    let user = *s.typed.lock().unwrap();
    // The call its end dropped, not one the user's Esc did.
    let dropped = st.hung_up.is_some_and(|at| at.elapsed() < HUNG_UP && user.is_none_or(|t| at.saturating_duration_since(t) > Duration::from_secs(1)));
    st.hooked
        && match st.activity {
            Some(Activity::Working) => true,
            Some(Activity::NeedsPermission(_)) => s.answered.load(Ordering::Relaxed),
            _ => dropped,
        }
}

/// Session `s`'s agent (one dino started) died: noted the first time it's asked after it did.
pub(crate) fn died(d: &Daemon, s: &Session) -> Option<Died> {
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
        *died = Some(note(d, &s.id, how, on_a_turn(d, s)));
    }
    died.clone()
}

/// `s`'s agent died, and dino is about to start it again.
pub(crate) fn comes_back(d: &Daemon, s: &Session) -> bool {
    if s.agent_id == "shell" { !s.pane.is_exited() && typed::may_come_back(s) } else { died(d, s).is_some_and(|x| !x.given_up) }
}

/// `s`'s agent is on its way back, to go on with the turn its death cut off.
pub(crate) fn goes_on(s: &Session) -> bool {
    let typed = s.back.lock().unwrap().as_ref().is_some_and(|b| b.cut && b.ran.is_none());
    (typed && s.elsewhere.lock().unwrap().is_none()) || s.died.lock().unwrap().as_ref().is_some_and(|x| x.cut && !x.given_up)
}

/// `s`'s `agent` died, `how`, in the middle of a turn, and is started again now: it's to be told to
/// go on. Not twice in a turn, which its row then says; nor when something else has its conversation.
pub(crate) fn tell(d: &Daemon, s: &Session, agent: &str, conversation: Option<&str>, how: &str) -> &'static str {
    if d.proxy.stats.session(&s.id).told {
        return ", cut off again in the same turn";
    }
    if conversation.is_some_and(|c| runner::elsewhere(d, agent, c, &s.id).is_none()) {
        peers::go_on(d, &s.id, how);
    }
    ""
}

/// What a client is told of `s`'s agent, which died and is left ended.
pub(crate) fn left(s: &Session) -> String {
    s.died.lock().unwrap().as_ref().map(|x| x.how.clone()).unwrap_or_default()
}

/// How long a shell has to draw its prompt after its agent went, and say how that ended: a busy Mac
/// takes its time over one.
const SAYS_WITHIN: Duration = Duration::from_secs(60);

/// Agent `f` typed into shell `s`, there since `since` with `prompts` prompts drawn before it, has
/// gone, which `cut` a turn off: its conversation stays the shell's to go on with (`Session::was`).
pub(crate) fn left_shell(d: &Daemon, s: &Session, f: &FoundSession, since: Instant, prompts: u64, cut: bool) {
    // dino is having it back already.
    if s.back.lock().unwrap().is_some() {
        return;
    }
    let mut was = s.was.lock().unwrap();
    // Ended for its conversation to go on in another session: that one's from now on.
    if runner::ended_by_dino(d, f.pid) {
        *was = None;
        return;
    }
    let conversation = s.agent_session.lock().unwrap().clone().or_else(|| Some(f.session_id.clone()).filter(|c| !c.is_empty()));
    // As it was last saved, its mode and model with it; else as it was typed.
    if was.as_ref().is_none_or(|t| t.conversation != conversation) {
        let view = agent(&f.agent).is_none_or(|a| a.view(&f.args).is_some());
        *was = conversation.filter(|_| !view).map(|c| typed::Typed {
            agent: f.agent.clone(),
            conversation: Some(c),
            controls: controls::from_args(&f.agent, &f.args),
            args: f.args.clone(),
            cwd: f.cwd.clone(),
            config: None,
        });
    }
    let gone = was.clone();
    drop(was);
    // A shell that marks no prompts never says how it ended.
    if prompts > 0 || typed::marks(d, s) {
        *s.back.lock().unwrap() = gone.map(|agent| typed::Back { agent, prompts, at: Instant::now(), ran: Some(since.elapsed()), died: None, cut, typed: false });
    }
}

/// One look at the agent that was typed into shell `s` and has gone: had back if it died, unless the
/// shell is the user's again (something else runs there, or they type).
pub(crate) fn in_shell(d: &Daemon, s: &Session) {
    let gone = s.back.lock().unwrap().clone().and_then(|b| b.ran.map(|ran| (b, ran)));
    let Some((b, ran)) = gone else {
        let left = s.left.lock().unwrap().clone().filter(|what| what.starts_with("is suspended"));
        if let Some(t) = left.and_then(|_| s.was.lock().unwrap().clone()).filter(|t| s.agent_now() == "shell" && typed::suspended(s, t).is_none()) {
            stays_gone(d, s, &t.agent, "ended while it was suspended: Resume Agent goes on with it".into());
        }
        return;
    };
    let user = *s.typed.lock().unwrap();
    let said = s.pane.shared.prompts.load(Ordering::Relaxed) > b.prompts;
    let theirs = s.pane.is_exited() || user.is_some_and(|t| t > b.at);
    if !said && !theirs && b.at.elapsed() < SAYS_WITHIN {
        return;
    }
    // (What it stays is said before it's no longer on its way: what's queued is kept for either.)
    let stays = |what: String| {
        stays_gone(d, s, &b.agent.agent, what);
        *s.back.lock().unwrap() = None;
    };
    if theirs || s.pane.foreground() != s.pane.pid() {
        *s.back.lock().unwrap() = None;
        return;
    }
    if !said {
        return stays("ended, and its shell hasn't said how: Resume Agent goes on with it".into());
    }
    // What the shell says of it is how it ended only once it has.
    if let Some(there) = typed::suspended(s, &b.agent) {
        return stays(there);
    }
    let code = s.pane.shared.last_exit.lock().unwrap().unwrap_or(0) as u32;
    let Some(how) = died_of(&b.agent.agent, code, ran, user.map(|t| b.at.saturating_duration_since(t))) else {
        *s.back.lock().unwrap() = None;
        return;
    };
    let x = note(d, &s.id, how, b.cut);
    if x.given_up {
        return stays(x.how);
    }
    typed::bring_back(d, s, b.agent, b.prompts, Some((x.how, x.cut)));
}

/// The `agent` typed into shell `s` is gone, not that the user quit it, and isn't on its way back:
/// `what` became of it is said in its terminal, and on its row until the user types there. What's
/// queued for it waits until it's resumed.
pub(crate) fn stays_gone(d: &Daemon, s: &Session, agent: &str, what: String) {
    say(s, &format!("{agent} {what}"));
    *s.left.lock().unwrap() = Some(what.clone());
    *s.came_back.lock().unwrap() = Some((what, Instant::now()));
    super::save(d);
    bump(d);
}

/// Agent `f` is there in shell `s`: the one dino typed a command for, or one the user had back.
pub(crate) fn there(d: &Daemon, s: &Session, f: &FoundSession) {
    if s.left.lock().unwrap().take().is_some() {
        *s.came_back.lock().unwrap() = None;
    }
    // Not the one it's back in place of, on its way out.
    let Some(b) = s.back.lock().unwrap().clone().filter(|b| b.typed) else { return };
    if let Some(how) = b.died {
        let told = if b.cut { tell(d, s, &f.agent, b.agent.conversation.as_deref(), &how) } else { "" };
        *s.came_back.lock().unwrap() = Some((format!("{how}; resumed{told}"), Instant::now()));
        bump(d);
    }
    *s.back.lock().unwrap() = None;
}

/// `s`'s own agent, dead in the middle of a turn as this dinod hands over, is told to go on with it
/// by the next one, which starts it again: what's queued is kept.
pub(crate) fn told_by_the_next(d: &Daemon, s: &Session) {
    if let Some(x) = died(d, s).filter(|x| x.cut && !x.given_up) {
        let conversation = s.agent_session.lock().unwrap().clone();
        tell(d, s, &s.agent_id, conversation.as_deref(), &x.how);
    }
}

/// One look at the agents that died: each started again once its wait is over.
pub(crate) fn watch(d: &Daemon) {
    let sessions: Vec<Arc<Session>> = d.sessions.lock().unwrap().iter().filter(|s| !s.replaced.load(Ordering::Relaxed)).cloned().collect();
    for s in sessions {
        // Its hooks don't say that you answered it until what it asked for is done: its own record
        // does, at each look.
        if matches!(d.proxy.stats.session(&s.id).activity, Some(Activity::NeedsPermission(_))) {
            stats(d, &s);
        }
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
        let conversation = s.agent_session.lock().unwrap().clone();
        let told = if x.cut { tell(d, &s, &s.agent_id, conversation.as_deref(), &x.how) } else { "" };
        if let Err(e) = restart_saying(d, &s.id, Some(format!("{}; resumed{told}", x.how)), |_| {}) {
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
        assert_eq!(of("claude", 143).as_deref(), Some("was killed by signal 15"));
        assert_eq!(of("pi", 137).as_deref(), Some("was killed by signal 9"));
        assert_eq!(of("codex", 1).as_deref(), Some("stopped with an error (code 1)"), "Codex's way out on SIGTERM");
        // The user quit it (/exit, ⌃C) or suspended it (⌃Z), or it's an agent whose codes aren't known.
        for (agent, code) in [("claude", 0), ("codex", 0), ("claude", 130), ("pi", 1)] {
            assert_eq!(of(agent, code), None, "{agent} {code}");
        }
        // It never got going; the user was typing to it.
        assert_eq!(died_of("claude", 1, Duration::from_secs(2), None), None);
        assert_eq!(died_of("codex", 1, long, Some(Duration::from_secs(1))), None);
        assert!(died_of("claude", 143, Duration::from_secs(2), Some(Duration::ZERO)).is_some(), "a signal is one whenever it comes");
    }
}
