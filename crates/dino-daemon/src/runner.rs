//! Who runs a session's conversation. An agent writes its conversation as if it were alone on it:
//! two at once, each goes on from what it had, and what the other said is lost to it. So dino
//! starts none while another process is on it, whoever started that one (you, in another terminal
//! or a dino shell; a tool, headless), as the agents' own records say (`found::runners`). The
//! session shows where it runs, and starts it again once that ends.
//!
//! An agent of dino's that runs already is never ended for another one: what it said since would go
//! with it. Both run then, and the row says where the other one is. Continue Here Now, on a row
//! that waits, ends the other one: a headless run at once, else after its turn.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use dino_core::found::{self, FoundSession, Runner};
use dino_core::ipc::RunningElsewhere;

use super::{Daemon, Session, bump, headless, keep_screen, moved_note, restart_saying, shown_name, stamp, stop, tty_of, typed};

/// `by` runs a session's conversation outside the session: `headless`, or in dino session `session`.
fn running(by: &FoundSession, headless: bool, session: Option<String>) -> RunningElsewhere {
    let pid = by.pid.map(|p| format!(" (process {p})")).unwrap_or_default();
    let place = match (&session, &by.terminal) {
        (Some(id), _) => format!("in dino session {id}{pid}"),
        _ if headless => format!("without a terminal{pid}"),
        (None, Some(t)) => format!("in {t}{pid}"),
        (None, None) => format!("outside dino{pid}"),
    };
    RunningElsewhere { place, headless, busy: by.status.as_deref() == Some("busy"), then_here: false, pid: by.pid, session }
}

/// The conversation `s` is on, with its agent's id as `found::runners` takes it.
fn on(s: &Session) -> Option<(String, String)> {
    let conversation = s.agent_session.lock().unwrap().clone().filter(|_| s.host.is_none())?;
    let agent = s.typed_next.lock().unwrap().as_ref().map(|t| t.agent.clone()).unwrap_or_else(|| s.agent_now());
    Some((agent.trim_end_matches("-free").to_string(), conversation))
}

/// `r` runs in the terminal of pane process `pid`.
fn under(r: &Runner, pid: Option<u32>) -> bool {
    pid.is_some_and(|pid| r.found.pid == Some(pid) || r.parents.contains(&pid))
}

/// The one of `runners` on `conversation` that isn't in session `id`'s own terminal (now, or
/// before the restart under way), nor one dino is stopping.
fn other(d: &Daemon, runners: &[Runner], agent: &str, conversation: &str, id: &str) -> Option<RunningElsewhere> {
    let sessions = d.sessions.lock().unwrap().clone();
    let own: Vec<Option<u32>> = sessions.iter().filter(|s| s.id == id).map(|s| s.pane.pid()).collect();
    let leaving = d.leaving.lock().unwrap().clone();
    let Some(r) = runners
        .iter()
        .find(|r| r.found.agent == agent && r.found.session_id == conversation && !own.iter().any(|p| under(r, *p)) && !leaving.iter().any(|(p, ..)| under(r, Some(*p))))
    else {
        // One of dino's started a moment ago: its agent's records don't say so yet.
        let s = sessions.iter().find(|s| {
            let runs = s.id != id && !s.pane.is_exited() && !s.replaced.load(Ordering::Relaxed) && s.typed_next.lock().unwrap().is_none();
            runs && s.agent_session.lock().unwrap().as_deref() == Some(conversation)
        })?;
        let by = s.typed().unwrap_or_else(|| found::running_as(agent, conversation, s.pane.pid()));
        return Some(running(&by, headless(&s.agent_id, &s.args, false, None), Some(s.id.clone())));
    };
    let session = sessions.iter().find(|s| s.id != id && under(r, s.pane.pid())).map(|s| s.id.clone());
    Some(running(&r.found, r.headless, session))
}

/// What runs `conversation` of `agent` now, apart from session `id`: asked before it's started
/// there.
pub(crate) fn elsewhere(d: &Daemon, agent: &str, conversation: &str, id: &str) -> Option<RunningElsewhere> {
    let agent = agent.trim_end_matches("-free");
    let runners = found::runners(&HashSet::from([(agent.to_string(), conversation.to_string())]));
    other(d, &runners, agent, conversation, id)
}

/// Program `pid` of dino's is being stopped: what's left of it a moment isn't somebody else's.
pub(crate) fn leaving(d: &Daemon, pid: Option<u32>) {
    let Some(p) = pid.and_then(dino_core::procinfo::process) else { return };
    let mut leaving = d.leaving.lock().unwrap();
    leaving.retain(|(pid, started, at)| at.elapsed() < Duration::from_secs(60) || dino_core::procinfo::alive(*pid, *started));
    leaving.push((p.pid, p.started_us, Instant::now()));
}

/// dino ended process `pid`: nobody killed it.
pub(crate) fn ended_by_dino(d: &Daemon, pid: Option<u32>) -> bool {
    pid.is_some() && d.leaving.lock().unwrap().iter().any(|(p, ..)| Some(*p) == pid)
}

/// One look at where every session's conversation runs: shown (`SessionInfo::running_elsewhere`),
/// and started here once it ended there, in the sessions that wait for that.
pub(crate) fn watch(d: &Daemon) {
    let sessions: Vec<Arc<Session>> = d.sessions.lock().unwrap().iter().filter(|s| !s.replaced.load(Ordering::Relaxed)).cloned().collect();
    let conversations: Vec<(Arc<Session>, (String, String))> = sessions.into_iter().filter_map(|s| on(&s).map(|c| (s, c))).collect();
    if conversations.is_empty() {
        return;
    }
    let runners = found::runners(&conversations.iter().map(|(_, c)| c.clone()).collect());
    for (s, (agent, conversation)) in conversations {
        let now = other(d, &runners, &agent, &conversation, &s.id);
        let changed = std::mem::replace(&mut *s.elsewhere.lock().unwrap(), now.clone()) != now;
        if changed {
            bump(d);
        }
        // Still there, unless the user wants it here now.
        if now.is_some_and(|e| !s.takes.load(Ordering::Relaxed) || !end_there(d, &s, &agent, &e)) {
            continue;
        }
        if s.agent_id == "shell" {
            // Its shell at its prompt: the agent that was typed there is typed again.
            let next = (s.pane.foreground() == s.pane.pid()).then(|| s.typed_next.lock().unwrap().take()).flatten();
            if let Some(t) = next {
                typed::resume(d, &s, t, true);
            }
        } else if s.waits {
            eprintln!("{} dinod: session {}: its conversation ended elsewhere; it goes on here", stamp(), s.id);
            keep_screen(d, &s);
            if let Err(e) = restart_saying(d, &s.id, Some("this conversation ran elsewhere; it goes on here".into()), None, |_| {}) {
                eprintln!("{} dinod: session {}: {e}", stamp(), s.id);
            }
        }
    }
}

/// The user wants session `s`'s conversation here (`Session::takes`), and `e` runs it: ended there,
/// a run nobody types to at once, else once its turn is over. False when it runs on.
fn end_there(d: &Daemon, s: &Session, agent: &str, e: &RunningElsewhere) -> bool {
    let Some(pid) = e.pid else { return false };
    if !e.headless && dino_core::agent::agent(agent).and_then(|a| a.busy(pid)) == Some(true) {
        return false;
    }
    let tty = tty_of(pid).filter(|_| !e.headless);
    leaving(d, Some(pid));
    if let Err(e) = stop(pid) {
        eprintln!("{} dinod: session {}: {e}", stamp(), s.id);
        return false;
    }
    eprintln!("{} dinod: session {}: its conversation was asked for here; ended {}", stamp(), s.id, e.place);
    if let Some(tty) = tty {
        moved_note(&tty, &shown_name(s).unwrap_or_else(|| s.name.clone()), &s.id);
    }
    true
}
