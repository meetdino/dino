//! Who runs a session's conversation. An agent writes its conversation as if it were alone on it:
//! two at once, each goes on from what it had, and what the other said is lost to it. So dino
//! starts none while another process is on it, whoever started that one (you, in another terminal
//! or a dino shell; a tool, headless), as the agents' own records say (`found::runners`). The
//! session shows where it runs, and starts it again once that ends.
//!
//! What you start yourself dino can't refuse: its own agent then leaves the conversation to
//! yours as soon as it's between turns, and both show meanwhile.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dino_core::found::{self, Runner};
use dino_core::ipc::RunningElsewhere;

use super::{Daemon, Session, bump, headless, holder, keep_screen, restart_with, restartable, stamp, typed};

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
        .find(|r| r.found.agent == agent && r.found.session_id == conversation && !own.iter().any(|p| under(r, *p)) && !leaving.iter().any(|(p, _)| under(r, Some(*p))))
    else {
        // One of dino's started a moment ago: its agent's records don't say so yet.
        let s = holder(d, conversation, Some(id)).filter(|s| !s.pane.is_exited() && s.typed_next.lock().unwrap().is_none())?;
        let by = s.typed().unwrap_or_else(|| found::running_as(agent, conversation, s.pane.pid()));
        return Some(RunningElsewhere { by, headless: headless(&s.agent_id, &s.args, false, None), session: Some(s.id.clone()), then_here: false });
    };
    let session = sessions.iter().find(|s| s.id != id && under(r, s.pane.pid())).map(|s| s.id.clone());
    Some(RunningElsewhere { by: r.found.clone(), headless: r.headless, session, then_here: false })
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
    leaving.retain(|(pid, started)| dino_core::procinfo::alive(*pid, *started));
    leaving.push((p.pid, p.started_us));
}

/// One look at where every session's conversation runs: shown (`SessionInfo::running_elsewhere`),
/// started here again once it ended there, and left to what the user started since.
pub(crate) fn watch(d: &Daemon) {
    let sessions: Vec<Arc<Session>> = d.sessions.lock().unwrap().iter().filter(|s| !s.replaced.load(Ordering::Relaxed)).cloned().collect();
    let conversations: Vec<(Arc<Session>, (String, String))> = sessions.into_iter().filter_map(|s| on(&s).map(|c| (s, c))).collect();
    if conversations.is_empty() {
        return;
    }
    let runners = found::runners(&conversations.iter().map(|(_, c)| c.clone()).collect());
    for (s, (agent, conversation)) in conversations {
        let now = other(d, &runners, &agent, &conversation, &s.id).map(|e| RunningElsewhere { then_here: s.waits || s.typed_next.lock().unwrap().is_some(), ..e });
        let changed = {
            let mut e = s.elsewhere.lock().unwrap();
            let key = |e: &Option<RunningElsewhere>| e.as_ref().map(|e| (e.by.pid, e.by.status.clone(), e.session.clone()));
            let changed = key(&e) != key(&now);
            *e = now.clone();
            changed
        };
        if changed {
            bump(d);
        }
        if now.is_none() && s.agent_id == "shell" {
            // Its shell at its prompt: the agent that was typed there is typed again.
            let next = (s.pane.foreground() == s.pane.pid()).then(|| s.typed_next.lock().unwrap().take()).flatten();
            if let Some(t) = next {
                typed::resume(d, &s, t);
            }
            continue;
        }
        let result = match now {
            None if s.waits => {
                eprintln!("{} dinod: session {}: its conversation ended elsewhere; it goes on here", stamp(), s.id);
                keep_screen(d, &s);
                restart_with(d, &s.id, |_| {})
            }
            // Ended here, or typed into this shell, where it's yours to end: only shown.
            Some(e) if changed || s.pane.is_exited() || s.agent_id == "shell" || !gives_way(d, &s, &e) || !restartable(d, &s) => continue,
            Some(e) => {
                eprintln!("{} dinod: session {}: its conversation was opened {}; it's left to that one", stamp(), s.id, e.place());
                keep_screen(d, &s);
                restart_with(d, &s.id, |_| {})
            }
            None => continue,
        };
        if let Err(e) = result {
            eprintln!("{} dinod: session {}: {e}", stamp(), s.id);
        }
    }
}

/// Whether session `s`, dino's agent in it, leaves the conversation to `e`: to anything the user or
/// a tool started, and to another session dino started an agent in only when that one is newer, or
/// one of the two would never go. One that answers and exits is let finish.
fn gives_way(d: &Daemon, s: &Session, e: &RunningElsewhere) -> bool {
    if headless(&s.agent_id, &s.args, false, None) {
        return false;
    }
    let dinos = e.session.as_ref().is_some_and(|id| d.sessions.lock().unwrap().iter().any(|o| &o.id == id && o.agent_id != "shell"));
    let began = |pid: Option<u32>| pid.and_then(dino_core::procinfo::process).map(|p| p.started_us);
    !dinos || e.headless || began(e.by.pid) > began(s.pane.pid())
}
