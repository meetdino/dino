//! The permission mode and model a session's agent is really on.
//!
//! What dino asked for when it started the agent isn't always what it's in: Claude switches mode
//! itself (Shift+Tab, leaving plan mode). So the mode is the one the agent's own screen shows,
//! else the one it last showed there, else the one its hooks last reported. The model is the one
//! the agent last said it's on (`/model` in it included): Claude's hooks, Codex's rollout, other
//! agents' own records; else the one it was started with. Both are what it starts again with.

use dino_core::controls::{self, Controls};

use super::{Daemon, Session};

/// What a session's agent has shown of its mode since it started.
#[derive(Default)]
pub(crate) struct Seen {
    /// The mode its screen last showed.
    now: Option<String>,
}

/// How much of the bottom of its screen an agent's mode is shown in (see `Agent::screen_mode`).
const FOOTER_LINES: usize = 3;

/// The mode `s`'s agent shows on its screen now, noted as the one it's in. It reads the screen:
/// never call it holding a lock of the session's, which the pane's reader takes holding the screen.
fn on_screen(s: &Session) -> Option<String> {
    if s.host.is_some() || s.pane.is_exited() {
        return None;
    }
    let mode = s.adapter()?.screen_mode(&s.pane.last_lines(FOOTER_LINES))?;
    s.mode_seen.lock().unwrap().now = Some(mode.clone());
    Some(mode)
}

/// The mode `s`'s agent is in, as far as dino can tell: its screen now, else what it last showed
/// there, else what its hooks last said (`hooked`, in the agent's words). `None` when nothing has
/// said: it's in whatever it was started with.
pub(crate) fn now(s: &Session, hooked: Option<&str>) -> Option<String> {
    on_screen(s).or_else(|| s.mode_seen.lock().unwrap().now.clone()).or_else(|| hooked.and_then(|m| controls::reported_mode(&s.agent_now(), m)))
}

/// The model `s`'s agent says it's on (`said`: `SessionStats::agent_model`), once it has said
/// since it started; `None` until then, when it's on the one it was started with, and for an agent
/// whose model dino picks for each turn (the free tier).
pub(crate) fn model_now(s: &Session, said: Option<&str>) -> Option<String> {
    said.filter(|_| s.adapter().is_some_and(|a| a.picks_model())).map(String::from)
}

/// `s`'s controls as its agent runs with them now: its mode and model as it says they are (see
/// `now`, `model_now`), over the ones it was started with. What it restarts with, so a restart
/// doesn't undo a switch.
pub(crate) fn current(d: &Daemon, s: &Session) -> Controls {
    let st = d.proxy.stats.session(&s.id);
    let launched = s.launched_controls();
    Controls { mode: now(s, st.agent_mode.as_deref()).or_else(|| launched.mode.clone()), model: model_now(s, st.agent_model.as_deref()).or_else(|| launched.model.clone()), ..launched }
}
