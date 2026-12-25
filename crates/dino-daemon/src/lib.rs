//! dinod: owns agent sessions (PTY + terminal state), the proxy and the router. Clients (the app,
//! `dino attach` inside a Ghostty surface, the `dino` command line) talk to it over a Unix socket;
//! agents keep running when every client goes away.

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use dino_core::agent::{Says, StatusSource, agent};
use dino_core::controls::{self, Controls, Knobs};
use dino_core::found::{self, FoundSession, Source};
use dino_core::ipc::{self, LauncherInfo, QuotaInfo, Request, Response, SessionInfo, WindowInfo};
use dino_core::models::Catalog;
use dino_core::providers::{Format, ProviderRoute, pick_format, route_path};
use dino_core::said::Said;
use dino_core::settings::{self, Settings};
use dino_core::{claude_config, claude_token, detect_agents, load_keys, new_uuid, pr, proxy_wiring, ssh, trust, user_shell, worktree};
use dino_proxy::{Activity, Proxy, SessionStats};
use dino_term::{Pane, SpawnSpec};

mod accounts;
mod agentlog;
mod agentserver;
#[cfg_attr(target_os = "linux", path = "awake_linux.rs")]
mod awake;
mod build_cache;
mod chatgpt;
mod claude_accounts;
mod claude_login;
mod clients;
mod cloud;
mod codex;
mod codex_accounts;
mod computer_use;
mod cost;
mod fallbacks;
mod fork;
#[cfg_attr(target_os = "linux", path = "inotify.rs")]
mod fsevents;
mod github;
mod handover;
pub use dino_term::START_OVER;
pub use handover::FORMAT as HANDOVER_FORMAT;
mod gitstate;
mod hidden;
mod killed;
#[cfg_attr(target_os = "linux", path = "lid_linux.rs")]
mod lid;
mod lifecycle;
mod mode;
mod network;
mod pasted;
mod peers;
mod preview;
mod procs;
mod providers;
mod runner;
mod schedule;
mod servers;
mod shell;
mod stats;
mod subtoken;
mod sync;
mod tmux;
mod tmux_mirror;
mod triggers;
mod typed;
mod update;
mod whatsapp;

/// The line between a resumed session's screen from before dinod restarted and what follows. The
/// program starting now gets the terminal as a new one is: back on the normal screen, and none of
/// the input modes the one before it asked for (bracketed paste, focus and mouse reports, cursor
/// keys, keypad, kitty keyboard flags), which a shell at its prompt would get as text.
const NEW_PROGRAM: &[u8] = b"\x1b[?1049l\r\n\x1b[?2004l\x1b[?1004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1l\x1b>\x1b[?25h\x1b[=0;1u\x1b[0m";

/// What that line says, when it's dinod that restarted.
const RESTARTED: &str = "dino restarted; above is where this session was";

/// `line` as dino says it in a session's terminal: a line of its own, dimmed.
fn said_line(line: &str) -> Vec<u8> {
    format!("\x1b[0m\x1b[2m-- {line} --\x1b[0m\r\n").into_bytes()
}

/// A saved screen without the restart lines earlier restarts left in it: one line per restart,
/// not one more each time.
fn without_restart_marks(screen: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(screen.len());
    for line in screen.split_inclusive(|&b| b == b'\n') {
        if !line.windows(RESTARTED.len()).any(|w| w == RESTARTED.as_bytes()) {
            out.extend_from_slice(line);
        }
    }
    out
}

/// Scrollback lines replayed to a newly attached client that doesn't say how much it keeps.
const REPLAY_HISTORY: usize = 2000;

/// Scrollback lines the last client that said how much it keeps asked for: an ended session's
/// screen is saved with that many.
static REPLAY: AtomicUsize = AtomicUsize::new(REPLAY_HISTORY);

/// Who's reading a session's output, each with its id.
type Subscribers = Arc<Mutex<Vec<(u64, Sender<Vec<u8>>)>>>;

struct Session {
    id: String,
    name: String,
    agent_id: String,
    launcher: String,
    /// Extra args the user passed, re-used on resume.
    args: Vec<String>,
    cwd: PathBuf,
    started_at: u64,
    /// The agent's own conversation id (Claude's session UUID, Codex's rollout id), for resume.
    agent_session: Mutex<Option<String>>,
    pane: Arc<Pane>,
    subscribers: Subscribers,
    /// When the agent last wrote something the user didn't just cause (see `USER_ECHO`).
    last_output: Arc<Mutex<Option<Instant>>>,
    /// When the agent last wrote anything at all.
    last_write: Arc<Mutex<Option<Instant>>>,
    /// The question it's waiting on the user for, as dinod watches its dialog (see [`Asked`]).
    asked: Mutex<Option<Asked>>,
    /// The user's last keystroke, resize, focus change or attach.
    poked: Arc<Mutex<Option<Instant>>>,
    /// The user's last keystroke.
    typed: Mutex<Option<Instant>>,
    /// The last local web address the agent printed.
    local_url: Arc<Mutex<Option<String>>>,
    attached: AtomicUsize,
    /// Its attached clients' sizes and focus: which of them its size follows.
    clients: Mutex<clients::Clients>,
    auto: Mutex<AutoState>,
    /// Mode, model and effort it was started with.
    controls: Controls,
    /// What it was started with to put modes in its own mode key's cycle without starting in
    /// them (see `Agent::reach_args`).
    reach: Vec<String>,
    /// The permission mode its agent has shown since it started (see `mode`).
    mode_seen: Mutex<mode::Seen>,
    /// Being replaced by a restart (see `restart`): its program is stopped, and clients wait for
    /// the one taking its place rather than attach to it.
    replaced: AtomicBool,
    /// The scheduled task that started it, by name.
    scheduled: Option<String>,
    /// The session whose agent started it, by id.
    started_by: Option<String>,
    /// The session whose agent last messaged it, by id.
    messaged_by: Mutex<Option<String>>,
    /// The name the user gave it, shown over the agent's title.
    label: Mutex<Option<String>>,
    /// Kept at the top of its group, and never archived by dino on its own.
    pinned: AtomicBool,
    /// When a client asked for it to be shown, in ms since the epoch; 0 for never.
    revealed: AtomicU64,
    /// The SSH host it runs on; `cwd` is then a path there, and nothing local applies to it.
    host: Option<String>,
    /// Codex's rollout: which conversation it's on, where its turn is, its context window.
    rollout: Mutex<codex::Rollout>,
    /// The record Kimi Code and Pi write of their conversation: where their turn is.
    log: Mutex<agentlog::Log>,
    /// Where its agent serves its own API, for agents dino follows that way (OpenCode).
    server: Option<agentserver::Address>,
    /// A shell's: what runs in its foreground, an agent someone typed there among it (see `typed`).
    inside: Mutex<Inside>,
    /// Once it has ended: its last screen is on disk (see `save`).
    screen_saved: AtomicBool,
    /// While it runs: when its screen was last kept on disk (see `save_live_screens`).
    live_saved: Mutex<Option<Instant>>,
    /// Background commands its agent left serving, as last looked at (see `servers`).
    servers: Mutex<Vec<servers::Server>>,
    /// The provider and model it runs on instead of its agent's own account.
    route: Option<ProviderRoute>,
    /// Started with this agent because the one asked for was at its limit.
    instead_of: Option<ipc::InsteadOf>,
    /// What chose the account of an agent started by hand that dino continues (see
    /// `agent::account_env`), for every start of it. Secrets: only in its environment and in
    /// dinod's private files, never shown or logged.
    account: Vec<(String, String)>,
    /// The session its conversation was forked from (see `fork`).
    forked_from: Mutex<Option<ipc::ForkedFrom>>,
    /// A fork dino started whose own conversation isn't saved yet: starting it again forks again.
    fork_pending: AtomicBool,
    /// Its agent wasn't started, its conversation running elsewhere: it is once that ends.
    waits: bool,
    /// The user wants it here now: what runs it elsewhere is ended (see `runner`).
    takes: AtomicBool,
    /// When its program was started, or taken over from the dinod before.
    since: Instant,
    /// The turn it was on when its own record last said it rests or asks (see `killed::on_a_turn`).
    rested: AtomicU64,
    /// How its agent died, once it has with nobody asking (see `killed`).
    died: Mutex<Option<killed::Died>>,
    /// What it was started again after, and when (see `SessionInfo::came_back`).
    came_back: Mutex<Option<(String, Instant)>>,
    /// The agent last typed into this shell, as last saved: what Resume goes on with once it's gone.
    was: Mutex<Option<typed::Typed>>,
    /// That agent has gone, or is on its way back.
    back: Mutex<Option<typed::Back>>,
    /// What else runs its conversation, as last looked at (see `runner`).
    elsewhere: Mutex<Option<ipc::RunningElsewhere>>,
    /// Its agent has moved to another conversation, seen then, whose record isn't written yet:
    /// what kind of move it was waits a moment for it (see `fork::follow`).
    moving_to: Mutex<Option<(String, Instant)>>,
    /// Since its program ended, its conversation's record was looked at (see `drop_unused`).
    looked_unused: AtomicBool,
    /// Whether something typed into it may be in its input, unsent (see `peers::Draft`).
    draft: Mutex<peers::Draft>,
}

/// What a shell is running in the foreground, as last looked at.
#[derive(Default)]
struct Inside {
    fg: Option<u32>,
    /// `fg`'s process name, as of `checked`.
    fg_name: Option<String>,
    checked: Option<Instant>,
    /// The agent typed into it, while it runs there and dino follows it: the session's agent (see
    /// `typed`).
    found: Option<FoundSession>,
    /// When `found` was first seen, and how many prompts the shell had drawn by then.
    since: Option<(Instant, u64)>,
    /// The shell's own title from before the command started, put back when an agent leaves.
    before: Option<Option<String>>,
    /// The foreground is a tmux client: its tmux and server, and what it shows as last asked.
    tmux: Option<((PathBuf, PathBuf), Option<tmux::View>)>,
    /// Its bells and notifications, and the counts they were taken at.
    alerts: TmuxAlerts,
}

/// Bells and notifications from a tmux in a dino shell, kept for clients to show together.
#[derive(Default)]
struct TmuxAlerts {
    bells: u64,
    notices: u64,
    next: u64,
    list: std::collections::VecDeque<ipc::TmuxAlert>,
}

impl TmuxAlerts {
    /// The most kept: older ones drop off.
    const KEEP: usize = 20;

    fn push(&mut self, text: String) {
        self.next += 1;
        self.list.push_back(ipc::TmuxAlert { seq: self.next, text });
        while self.list.len() > Self::KEEP {
            self.list.pop_front();
        }
    }
}

/// How often to look again at a foreground command that hasn't changed: an agent's title and
/// status move while it runs, and a wrapper script may start one late.
const INSIDE_RECHECK: std::time::Duration = std::time::Duration::from_secs(2);

impl Daemon {
    fn launcher(&self, short: &str) -> Option<LauncherInfo> {
        self.launchers.read().unwrap().iter().find(|l| l.short == short).cloned()
    }

    /// A launcher to start something new with: known, and allowed by the policies.
    fn allowed_launcher(&self, short: &str) -> anyhow::Result<LauncherInfo> {
        let l = self.launcher(short).ok_or_else(|| anyhow::anyhow!("unknown agent {short}"))?;
        anyhow::ensure!(Settings::load().policies.allows(short), "{} is turned off (Settings → Agents)", l.label);
        Ok(l)
    }

    /// Every launcher, with the controls the policies let it offer.
    fn all_launchers(&self) -> Vec<LauncherInfo> {
        let allow_bypass = Settings::load().policies.allow_bypass;
        let mut out = self.launchers.read().unwrap().clone();
        for l in &mut out {
            l.knobs = self.knobs(&l.agent_id, allow_bypass);
            l.answers_once = agent(&l.agent_id).is_some_and(|a| a.answers_once());
            l.formats = agent(&l.agent_id).map(|a| a.provider_formats().to_vec()).unwrap_or_default();
            l.forks = agent(&l.agent_id).is_some_and(|a| a.fork_args("", Path::new(""), &mut None).is_some());
        }
        out
    }

    /// What `agent_id` offers, its models as its own files last said.
    fn knobs(&self, agent_id: &str, allow_bypass: bool) -> Knobs {
        let catalogs = self.catalogs.read().unwrap();
        let catalog = agent(agent_id).and_then(|a| catalogs.get(a.catalog_key()));
        controls::knobs(agent_id, allow_bypass, catalog)
    }

    /// The launchers to offer: the allowed ones, the default (Claude Code unless set) first.
    fn offered(&self) -> Vec<LauncherInfo> {
        let p = Settings::load().policies;
        let mut out: Vec<LauncherInfo> = self.all_launchers().into_iter().filter(|l| p.allows(&l.short)).collect();
        let default = p.default_agent.unwrap_or_else(|| "claude".into());
        if let Some(i) = out.iter().position(|l| l.short == default) {
            let l = out.remove(i);
            out.insert(0, l);
        }
        out
    }
}

struct Daemon {
    /// The folder dinod keeps its own files in (sessions, screens, groups, worktrees, archived):
    /// dino's folder; in tests each daemon's own, so tests running at once never write each other's.
    home: PathBuf,
    proxy: Proxy,
    /// Rebuilt when keys change: the free tier needs one.
    launchers: RwLock<Vec<LauncherInfo>>,
    /// Agent id → the models its own files list (see `watch_catalogs`).
    catalogs: RwLock<HashMap<String, Catalog>>,
    sessions: Mutex<Vec<Arc<Session>>>,
    /// Each session's address on Reason Network, as last told (see `network`).
    network: network::Addresses,
    worktrees: Mutex<Vec<SessionWorktree>>,
    /// Session id → the PR from its branch, as of the last poll.
    prs: Mutex<HashMap<String, ipc::PrInfo>>,
    /// One PR poll at a time, so an automatic step is never taken twice. Held with it: the branches
    /// it last found no PR for, where they were pushed to then and when (see `refresh_prs`).
    pr_poll: Mutex<HashMap<(PathBuf, String), (String, Instant)>>,
    /// Sessions whose PR merged or closed, to archive once their turn is over; since when.
    closing: Mutex<HashMap<String, Instant>>,
    /// Sessions closed with time to undo it (see `Request::Close`): gone from every list, their
    /// program and screen kept until then.
    closed: Mutex<Vec<Closed>>,
    /// Dev servers started for previews, each tied to a session.
    previews: Mutex<Vec<Arc<preview::Server>>>,
    /// Subagents that run in a worktree of their own, and whose session started them.
    subagents: Mutex<Vec<SubagentWorktree>>,
    /// Worktree path → its git summary and what it was read at; git is too slow for every tree poll.
    summaries: Mutex<HashMap<String, gitstate::Known>>,
    /// Which worktrees changed, and each repo's worktrees as last listed (see `gitstate`).
    git: gitstate::State,
    schedule: schedule::Scheduler,
    /// Keeping agents running with the lid closed.
    lid: lid::Lid,
    /// Who keeps the Mac awake, dinod's own assertion among them.
    awake: awake::Awake,
    /// Stopped sessions kept to start again, newest first.
    archived: Mutex<Vec<lifecycle::Archived>>,
    /// Worktree path → its size on disk and when it was measured.
    sizes: Mutex<HashMap<String, (Instant, u64)>>,
    /// Worktree path → every commit in it is pushed, measured with its size (git is too slow per poll).
    pushed: Mutex<HashMap<String, bool>>,
    /// A thread is measuring sizes.
    measuring: AtomicBool,
    /// The last tree for each set of folders asked about, so a request never waits on git.
    trees: Mutex<HashMap<Vec<String>, TreeCache>>,
    /// Bumped when what the tree shows changes: a read that started before is dropped.
    tree_gen: AtomicU64,
    /// Bumped by every request but a state read: clients waiting on `StateChange` look again now
    /// rather than at their next look, so what a request did shows at once.
    asked: Arc<(Mutex<u64>, std::sync::Condvar)>,
    next_id: AtomicU64,
    next_sub: AtomicU64,
    /// The routes each agent's sessions use, to know when an agent is at its limit.
    fallback_seen: Mutex<fallbacks::Seen>,
    /// Sessions whose cost a client is looking at (the sidebar's hover card).
    costs: cost::Costs,
    /// Builds found running for no session as dinod started (see `procs::settle`), each with
    /// when its top process started, until they end or are stopped.
    leftovers: Mutex<Vec<(ipc::Leftover, u64)>>,
    /// Conversations an agent is being started on, until its session is in the list (see
    /// `Starting`): their records stay meanwhile (see `drop_unused`).
    starting: Mutex<HashSet<String>>,
    /// When each session's agent died, lately (see `killed`).
    deaths: Mutex<HashMap<String, Vec<Instant>>>,
    /// Programs dino is stopping, or did a moment ago, each with when it started and since when
    /// (see `runner::leaving`).
    leaving: Mutex<Vec<(u32, u64, Instant)>>,
    /// Sessions ended for good whose program may still be stopping (see `end`), for `drop_unused`.
    ending: Mutex<Vec<Arc<Session>>>,
    /// Session id → the user's messages waiting for its turn to end (see `peers::deliver`).
    queues: Mutex<HashMap<String, peers::Queue>>,
    /// The session WhatsApp talks to (see `peers::receiver`).
    receiver: Mutex<Option<String>>,
}

/// `dino lid-watchdog <pid>`: see [`lid`].
pub fn lid_watchdog(pid: i32) {
    lid::watchdog(pid)
}

/// launchd starts dinod with 256 files open at most (its soft limit), and each session holds a
/// few (its terminal), each tab attached to one a socket, each connection to the proxy one: some
/// 40 sessions with their tabs open ran out ("Too many open files"), and dinod couldn't write
/// their settings or start its build cache. Up to 10240 (macOS's OPEN_MAX), or the
/// hard limit if that's lower, never unlimited: what dinod starts has the same, and a program
/// that closes every descriptor up to its limit would never finish.
fn raise_open_files() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: fills our own struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let want = limit.rlim_max.min(10_240);
    if want > limit.rlim_cur {
        // SAFETY: reads our own struct.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &libc::rlimit { rlim_cur: want, ..limit }) };
    }
}

/// `build`: which build of dino this is (`DINO_BUILD` when it was compiled: app/build.sh and
/// scripts/release.sh set it to the commit), told to clients with the binary dinod runs from, so
/// an app can tell a dinod from another build of the same version from its own.
pub fn run(build: Option<&'static str>) -> anyhow::Result<()> {
    under_launchd();
    raise_open_files();
    let _ = BUILD.set(build.map(str::to_string));
    // Now, while it's still there: a rebuild can put another binary at this path, or none.
    let _ = EXE.set(std::env::current_exe().and_then(|e| e.canonicalize()).ok().map(|e| e.to_string_lossy().into_owned()));
    // Nothing dinod starts is a child of the agent session that may have started dinod.
    for var in dino_core::PARENT_AGENT_ENV {
        // SAFETY: first thing, before dinod starts any thread.
        unsafe { std::env::remove_var(var) };
    }
    // A Claude subscription token in dinod's own environment would reach everything it starts,
    // other agents included: only the key store's goes out, and only to Claude Code.
    // SAFETY: as above.
    unsafe { std::env::remove_var(claude_token::KEY) };
    // The session that started dinod (its tag): what dinod starts isn't that session's.
    // SAFETY: as above.
    unsafe { std::env::remove_var(procs::TAG) };
    // dino's own wiring, inherited when dinod was started from a dino session (a Claude's Bash tool
    // there): another session's, maybe another dinod's. Shells don't override it, so it would send
    // their programs, and the agents typed there, to that session.
    for var in ["ANTHROPIC_BASE_URL", dino_core::SHELL_CLAUDE_BASE_URL] {
        if std::env::var(var).is_ok_and(|v| dino_core::is_proxy_url(&v)) {
            // SAFETY: as above.
            unsafe { std::env::remove_var(var) };
        }
    }
    handover::note_host();
    let path = ipc::socket_path();
    // Started over the dinod before it, in its process: its socket, its lock and its proxy's
    // sockets are this one's already (see `handover`).
    let mut carried = handover::begin();
    // Held while dinod runs: no second one takes the socket over.
    let (_lock, listener) = match carried.as_mut() {
        Some(c) => (c.lock.try_clone()?, c.socket.try_clone()?),
        None => {
            let lock = claim_socket(&path)?;
            let listener = UnixListener::bind(&path)?;
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
            (lock, listener)
        }
    };
    {
        use std::os::fd::AsRawFd;
        *handover::OWN.lock().unwrap() = Some((listener.as_raw_fd(), _lock.as_raw_fd()));
    }
    // Running: a stop from now on is either asked for (marked again then) or a crash.
    let _ = std::fs::remove_file(stopped_mark());
    let home = dino_core::config_dir();
    let saved = load_saved(&home);

    // Your other Claude accounts' tokens into the Keychain, should the key file still hold some.
    if let Err(e) = dino_core::account_store::migrate() {
        eprintln!("claude accounts: not moved into the Keychain yet: {e}");
    }
    let keys = load_keys();
    let free_tier = free_tier(&keys);
    let plans = providers::plan_routes(&keys);
    let proxy = start_proxy(keys, carried.as_mut().and_then(|c| c.proxy.take()))?;
    drop(carried);
    proxy.set_plans(plans);
    proxy.set_budget(Settings::load().policies.session_token_budget);
    proxy.set_free_models(Settings::load().experimental.free_models);
    proxy.keep_free_models(dino_core::config_dir().join("free-models.json"));
    let daemon = new_daemon(home, proxy, launchers(free_tier));
    // Before sessions restart, so they get the efforts their models take. Taken over from the
    // dinod before, theirs are running: read once dinod answers (asking Claude takes a second or two).
    let mut stamps = CatalogStamps::new();
    let taken_over = handover::carried();
    if !taken_over {
        read_catalogs(&daemon, &mut stamps, true);
    }
    // What the sessions before left running, looked at before they come back.
    let leftovers = {
        let ids: Vec<String> = saved.iter().map(|s| s.id.clone()).collect();
        let mut known: Vec<PathBuf> = saved.iter().filter(|s| s.host.is_none()).map(|s| PathBuf::from(&s.cwd)).collect();
        for w in daemon.worktrees.lock().unwrap().iter() {
            known.extend([w.path.clone(), w.repo.clone()]);
        }
        known.retain(|k| k.is_absolute() && k.parent().is_some());
        // Taken over from the dinod before: what its sessions run is still theirs, in their
        // terminals, and what was left over before it is as it found it.
        if handover::carried() { handover::leftovers() } else { procs::settle(&daemon.home, &ids, &known) }
    };
    *daemon.leftovers.lock().unwrap() = leftovers;
    restore(&daemon, saved);
    // Closed in the dinod before with time left to undo it: closed here for as long, where it was.
    for c in handover::closed() {
        let id = c.session.id.clone();
        if spawn(&daemon, Launch::of(c.session.clone())).is_ok()
            && close(&daemon, &id, c.left_ms.max(1))
            && let Some(closed) = daemon.closed.lock().unwrap().iter_mut().find(|k| k.session.id == id)
        {
            closed.at = c.at;
        }
    }
    handover::settle(&daemon.home);
    // WhatsApp's receiver, if it's still a session: its id may be another's later.
    peers::forget_gone_receiver(&daemon);
    lid::start(daemon.clone());
    subtoken::start();
    claude_accounts::start(&daemon);
    codex_accounts::start(&daemon);
    update::start(daemon.clone());
    tmux_mirror::start(daemon.clone());
    // Computer use as its switch says: added to agents installed since, or removed when it was
    // turned off (or by the organization) while dinod wasn't running.
    std::thread::spawn(computer_use::reconcile);
    std::thread::spawn(build_cache::reconcile);
    {
        // Pick up late-discovered agent ids (Codex) and sessions that exited on their own.
        let d = daemon.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                save(&d);
                save_live_screens(&d, false);
                stats::tick(&d);
                drop_unused(&d, false);
                {
                    let mut left = d.leftovers.lock().unwrap();
                    if !left.is_empty() {
                        left.retain(|(l, started)| dino_core::procinfo::alive(l.pid, *started));
                    }
                }
            }
        });
    }
    {
        let d = daemon.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                peers::deliver(&d);
            }
        });
    }
    {
        let d = daemon.clone();
        std::thread::spawn(move || {
            if taken_over {
                read_catalogs(&d, &mut stamps, true);
            }
            watch_catalogs(&d, stamps)
        });
    }
    {
        let d = daemon.clone();
        std::thread::spawn(move || {
            loop {
                refresh_prs(&d);
                pasted::sweep_old();
                lifecycle::sweep_merged(&d);
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        });
    }
    {
        let d = daemon.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let looking = killed::LOOKING.lock().unwrap();
                watch_shells(&d);
                killed::watch(&d, false);
                drop(looking);
                typed::watch(&d);
            }
        });
    }
    {
        let d = daemon.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                servers::watch(&d);
                runner::watch(&d);
            }
        });
    }
    {
        let d = daemon.clone();
        std::thread::spawn(move || network::watch(&d));
    }
    {
        let d = daemon.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(500));
                codex::watch(&d);
                agentlog::watch(&d);
                fork::follow(&d);
            }
        });
    }
    schedule::start(&daemon);
    providers::start();
    {
        let (d, d2) = (daemon.clone(), daemon.clone());
        sync::start(
            Box::new(move || {
                let mut out: Vec<String> = d.worktrees.lock().unwrap().iter().map(|w| w.repo.display().to_string()).collect();
                out.extend(d.sessions.lock().unwrap().iter().filter_map(|s| worktree::repo_root(&s.cwd).ok()).map(|p| p.display().to_string()));
                out.sort();
                out.dedup();
                out
            }),
            Box::new(move || {
                d2.proxy.set_budget(Settings::load().policies.session_token_budget);
                d2.proxy.set_free_models(Settings::load().experimental.free_models);
                schedule::keep_awake(&d2);
                keys_changed(&d2);
            }),
        );
    }
    {
        // The ChatGPT sign-in's access token lasts an hour: a new one before it runs out.
        let d = daemon.clone();
        std::thread::spawn(move || {
            // Failures in a row: offline or OpenAI down, it waits longer each time (up to 15
            // minutes) rather than asking every 30 seconds all night.
            let mut failed = 0u32;
            loop {
                let keys = load_keys();
                // The sign-in this refresh is for: one made or gone meanwhile isn't touched.
                let old = keys.get(chatgpt::REFRESH_KEY).cloned().unwrap_or_default();
                match chatgpt::refresh_if_due(&chatgpt::Endpoints::default().token, &keys) {
                    Ok(Some(t)) => {
                        failed = 0;
                        match chatgpt::keep_refreshed(&old, &t) {
                            Ok(true) => {
                                providers::set_error("chatgpt", None);
                                keys_changed(&d);
                            }
                            Ok(false) => {}
                            Err(e) => eprintln!("dinod: couldn't keep the new ChatGPT sign-in: {e}"),
                        }
                    }
                    Ok(None) => failed = 0,
                    Err(e) => {
                        failed += 1;
                        eprintln!("dinod: ChatGPT sign-in refresh: {e} (try {failed}, next in {}s)", refresh_wait(failed).as_secs());
                        // Turned down: signed out, and it says why, rather than asking again every time.
                        if e.downcast_ref::<chatgpt::Refused>().is_some() && chatgpt::forget_refused(&old).unwrap_or(false) {
                            keys_changed(&d);
                        }
                        providers::set_error("chatgpt", Some(format!("Sign in with ChatGPT again: {e}")));
                    }
                }
                std::thread::sleep(refresh_wait(failed));
            }
        });
    }
    log_exits();
    let manager = if cfg!(target_os = "macos") { "launchd" } else { "systemd" };
    let by = LAUNCHD_LABEL.get().map(|l| format!(", {manager}'s {l}")).unwrap_or_default();
    let build = BUILD.get().cloned().flatten().map(|b| format!(" ({b})")).unwrap_or_default();
    eprintln!("{} dinod {}{build} listening on {} (pid {}{by})", stamp(), env!("CARGO_PKG_VERSION"), path.display(), std::process::id());
    handover::serving();
    // `dino whatsapp run`, while WhatsApp is linked and it isn't turned off: the one the dinod
    // before in this process ran, else one of its own.
    let d = daemon.clone();
    whatsapp::keep(handover::whatsapp(), move || peers::receiver_working(&d));
    for stream in listener.incoming().flatten() {
        // Another user's process is hung up on, whatever the socket's permissions let through.
        if !same_user(&stream) {
            continue;
        }
        let daemon = daemon.clone();
        std::thread::spawn(move || {
            let _ = serve(&daemon, stream);
        });
    }
    Ok(())
}

/// The build of dino this is, and the binary it runs from (see `run`).
static BUILD: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
static EXE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// The launch agent that started this dinod (see crates/dino/src/launchd.rs), if one did.
static LAUNCHD_LABEL: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Started by launchd: what a client that starts dinod gives it, made here. Its output goes to
/// dinod.log, and `PATH` is the login shell's, whoever asked launchd to start it (a `dino` run from
/// a shell with nvm or a venv on, say, would hand that on to every agent): launchd's is
/// /usr/bin:/bin:/usr/sbin:/sbin. The label is kept out of what dinod starts.
fn under_launchd() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let Some(label) = std::env::var(dino_core::LAUNCHD_ENV).ok() else { return };
    // SAFETY: first thing in dinod, before it starts any thread.
    unsafe { std::env::remove_var(dino_core::LAUNCHD_ENV) };
    let _ = LAUNCHD_LABEL.set(label);
    let dir = dino_core::config_dir();
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir);
    if let Ok(log) = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(dir.join("dinod.log")) {
        // SAFETY: live descriptors; stdout and stderr become the log.
        unsafe {
            libc::dup2(log.as_raw_fd(), 1);
            libc::dup2(log.as_raw_fd(), 2);
        }
    }
    if let Some(mut path) = dino_core::discover::login_path() {
        if let Some(own) = std::env::var_os("PATH") {
            path.push(":");
            path.push(own);
        }
        // SAFETY: as above; the login shell has exited, and no thread has started.
        unsafe { std::env::set_var("PATH", path) };
    }
}

/// Get the socket at `path` ready to bind: its directory made private (0700), and refused if
/// another user owns it; the lock that makes this the one dinod, held while the file returned is
/// open; and a socket left by a dinod that died cleared away.
fn claim_socket(path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let dir = path.parent().ok_or_else(|| anyhow::anyhow!("no directory for the socket {}", path.display()))?;
    if let Some(up) = dir.parent() {
        std::fs::create_dir_all(up)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
        _ => {}
    }
    let meta = std::fs::metadata(dir)?;
    // SAFETY: no arguments; it can't fail.
    let me = unsafe { libc::geteuid() };
    anyhow::ensure!(meta.is_dir(), "{} isn't a directory; dinod keeps its socket there", dir.display());
    anyhow::ensure!(meta.uid() == me, "{} belongs to another user (uid {}, not {me}); dinod won't put its socket there", dir.display(), meta.uid());
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let lock = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(dir.join("dinod.lock"))?;
    // SAFETY: a live file descriptor. The lock goes when it's closed, or dinod exits.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let held = io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock;
        anyhow::ensure!(!held, "dinod is already running ({})", path.display());
        // Otherwise it's a file system without locks: the check below is all there is.
    }
    // Also one from before the lock.
    if UnixStream::connect(path).is_ok() {
        anyhow::bail!("dinod is already running ({})", path.display());
    }
    let _ = std::fs::remove_file(path);
    Ok(lock)
}

/// Whether the process at the other end of `stream` runs as this user.
/// Local time for dinod's log, to the second.
fn stamp() -> String {
    let mut buf = [0u8; 32];
    // SAFETY: `t` and `tm` are locals; strftime writes at most `buf.len()` bytes into `buf`.
    let n = unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), c"%Y-%m-%d %H:%M:%S".as_ptr(), &tm)
    };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Every way dinod stops leaves a line in its log, so a restart can be told apart from a crash:
/// a panic, a signal (one it can't catch, SIGKILL, is the only kind that leaves none).
fn log_exits() {
    let _ = STOPPED_MARK.set(std::ffi::CString::new(stopped_mark().as_os_str().as_encoded_bytes()).unwrap_or_default());
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("{} dinod panicked:", stamp());
        default(info);
    }));
    extern "C" fn on_signal(sig: libc::c_int) {
        // Only async-signal-safe calls here: a fixed message, then the default action.
        let msg: &[u8] = match sig {
            libc::SIGTERM => b"dinod stopped by SIGTERM\n",
            libc::SIGINT => b"dinod stopped by SIGINT\n",
            libc::SIGHUP => b"dinod stopped by SIGHUP\n",
            _ => b"dinod stopped by a signal\n",
        };
        // SAFETY: write(2), open(2), close(2), signal(2) and raise(3) are async-signal-safe, and the
        // mark's path was made before any signal could come.
        unsafe {
            libc::write(2, msg.as_ptr().cast(), msg.len());
            // The build cache's server stops with dinod, and the WhatsApp bot (its process group).
            let server = build_cache::SERVER_PID.load(Ordering::Relaxed);
            if build_cache::own_child(server) {
                libc::kill(server, libc::SIGTERM);
            }
            let bot = whatsapp::PID.load(Ordering::Relaxed);
            if bot > 0 {
                libc::kill(-bot, libc::SIGTERM);
            }
            if let Some(mark) = STOPPED_MARK.get() {
                let fd = libc::open(mark.as_ptr(), libc::O_CREAT | libc::O_WRONLY, 0o600);
                if fd >= 0 {
                    libc::close(fd);
                }
            }
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: installs a handler that only does async-signal-safe work.
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
}

/// Left when dinod stops because it was asked to (`dino stop`, quitting with Stop, an update, a
/// signal) and removed when one starts: a client that loses dinod with no mark lost it to a crash,
/// and may start it again.
fn stopped_mark() -> PathBuf {
    dino_core::stopped_mark()
}

static STOPPED_MARK: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();

/// The process on the other end of a connection, for the log: "pid 123 (Dino)".
fn peer(stream: &UnixStream) -> String {
    use std::os::fd::AsRawFd;
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: a live socket; `pid` and `len` are locals of the right size. LOCAL_PEERPID is macOS's.
    let ok = unsafe { libc::getsockopt(stream.as_raw_fd(), 0, 2, (&mut pid as *mut libc::pid_t).cast(), &mut len) } == 0;
    if !ok || pid <= 0 {
        return "an unknown process".into();
    }
    let name = dino_core::procinfo::name(pid as u32).unwrap_or_default();
    format!("pid {pid} ({name})")
}

fn same_user(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "macos")]
    let mut uid: libc::uid_t = 0;
    #[cfg(target_os = "macos")]
    let mut gid: libc::gid_t = 0;
    // SAFETY: a live socket, and two locals to fill in.
    #[cfg(target_os = "macos")]
    let known = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0;
    // Linux has no getpeereid: the peer's credentials from SO_PEERCRED.
    #[cfg(target_os = "linux")]
    let (known, uid) = {
        let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: a live socket, and a local of the size given.
        let ok = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut libc::c_void, &mut len) } == 0;
        (ok, cred.uid)
    };
    // SAFETY: no arguments; it can't fail.
    known && uid == unsafe { libc::geteuid() }
}

/// Each catalog's files (and the agent's program) as last read, with when they changed.
type CatalogStamps = HashMap<&'static str, Vec<(PathBuf, Option<SystemTime>)>>;

/// Set `d.catalogs` to what each agent's own files list, for those whose files (or the agent
/// itself) changed since `seen`.
fn read_catalogs(d: &Daemon, seen: &mut CatalogStamps, starting: bool) {
    for a in dino_core::agent::all() {
        let agent = a.id();
        // Left to the first look after (see `watch_catalogs`).
        if starting && !a.catalog_first() {
            continue;
        }
        let program = d.launchers.read().unwrap().iter().find(|l| l.agent_id == agent).map(|l| l.program.clone());
        let Some(program) = program else {
            d.catalogs.write().unwrap().remove(agent);
            continue;
        };
        let mut files = a.catalog_sources();
        files.push(PathBuf::from(&program));
        let stamp: Vec<_> = files
            .into_iter()
            .map(|p| {
                let m = p.metadata().and_then(|m| m.modified()).ok();
                (p, m)
            })
            .collect();
        if seen.get(agent) == Some(&stamp) {
            continue;
        }
        let catalog = a.catalog(&program);
        let mut catalogs = d.catalogs.write().unwrap();
        match catalog {
            Some(c) => catalogs.insert(agent.to_string(), c),
            None => catalogs.remove(agent),
        };
        seen.insert(agent, stamp);
    }
}

/// Keep reading the catalogs as the agents rewrite them; off the request path.
fn watch_catalogs(d: &Daemon, mut seen: CatalogStamps) {
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3));
        read_catalogs(d, &mut seen, false);
    }
}

/// The daemon's state, with what was saved of it (all but the sessions, see `restore`).
fn new_daemon(home: PathBuf, proxy: Proxy, launchers: Vec<LauncherInfo>) -> Arc<Daemon> {
    let home_for_queues = home.clone();
    let daemon = Arc::new(Daemon {
        worktrees: Mutex::new(load_worktrees(&home)),
        subagents: Mutex::new(load_subagents(&home)),
        archived: Mutex::new(lifecycle::load_archived(&home)),
        home,
        proxy,
        launchers: RwLock::new(launchers),
        catalogs: RwLock::default(),
        sessions: Mutex::default(),
        network: Default::default(),
        prs: Mutex::default(),
        pr_poll: Mutex::default(),
        closing: Mutex::default(),
        closed: Mutex::default(),
        previews: Mutex::default(),
        summaries: Mutex::default(),
        git: gitstate::State::default(),
        schedule: schedule::Scheduler::load(),
        // A unit struct on Linux, where neither holds anything.
        lid: Default::default(),
        awake: Default::default(),
        sizes: Mutex::default(),
        pushed: Mutex::default(),
        measuring: AtomicBool::new(false),
        trees: Mutex::default(),
        tree_gen: AtomicU64::new(0),
        asked: Default::default(),
        next_id: AtomicU64::new(1),
        next_sub: AtomicU64::new(1),
        fallback_seen: Mutex::default(),
        costs: cost::Costs::default(),
        leaving: Mutex::default(),
        deaths: Mutex::default(),
        leftovers: Mutex::default(),
        starting: Mutex::default(),
        ending: Mutex::default(),
        queues: Mutex::new(peers::load_queues(&home_for_queues)),
        receiver: Mutex::new(peers::load_receiver(&home_for_queues)),
    });
    // Archived ids stay theirs, so a new session never takes one.
    let max_id = daemon.archived.lock().unwrap().iter().filter_map(|a| a.saved.id.parse::<u64>().ok()).max().unwrap_or(0);
    daemon.next_id.fetch_max(max_id + 1, Ordering::Relaxed);
    daemon
}

fn launchers(free_tier: bool) -> Vec<LauncherInfo> {
    launchers_from(free_tier, detect_agents())
}

/// dino's key store changed: the proxy, what can be started and the providers follow.
/// A ChatGPT sign-in's tokens go to dino's key store, and the proxy uses them from the next request.
/// How long the ChatGPT sign-in refresh waits after `failed` failures in a row: 30 s normally,
/// doubling per failure, at most 15 minutes.
fn refresh_wait(failed: u32) -> std::time::Duration {
    std::time::Duration::from_secs((30u64 << failed.min(5)).min(15 * 60))
}

fn save_chatgpt(d: &Daemon, t: &chatgpt::Tokens) -> anyhow::Result<()> {
    for (k, v) in t.keys() {
        settings::set_key(k, Some(&v))?;
    }
    providers::set_error("chatgpt", None);
    keys_changed(d);
    Ok(())
}

/// dinod's proxy, with `keys` and your other Claude accounts' tokens (from the Keychain, in memory
/// only), their names, and the one chosen for Claude Code's calls to go to first.
fn start_proxy(keys: HashMap<String, String>, carried: Option<dino_proxy::Carried>) -> anyhow::Result<Proxy> {
    let proxy = Proxy::start_on(dino_core::account_store::with_accounts(keys), carried)?;
    proxy.set_account_names(claude_accounts::proxy_names());
    proxy.set_chosen_account(claude_accounts::chosen_token().as_deref());
    Ok(proxy)
}

pub(crate) fn keys_changed(d: &Daemon) {
    let keys = load_keys();
    *d.launchers.write().unwrap() = launchers(free_tier(&keys));
    d.proxy.set_plans(providers::plan_routes(&keys));
    // With your other Claude accounts' tokens, from the Keychain, in memory only.
    d.proxy.set_keys(dino_core::account_store::with_accounts(keys));
    d.proxy.set_account_names(claude_accounts::proxy_names());
    d.proxy.set_chosen_account(claude_accounts::chosen_token().as_deref());
    std::thread::spawn(|| providers::refresh(true));
}

/// The free tier is offered: turned on in Settings → Experimental, and there's a key for it.
fn free_tier(keys: &HashMap<String, String>) -> bool {
    Settings::load().experimental.free_models && keys.contains_key("NVIDIA_API_KEY")
}

/// Settings → Experimental's free models were turned on or off: the proxy, and what can be started.
fn free_models_changed(d: &Daemon) {
    let on = Settings::load().experimental.free_models;
    if d.proxy.free_models() != on {
        d.proxy.set_free_models(on);
        *d.launchers.write().unwrap() = launchers(free_tier(&load_keys()));
    }
}

fn launchers_from(free_tier: bool, agents: Vec<dino_core::Detected>) -> Vec<LauncherInfo> {
    let mut out = vec![];
    for d in agents {
        let program: String = d.path.to_string_lossy().into();
        if d.kind.id == "claude" && free_tier {
            out.push(LauncherInfo {
                short: "free".into(),
                agent_id: "claude-free".into(),
                label: "Claude Code · free models".into(),
                program: program.clone(),
                knobs: Default::default(),
                answers_once: false,
                formats: vec![],
                forks: false,
            });
        }
        if d.kind.id == "qwen" && free_tier {
            out.push(LauncherInfo {
                short: "qwen-free".into(),
                agent_id: "qwen-free".into(),
                label: "Qwen Code · free models".into(),
                program: program.clone(),
                knobs: Default::default(),
                answers_once: false,
                formats: vec![],
                forks: false,
            });
        }
        if d.kind.id == "kimi" && free_tier {
            out.push(LauncherInfo {
                short: "kimi-free".into(),
                agent_id: "kimi-free".into(),
                label: "Kimi Code · free models".into(),
                program: program.clone(),
                knobs: Default::default(),
                answers_once: false,
                formats: vec![],
                forks: false,
            });
        }
        if d.kind.id == "pi" && free_tier {
            out.push(LauncherInfo {
                short: "pi-free".into(),
                agent_id: "pi-free".into(),
                label: "Pi · free models".into(),
                program: program.clone(),
                knobs: Default::default(),
                answers_once: false,
                formats: vec![],
                forks: false,
            });
        }
        if d.kind.id == "hermes" && free_tier {
            out.push(LauncherInfo {
                short: "hermes-free".into(),
                agent_id: "hermes-free".into(),
                label: "Hermes Agent · free models".into(),
                program: program.clone(),
                knobs: Default::default(),
                answers_once: false,
                formats: vec![],
                forks: false,
            });
        }
        out.push(LauncherInfo {
            short: d.kind.id.into(),
            agent_id: d.kind.id.into(),
            label: d.kind.name.into(),
            program,
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        });
    }
    let shell = user_shell();
    let shell_name = shell.rsplit('/').next().unwrap_or("shell").to_string();
    out.push(LauncherInfo {
        short: "shell".into(),
        agent_id: "shell".into(),
        label: format!("Shell ({shell_name})"),
        program: shell,
        knobs: Default::default(),
        answers_once: false,
        formats: vec![],
        forks: false,
    });
    out
}

/// The agents on the login shell's current `PATH` (and dinod's own): one installed since dinod
/// started becomes one dino can start.
fn rediscover(d: &Daemon) -> Vec<dino_core::Detected> {
    let mut path = dino_core::discover::login_path().unwrap_or_default();
    if let Some(own) = std::env::var_os("PATH") {
        path.push(":");
        path.push(own);
    }
    let found = dino_core::detect_agents_in(&path);
    let startable: Vec<String> = d.launchers.read().unwrap().iter().map(|l| l.agent_id.clone()).collect();
    if found.iter().any(|a| !startable.iter().any(|s| s == a.kind.id)) {
        *d.launchers.write().unwrap() = launchers_from(free_tier(&load_keys()), found.clone());
    }
    found
}

/// What runs agent `id`, to continue a session found running as process `pid`: a launcher dino
/// has, or finds now on the login `PATH`, else the program the process itself runs (see
/// `dino_core::program_of`), kept as a launcher from then on. Why not, when none of those has it.
fn launcher_for(d: &Daemon, id: &str, pid: Option<u32>) -> anyhow::Result<()> {
    if d.launcher(id).is_some() || (rediscover(d).iter().any(|a| a.kind.id == id) && d.launcher(id).is_some()) {
        return Ok(());
    }
    let Some(kind) = dino_core::KNOWN_AGENTS.iter().find(|k| k.id == id) else { anyhow::bail!("dino can't run {id}, so it keeps running where it is") };
    if let Some(program) = pid.and_then(|p| dino_core::program_of(kind, p)) {
        let program = program.display().to_string();
        d.launchers.write().unwrap().push(LauncherInfo {
            short: id.into(),
            agent_id: id.into(),
            label: kind.name.into(),
            program,
            knobs: Default::default(),
            answers_once: agent(id).is_some_and(|a| a.answers_once()),
            formats: vec![],
            forks: false,
        });
        return Ok(());
    }
    anyhow::bail!(
        "dino can't find the `{bin}` command: it isn't on your login shell's PATH or in the usual install folders (~/.local/bin, ~/.npm-global/bin, /opt/homebrew/bin…). {name} keeps running where it is. To fix this, run `command -v {bin}` in the terminal where {name} runs, add that folder to PATH in your login profile (~/.zprofile for zsh), and try again.",
        name = kind.name,
        bin = kind.bin
    )
}

/// Every agent dino knows, as it is on this Mac now. Looked up on the login shell's current `PATH`,
/// so one installed since dinod started is found, and becomes one dino can start.
fn agent_setup(d: &Daemon) -> Vec<ipc::AgentSetupInfo> {
    let found = rediscover(d);
    std::thread::scope(|s| {
        let probes: Vec<_> = dino_core::KNOWN_AGENTS
            .iter()
            .filter(|k| k.id != "gemini")
            .map(|kind| {
                let bin = found.iter().find(|a| a.kind.id == kind.id).map(|a| a.path.clone());
                s.spawn(move || {
                    let setup = dino_core::discover::setup(kind.id);
                    let status = bin.as_deref().and_then(|b| dino_core::discover::sign_in_status(kind.id, b));
                    ipc::AgentSetupInfo {
                        id: kind.id.into(),
                        name: kind.name.into(),
                        version: bin.as_deref().and_then(dino_core::discover::version_of),
                        path: bin.map(|b| b.display().to_string()),
                        signed_in: status.as_ref().map(|s| s.0),
                        account: status.and_then(|s| s.1),
                        install: dino_core::discover::install_hint(kind.id).into(),
                        sign_in: setup.sign_in.map(String::from),
                        sign_in_hint: setup.sign_in_hint.map(String::from),
                        homepage: setup.homepage.into(),
                        sign_in_note: setup.sign_in_note.map(String::from),
                    }
                })
            })
            .collect();
        probes.into_iter().map(|p| p.join().unwrap()).collect()
    })
}

/// Run agent `id`'s own install or sign-in command in a new shell, typed at its prompt as if by
/// hand: the user sees it run, answers its questions, and the shell stays when it's done.
fn agent_action(d: &Daemon, id: &str, action: &str) -> anyhow::Result<String> {
    let kind = dino_core::KNOWN_AGENTS.iter().find(|k| k.id == id).ok_or_else(|| anyhow::anyhow!("unknown agent {id}"))?;
    let (command, label) = match action {
        "install" => (dino_core::discover::install_hint(id), format!("Install {}", kind.name)),
        "sign_in" => (dino_core::discover::setup(id).sign_in.unwrap_or_default(), format!("Sign in to {}", kind.name)),
        _ => anyhow::bail!("unknown action {action}"),
    };
    anyhow::ensure!(!command.is_empty(), "dino can't {} {}", action.replace('_', " "), kind.name);
    let session = spawn(d, Launch::new("shell", vec![], Some(home().display().to_string())))?;
    let s = d.sessions.lock().unwrap().iter().find(|s| s.id == session).cloned().ok_or_else(|| anyhow::anyhow!("the shell has closed"))?;
    *s.label.lock().unwrap() = Some(label);
    type_at_prompt(s, command.to_string());
    Ok(session)
}

/// Install sccache for the build cache, in a new shell where its command shows as it runs: never
/// without being asked.
fn install_sccache(d: &Daemon) -> anyhow::Result<String> {
    let session = spawn(d, Launch::new("shell", vec![], Some(home().display().to_string())))?;
    let s = d.sessions.lock().unwrap().iter().find(|s| s.id == session).cloned().ok_or_else(|| anyhow::anyhow!("the shell has closed"))?;
    *s.label.lock().unwrap() = Some("Install sccache".into());
    type_at_prompt(s, dino_core::build_cache::install_command().to_string());
    Ok(session)
}

/// Interrupt the agent's turn with its own key, as if pressed in its pane: the agent stops what it
/// does (a tool call included) and waits for you, and the session goes on. A shell's agent typed
/// there is interrupted the same way; a plain shell has no turn to interrupt.
fn interrupt(d: &Daemon, s: &Session) -> anyhow::Result<()> {
    let id = s.agent_now();
    anyhow::ensure!(id != "shell", "no agent is running in this shell");
    let a = agent(&id).ok_or_else(|| anyhow::anyhow!("dino can't interrupt {id}"))?;
    let keys = a.interrupt_keys();
    // Ctrl+C at its prompt would quit it: only mid-turn.
    if keys == b"\x03" && matches!(stats(d, s).activity, None | Some(Activity::Done)) {
        return Ok(());
    }
    s.pane.write(keys.to_vec());
    // What it was doing in an app or the browser is over: the banner goes once it's quiet.
    d.proxy.stats.tools_done(&s.id);
    Ok(())
}

/// Type `line` at a new shell's prompt and press Return, as if by hand: once the shell has drawn
/// its prompt, so the line lands there and not in its startup.
fn type_at_prompt(s: Arc<Session>, line: String) {
    std::thread::spawn(move || {
        let started = Instant::now();
        while s.pane.text(0).trim().is_empty() && started.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        type_line(&s, &line);
    });
}

/// Settings → tmux's "New tabs open in tmux": `tmux new -A -s <name>` typed at the new shell's
/// prompt, as if by hand, so leaving tmux leaves the shell. Not when the shell's own startup
/// already went into tmux. Then watched until the client is in: when its server doesn't answer
/// (stopped, stuck in its config), the client is stopped and the tab says it's a plain shell.
fn tmux_tab(s: Arc<Session>, name: String) {
    std::thread::spawn(move || {
        let shell = s.pane.pid();
        let at_prompt = || s.pane.foreground().is_none_or(|fg| Some(fg) == shell);
        let started = Instant::now();
        while (s.pane.text(0).trim().is_empty() || !at_prompt()) && started.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        // Already a tmux client: started by the shell's startup, or the shell itself (`exec tmux`).
        if s.pane.is_exited() || s.pane.foreground().is_some_and(tmux::is_tmux_process) {
            return;
        }
        type_line(&s, &format!("tmux new -A -s {name}"));
        // Until the client is attached, back at the prompt, or given up on.
        let typed = Instant::now();
        let mut client = None;
        while typed.elapsed() < std::time::Duration::from_secs(10) && !s.pane.is_exited() {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let Some(fg) = s.pane.foreground().filter(|fg| Some(*fg) != shell) else {
                // Not started yet (the line still being typed), or tmux has exited, having said why.
                if typed.elapsed() > std::time::Duration::from_secs(3) {
                    return;
                }
                continue;
            };
            // Its server's socket shows up once the server is running.
            if client.as_ref().is_none_or(|(pid, _)| *pid != fg) {
                client = tmux::client(fg).map(|c| (fg, c));
            }
            let Some((_, (bin, socket))) = &client else { continue };
            match tmux::ask(bin, socket, &["list-clients", "-F", "#{client_pid}"]) {
                Some(out) if out.lines().any(|l| l.trim() == fg.to_string()) => return,
                Some(_) => {}
                None if tmux::stuck(socket) => {
                    say_in(&s, "tmux isn't answering, so this is a plain shell (Settings → tmux)");
                    let _ = stop(fg, 1);
                    return;
                }
                None => {}
            }
        }
    });
}

/// A line from dino in session `s`'s terminal, as its output: `▲▲ dino  text`.
fn say_in(s: &Session, text: &str) {
    use std::os::unix::fs::OpenOptionsExt;
    let Some(tty) = s.pane.pid().and_then(tty_of) else { return };
    let note = format!("\r\n\x1b[38;2;117;179;64m▲▲ dino\x1b[0m  {text}\r\n");
    // Never as dinod's own controlling terminal.
    let file = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NOCTTY).open(&tty);
    let _ = file.and_then(|mut t| io::Write::write_all(&mut t, note.as_bytes()));
}

fn serve(d: &Arc<Daemon>, mut stream: UnixStream) -> io::Result<()> {
    let mut sent = None;
    loop {
        let (kind, payload) = ipc::read_frame(&mut stream)?;
        if kind != ipc::JSON {
            continue;
        }
        let req: Request = match serde_json::from_slice(&payload) {
            Ok(r) => r,
            Err(e) => {
                ipc::write_json(&mut stream, &Response::Error { message: format!("bad request: {e}") })?;
                continue;
            }
        };
        // What the sidebar's tree shows changes: the next ask reads git again instead of the cache.
        let reshapes = matches!(
            req,
            Request::New { .. }
                | Request::Fork { .. }
                | Request::Start { .. }
                | Request::Receiver { .. }
                | Request::Kill { .. }
                | Request::Close { .. }
                | Request::Reopen { .. }
                | Request::RemoveWorktree { .. }
                | Request::CleanWorktree { .. }
                | Request::Archive { .. }
                | Request::Unarchive { .. }
                | Request::Delete { dry_run: false, .. }
                | Request::RemoveStored { .. }
                | Request::FreeUpSpace
        );
        // Nothing a client shows changes with these: no client looks again because of them. The app
        // asks most of them every few seconds (the sidebar's tree, automations, agents in other
        // terminals, settings, a hover card's cost, the build cache's stats while Settings shows them).
        let reads_state = matches!(
            req,
            Request::State
                | Request::StateChange { .. }
                | Request::OutputRate { .. }
                | Request::SessionCost { .. }
                | Request::BuildCache
                | Request::BuildCacheEnsure
                | Request::Tree { .. }
                | Request::Found { .. }
                | Request::Launchers
                | Request::ScheduleList
                | Request::Archived
                | Request::Settings
                | Request::PutFile { .. }
        );
        // Until it's answered: asked again by a client whose answer never came, it'd go twice.
        let gives = matches!(req, Request::Message { .. } | Request::UserMessage { .. } | Request::SendInput { .. });
        let _giving = gives.then(|| handover::GIVING.read().unwrap());
        let resp = match req {
            Request::State => state(d),
            Request::StateChange { seen } => state_change(d, seen, &mut sent),
            Request::OutputRate { seen, seen_input } => {
                let (tokens_per_second, input_tokens_per_second) = d.proxy.stats.rate.changed(seen, seen_input, std::time::Duration::from_secs(60));
                Response::OutputRate { tokens_per_second, input_tokens_per_second }
            }
            Request::Launchers => Response::Launchers { launchers: d.offered() },
            Request::AllLaunchers => Response::Launchers { launchers: d.all_launchers() },
            Request::AgentSetup => Response::AgentSetup { agents: agent_setup(d) },
            Request::AgentAction { id, action } => match agent_action(d, &id, &action) {
                Ok(id) => {
                    save(d);
                    Response::Created { id, given: false }
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ComputerUse => Response::ComputerUse { info: computer_use::info() },
            Request::ComputerUseInstall => match computer_use::install() {
                Ok(()) => Response::ComputerUse { info: computer_use::info() },
                Err(e) => Response::Error { message: format!("{e:#}") },
            },
            Request::ComputerUsePermissions => match computer_use::permissions() {
                Ok(()) => Response::ComputerUse { info: computer_use::info() },
                Err(e) => Response::Error { message: format!("{e:#}") },
            },
            Request::ComputerUseAgent { agent, on } => match computer_use::set(&agent, on) {
                Ok(()) => Response::ComputerUse { info: computer_use::info() },
                Err(e) => Response::Error { message: format!("{e:#}") },
            },
            Request::BuildCache => Response::BuildCache { info: build_cache::info() },
            Request::BuildCacheEnsure => {
                build_cache::heal();
                Response::Ok
            }
            Request::BuildCacheInstall => match install_sccache(d) {
                Ok(id) => {
                    save(d);
                    Response::Created { id, given: false }
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::Settings => {
                let managed = dino_core::settings::Managed::load();
                Response::Settings { settings: Settings::load(), locked: managed.locked_paths(), locked_from: managed.locked_from(), ssh_config_hosts: ssh::config_hosts(), error: Settings::error() }
            }
            Request::SetSettings { settings } => match codex_accounts::with_chosen(claude_accounts::with_chosen(settings)).save() {
                Ok(()) => {
                    d.proxy.set_budget(Settings::load().policies.session_token_budget);
                    fallbacks::sync(d);
                    free_models_changed(d);
                    schedule::keep_awake(d);
                    sync_all_shell_agents(d);
                    sync::kick();
                    // Computer use turned on or off: added to agents, or what dino added goes.
                    std::thread::spawn(computer_use::reconcile);
                    std::thread::spawn(build_cache::reconcile);
                    Response::Ok
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ClaudeToken { action, value } => match subtoken::serve(d, &action, value) {
                Ok(token) => Response::ClaudeToken { token },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ClaudeAccounts { action, value, account, order } => match claude_accounts::serve(d, &action, value, account, order) {
                Ok(accounts) => Response::ClaudeAccounts { accounts },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::Accounts { provider, action, value, account, order } => match match provider.as_str() {
                "claude" => claude_accounts::serve(d, &action, value, account, order),
                "codex" => codex_accounts::serve(d, &action, value, account, order),
                _ => Err(anyhow::anyhow!("dino keeps no accounts for {provider}")),
            } {
                Ok(accounts) => Response::Accounts { provider, accounts },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::Power { action } => match lid::serve(d, &action) {
                Ok(power) => Response::Power { power },
                Err(message) => Response::Error { message },
            },
            Request::Sync { action, value } => {
                let done = match action.as_str() {
                    "status" => {
                        sync::looking();
                        Ok(None)
                    }
                    "login" => sync::login(value).map(Some),
                    "login_device" => sync::login_device(value).map(|()| None),
                    "login_email" => sync::login_email(value.as_deref().unwrap_or("")).map(|()| None),
                    "cancel_login" => {
                        sync::cancel_login();
                        Ok(None)
                    }
                    "resolve" => sync::resolve(value.as_deref().unwrap_or("")).map(|()| None),
                    "now" => {
                        sync::now();
                        Ok(None)
                    }
                    "undo" => sync::undo().map(|()| None),
                    "logout" => {
                        sync::logout();
                        Ok(None)
                    }
                    other => Err(anyhow::anyhow!("no sync action {other}")),
                };
                match done {
                    Ok(Some(url)) => Response::Connect { url },
                    Ok(None) => Response::Sync { status: sync::status() },
                    Err(e) => Response::Error { message: e.to_string() },
                }
            }
            Request::ScheduleList => Response::Schedule { tasks: schedule::list(d) },
            Request::SchedulePut { task } => match schedule::put(d, task) {
                Ok(_) => Response::Schedule { tasks: schedule::list(d) },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ScheduleDelete { id } => match schedule::delete(d, &id) {
                Ok(()) => Response::Schedule { tasks: schedule::list(d) },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ScheduleRun { id } => match schedule::run_now(d, &id) {
                Ok(id) => Response::Created { id, given: false },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ScheduleTick { now } => {
                schedule::tick(d, now.unwrap_or_else(now_secs));
                Response::Schedule { tasks: schedule::list(d) }
            }
            Request::Keys => Response::Keys { keys: settings::key_status() },
            Request::SetKey { name, value } => match settings::set_key(&name, value.as_deref()) {
                Ok(()) => {
                    keys_changed(d);
                    sync::kick();
                    Response::Ok
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ConnectProvider { provider } if provider == "openrouter" => {
                let d = d.clone();
                match providers::connect_openrouter(move |key| {
                    settings::set_key(providers::OPENROUTER_KEY, Some(&key))?;
                    keys_changed(&d);
                    Ok(())
                }) {
                    Ok(url) => Response::Connect { url },
                    Err(e) => Response::Error { message: e.to_string() },
                }
            }
            Request::DisconnectProvider { provider } if provider == "openrouter" => match settings::set_key(providers::OPENROUTER_KEY, None) {
                Ok(()) => {
                    providers::forget("openrouter");
                    keys_changed(d);
                    Response::Ok
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ConnectProvider { provider } if provider == "chatgpt" => {
                let d = d.clone();
                match chatgpt::connect(chatgpt::Endpoints::default(), move |t| save_chatgpt(&d, &t)) {
                    Ok(url) => Response::Connect { url },
                    Err(e) => Response::Error { message: e.to_string() },
                }
            }
            Request::DisconnectProvider { provider } if provider == "chatgpt" => match chatgpt::SIGNED_IN.iter().try_for_each(|k| settings::set_key(k, None)) {
                Ok(()) => {
                    providers::forget("chatgpt");
                    keys_changed(d);
                    Response::Ok
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ConnectPlan { plan, key, base } => match providers::connect_plan(&plan, &key, base.as_deref(), settings::set_key) {
                Ok(()) => {
                    keys_changed(d);
                    Response::Ok
                }
                Err(message) => Response::Error { message },
            },
            Request::DisconnectProvider { provider } if provider.starts_with(dino_core::plans::PREFIX) => match providers::disconnect_plan(&provider, settings::set_key) {
                Ok(()) => {
                    keys_changed(d);
                    Response::Ok
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ConnectProvider { provider } if provider.starts_with(dino_core::plans::PREFIX) => {
                Response::Error { message: "connect a coding plan with its API key: paste it in Settings → Models & Providers, or run `dino login <plan>`".into() }
            }
            Request::ConnectProvider { provider } | Request::DisconnectProvider { provider } => Response::Error { message: format!("{provider} doesn't need signing in: dino finds it on your Mac") },
            Request::Providers => {
                let mut list = providers::list();
                // A plan's last refusal (key, balance, limit), as the proxy saw it.
                for p in list.iter_mut().filter(|p| p.connected) {
                    if let Some(e) = p.id.strip_prefix(dino_core::plans::PREFIX).and_then(|id| d.proxy.stats.plan_error(id)) {
                        p.error = Some(e);
                    }
                }
                Response::Providers { providers: list }
            }
            Request::Models { provider } => {
                let (models, loading, error) = providers::rows(&provider);
                Response::Models { provider, models, loading, error }
            }
            // A folder chosen that isn't one here (typed in a window on another Mac, say) is said as
            // such; any other starts in your home folder (a shell's folder since removed).
            Request::New { cwd: Some(cwd), host: None, chosen: true, .. } if !Path::new(&cwd).is_dir() => Response::Error { message: format!("There's no folder at {cwd}") },
            Request::New { launcher, args, cwd, cols, rows, worktree, controls, host, prompt, by, run_in, route, reveal, tmux, stay, chosen: _ } => {
                // A shell's "prompt" is a line typed at its prompt (a script opened with dino, a
                // man page), not an argument; a tmux session to attach to takes its place.
                let shell = launcher == "shell";
                let tmux = tmux.filter(|t| shell && host.is_none() && dino_core::settings::Tmux::valid_name(t));
                let (prompt, line) = if shell { (None, prompt.filter(|_| tmux.is_none())) } else { (prompt, None) };
                let launch =
                    Launch { cols, rows, controls, host, prompt, agents: by.iter().chain(&run_in).any(|id| peers::has_agent(d, id)), started_by: by, route, stay, ..Launch::new(&launcher, args, cwd) };
                match if worktree { spawn_in_worktree(d, launch) } else { spawn_or_give(d, launch) } {
                    Ok((id, given)) => {
                        let s = d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned();
                        if let Some(s) = s {
                            if reveal {
                                let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_millis() as u64);
                                s.revealed.store(ms, Ordering::Relaxed);
                            }
                            if let Some(line) = line {
                                type_at_prompt(s, line);
                            } else if let Some(name) = tmux {
                                tmux_tab(s, name);
                            }
                        }
                        save(d);
                        Response::Created { id, given }
                    }
                    Err(e) => Response::Error { message: e.to_string() },
                }
            }
            Request::KeepTerminal { id, on } => match d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned() {
                Some(s) if s.agent_id == "shell" => {
                    let mark = keep_terminal_mark(&id);
                    let done = if on {
                        private_dir(&session_files(&id)).and_then(|_| write_private(&mark, b""))
                    } else {
                        std::fs::remove_file(&mark).or_else(|e| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
                    };
                    match done {
                        Ok(()) => {
                            sync_shell_agents(d, &s, &Settings::load());
                            Response::Ok
                        }
                        Err(e) => Response::Error { message: e.to_string() },
                    }
                }
                _ => Response::Error { message: format!("no shell {id}") },
            },
            Request::Kill { id } => {
                if kill(d, &id) {
                    save(d);
                    Response::Ok
                } else {
                    Response::Error { message: format!("no session {id}") }
                }
            }
            Request::Close { id, undo_ms } => {
                if close(d, &id, undo_ms) {
                    save(d);
                    Response::Ok
                } else {
                    Response::Error { message: format!("no session {id}") }
                }
            }
            Request::Reopen { id } => {
                if reopen(d, &id) {
                    save(d);
                    Response::Ok
                } else {
                    Response::Error { message: format!("{id} can't be reopened anymore") }
                }
            }
            Request::Attach { id, cols, rows, wait, scrollback } => {
                let session = loop {
                    match attachable(d, &id) {
                        // Restarting: wait for the one taking its place.
                        Some(s) if s.replaced.load(Ordering::Relaxed) => {}
                        // Ended: wait for it to be resumed, from this client or any other.
                        Some(s) if wait && s.pane.is_exited() => {}
                        other => break other,
                    }
                    if client_gone(&stream) {
                        return Ok(());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                };
                return match session {
                    Some(s) => attach(d, &s, stream, cols, rows, scrollback),
                    None => ipc::write_json(&mut stream, &Response::Error { message: format!("no session {id}") }),
                };
            }
            Request::StopServer { id, task } => {
                let s = d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned();
                match s.map(|s| servers::stop(d, &s, &task)) {
                    Some(Ok(())) => Response::Ok,
                    Some(Err(e)) => Response::Error { message: e.to_string() },
                    None => Response::Error { message: format!("no session {id}") },
                }
            }
            Request::Fork { id, name, worktree, prompt } => match fork::fork(d, &id, name, worktree, prompt) {
                Ok(id) => Response::Created { id, given: false },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::StopLeftovers { pids } => {
                let picked: Vec<(ipc::Leftover, u64)> = {
                    let mut left = d.leftovers.lock().unwrap();
                    let (go, stay) = left.drain(..).partition(|(l, _)| pids.is_empty() || pids.contains(&l.pid));
                    *left = stay;
                    go
                };
                for (l, started) in picked {
                    procs::stop_leftover(&d.home, l.pid, started);
                }
                Response::Ok
            }
            Request::Resume { id } => match resume(d, &id) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::Found { cloud, running_only, limit, query, hidden, said } => {
                let query = query.as_deref().unwrap_or("");
                match if said { history_said(d, query) } else { Some(HashMap::new()) } {
                    Some(said) => {
                        let (sessions, more, hidden) = discover(d, cloud, running_only, limit, query, hidden, &said);
                        Response::Found { sessions, more, hidden, said }
                    }
                    None => Response::Error { message: "A newer search took this one's place.".into() },
                }
            }
            Request::Hide { session, hidden } => match hidden::set(&d.home, &session, hidden) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::TmuxShow { socket, pane } => {
                let tty = tmux::show(&socket, &pane);
                // The dino tab whose shell runs that client, to bring it forward too.
                let session = tty
                    .as_ref()
                    .and_then(|tty| d.sessions.lock().unwrap().iter().find(|s| s.inside.lock().unwrap().tmux.as_ref().and_then(|t| t.1.as_ref()).is_some_and(|v| &v.tty == tty)).map(|s| s.id.clone()));
                Response::TmuxShown { tty, session }
            }
            Request::TmuxScreen { socket, pane } => match tmux::screen(&socket, &pane) {
                Some(text) => Response::Text { text },
                None => Response::Error { message: "that tmux pane is gone".into() },
            },
            Request::Stats { range } => match stats::report(d, range) {
                Ok(report) => Response::Stats { report: Box::new(report) },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::StatsClear => match stats::clear(d) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::Conversation { agent, session_id, before } => match dino_core::history::conversation(&agent, &session_id, before) {
                Some(page) => Response::Conversation { page },
                None => Response::Error { message: "no transcript for that session on this Mac".into() },
            },
            Request::ContinueHere { id } => match local_session(d, &id).and_then(|s| continue_here(d, &s)) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::Adopt { session, cwd } => match adopt(d, session, cwd) {
                Ok(id) => {
                    save(d);
                    Response::Created { id, given: false }
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::Tree { folders, known } => {
                let (repos, version) = cached_tree(d, folders);
                if known.as_ref() == Some(&version) {
                    Response::Tree { repos: Vec::new(), version: Some(version), same: true }
                } else {
                    Response::Tree { repos: (*repos).clone(), version: Some(version), same: false }
                }
            }
            Request::Changes { id } => changes(d, &id).unwrap_or_else(|e| Response::Error { message: e.to_string() }),
            // Each connection has its own thread, so a review blocks only the one asking.
            Request::Review { id } => match review(d, &id) {
                Ok(findings) => Response::Review { findings },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::Start { launcher, cwd, prompt, worktree, by } => match peers::start(d, &launcher, cwd, prompt, worktree, by) {
                Ok(id) => Response::Created { id, given: false },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ReadSession { id, lines } => match peers::read(d, &id, lines) {
                Ok(text) => Response::Text { text },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ReadSubagent { session, agent, worktree } => {
                let found = match (&session, &agent, &worktree) {
                    (Some(session), Some(agent), _) => read_subagent(d, session, agent),
                    (_, _, Some(worktree)) => subagent_of_worktree(d, worktree),
                    _ => None,
                };
                match found {
                    Some(subagent) => Response::Subagent { subagent },
                    None => Response::Error { message: "dino can't find that subagent".into() },
                }
            }
            Request::Message { id, text, by } => peers::message_request(d, &id, &text, by),
            Request::UserMessage { id, text, from } => peers::queued_result(peers::user_message(d, &id, &text, from)),
            Request::Receiver { new } => match peers::receiver(d, new) {
                Ok(id) => Response::Created { id, given: false },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::ReceiverOff => {
                peers::receiver_off(d);
                Response::Ok
            }
            Request::WhatsApp { on } => match whatsapp::status(on) {
                Ok(text) => Response::Text { text },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::CancelQueued { id } => {
                let (count, upto) = peers::cancel(d, &id);
                Response::Cancelled { count, upto }
            }
            Request::Answered { id, n, part } => {
                peers::answered(d, &id, n, part);
                Response::Ok
            }
            Request::Ask { id, question } => match peers::ask(d, &id, &question) {
                Ok(text) => Response::Text { text },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::AskCancel { id } => {
                dino_core::review::cancel(&peers::ask_key(&id));
                Response::Ok
            }
            Request::ReviewCancel { id } => {
                dino_core::review::cancel(&id);
                Response::Ok
            }
            Request::SendInput { id, text, submit } => {
                let session = d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned();
                match session {
                    Some(s) if !s.pane.is_exited() => match send_input(&s, &text, submit) {
                        Ok(()) => Response::Ok,
                        Err(e) => Response::Error { message: e.to_string() },
                    },
                    Some(_) => Response::Error { message: format!("{id} has exited") },
                    None => Response::Error { message: format!("no session {id}") },
                }
            }
            Request::PutFile { name, data } => {
                let stored = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data).map_err(io::Error::other).and_then(|d| pasted::store(&name, &d));
                match stored {
                    Ok(path) => Response::Stored { path: path.display().to_string() },
                    Err(e) => Response::Error { message: format!("couldn't keep {name}: {e}") },
                }
            }
            Request::SendKeys { id, text } => match d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned() {
                Some(s) if s.pane.is_exited() => Response::Error { message: format!("{id} has exited") },
                // In line mode its terminal prints them (`^[[105;9u`) for what runs to read as text:
                // a command, or the shell itself before its next prompt (old bash asking for a #
                // line). A line editor reads keys (a shell's, or one behind a tmux client or ssh).
                Some(s) if !s.pane.reads_keys() => Response::Error { message: format!("{id} isn't at a prompt") },
                Some(s) => {
                    peers::keys(d, &s, text.as_bytes());
                    s.pane.write(text.into_bytes());
                    Response::Ok
                }
                None => Response::Error { message: format!("no session {id}") },
            },
            Request::Interrupt { id } => match d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned() {
                Some(s) if !s.pane.is_exited() => match interrupt(d, &s) {
                    Ok(()) => Response::Ok,
                    Err(e) => Response::Error { message: e.to_string() },
                },
                Some(_) => Response::Error { message: format!("{id} has exited") },
                None => Response::Error { message: format!("no session {id}") },
            },
            Request::Foreground { id } => match d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned() {
                Some(s) => Response::Foreground { foreground: foreground_now(&s) },
                None => Response::Error { message: format!("no session {id}") },
            },
            Request::ShellOutput { id } => match d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned() {
                Some(s) => Response::ShellOutput { output: s.pane.shared.last_output.lock().unwrap().clone(), exit: *s.pane.shared.last_exit.lock().unwrap() },
                None => Response::Error { message: format!("no session {id}") },
            },
            Request::SessionCost { id } => match d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned() {
                Some(s) if s.host.is_some() => Response::Error { message: format!("{id} runs on {}, so dino can't measure it from this Mac", s.host.as_deref().unwrap_or_default()) },
                Some(s) => match d.costs.measure(&d.home, &id, s.pane.pid().filter(|_| !s.pane.is_exited())) {
                    Some(cost) => Response::SessionCost { cost },
                    None => Response::Error { message: format!("{id} has exited") },
                },
                None => Response::Error { message: format!("no session {id}") },
            },
            Request::PrDraft { id } => match pr_session(d, &id) {
                Ok(s) => {
                    let came_from = session_worktree(d, &s.cwd).and_then(|w| pr::branch(&w.checkout));
                    Response::PrDraft { draft: pr::draft(&s.cwd, came_from.as_deref(), s.pane.title().as_deref()) }
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::PrCreate { id, title, body, base, draft } => match pr_session(d, &id).and_then(|s| pr::create(&s.cwd, &title, &body, &base, draft)) {
                Ok(pr) => {
                    d.prs.lock().unwrap().insert(id, pr.clone());
                    refresh_prs_soon(d);
                    Response::Pr { pr }
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::PrFix { id } => match pr_fix(d, &id) {
                Ok(()) => {
                    refresh_prs_soon(d);
                    Response::Ok
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::PrMerge { id } => {
                let result = pr_session(d, &id).and_then(|s| {
                    let branch = pr::branch(&s.cwd).ok_or_else(|| anyhow::anyhow!("Not on a branch"))?;
                    pr::merge(&s.cwd, &branch, None)
                });
                match result {
                    Ok(pr) => {
                        pr_done(d, &id, &pr);
                        refresh_prs_soon(d);
                        Response::Pr { pr }
                    }
                    Err(e) => Response::Error { message: e.to_string() },
                }
            }
            Request::PrAuto { id, fix, merge } => match pr_session(d, &id) {
                Ok(s) => {
                    {
                        let mut a = s.auto.lock().unwrap();
                        if let Some(on) = fix {
                            // Turned on again: three more tries.
                            if on && !a.pr.fix {
                                a.pr.fixes = 0;
                            }
                            a.pr.fix = on;
                        }
                        if let Some(on) = merge {
                            if on && !a.pr.merge {
                                a.merge_failed = None;
                            }
                            a.pr.merge = on;
                        }
                        a.pr.note = None;
                    }
                    save(d);
                    // Act on the PR as it is now, not in half a minute.
                    refresh_prs_soon(d);
                    Response::Ok
                }
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::PreviewConfigs { id } => match session_cwd(d, &id) {
                Ok(cwd) => match dino_core::preview::configs(&cwd) {
                    Ok(configs) => Response::PreviewConfigs { configs, error: None },
                    Err(e) => Response::PreviewConfigs { configs: vec![], error: Some(e.to_string()) },
                },
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::PreviewStart { id, name, approved } => match preview_start(d, &id, &name, approved.as_ref()) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::PreviewStop { id, name } => {
                if let Some(s) = d.previews.lock().unwrap().iter().find(|s| s.session == id && s.config.name == name) {
                    s.stop();
                }
                Response::Ok
            }
            Request::PreviewLog { id, name } => match d.previews.lock().unwrap().iter().find(|s| s.session == id && s.config.name == name) {
                Some(s) => Response::PreviewLog { text: s.log() },
                None => Response::Error { message: format!("{name} hasn't been started") },
            },
            Request::RemoveWorktree { path, apply } => match remove_worktree(d, &path, apply) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error { message: e.to_string() },
            },
            Request::CleanWorktree { path, force } => match lifecycle::clean_up(d, &path, force) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error { message: format!("Couldn't clean up {path}: {e}") },
            },
            req @ (Request::Rename { .. }
            | Request::Pin { .. }
            | Request::Archive { .. }
            | Request::Archived
            | Request::Unarchive { .. }
            | Request::DeleteArchived { .. }
            | Request::Delete { .. }
            | Request::Storage
            | Request::RemoveStored { .. }
            | Request::FreeUpSpace) => lifecycle::serve(d, req),
            // Answered only when it couldn't: its end of the connection closes as it becomes that dino.
            Request::Handover { exe } => {
                let exe = exe.map(PathBuf::from).or_else(|| std::env::current_exe().ok()).unwrap_or_default();
                eprintln!("{} dinod asked by {} to become {}", stamp(), peer(&stream), exe.display());
                let ending = handover::ENDING.lock().unwrap();
                let e = handover::go(d, &exe);
                drop(ending);
                if handover::STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
                    Response::Stopping
                } else {
                    eprintln!("{} dinod goes on as it was: {e:#}", stamp());
                    Response::Error { message: format!("{e:#}") }
                }
            }
            Request::Shutdown => {
                eprintln!("{} dinod stopping: asked to by {}", stamp(), peer(&stream));
                handover::STOPPING.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ending = handover::ENDING.lock().unwrap();
                ipc::write_json(&mut stream, &Response::Ok)?;
                stop_all(d);
                std::process::exit(0);
            }
            Request::Version => Response::Version {
                dino: env!("CARGO_PKG_VERSION").into(),
                installed: update::installed(),
                launchd: LAUNCHD_LABEL.get().cloned(),
                build: BUILD.get().cloned().flatten(),
                exe: EXE.get().cloned().flatten(),
                handover: handover::hands_over(),
                took_over: handover::carried(),
            },
        };
        if reshapes {
            reshaped(d);
        }
        if !reads_state {
            *d.asked.0.lock().unwrap() += 1;
            d.asked.1.notify_all();
        }
        ipc::write_json(&mut stream, &resp)?;
    }
}

/// What to start. `restore` resumes a saved session; `prompt` is sent once, at the start.
#[derive(Default)]
struct Launch {
    launcher: String,
    args: Vec<String>,
    cwd: Option<String>,
    cols: u16,
    rows: u16,
    restore: Option<SavedSession>,
    name: Option<String>,
    prompt: Option<String>,
    /// For a new session; what's left open comes from Settings → Agents. A restored one keeps its own.
    controls: Controls,
    /// The scheduled task starting it, by name.
    scheduled: Option<String>,
    /// The session whose agent is starting it, by id.
    started_by: Option<String>,
    /// An agent asks for it: its prompt is another agent's message, not the user's.
    agents: bool,
    /// Over SSH, on this host; a restored session keeps its own.
    host: Option<String>,
    /// On a provider's model instead of the agent's own account; a restored session keeps its own.
    route: Option<ProviderRoute>,
    /// Start this agent even while it's at its limit, not the one its fallback names.
    stay: bool,
    /// It's WhatsApp's receiver (see `peers::receiver`): registered as its id is chosen, so it's
    /// wired as one from the start.
    receiver: bool,
    /// What its agent did that has it start again ("was killed by signal 15 at 16:34; resumed"):
    /// said in its terminal, and on its row (`SessionInfo::came_back`). Without, its terminal says
    /// dinod's restart.
    why: Option<String>,
}

impl Launch {
    fn new(launcher: &str, args: Vec<String>, cwd: Option<String>) -> Self {
        Self { launcher: launcher.into(), args, cwd, cols: 120, rows: 40, ..Default::default() }
    }

    /// To start a saved session again.
    fn of(s: SavedSession) -> Self {
        Self { restore: Some(s.clone()), ..Self::new(&s.launcher, s.args, Some(s.cwd)) }
    }
}

fn spawn(d: &Daemon, launch: Launch) -> anyhow::Result<String> {
    spawn_or_give(d, launch).map(|(id, _)| id)
}

/// The same, and whether it's a session that was there already (`Response::Created`).
fn spawn_or_give(d: &Daemon, launch: Launch) -> anyhow::Result<(String, bool)> {
    let Launch { launcher, mut args, cwd, cols, rows, restore, name, mut prompt, mut controls, scheduled, started_by, agents, host, route, stay, receiver, why } = launch;
    // A prompt typed among the agent's arguments (`dino new claude … "fix it"`) is given once, as
    // the session starts, and kept apart from them: a session resuming its conversation (dinod
    // restarted, unarchived, taken over) would otherwise be asked it again. One saved with it in
    // them, or found on a command line the user typed, loses it as it resumes.
    if let Some((rest, p)) = d.launcher(launcher.as_str()).and_then(|l| agent(&l.agent_id)).and_then(|a| a.launch_prompt(&args)) {
        if restore.is_none() && prompt.is_none() {
            prompt = Some(p);
            args = rest;
        } else if restore.is_some() {
            args = rest;
        }
    }
    if let Some(p) = prompt.as_deref().filter(|_| agents) {
        dino_core::agent::check_message(p)?;
    }
    // A new session told which conversation to go on with (`dino claude --resume <id>`) is that
    // conversation's. One dino has already is its session. A run that answers and exits (`-p`) is
    // one of its own only where nothing of dino's has it open: else its prompt goes there.
    let mut named = None;
    if restore.is_none()
        && host.is_none()
        && let Some(l) = d.launcher(launcher.as_str())
        && let Some((rest, c)) = names_a_conversation(&l.agent_id, &args)
    {
        let once = headless(&l.agent_id, &args, false, None);
        let open = |h: &Session| !h.pane.is_exited() || h.waits || killed::comes_back(d, h);
        if let Some(h) = holder(d, &c, true).filter(|h| !once || open(h)) {
            anyhow::ensure!(!once || prompt.is_some(), "{} has that conversation open, and there's no prompt here to give it", h.name);
            if !open(&h) {
                start_again(d, &h)?;
            }
            // As any message of the user's: not into what's half typed there, nor a question.
            if let Some(p) = prompt {
                let _giving = handover::GIVING.read().unwrap();
                peers::user_message(d, &h.id, &p, None)?;
            }
            return Ok((h.id.clone(), true));
        }
        if let Some(e) = runner::elsewhere(d, &l.agent_id, &c, "").filter(|e| once || e.session.is_none()) {
            anyhow::bail!("that conversation runs {}", e.place);
        }
        args = rest;
        named = Some(c);
    }
    // The prompt goes on the agent's command line, here or over SSH: it mustn't pass for a flag.
    if let Some(p) = &prompt {
        dino_core::agent::check_prompt(p)?;
    }
    let host = restore.as_ref().map_or(host, |r| r.host.clone());
    let launcher = launcher.as_str();
    // Sessions already running come back even if the policies changed since; new ones must be allowed.
    let mut l = match restore {
        Some(_) => d.launcher(launcher).ok_or_else(|| anyhow::anyhow!("unknown agent {launcher}"))?,
        None => d.allowed_launcher(launcher)?,
    };
    let settings = Settings::load();
    // The agent is at its limit: a new session on its own account starts with the agent its
    // fallback names (Settings → Agents), unless asked to stay. Its arguments were the other
    // agent's; its mode carries over.
    let mut instead_of = restore.as_ref().and_then(|r| r.instead_of.clone());
    if restore.is_none()
        && host.is_none()
        && route.is_none()
        && !stay
        && let Some((other, switch, why)) = fallbacks::instead(d, &settings, &l.agent_id)
    {
        eprintln!("{} dinod: {} is at its limit ({}): starting {} instead", stamp(), l.label, why.name, other.label);
        l = other;
        args.clear();
        controls = Controls { model: switch.model, effort: None, ..controls };
        instead_of = Some(why);
    }
    // Control flags typed into the args count as the session's controls, and give way to one
    // chosen later: a session started with --dangerously-skip-permissions is in bypass.
    let in_args = controls::from_args(&l.agent_id, &args);
    let controls = match &restore {
        Some(r) => r.controls.or(&in_args),
        None => {
            let controls = controls.or(&in_args);
            check_bypass(&controls, &settings)?;
            // A default saved while bypass was allowed falls back to the agent's own mode.
            let mut defaults = settings.agent_defaults(&l.agent_id);
            if check_bypass(&defaults, &settings).is_err() {
                defaults.mode = None;
            }
            // One started by another agent (`dino mcp`) never gets bypass from the user's
            // defaults: what the user chose for sessions they start isn't a choice for those an
            // agent starts. It runs in the agent's own mode, unless the request names one.
            if started_by.is_some() && defaults.mode.as_deref() == Some("bypass") {
                defaults.mode = None;
            }
            // On a provider's model, the agent's own default model and effort don't apply.
            if route.is_some() {
                defaults.model = None;
                defaults.effort = None;
            }
            controls.or(&defaults)
        }
    };
    let args = controls::without(&l.agent_id, &args, &controls);
    let route = match &restore {
        Some(r) => r.route.clone(),
        None => route.map(|r| provider_route(&l, r)).transpose()?,
    };
    anyhow::ensure!(route.is_none() || host.is_none(), "a provider's model runs through dino on this Mac; start the session here instead");
    let id = match &restore {
        Some(r) => r.id.clone(),
        None => d.next_id.fetch_add(1, Ordering::Relaxed).to_string(),
    };
    if receiver {
        peers::set_receiver(d, Some(&id));
    }
    let mut agent_session = restore.as_ref().and_then(|r| r.agent_session.clone()).or_else(|| named.clone());
    // Its record stays while it starts on it, though the session ended there before.
    let starting = agent_session.clone().map(|c| Starting::new(d, c));
    // Resuming its conversation, an agent may keep some of it as it was (CodeWhale its model):
    // the session shows what will run, not what was asked.
    let controls = match (&restore, agent(&l.agent_id), agent_session.as_deref()) {
        (Some(_), Some(a), Some(conversation)) => a.resumed(conversation, controls),
        _ => controls,
    };
    // Ended before dinod stopped: it comes back as it was, not running, until resumed.
    let ended = restore.as_ref().filter(|r| r.ended);
    // Its program still running, handed over by the dinod before this one (see `handover`): its
    // terminal is taken over as it is, and nothing is started.
    let handed = restore.as_ref().filter(|r| !r.ended).and_then(|r| handover::take(&r.id));
    // One conversation, one agent: with another process on it, this one's isn't started. It comes
    // up as one that ended does, and starts once that one has (see `runner`).
    let elsewhere = match &agent_session {
        Some(c) if named.is_none() && ended.is_none() && handed.is_none() && host.is_none() => runner::elsewhere(d, &l.agent_id, c, &id),
        _ => None,
    };
    let waits = elsewhere.is_some();
    let idle = ended.or(restore.as_ref().filter(|_| waits));
    // Something typed into it and not sent, as the dinod before saw.
    let draft = handed.as_ref().is_some_and(|(t, ..)| t.draft);
    // Not started here, but its conversation is still read: where its Claude keeps it.
    if let Some(r) = restore.as_ref().filter(|_| host.is_none() && (idle.is_some() || handed.is_some())) {
        session_claude_config(&repo_env(&settings, Path::new(&r.cwd)), &r.account);
    }
    // An agent that takes no first message on its command line (Kimi Code, Amp) gets it typed in,
    // once it's ready for one.
    let typed_prompt = prompt.clone().filter(|p| idle.is_none() && prompt_args(&l.agent_id, p.clone()).is_empty());
    let (spec, cwd, server, reach) = match (&handed, &host) {
        (Some((t, ..)), _) => (None, t.cwd.clone(), t.server.clone(), t.reach.clone()),
        _ if idle.is_some() => (None, PathBuf::from(idle.map(|r| r.cwd.clone()).unwrap_or_default()), None, vec![]),
        (_, Some(host)) => {
            let folder = cwd.filter(|c| !c.is_empty()).or_else(|| settings.ssh.get(host).map(|h| h.folder.clone())).filter(|f| !f.is_empty());
            let folder = folder.unwrap_or_else(|| "~".into());
            let restoring = restore.is_some();
            (Some(remote_spec(d, &settings, &l, host, &folder, &id, &mut agent_session, restoring, &controls, &args, prompt)?), PathBuf::from(folder), None, vec![])
        }
        (_, None) => {
            let (spec, cwd, server, reach) = local_spec(d, &settings, &l, cwd, &id, &mut agent_session, restore.as_ref(), &controls, &args, prompt, route.as_ref());
            (Some(spec), cwd, server, reach)
        }
    };

    let subscribers: Subscribers = Arc::default();
    let last_output: Arc<Mutex<Option<Instant>>> = Arc::default();
    let poked: Arc<Mutex<Option<Instant>>> = Arc::default();
    // A terminal handed over was written to until just now, for all this dinod knows: an agent
    // mid-turn in it hasn't gone quiet (see `stats`) for not having been seen yet.
    let last_write: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(handed.as_ref().map(|_| Instant::now())));
    let local_url: Arc<Mutex<Option<String>>> = Arc::default();
    let (subs, last, poke, write, url) = (subscribers.clone(), last_output.clone(), poked.clone(), last_write.clone(), local_url.clone());
    let mut tail = String::new();
    let tap = move |bytes: &[u8]| {
        if !bytes.is_empty() {
            *write.lock().unwrap() = Some(Instant::now());
        }
        // Echoes and redraws answer the user; they don't mean the agent is working.
        let echo = poke.lock().unwrap().is_some_and(|t| t.elapsed() < USER_ECHO);
        if !bytes.is_empty() && !echo {
            *last.lock().unwrap() = Some(Instant::now());
            // A dev server the agent started, or told the user about: the app offers a preview.
            // Only up to the last space, so an address split across two chunks is read whole, from
            // the next one with the unread tail in front.
            // Every address it looks for starts with "http": output without one (almost all of
            // it) only keeps its last word, in case an address starts there.
            let edge: Vec<u8> = tail.bytes().rev().take(3).collect::<Vec<_>>().into_iter().rev().chain(bytes.iter().take(3).copied()).collect();
            if tail.contains("http") || memchr::memmem::find(bytes, b"http").is_some() || memchr::memmem::find(&edge, b"http").is_some() {
                let text = format!("{tail}{}", preview::strip_ansi(&String::from_utf8_lossy(bytes)));
                let done = text.char_indices().rfind(|(_, c)| c.is_whitespace()).map_or(0, |(i, c)| i + c.len_utf8());
                if let Some(found) = dino_core::preview::find_local_url(&text[..done]) {
                    *url.lock().unwrap() = Some(found);
                }
                let rest = &text[done..];
                tail = if rest.len() > 256 { String::new() } else { rest.to_string() };
            } else {
                let from = bytes.len().saturating_sub(300);
                let last = bytes[from..].iter().rposition(|b| b.is_ascii_whitespace()).map_or(from, |i| from + i + 1);
                let word = preview::strip_ansi(&String::from_utf8_lossy(&bytes[last..]));
                // No space at all: the word goes on from the last chunk's.
                let whole = if last == 0 { format!("{tail}{word}") } else { word };
                tail = if (last == from && from > 0) || whole.len() > 256 { String::new() } else { whole };
            }
        }
        // An empty chunk means EOF; it's forwarded so clients learn the session ended.
        subs.lock().unwrap().retain(|(_, tx)| tx.send(bytes.to_vec()).is_ok());
    };
    let adopted = handed.is_some();
    // An agent of its shell's that has gone or is on its way back, and whether the prompt it was
    // to be typed at has been drawn: the dinod before saw that one.
    let (mut back, mut seen_prompt) = (None, false);
    let was = restore.as_ref().and_then(|r| r.was.clone().or_else(|| r.typed.clone()));
    let pane = match (handed, spec) {
        (Some((mut t, master, pane)), _) => {
            if let Some((b, seen)) = t.back.take() {
                (back, seen_prompt) = (Some(typed::Back { prompts: pane.shared.prompts.load(Ordering::Relaxed), ..b }), seen);
            }
            pane.adopt(master, t.pid, tap)?;
            pane
        }
        (None, Some(spec)) => {
            #[cfg(test)]
            tests::away_from_your_home(&spec.env);
            Pane::spawn(spec, cols.max(20), rows.max(5), tap)?
        }
        (None, None) if waits => Pane::ended(&last_screen(d, &id), cols.max(20), rows.max(5), None),
        (None, None) => Pane::ended(&load_screen(&d.home, &id), cols.max(20), rows.max(5), ended.and_then(|r| r.exit_code)),
    };
    // The prompts in it aren't the new shell's: how many there are.
    let mut shown = 0u64;
    // Resumed after dinod stopped or crashed: what its pane showed then, above the agent's resume.
    if restore.is_some()
        && !adopted
        && !pane.is_exited()
        && let Some(before) = std::fs::read(live_screens_dir(&d.home).join(&id)).ok().filter(|b| !b.is_empty())
    {
        let before = without_restart_marks(&before);
        shown = [b"\x1b]133;A", b"\x1b]133;N"].iter().map(|m| memchr::memmem::find_iter(&before, m).count() as u64).sum();
        pane.feed(&before);
        // Back on the normal screen (it may have been saved with a full-screen program up),
        // and a line between then and now.
        pane.feed(NEW_PROGRAM);
        pane.feed(&said_line(&why.as_ref().map_or(RESTARTED.into(), |w| format!("{} {w}", l.label))));
    }
    // A shell's `cd` shows at once rather than at the next look (the sidebar files it by folder).
    let asked = d.asked.clone();
    let _ = pane.shared.on_cwd.set(Box::new(move || {
        *asked.0.lock().unwrap() += 1;
        asked.1.notify_all();
    }));
    // So does a password prompt in a shell: the app turns on secure keyboard entry as the user
    // types. Agents read no passwords of their own, and their output isn't looked at for one.
    pane.shared.watch_password.store(l.agent_id == "shell" && host.is_none(), Ordering::Relaxed);
    let asked = d.asked.clone();
    let _ = pane.shared.on_password.set(Box::new(move || {
        *asked.0.lock().unwrap() += 1;
        asked.1.notify_all();
    }));

    let mut sessions = d.sessions.lock().unwrap();
    let name = match (&restore, name) {
        (Some(r), _) => r.name.clone(),
        (None, Some(name)) => name,
        (None, None) => {
            // The first free name: counting would repeat one once an earlier session is gone.
            let taken = |n: &str| sessions.iter().any(|s| s.name == n);
            std::iter::once(l.short.clone()).chain((2..).map(|n| format!("{}-{n}", l.short))).find(|n| !taken(n)).unwrap()
        }
    };
    sessions.push(Arc::new(Session {
        id: id.clone(),
        name,
        agent_id: l.agent_id.clone(),
        launcher: l.short.clone(),
        args,
        cwd,
        started_at: restore.as_ref().map_or_else(now_secs, |r| r.started_at),
        agent_session: Mutex::new(back.as_ref().filter(|b| b.ran.is_none()).and(was.as_ref()).and_then(|t| t.conversation.clone()).or(agent_session)),
        pane,
        subscribers,
        last_output,
        last_write,
        asked: Mutex::default(),
        poked,
        typed: Mutex::default(),
        local_url,
        attached: AtomicUsize::new(0),
        clients: Mutex::default(),
        auto: Mutex::new(restore.as_ref().map(|r| r.auto.clone()).unwrap_or_default()),
        controls,
        reach,
        mode_seen: Mutex::default(),
        replaced: AtomicBool::new(false),
        scheduled: restore.as_ref().map_or(scheduled, |r| r.scheduled.clone()),
        started_by: restore.as_ref().map_or(started_by, |r| r.started_by.clone()),
        messaged_by: Mutex::new(restore.as_ref().and_then(|r| r.messaged_by.clone())),
        label: Mutex::new(restore.as_ref().and_then(|r| r.label.clone())),
        pinned: AtomicBool::new(restore.as_ref().is_some_and(|r| r.pinned)),
        revealed: AtomicU64::new(0),
        host,
        rollout: Mutex::default(),
        log: Mutex::default(),
        server,
        inside: Mutex::default(),
        screen_saved: AtomicBool::new(false),
        live_saved: Mutex::default(),
        servers: Mutex::new(vec![]),
        route,
        instead_of,
        account: restore.as_ref().map(|r| r.account.clone()).unwrap_or_default(),
        forked_from: Mutex::new(restore.as_ref().and_then(|r| r.forked_from.clone())),
        fork_pending: AtomicBool::new(restore.as_ref().is_some_and(|r| r.fork_pending)),
        waits,
        since: Instant::now(),
        rested: AtomicU64::new(0),
        died: Mutex::default(),
        came_back: Mutex::new(why.map(|w| (w, Instant::now()))),
        was: Mutex::new(was),
        back: Mutex::new(back),
        elsewhere: Mutex::new(elsewhere),
        takes: AtomicBool::new(waits && restore.as_ref().is_some_and(|r| r.takes)),
        moving_to: Mutex::default(),
        looked_unused: AtomicBool::new(false),
        draft: Mutex::new(peers::Draft::carried(draft)),
    }));
    let session = sessions.last().cloned();
    drop(sessions);
    drop(starting);
    if let Some(s) = session {
        // A shell's agent typed there, running as it was saved: started there again.
        // (One handed over is still running there: found again as one typed there is.)
        let typed = restore.as_ref().and_then(|r| r.typed.clone()).filter(|_| !adopted && s.agent_id == "shell" && s.host.is_none() && !s.pane.is_exited());
        if restore.is_some() && !adopted {
            let conversation = typed.as_ref().and_then(|t| t.conversation.clone()).or_else(|| s.agent_session.lock().unwrap().clone());
            stats::seed(d, &s.id, None, s.started_at, conversation.as_deref());
        }
        fallbacks::set(d, &settings, &providers::list(), &s);
        sync_shell_agents(d, &s, &Settings::load());
        if let Some(t) = typed {
            typed::bring_back(d, &s, t, shown, None);
        }
        // Have another drawn.
        if seen_prompt {
            s.new_prompt();
        }
        if s.server.is_some() && !s.pane.is_exited() {
            agentserver::follow(d.proxy.stats.clone(), s);
        }
    }
    if let Some(p) = typed_prompt {
        schedule::type_when_ready(d, &id, &p);
    }
    Ok((id, false))
}

/// The variable a dino shell's integration reads for an agent's dino settings (`dino-agents.*`).
const SHELL_AGENT_ENV: &str = "DINO_CLAUDE_SETTINGS";

/// Claude's settings for agents typed into shell `id`: hooks that report to this shell's session.
fn shell_agent_settings(id: &str) -> PathBuf {
    session_files(id).join("claude-hooks.json")
}

/// The variable a dino shell's integration reads for the arguments a Codex typed there runs with
/// (`dino-agents.*`); the proxy's key is beside them, in `codex-key`.
const SHELL_CODEX_ENV: &str = "DINO_CODEX_ARGS";

/// The arguments a Codex typed into shell `id` runs with, one a line: dino's proxy, as a Codex
/// dino starts gets them (see `shell_codex`).
fn shell_codex_args(id: &str) -> PathBuf {
    session_files(id).join("codex-args")
}

/// What a Codex typed into shell `id` is run with to go through dino's proxy, as a Codex dino
/// starts is: the same arguments (`Agent::wiring`), and the proxy's key, which goes in its
/// environment. `None`, so it runs as it is: routing off, an OPENAI_BASE_URL of the user's, an
/// API-key login (which a Codex dino starts sends through dino's own API route; one typed keeps
/// going where it goes), or a provider of the user's own in Codex's config, which wins.
fn shell_codex(d: &Daemon, id: &str, settings: &Settings) -> Option<(Vec<String>, String)> {
    let (_, args) = dino_core::agent::agent("codex")?.wiring(settings.routing.proxy, &|p| d.proxy.header_base_url(id, p), None);
    let signed_in_with_chatgpt = args.iter().any(|a| a.contains(&format!("{}/codex", d.proxy.header_base_url(id, "chatgpt"))));
    (signed_in_with_chatgpt && !codex_provider_of_their_own()).then(|| (args, d.proxy.secret().to_string()))
}

/// The user's Codex config names a provider or a base URL of its own (at its top level).
fn codex_provider_of_their_own() -> bool {
    let config = std::fs::read_to_string(dino_core::models::codex_home().join("config.toml")).unwrap_or_default();
    config.lines().map(str::trim).take_while(|l| !l.starts_with('[')).any(|l| {
        ["model_provider", "openai_base_url", "chatgpt_base_url"]
            .iter()
            .any(|k| l.trim_start_matches(['"', '\'']).strip_prefix(k).is_some_and(|r| r.trim_start_matches(['"', '\'']).trim_start().starts_with('=')))
    })
}

/// "Keep as terminal" for shell `id`: agents typed there stay plain processes.
fn keep_terminal_mark(id: &str) -> PathBuf {
    session_files(id).join("keep-terminal")
}

fn keeps_terminal(id: &str) -> bool {
    keep_terminal_mark(id).exists()
}

/// Write or remove shell `s`'s agent settings, as the settings and its "Keep as terminal" say. The
/// hook URL carries the proxy's secret: the file is this user's alone. A Claude typed there reports
/// its context window too, as one dino starts does: through the user's own statusline, wrapped
/// (`statusline::shell_wrapper`) for the folder the shell is in; none when they have none there.
fn sync_shell_agents(d: &Daemon, s: &Session, settings: &Settings) {
    if s.agent_id != "shell" || s.host.is_some() {
        return;
    }
    let path = shell_agent_settings(&s.id);
    let here = shell_folder(s);
    SHELL_FOLDERS.lock().unwrap().get_or_insert_default().insert(s.id.clone(), here.clone());
    let codex_args = shell_codex_args(&s.id);
    if !typed::followed(settings, &s.id) {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&codex_args);
        let _ = std::fs::remove_file(session_files(&s.id).join("codex-key"));
        return;
    }
    // A Codex typed there: through the proxy, as one dino starts.
    match shell_codex(d, &s.id, settings) {
        Some((args, key)) => {
            let wrote = private_dir(&session_files(&s.id))
                .and_then(|_| write_private(&session_files(&s.id).join("codex-key"), key.as_bytes()))
                .and_then(|_| write_private(&codex_args, args.join("\n").as_bytes()));
            if let Err(e) = wrote {
                eprintln!("dinod: shell {}: couldn't write what a Codex typed there runs with ({e})", s.id);
            }
        }
        None => {
            let _ = std::fs::remove_file(&codex_args);
            let _ = std::fs::remove_file(session_files(&s.id).join("codex-key"));
        }
    }
    let config = session_claude_config(&repo_env(settings, &here), &s.account);
    let status_line = std::env::current_exe().ok().and_then(|dino| dino_core::statusline::shell_wrapper(&here, config.as_deref(), &dino, &path));
    let json = dino_core::claude_hook_settings(&d.proxy.base_url(&s.id, "hook"), status_line);
    if let Err(e) = private_dir(&session_files(&s.id)).and_then(|_| write_private(&path, json.as_bytes())) {
        eprintln!("dinod: shell {}: couldn't write its agent settings ({e})", s.id);
    }
}

/// The folder shell `s` is in: its prompt's, else the one it started in.
fn shell_folder(s: &Session) -> PathBuf {
    s.pane.shared.cwd.lock().unwrap().clone().map(PathBuf::from).unwrap_or_else(|| s.cwd.clone())
}

/// The folder each shell's agent settings were last written for, by session: a statusline can be a
/// project's own, so they're written again once the shell is in another (see `watch_shells`).
static SHELL_FOLDERS: Mutex<Option<HashMap<String, PathBuf>>> = Mutex::new(None);

/// Every shell's agent settings, after the settings changed.
fn sync_all_shell_agents(d: &Daemon) {
    let settings = Settings::load();
    for s in d.sessions.lock().unwrap().clone() {
        sync_shell_agents(d, &s, &settings);
    }
}

/// Session `id` on this Mac: the agent itself, wired to dino's proxy and hooks, in `cwd`; and
/// where it serves its own API, for an agent dino follows that way.
#[allow(clippy::too_many_arguments)]
fn local_spec(
    d: &Daemon,
    settings: &Settings,
    l: &LauncherInfo,
    cwd: Option<String>,
    id: &str,
    agent_session: &mut Option<String>,
    restore: Option<&SavedSession>,
    controls: &Controls,
    args: &[String],
    prompt: Option<String>,
    route: Option<&ProviderRoute>,
) -> (SpawnSpec, PathBuf, Option<agentserver::Address>, Vec<String>) {
    let cwd = cwd.map(PathBuf::from).or_else(|| std::env::current_dir().ok()).unwrap_or_default();
    // What it runs with besides dino's own wiring: the repo's environment, and the account an
    // agent started by hand keeps (see below).
    let repo = repo_env(settings, &cwd);
    let account = restore.map(|r| r.account.clone()).unwrap_or_default();
    let claude_config = session_claude_config(&repo, &account);
    // Claude reports its context window to its statusline; wrap the user's, if they have one.
    let adapter = agent(&l.agent_id);
    let status_line = std::env::current_exe().ok().filter(|_| adapter.is_some_and(|a| a.statusline())).and_then(|dino| dino_core::statusline::wrapper(&cwd, claude_config.as_deref(), &dino));
    // On a provider's model the agent's own API isn't routed (it isn't used): only its status
    // wiring, then the provider's, which wins. The proxy's URLs carry its secret, so they go in
    // the agent's environment or a private file; one that must have them on its command line gets
    // them without, and the secret in its environment (`keyed_urls`).
    let keyed = adapter.is_some_and(|a| a.keyed_urls());
    // Asked for the hooks' URL: the agent reports its own turns (see `Stats::reports_turns`).
    let hooked = std::cell::Cell::new(false);
    let base = |provider: &str| {
        hooked.set(hooked.get() || provider == "hook");
        if keyed { d.proxy.header_base_url(id, provider) } else { d.proxy.base_url(id, provider) }
    };
    // A conversation the agent's shared server has open is taken over there, as it ran: not routed
    // (see `Agent::in_shared_server`).
    let shared = agent_session.as_deref().zip(adapter).is_some_and(|(c, a)| a.in_shared_server(c));
    let (wiring_env, mut wired_args) = proxy_wiring(&l.agent_id, settings.routing.proxy && route.is_none() && !shared, &base, status_line);
    if hooked.get() {
        d.proxy.stats.reports_turns(id);
    }
    // The model picked since (the model control), over the one it started on.
    let model = route.map(|r| controls.model.clone().unwrap_or_else(|| r.model.clone()));
    let provider = route
        .zip(adapter)
        .zip(model.as_deref())
        .and_then(|((r, a), m)| a.provider_wiring_for(&base(&route_path(&r.provider)), r.format?, m, providers::model(&r.provider, m).as_ref()));
    // The repo's environment first: dino's own wiring must win, or metering and hooks break.
    let in_full = adapter.and_then(|a| a.in_full()).map(|(k, v)| (k.to_string(), v.to_string()));
    let mut env: HashMap<String, String> = in_full.into_iter().chain(repo).collect();
    env.extend(wiring_env);
    if let Some((penv, pargs)) = provider.clone() {
        env.extend(penv);
        wired_args.extend(pargs);
    }
    // One compiler cache for every session's builds, whatever worktree they're in; shells too, for
    // what's built by hand or by an agent typed there.
    if let Some((k, v)) = build_cache::session_env(settings, &env) {
        env.insert(k, v);
    }
    // Which session this is, for `dino mcp` run inside it (added to an agent's config by hand).
    env.insert("DINO_SESSION".into(), id.to_string());
    // And for dinod: what it runs, wherever it goes, stops with the session (see `procs`).
    env.insert(procs::TAG.into(), procs::tag(&d.home, id));
    // What draws it is Ghostty's engine: say so, so programs (tmux among them) use what it can do.
    // Over SSH, `ssh` falls back to xterm-256color (see the shell integration).
    if let Some(dir) = shell::terminfo() {
        env.insert("TERM".into(), "xterm-ghostty".into());
        env.insert("TERMINFO".into(), dir.display().to_string());
    }
    if keyed {
        env.insert(dino_core::agent::KEY_ENV.into(), d.proxy.secret().into());
    }
    // An agent dino follows through its own server serves on a port of dino's choosing, locked
    // with a password of its own; its password goes in its environment, never its command line.
    let server = adapter.filter(|a| a.status_source() == StatusSource::Server).and_then(|_| agentserver::address());
    if let (Some(a), Some(addr)) = (adapter, &server) {
        let (senv, sargs) = a.serve(addr.port, &addr.password);
        env.extend(senv);
        wired_args.extend(sargs);
    }
    // Where `dino statusline` reports, read from its environment rather than its command line.
    if wired_args.iter().any(|a| a.contains(r#""statusLine""#)) {
        env.insert(dino_core::statusline::HOOK_ENV.into(), d.proxy.base_url(id, "hook"));
    }
    // The Claude subscription token, for the real Claude Code only, in its env, never its argv;
    // after a sign-in check under way (a token just set) has said whether it needs it.
    if l.agent_id == "claude" && route.is_none() {
        subtoken::settled();
    }
    if let Some(t) = claude_token::for_launch(&l.agent_id, claude_token::Launch::Local, route.is_some(), settings, &dino_core::account_store::with_accounts(load_keys()), claude_token::signed_in()) {
        env.insert(claude_token::KEY.into(), t);
    }
    // An agent started by hand keeps the account it had there (another account's token, its
    // own gateway) over dino's defaults, the key store's token and the user's own login.
    // Its own from before, or one a new session was told to go on with.
    let restoring = restore.is_some() || agent_session.is_some();
    env.extend(account);
    // WhatsApp's receiver has dino's tools whatever the policy: they're what it's for.
    let receiver = peers::is_receiver(d, id);
    if adapter.is_some_and(|a| a.session_tools()) && (settings.policies.session_tools || receiver) {
        peers::wire_claude(id, &mut wired_args, receiver);
    }
    if l.agent_id == "shell" && settings.machine.shell_integration && shell::wire(&l.program, &mut env, &mut wired_args, &settings.machine.shell_integration_mode, &settings.machine.shell_features) {
        // Where the shell integration finds the settings that make an agent typed here report to
        // this session (see `sync_shell_agents`); it reads the file each time, so it can come and go.
        env.insert(SHELL_AGENT_ENV.into(), shell_agent_settings(id).display().to_string());
        env.insert(SHELL_CODEX_ENV.into(), shell_codex_args(id).display().to_string());
    } else {
        // Nothing there to hand it to an agent.
        env.remove(dino_core::SHELL_CLAUDE_BASE_URL);
    }

    // A fork whose own conversation isn't saved yet forks the original (again); otherwise resume
    // the agent's own conversation when we know it, or start one we can resume later.
    let forking = restore
        .filter(|r| r.fork_pending)
        .and_then(|r| r.forked_from.as_ref())
        .zip(adapter)
        .filter(|(_, a)| agent_session.as_deref().is_none_or(|c| a.transcript(c).is_none()))
        .and_then(|(f, a)| a.fork_args(&f.conversation, &cwd, agent_session));
    if let Some((before, after)) = forking {
        wired_args.splice(0..0, before);
        wired_args.extend(after);
    } else if let Some(a) = adapter {
        let (before, after) = a.session_args(agent_session, restoring);
        if let Some(c) = agent_session.as_deref() {
            a.prepare_session(c, &cwd);
        }
        wired_args.splice(0..0, before);
        wired_args.extend(after);
    }
    // The provider's wiring names the model.
    let controls = Controls { model: if provider.is_some() { None } else { controls.model.clone() }, ..controls.clone() };
    wired_args.extend(controls::args(&l.agent_id, &controls, &d.knobs(&l.agent_id, true)));
    // Bypass in the cycle of the agent's own mode key while the policies allow it (Claude's
    // Shift+Tab): switching into it in the agent is a keypress, not a new session.
    let reach = match adapter {
        Some(a) if settings.policies.allow_bypass && controls.mode.as_deref() != Some("bypass") => a.reach_args("bypass", &cwd, claude_config.as_deref()),
        _ => vec![],
    };
    wired_args.extend(reach.iter().cloned());
    wired_args.extend(args.iter().cloned());
    wired_args.extend(prompt.map(|p| prompt_args(&l.agent_id, p)).unwrap_or_default());
    private_settings(id, &mut wired_args);
    // Its program's own folder on its PATH, last: a Node CLI's `#!/usr/bin/env node` finds the
    // node installed next to it (nvm, fnm, Volta), when the PATH dino has doesn't.
    if l.agent_id != "shell"
        && let Some(dir) = Path::new(&l.program).parent().filter(|d| d.is_absolute())
    {
        let path = env.get("PATH").cloned().or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
        if !std::env::split_paths(&path).any(|p| p == dir) {
            env.insert("PATH".into(), if path.is_empty() { dir.display().to_string() } else { format!("{path}:{}", dir.display()) });
        }
    }
    (SpawnSpec { program: l.program.clone(), args: wired_args, cwd: Some(cwd.clone()), env }, cwd, server, reach)
}

/// The Claude config folder a session's environment sets, from its repo's environment (`repo`)
/// and the account it keeps (`account`, which wins), rather than dinod's own: noted, so dino looks
/// for its Claude's records there (see `dino_core::claude_config`).
fn session_claude_config(repo: &[(String, String)], account: &[(String, String)]) -> Option<PathBuf> {
    let dir = claude_config::set_in(repo.iter().chain(account).map(|(k, v)| (k.as_str(), v.as_str())))?;
    claude_config::note(&dir);
    Some(dir)
}

/// `args` without the conversation they name to go on with (`--resume <id>`), and that one, when
/// agent `agent_id` has it.
fn names_a_conversation(agent_id: &str, args: &[String]) -> Option<(Vec<String>, String)> {
    let a = agent(agent_id)?;
    let c = a.conversation_in(args).filter(|c| a.transcript(c).is_some())?;
    let at = args.iter().position(|x| *x == c || x.ends_with(&format!("={c}")))?;
    // Its flag before it, unless it's in the same word.
    let from = if args[at] == c { at.checked_sub(1)? } else { at };
    Some(([&args[..from], &args[at + 1..]].concat(), c))
}

/// Where a session's private files go: inside dino's own folder, which only its user can open.
fn session_files(id: &str) -> PathBuf {
    let name: String = id.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    dino_core::config_dir().join("run").join(name)
}

/// Settings given to Claude as JSON (`--settings {…}`) hold the proxy's hook URL, and its secret:
/// written to a file only this user can read, and its path given instead. A command line is
/// readable by every user of the Mac.
fn private_settings(id: &str, args: &mut [String]) {
    private_settings_in(&session_files(id), id, args);
}

fn private_settings_in(dir: &Path, id: &str, args: &mut [String]) {
    let Some(i) = args.iter().position(|a| a == "--settings").map(|i| i + 1).filter(|&i| args.get(i).is_some_and(|v| v.trim_start().starts_with('{'))) else { return };
    let path = dir.join("claude-settings.json");
    let written = private_dir(dir).and_then(|_| write_private(&path, args[i].as_bytes()));
    match written {
        Ok(()) => args[i] = path.display().to_string(),
        Err(e) => eprintln!("dinod: session {id}: couldn't write its settings privately ({e}); they stay on its command line"),
    }
}

/// `dir`, made if need be, that only this user can open.
fn private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Drop a session's private files, once the session is gone for good.
pub(crate) fn forget_session_files(id: &str) {
    let _ = std::fs::remove_dir_all(session_files(id));
}

/// Session `id` on `host`: `ssh` in the terminal, the agent in `folder` there. Only Claude's
/// status hooks come back, through a tunnel to a hooks-only port (see `dino_core::ssh`); API
/// traffic goes direct from the host, since routing it here would put dino's proxy, and the keys
/// behind it, within reach of everyone on that machine.
#[allow(clippy::too_many_arguments)]
fn remote_spec(
    d: &Daemon,
    settings: &Settings,
    l: &LauncherInfo,
    host: &str,
    folder: &str,
    id: &str,
    agent_session: &mut Option<String>,
    restoring: bool,
    controls: &Controls,
    args: &[String],
    prompt: Option<String>,
) -> anyhow::Result<SpawnSpec> {
    anyhow::ensure!(settings.ssh.contains_key(host), "{host} isn't one of your environments (Settings → Environments)");
    let mut wired: Vec<String> = vec![];
    let mut tunnel = None;
    let bin = Path::new(&l.program).file_name().map_or_else(|| l.program.clone(), |n| n.to_string_lossy().into_owned());
    let program = match l.agent_id.as_str() {
        "claude" => {
            let port = ssh::pick_port();
            tunnel = Some((port, d.proxy.remote_port));
            // The token is all that lets its hooks in: none rather than a guessable one.
            let token = dino_core::try_new_uuid().map_err(|e| anyhow::anyhow!("no random token for its hooks: {e}"))?;
            wired.extend(["--settings".into(), dino_core::claude_hook_settings(&d.proxy.remote_hook_url(id, &token, port), None)]);
            d.proxy.stats.reports_turns(id);
            ssh::Program::Claude { session: agent_session.get_or_insert_with(new_uuid), resume: restoring }
        }
        _ if agent(&l.agent_id).is_some_and(|a| a.free()) => anyhow::bail!("{} runs through dino on this Mac; start the session here instead", l.label),
        "shell" => ssh::Program::Shell,
        _ => ssh::Program::Agent { bin: &bin, name: &l.label },
    };
    wired.extend(controls::args(&l.agent_id, controls, &d.knobs(&l.agent_id, true)));
    wired.extend(args.iter().cloned());
    wired.extend(prompt.map(|p| prompt_args(&l.agent_id, p)).unwrap_or_default());
    let command = ssh::remote_command(host, folder, &program, &wired);
    let dir = ssh::control_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let mut env = HashMap::from([("DINO_SESSION".to_string(), id.to_string())]);
    // The Claude subscription token rides in ssh's environment, for Claude Code there alone.
    let token = claude_token::for_launch(&l.agent_id, claude_token::Launch::Remote, false, settings, &dino_core::account_store::with_accounts(load_keys()), None);
    let send_token = token.is_some();
    if let Some(t) = token {
        env.insert(ssh::TOKEN_ENV.into(), t);
    }
    Ok(SpawnSpec { program: "ssh".into(), args: ssh::ssh_args(host, tunnel, &command, send_token), cwd: Some(home()), env })
}

/// `r` for launcher `l`, checked, with the API shape they'll talk in: the first the agent speaks
/// that the provider serves.
fn provider_route(l: &LauncherInfo, r: ProviderRoute) -> anyhow::Result<ProviderRoute> {
    let a = agent(&l.agent_id).filter(|a| !a.provider_formats().is_empty()).ok_or_else(|| anyhow::anyhow!("{} can't run on another provider's model", l.label))?;
    anyhow::ensure!(!r.model.trim().is_empty(), "pick a model to run {} on", l.label);
    let (name, serves) = match r.provider.as_str() {
        // dino's own: it answers Anthropic Messages and Chat Completions.
        "free" => ("free models".to_string(), vec![Format::Anthropic, Format::Chat]),
        id => {
            let p = providers::find(id).ok_or_else(|| anyhow::anyhow!("there's no provider called {id}"))?;
            anyhow::ensure!(!p.local || p.connected, "{} isn't running on this Mac", p.name);
            anyhow::ensure!(p.plan.is_none() || p.connected, "{} isn't connected: add its key in Settings → Models & Providers", p.name);
            anyhow::ensure!(!p.formats.is_empty(), "dino is still checking which APIs {} supports; try again in a moment", p.name);
            (p.name, p.formats)
        }
    };
    let speaks = a.provider_formats();
    let format = pick_format(speaks, &serves).ok_or_else(|| {
        let wants: Vec<&str> = speaks.iter().map(|f| f.label()).collect();
        anyhow::anyhow!("{} needs {}, which {name} doesn't support", l.label, wants.join(" or "))
    })?;
    Ok(ProviderRoute { format: Some(format), name, ..r })
}

/// The mode that never asks is refused unless the policies allow it.
fn check_bypass(c: &Controls, settings: &Settings) -> anyhow::Result<()> {
    anyhow::ensure!(c.mode.as_deref() != Some("bypass") || settings.policies.allow_bypass, "bypass mode isn't allowed (Settings → Agents)");
    Ok(())
}

/// Settings → Repositories' environment for sessions in `dir`: its repo's, found by the main
/// checkout so that worktrees share it.
fn repo_env(settings: &Settings, dir: &Path) -> Vec<(String, String)> {
    if settings.repos.values().all(|r| r.env.is_empty()) {
        return vec![];
    }
    // Keys are main checkouts, but one chosen by hand may be a worktree or a folder inside the repo.
    let main_of = |p: &Path| worktree::list(p).ok().and_then(|w| w.into_iter().next()).map(|w| real(Path::new(&w.path)));
    let Some(main) = main_of(dir) else { return vec![] };
    let repo = |k: &String| real(Path::new(k)) == main || main_of(Path::new(k)).as_ref() == Some(&main);
    settings.repos.iter().filter(|(k, r)| !r.env.is_empty() && repo(k)).flat_map(|(_, r)| r.env.clone()).collect()
}

/// See `state`: how long a working agent can be silent before its turn counts as over.
const TURN_OVER_QUIET: std::time::Duration = std::time::Duration::from_millis(2500);

/// How long after a keystroke, resize or attach the agent's output is taken as its answer to
/// that (an echo, a redraw) rather than as work of its own.
const USER_ECHO: std::time::Duration = std::time::Duration::from_millis(700);

impl Session {
    fn poke(&self) {
        *self.poked.lock().unwrap() = Some(Instant::now());
    }

    /// Its size, as the client the user is looking at has it (see `clients`).
    fn fit(&self) {
        // Held while it's applied, so two clients' changes at once can't land out of order.
        let clients = self.clients.lock().unwrap();
        if let Some((cols, rows)) = clients.size() {
            self.pane.resize(cols, rows);
        }
    }

    /// After `f` changed which clients are focused: the size they decide now, then the agent told
    /// whether the user is looking at it, if that changed (or `f` was a client gaining focus,
    /// which its terminal would have said too).
    fn focus_changed(&self, f: impl FnOnce(&mut clients::Clients), gained: bool) {
        let (was, now) = {
            let mut c = self.clients.lock().unwrap();
            let was = c.focused();
            f(&mut c);
            (was, c.focused())
        };
        self.fit();
        if (gained || was != now) && !self.pane.is_exited() {
            self.pane.report_focus(now);
        }
    }
}

/// Whether the client on `stream` hung up. Only for a client that sends nothing meanwhile.
fn client_gone(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut b = 0u8;
    // SAFETY: a one-byte peek into a live local.
    let n = unsafe { libc::recv(stream.as_raw_fd(), (&raw mut b).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    n == 0 || (n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock)
}

/// `s`'s program ended: whether it died and another has taken its place, waited for here (see
/// `killed`).
fn comes_back(d: &Daemon, s: &Session) -> bool {
    // The output ends a moment before the process is reaped.
    let since = Instant::now();
    while !s.pane.is_exited() && since.elapsed() < std::time::Duration::from_secs(1) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    while killed::comes_back(d, s) && since.elapsed() < std::time::Duration::from_secs(20) {
        if s.replaced.load(Ordering::Relaxed) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

/// Say `line` in `s`'s terminal, to whoever is attached too.
fn say(s: &Session, line: &str) {
    let bytes = [b"\r\x1b[2K".as_slice(), &said_line(line)].concat();
    s.pane.feed(&bytes);
    s.subscribers.lock().unwrap().retain(|(_, tx)| tx.send(bytes.clone()).is_ok());
}

/// What an attached client is told when `s`'s program ends: the line to show if the session is
/// kept to be resumed, nothing if it's gone (killed, archived).
fn ended_note(d: &Daemon, s: &Arc<Session>) -> Vec<u8> {
    if !d.sessions.lock().unwrap().iter().any(|o| Arc::ptr_eq(o, s)) {
        return vec![];
    }
    let label = d.launcher(&s.launcher).map_or_else(|| s.launcher.clone(), |l| l.label);
    if let Some(e) = s.elsewhere.lock().unwrap().as_ref().filter(|_| s.waits) {
        return format!("{label} runs this conversation {} · it goes on here when that ends, or with Continue Here Now", e.place).into_bytes();
    }
    let died = s.died.lock().unwrap().as_ref().map(|x| x.how.clone());
    let what = match s.pane.exit_code() {
        _ if died.is_some() => format!("{label} {}", died.unwrap_or_default()),
        Some(c) if c != 0 => format!("{label} exited with code {c}"),
        _ => format!("{label} ended"),
    };
    let action = if s.agent_id == "shell" { "Enter starts a new one" } else { "Enter resumes" };
    format!("{what} · {action}").into_bytes()
}

/// A client attached to session `s` as `id`, until this is dropped: its size and focus count
/// toward the session's (see `clients`), and its terminal answers the program's queries in place
/// of dinod's emulator. However the client goes, dropping this leaves the session as it was.
struct Attached<'a> {
    s: &'a Session,
    id: u64,
}

impl<'a> Attached<'a> {
    fn new(s: &'a Session, id: u64, size: (u16, u16)) -> Self {
        // Its size, unless another client is the one being looked at (see `clients`).
        s.clients.lock().unwrap().join(id, size);
        s.fit();
        // The client's terminal answers queries now; the daemon's emulator must stay quiet.
        s.attached.fetch_add(1, Ordering::Relaxed);
        s.pane.shared.answer_queries.store(false, Ordering::Relaxed);
        Self { s, id }
    }
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        let (s, id) = (self.s, self.id);
        s.focus_changed(|c| c.leave(id), false);
        s.subscribers.lock().unwrap().retain(|(sub, _)| *sub != id);
        if s.attached.fetch_sub(1, Ordering::Relaxed) == 1 {
            s.pane.shared.answer_queries.store(true, Ordering::Relaxed);
        }
    }
}

/// Stream a session to a client until it detaches or the session ends.
fn attach(d: &Arc<Daemon>, s: &Arc<Session>, mut stream: UnixStream, cols: u16, rows: u16, scrollback: Option<u64>) -> io::Result<()> {
    // As much scrollback as the client keeps (Ghostty's `scrollback-limit`), kept from now on by
    // this session and the ones started after it.
    let history = scrollback.map_or(REPLAY_HISTORY, |bytes| dino_term::history_lines(bytes, cols));
    if scrollback.is_some() {
        dino_term::keep_history(history);
        s.pane.keep_history(history);
        REPLAY.store(history, Ordering::Relaxed);
    }
    let mut out = stream.try_clone()?;
    ipc::write_json(&mut stream, &Response::Ok)?;
    s.poke();
    let sub_id = d.next_sub.fetch_add(1, Ordering::Relaxed);
    let attached = Attached::new(s, sub_id, (cols, rows));

    let (tx, rx) = channel::<Vec<u8>>();
    // Subscribed as its screen is taken, so what it's sent after that is exactly what came next.
    // Not to a program a restart is replacing, which `restart` marks before it drops the
    // subscribers: the client would wait on it for good, its keys going to a program that's
    // gone. Let go instead, it reattaches, to the new one.
    let replay = s.pane.replay_then(history, |bytes| {
        let mut subscribers = s.subscribers.lock().unwrap();
        (!s.replaced.load(Ordering::Relaxed)).then(|| subscribers.push((sub_id, tx))).map(|()| bytes)
    });
    let Some(replay) = replay else { return Ok(()) };
    let exited_already = s.pane.is_exited();
    let (d2, s2) = (d.clone(), s.clone());
    let writer = std::thread::spawn(move || {
        // Its screen goes out here, while its keys are read: sent first, a client slow to read it
        // (a long scrollback) or that never does held them back until it had, and one that left
        // first lost them.
        if ipc::write_frame(&mut out, ipc::DATA, &replay).is_err() {
            let _ = out.shutdown(std::net::Shutdown::Both);
            return;
        }
        if exited_already {
            if comes_back(&d2, &s2) {
                let _ = out.shutdown(std::net::Shutdown::Both);
                return;
            }
            let _ = ipc::write_frame(&mut out, ipc::EXIT, &ended_note(&d2, &s2));
            return;
        }
        while let Ok(mut bytes) = rx.recv() {
            // What else came while the last frame went out goes in one frame: a burst of output
            // costs a few writes and client wakeups, not one per read from the PTY.
            let mut ended = bytes.is_empty();
            while !ended && bytes.len() < 256 << 10 {
                match rx.try_recv() {
                    Ok(more) if more.is_empty() => ended = true,
                    Ok(more) => bytes.extend_from_slice(&more),
                    Err(_) => break,
                }
            }
            if !bytes.is_empty() && ipc::write_frame(&mut out, ipc::DATA, &bytes).is_err() {
                break;
            }
            if ended {
                // A fullscreen agent ends on its last screen, not the one it switched back to.
                if s2.pane.shared.kept_alt.load(Ordering::Relaxed) {
                    let screen = [dino_term::START_OVER, &s2.pane.replay(history)].concat();
                    let _ = ipc::write_frame(&mut out, ipc::DATA, &screen);
                }
                // Died and starting again: its stream ends without an exit, and its client
                // attaches to the one taking its place.
                if !comes_back(&d2, &s2) {
                    let _ = ipc::write_frame(&mut out, ipc::EXIT, &ended_note(&d2, &s2));
                }
                break;
            }
        }
        let _ = out.shutdown(std::net::Shutdown::Both);
    });

    while let Ok((kind, payload)) = ipc::read_frame(&mut stream) {
        match kind {
            ipc::DATA => {
                // From an older client, includes the focus in/out reports agents ask for: Claude
                // repaints on those.
                s.poke();
                if peers::by_hand(&payload) {
                    *s.typed.lock().unwrap() = Some(Instant::now());
                }
                peers::keys(d, s, &payload);
                s.pane.write(payload)
            }
            ipc::RESIZE => {
                s.poke();
                if let Some((c, r)) = ipc::parse_resize(&payload) {
                    s.clients.lock().unwrap().resize(sub_id, (c, r));
                    s.fit();
                }
            }
            ipc::FOCUS => {
                // Claude repaints on a focus report: what it draws then isn't its work.
                s.poke();
                let on = payload.first() == Some(&1);
                s.focus_changed(|c| c.focus(sub_id, on), on);
            }
            _ => {}
        }
    }
    // Its subscription gone, the writer stops waiting for output.
    drop(attached);
    let _ = writer.join();
    Ok(())
}

/// What the own record of `s`'s agent says it's doing (see `Agent::says`), while it runs here; that
/// it asks, too, by its screen, before the record does.
fn says(s: &Session) -> Option<Says> {
    let pid = s.agent_pid().filter(|_| s.host.is_none() && !s.pane.is_exited())?;
    let a = s.adapter()?;
    a.says(pid).map(|now| if now == Says::Rests { a.asks(Some(pid), &s.pane.text(0)).map_or(now, Says::Asks) } else { now })
}

/// The session's usage and activity.
fn stats(d: &Daemon, s: &Session) -> SessionStats {
    // What its agent was doing as it went is noted before any of this ends its turn (see `killed`).
    if s.pane.is_exited() {
        killed::died(d, s);
    }
    let mut st = d.proxy.stats.session(&s.id);
    // Claude says itself what it does, at each look; its hooks say in which words it asks, and that a
    // turn is over whose subagents go on in the background, which its record has as busy.
    if let Some(now) = says(s) {
        let over = st.activity == Some(Activity::Done) && st.waiting().0 > 0;
        if st.asking.is_some() && !matches!(now, Says::Asks(_)) {
            d.proxy.stats.answered(&s.id);
        }
        if now == Says::Rests {
            d.proxy.stats.tools_done(&s.id);
        }
        st.activity = match (now, st.activity) {
            (Says::Asks(what), hooks) => {
                let hooks = hooks.and_then(|a| if let Activity::NeedsPermission(w) = a { Some(w) } else { None });
                Some(Activity::NeedsPermission(st.asking.take().or(hooks).unwrap_or(what)))
            }
            (Says::Works, _) if !over => Some(Activity::Working),
            (_, hooks) => hooks.map(|_| Activity::Done),
        };
        s.rested.store(if st.activity == Some(Activity::Working) { u64::MAX } else { st.turns }, Ordering::Relaxed);
        return st;
    }
    // Starting, or on its way out.
    if s.no_word() {
        return st;
    }
    // One whose record can't be read here (Claude on another machine), or that keeps none (Qwen).
    // Its spinner redraws many times a second, focused or not, even while a tool runs. Gone quiet
    // with no model call out: the turn was interrupted.
    let quiet = s.last_write.lock().unwrap().is_none_or(|t| t.elapsed() > TURN_OVER_QUIET);
    if st.activity == Some(Activity::Working) && st.in_flight == 0 && quiet && !st.tracked {
        d.proxy.stats.end_turn(&s.id);
        return d.proxy.stats.session(&s.id);
    }
    if let Some(Activity::NeedsPermission(what)) = st.activity.clone().filter(|_| !st.tracked && s.agent_now() == "claude")
        && question_answered(s, "claude", &what, st.questions)
    {
        // At work, for as long as it draws (above).
        d.proxy.stats.question_over(&s.id, &what);
        return d.proxy.stats.session(&s.id);
    }
    st
}

/// What Claude Code's own screen asks of you before its hooks can say anything: trusting the
/// folder, signing in, or its first-run setup. Its words, as it shows them.
fn setup_prompt(screen: &str) -> Option<&'static str> {
    let line = |choice: &str| screen.lines().any(|l| l.trim_start_matches(['❯', ' ']).trim_end() == choice);
    if screen.contains("Yes, I trust this folder") {
        Some("Trust this folder?")
    } else if screen.contains("Select login method") || screen.contains("Paste code here") {
        Some("Sign in to Claude Code")
    } else if screen.contains("Choose the text style") {
        Some("Finish setting up Claude Code")
    } else if screen.contains("Claude Code running in Bypass Permissions mode") && line("Yes, I accept") {
        // "No, exit" is the default.
        Some("Accept Bypass Permissions mode?")
    } else if screen.to_lowercase().contains("esc to keep browser tools off") && line("Yes, use my browser") {
        // It found its extension, and was started without `--chrome` or `--no-chrome` (2.1.357).
        Some("Let Claude use your browser?")
    } else {
        None
    }
}

/// What Claude's own screen asks before it can go on (see `setup_prompt`): until its first turn.
fn claude_setup(s: &Session, st: &SessionStats) -> Option<&'static str> {
    if s.agent_now() != "claude" || s.pane.is_exited() {
        return None;
    }
    st.activity.is_none().then(|| setup_prompt(&s.pane.text(0))).flatten()
}

/// What an agent whose questions are only on its screen (see `Agent::asking`) asks there:
/// before its record says anything, or while it says the turn is going (a permission dialog
/// mid-turn). Otherwise `activity`, as its record has it. One whose store is polled has its screen
/// read there instead (see `agentlog`), and what it asks is already in `activity`. So is one typed
/// into a shell without hooks (`hooked`): dino gave it nothing that says when it asks (Codex's
/// notices), so its screen does. And Codex on its shared server, which dino can't ask for its
/// notices (see `Agent::in_shared_server`): it has no rollout open of its own.
fn on_screen(s: &Session, activity: Option<String>, hooked: bool) -> Option<String> {
    if activity.as_deref().is_some_and(|a| a != "working") {
        return activity;
    }
    let typed = s.agent_id == "shell" && !hooked;
    let unheard = |a: &dyn dino_core::agent::Agent| s.agent_id != "shell" && a.status_source() == StatusSource::Rollout && s.agent_pid().is_some_and(|p| a.conversation_of(p).is_none());
    let asked = s
        .adapter()
        .filter(|a| (a.asks_on_screen() || typed || unheard(*a)) && a.status_source() != StatusSource::Polled && s.host.is_none() && !s.pane.is_exited())
        .and_then(|a| a.asks(s.agent_pid(), &s.pane.text(0)));
    asked.map(|what| format!("needs:{what}")).or(activity)
}

/// Pi brings no models: until it has a provider it says so and waits. Its sign-in dialog, or that
/// warning with nothing after it (a sign-in prints its result below), is a question for the user.
fn pi_setup_prompt(screen: &str) -> Option<&'static str> {
    if screen.contains("Select provider to configure") || screen.contains("Select authentication method") {
        return Some("Sign in to a provider in Pi");
    }
    let lines: Vec<&str> = screen.lines().collect();
    let warned = lines.iter().rposition(|l| l.contains("No models available") || l.contains("No API key found"))?;
    // What follows the warning in the conversation, up to Pi's input box: only the warning's own lines.
    let after = lines[warned + 1..].iter().map(|l| l.trim()).take_while(|l| !l.starts_with('─'));
    // Wrapped in a narrow pane, its sentence and paths go over several lines.
    let part_of_warning = |l: &str| !l.contains(' ') || ["/login", "provider", "API key", ".md", "Error:", "See:"].iter().any(|w| l.contains(w));
    let only_warning = after.filter(|l| !l.is_empty()).all(part_of_warning);
    only_warning.then_some("Connect a provider: type /login in Pi")
}

/// A question an agent asks in a dialog on its screen, as dinod watches it.
pub(crate) struct Asked {
    what: String,
    /// Which time it was asked, by the agent's count of its questions.
    nth: u64,
    /// When dinod first saw it asked.
    at: Instant,
    /// Its dialog has been on the screen.
    shown: bool,
    /// When its dialog was first seen gone again.
    gone: Option<Instant>,
}

/// Neither Codex nor a Claude on another machine says when you answer one of its dialogs by typing
/// (Claude's hooks, once the approved tool is done). So dinod watches the dialog (see
/// [`found::asking`]): it's answered once it has been on the screen, or missed, and is gone for a
/// moment, not just between two redraws.
pub(crate) fn question_answered(s: &Session, agent: &str, what: &str, nth: u64) -> bool {
    let mut asked = s.asked.lock().unwrap();
    if asked.as_ref().is_none_or(|a| a.what != what || a.nth != nth) {
        *asked = Some(Asked { what: what.to_string(), nth, at: Instant::now(), shown: false, gone: None });
    }
    let Some(a) = asked.as_mut() else { return false };
    if found::asking(agent, s.agent_pid(), &s.pane.text(0)) {
        (a.shown, a.gone) = (true, None);
        return false;
    }
    // Not drawn yet: its hook comes just before it.
    if !a.shown && a.at.elapsed() < std::time::Duration::from_secs(1) {
        return false;
    }
    a.gone.get_or_insert_with(Instant::now).elapsed() > std::time::Duration::from_millis(300)
}

/// Tokens in the context window, and its size as the agent reports it: Claude to its statusline,
/// Codex in its rollout. Without a report, the tokens the proxy saw and no size: the window
/// depends on the model, its variant and the agent's own settings, so dino doesn't guess. A report
/// without usage (a new or just compacted conversation) means an empty window.
fn context_use(s: &Session, st: &SessionStats) -> (u64, Option<u64>) {
    if let Some(r) = st.reported_context {
        return (r.used.unwrap_or(0), Some(r.window));
    }
    if watched(s)
        && let Some((used, window)) = codex::context(s)
    {
        return (used, Some(window));
    }
    (st.context().map_or(0, |(_, used)| used), None)
}

/// "1 agent", "2 commands", "1 agent, 1 command": what a turn ended on and still runs.
fn ports(servers: &[servers::Server]) -> String {
    servers.iter().flat_map(|x| x.ports.iter().map(u16::to_string)).collect::<Vec<_>>().join(", ")
}

fn waiting_words(agents: usize, commands: usize) -> String {
    let n = |k: usize, one: &str| (k > 0).then(|| format!("{k} {one}{}", if k == 1 { "" } else { "s" }));
    [n(agents, "agent"), n(commands, "command")].into_iter().flatten().collect::<Vec<_>>().join(", ")
}

/// Between turns, whatever its subagents and background commands still do: not working, not waiting on
/// the user, and quiet, or with a record of its own that says so (see `stats`): an animation (Claude's
/// line on the agents it waits for, its seasonal snow) never goes quiet, and would hold a message back
/// for good.
fn idle(d: &Daemon, s: &Session) -> bool {
    let st = stats(d, s);
    let quiet = || s.last_output.lock().unwrap().is_none_or(|t| t.elapsed() > TURN_OVER_QUIET);
    !s.pane.is_exited() && st.in_flight == 0 && !matches!(st.activity, Some(Activity::Working | Activity::NeedsPermission(_))) && (quiet() || says(s).is_some())
}

/// Idle, and not waiting on subagents or background commands its last turn left running.
fn finished(d: &Daemon, s: &Session) -> bool {
    idle(d, s) && d.proxy.stats.session(&s.id).waiting() == (0, 0)
}

/// A terminal title without the spinner or status glyphs an agent puts before its words (Claude
/// cycles ◐◓◑◒ while it works): no client shows them, and in the state each frame was a change
/// that woke every client waiting for one.
fn undecorated(title: &str) -> Option<String> {
    let t = title.trim_start_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '~' | '/' | '.'))).trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// What its agent calls the conversation: what its records call it (Codex's), else its terminal's
/// title. Not its shell's, while its agent typed there (`inside`) starts again.
fn agent_title(s: &Session, inside: bool) -> Option<String> {
    let named = s.rollout.lock().unwrap().title.clone();
    named.or_else(|| {
        s.pane
            .title()
            .filter(|_| s.agent_id != "shell" || s.agent_pid().is_some() || !inside)
            .and_then(|t| s.adapter().map_or(Some(t.clone()), |a| a.shown_title(&t)))
            .and_then(|t| undecorated(&t))
    })
}

/// The name it's listed by: the user's, else what its agent calls the conversation once that's
/// more than the agent's own name ("Claude Code"). None for a plain shell, or with neither.
fn shown_name(s: &Session) -> Option<String> {
    if let Some(label) = s.label.lock().unwrap().clone() {
        return Some(label);
    }
    let agent = s.agent_now();
    if agent == "shell" {
        return None;
    }
    let inside = s.inside.lock().unwrap().found.is_some();
    agent_title(s, inside).filter(|t| {
        let words: Vec<&str> = t.split_whitespace().collect();
        !(words.len() <= 2 && words.first().is_some_and(|w| agent.to_lowercase().starts_with(&w.to_lowercase())))
    })
}

/// What session `s` is doing, as the app shows it: "working", "done", "waiting:…", "server:…", or
/// "needs:…" for a question to the user, the ones only on its screen too (Claude's folder trust,
/// sign-in and bypass warning before its first hook, Codex's approvals, Pi's setup).
fn activity(s: &Session, st: &SessionStats, serving: &[servers::Server]) -> Option<String> {
    let waiting = st.waiting();
    // A server isn't work to wait on: once it's all that runs, the turn is over.
    let serving_waited = serving.iter().filter(|x| st.waits_on(&x.task)).count();
    // Before its first hook, Claude can already be waiting on you: its folder trust prompt, its
    // login, its first-run setup, its bypass warning. Shown, so it isn't "idle".
    on_screen(
        s,
        claude_setup(s, st)
            .map(|what| format!("needs:{what}"))
            .or_else(|| {
                st.activity.clone().map(|a| match a {
                    Activity::Working => "working".into(),
                    Activity::Done => match (waiting.0, waiting.1.saturating_sub(serving_waited)) {
                        (0, 0) if serving_waited > 0 => format!("server:{}", ports(serving)),
                        (0, 0) => "done".into(),
                        (agents, commands) => format!("waiting:{}", waiting_words(agents, commands)),
                    },
                    Activity::NeedsPermission(what) => format!("needs:{what}"),
                })
            })
            .or_else(|| (s.agent_now() == "pi" && !s.pane.is_exited()).then(|| pi_setup_prompt(&s.pane.text(0))).flatten().map(|what| format!("needs:{what}"))),
        st.hooked,
    )
}

/// The question session `s` puts to the user, as `state` shows it: on its screen or from its hooks.
fn asking(d: &Daemon, s: &Session) -> Option<String> {
    let st = stats(d, s);
    let serving = s.servers.lock().unwrap().clone();
    activity(s, &st, &serving).and_then(|a| a.strip_prefix("needs:").map(str::to_string))
}

/// Whether a session of `agent_id` started with `args` answers one prompt and leaves, with no
/// screen to open (`SessionInfo::headless`). Not one that ended without finishing (it failed, or
/// dinod stopped and it has no exit code): nobody would know, so it's listed as any session is.
fn headless(agent_id: &str, args: &[String], ended: bool, exit_code: Option<u32>) -> bool {
    (!ended || exit_code == Some(0)) && agent(agent_id).is_some_and(|a| a.is_one_shot(args))
}

/// `args` to open a session of `launcher`'s conversation with, to talk to: a run that answered one
/// prompt and left would only do so again.
fn reopened(d: &Daemon, launcher: &str, args: Vec<String>) -> Vec<String> {
    d.launcher(launcher).and_then(|l| agent(&l.agent_id)).and_then(|a| a.reopened(&args)).unwrap_or(args)
}

fn state(d: &Daemon) -> Response {
    let prs = d.prs.lock().unwrap().clone();
    let previews = d.previews.lock().unwrap().clone();
    let live = d.sessions.lock().unwrap().clone();
    let queues = d.queues.lock().unwrap().clone();
    let sessions = live
        .iter()
        .map(|s| {
            let st = stats(d, s);
            fallbacks::note(d, s, &st);
            let (context_tokens, context_limit) = context_use(s, &st);
            let label = s.label.lock().unwrap().clone();
            let agent_mode = mode::now(s, st.agent_mode.as_deref());
            let agent_model = mode::model_now(s, st.agent_model.as_deref());
            // What its agent was started with: dino's controls, or the flags typed with it.
            let launched = s.launched_controls();
            let model = agent_model.clone().or_else(|| launched.model.clone());
            let tasks = session_tasks(&st, &s.agent_cwd(), s.pane.is_exited());
            let (inside, running, tmux, foreground) = {
                let i = s.inside.lock().unwrap();
                let tmux = i.tmux.as_ref().and_then(|t| t.1.as_ref()).map(|v| ipc::TmuxPane {
                    target: v.target.clone(),
                    label: v.label.clone(),
                    busy: v.busy,
                    alerts: i.alerts.list.iter().cloned().collect(),
                });
                let foreground = i.fg.zip(i.fg_name.clone()).map(|(pid, name)| ipc::ForegroundProcess { pid, name });
                (i.found.clone(), i.fg.is_some() && i.tmux.is_none(), tmux, foreground)
            };
            let serving = s.servers.lock().unwrap().clone();
            let (fallback, usage_by_route) = (fallbacks::info(&st), fallbacks::usage(&st));
            // Read before the struct below: a lock taken in it is held to its end, and the pane's
            // reader takes some of them (`last_output`) holding the screen this reads.
            let activity = if killed::goes_on(s) { Some("working".into()) } else { activity(s, &st, &serving) };
            let output_ms_ago = s.last_output.lock().unwrap().map(|t| t.elapsed().as_millis() as u64);
            // Each of its locks read on its own, none held as the next is taken: a lock taken in
            // the struct below is held to its end, and `snapshot` (the save loop) takes some of
            // them in another order (`agent_session`, then `auto`): both waited on each other.
            let auto = s.auto.lock().unwrap().pr.clone();
            let to_tell = queues.get(&s.id).and_then(|q| q.items.front()).is_some_and(|m| m.n == 0);
            let local_url = s.local_url.lock().unwrap().clone();
            let messaged_by = s.messaged_by.lock().unwrap().clone();
            // A shell whose agent ended has the conversation still: Resume goes on with it there.
            let plain = s.agent_now() == "shell";
            let was = s.was.lock().unwrap().clone().filter(|_| plain).and_then(|t| t.conversation);
            let conversation = s.agent_session.lock().unwrap().clone().or(was);
            let came_back = killed::became(s).map(|why| if to_tell { why + ", and will be told to go on" } else { why });
            let running_elsewhere = s.elsewhere.lock().unwrap().clone().map(|e| ipc::RunningElsewhere { then_here: s.waits || s.back.lock().unwrap().is_some(), ..e });
            let peer_name = peer_name_of(s);
            let network_address = network::conversation(s).and_then(|c| d.network.of(&s.id, &c));
            let shell_cwd = s.pane.shared.cwd.lock().unwrap().clone();
            let last_exit = *s.pane.shared.last_exit.lock().unwrap();
            let title = label.clone().or_else(|| agent_title(s, inside.is_some()));
            // Died, and about to come back: nothing for its clients to act on.
            let exited = s.pane.is_exited() && !killed::comes_back(d, s);
            SessionInfo {
                id: s.id.clone(),
                name: s.name.clone(),
                agent_id: s.agent_id.clone(),
                title,
                exited,
                // A run that answers one prompt, cut short with the dinod that ran it, failed.
                exit_code: s.pane.exit_code().or_else(|| agent(&s.agent_id)?.is_one_shot(&s.args).then_some(1)).filter(|_| exited),
                output_ms_ago,
                bells: s.pane.shared.bells.load(Ordering::Relaxed),
                requests: st.requests,
                in_flight: st.in_flight,
                input_tokens: st.usage.total_input(),
                output_tokens: st.usage.output,
                cache_read_tokens: st.usage.cache_read,
                subagent_input_tokens: st.subagent_usage.total_input(),
                subagent_output_tokens: st.subagent_usage.output,
                last_model: st.last_model,
                tier: st.tier,
                activity,
                error: st.last_error,
                cwd: if s.host.is_some() { s.cwd.display().to_string() } else { real(&s.cwd) },
                host: s.host.clone(),
                pr: prs.get(&s.id).cloned(),
                auto,
                previews: previews.iter().filter(|p| p.session == s.id).map(|p| p.info()).collect(),
                local_url,
                // What it runs with as its agent says (its screen, its hooks, its record).
                controls: Controls { mode: agent_mode.or_else(|| launched.mode.clone()), model: model.clone(), ..launched },
                agent_model,
                context_tokens,
                context_limit,
                scheduled: s.scheduled.clone(),
                started_by: s.started_by.clone(),
                messaged_by,
                label,
                pinned: s.pinned.load(Ordering::Relaxed),
                keep_terminal: s.agent_id == "shell" && keeps_terminal(&s.id),
                revealed: Some(s.revealed.load(Ordering::Relaxed)).filter(|&t| t > 0),
                tasks,
                inside,
                conversation,
                came_back,
                running_elsewhere,
                peer_name,
                network_address,
                running,
                foreground,
                password: s.host.is_none() && !s.pane.is_exited() && *s.pane.shared.password.lock().unwrap(),
                tmux,
                shell_cwd,
                last_exit,
                servers: serving.into_iter().map(|x| ipc::ServerInfo { task: x.task, command: x.command, ports: x.ports }).collect(),
                // With the model it runs on now.
                route: s.route.clone().map(|r| ProviderRoute { model: model.unwrap_or(r.model), ..r }),
                using: st.computer.as_ref().filter(|c| c.active() && !s.pane.is_exited()).map(|c| c.reach.word().into()),
                fallback,
                usage_by_route,
                instead_of: s.instead_of.clone(),
                forked_from: s.forked_from.lock().unwrap().clone(),
                queued: queues.get(&s.id).map(|q| q.untold().chain(&q.items).cloned().collect()).unwrap_or_default(),
                queued_sent: queues.get(&s.id).map_or(0, |q| q.sent),
                unsent: peers::unsent(d, s),
                asked: peers::asked(d, s, queues.get(&s.id)),
                receiver: peers::is_receiver(d, &s.id),
                headless: headless(&s.agent_id, &s.args, s.pane.is_exited(), s.pane.exit_code()),
            }
        })
        .collect();
    let quotas = ["anthropic", "chatgpt"]
        .iter()
        .filter_map(|p| {
            d.proxy
                .stats
                .quota(p)
                .map(|q| QuotaInfo { provider: p.to_string(), windows: q.windows.into_iter().map(|(name, w)| WindowInfo { name, utilization: w.utilization, resets_at: w.resets_at }).collect() })
        })
        .collect();
    let limits = fallbacks::limits(d);
    let leftovers = d.leftovers.lock().unwrap().iter().map(|(l, _)| l.clone()).collect();
    let claude_accounts = claude_accounts::now(d);
    let codex_accounts = codex_accounts::now(d);
    Response::State { sessions, quotas, power: Some(d.power_info()), limits, leftovers, claude_accounts, codex_accounts, version: None }
}

/// Save and stop every session, ready to exit: the next dinod resumes them (`dino stop`).
/// Set once dinod is stopping, its sessions saved: nothing saves them again (see `save`).
static STOPPING: AtomicBool = AtomicBool::new(false);

fn stop_all(d: &Daemon) {
    save(d);
    // The sessions go from the list below while their agents are stopped, which takes seconds:
    // a save meanwhile (the save loop, a session ending) would write an empty list, and the next
    // dinod would start with none.
    STOPPING.store(true, Ordering::SeqCst);
    save_live_screens(d, true);
    let _ = std::fs::write(stopped_mark(), b"");
    lid::stop(d);
    awake::stop(d);
    build_cache::stop();
    whatsapp::stop_for_good();
    // Each stopped for sure (see `Pane::kill`), all at once, outside the lock; dinod exits next,
    // and an agent that outlived it would be left running unowned.
    // Closed ones end with them: they weren't saved.
    let sessions: Vec<_> = d.sessions.lock().unwrap().drain(..).collect();
    let closed: Vec<_> = d.closed.lock().unwrap().drain(..).map(|c| c.session).collect();
    let mut stopping: Vec<_> = sessions.iter().chain(&closed).filter_map(|s| s.pane.kill()).collect();
    // What they run apart from their terminals: the builds their agents left (they come back
    // without them), and all of what closed ones left.
    for (s, builds_only) in sessions.iter().map(|s| (s, true)).chain(closed.iter().map(|s| (s, false))) {
        if s.host.is_none() {
            stopping.extend(procs::stop_session(&d.home, &s.id, builds_only));
        }
    }
    for s in d.previews.lock().unwrap().drain(..) {
        s.stop();
    }
    for h in stopping {
        let _ = h.join();
    }
    // Every program is gone: the records of conversations nothing was said in go with them. The
    // next dinod begins them again for the sessions it resumes.
    d.ending.lock().unwrap().extend(sessions.into_iter().chain(closed));
    drop_unused(d, true);
    let _ = std::fs::remove_file(ipc::socket_path());
}

/// How often a `StateChange` looks at the state, and how long it waits with nothing new.
const STATE_LOOK: std::time::Duration = std::time::Duration::from_millis(250);
const STATE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// How often a client is told of what agents' work moves on all the time (see `shown`).
const STATE_MOVES: std::time::Duration = std::time::Duration::from_secs(1);

/// When a connection was last sent the state, and that state's tag for what's told at once.
type Sent = Option<(Instant, u64)>;

/// The state once it differs from `seen` (see `Request::StateChange`): at once, or where only what
/// moves all the time does, a second after the connection's last. With many agents at work
/// something had always moved, and the whole state went out at every look.
fn state_change(d: &Daemon, seen: Option<u64>, sent: &mut Sent) -> Response {
    let until = Instant::now() + STATE_WAIT;
    loop {
        let asked = *d.asked.0.lock().unwrap();
        let mut resp = state(d);
        let (tag, at_once) = shown(&mut resp);
        if let Response::State { version, .. } = &mut resp {
            *version = Some(tag);
        }
        let due = sent.is_none_or(|(at, was)| seen.is_none() || was != at_once || at.elapsed() >= STATE_MOVES);
        if (seen != Some(tag) && due) || Instant::now() >= until {
            *sent = Some((Instant::now(), at_once));
            return resp;
        }
        let guard = d.asked.0.lock().unwrap();
        if *guard == asked {
            let _ = d.asked.1.wait_timeout(guard, STATE_LOOK.min(until.saturating_duration_since(Instant::now())));
        }
    }
}

/// A tag for what clients show of state `resp`: it differs when that does. How long ago a session
/// last printed only counts by which side of 1.5 s and 5 s it is, as the app shows it: exact, it
/// would differ on every look. A shell's foreground counts by its name: a loop forking `sleep`
/// has another pid at each look, and nothing shows it.
///
/// And one for what's told at once: the sessions without what an agent's work moves on all the
/// time (its counts, title and tasks, what runs in front, when it last printed), and not the
/// accounts' windows, nor what keeps the Mac awake. Anything else is, a field added later too: a
/// session asking, done, ended, renamed or new.
fn shown(resp: &mut Response) -> (u64, u64) {
    let Response::State { sessions, .. } = resp else { return (0, 0) };
    let at_once: Vec<SessionInfo> = sessions
        .iter()
        .cloned()
        .map(|s| SessionInfo {
            title: None,
            output_ms_ago: None,
            requests: 0,
            in_flight: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            subagent_input_tokens: 0,
            subagent_output_tokens: 0,
            last_model: None,
            tier: None,
            context_tokens: 0,
            context_limit: None,
            tasks: Default::default(),
            inside: s.inside.map(|f| dino_core::found::FoundSession { title: String::new(), updated_at: 0, ..f }),
            foreground: None,
            usage_by_route: Vec::new(),
            ..s
        })
        .collect();
    let exact: Vec<(Option<u64>, Option<u32>)> = sessions.iter().map(|s| (s.output_ms_ago, s.foreground.as_ref().map(|f| f.pid))).collect();
    for s in sessions.iter_mut() {
        s.output_ms_ago = s.output_ms_ago.map(|ms| {
            if ms < 1500 {
                0
            } else if ms < 5000 {
                1500
            } else {
                5000
            }
        });
        if let Some(f) = &mut s.foreground {
            f.pid = 0;
        }
    }
    // Within the integers a JSON number holds exactly everywhere.
    let tag = |json: serde_json::Result<Vec<u8>>| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hasher::write(&mut h, &json.unwrap_or_default());
        std::hash::Hasher::finish(&h) & ((1 << 53) - 1)
    };
    let tags = (tag(serde_json::to_vec(&*resp)), tag(serde_json::to_vec(&at_once)));
    let Response::State { sessions, .. } = resp else { return tags };
    for (s, (ms, pid)) in sessions.iter_mut().zip(exact) {
        s.output_ms_ago = ms;
        if let (Some(f), Some(pid)) = (&mut s.foreground, pid) {
            f.pid = pid;
        }
    }
    tags
}

// ---- Persistence: sessions survive dinod restarts (and reboots) by resuming each agent. ----

#[derive(Serialize, Deserialize, Clone, Default)]
struct SavedSession {
    id: String,
    name: String,
    launcher: String,
    args: Vec<String>,
    cwd: String,
    started_at: u64,
    agent_session: Option<String>,
    #[serde(default)]
    auto: AutoState,
    #[serde(default)]
    controls: Controls,
    #[serde(default)]
    scheduled: Option<String>,
    #[serde(default)]
    started_by: Option<String>,
    #[serde(default)]
    messaged_by: Option<String>,
    label: Option<String>,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    host: Option<String>,
    /// Its program exited on its own: it comes back ended, its last screen up, until resumed.
    #[serde(default)]
    ended: bool,
    #[serde(default)]
    exit_code: Option<u32>,
    #[serde(default)]
    route: Option<ProviderRoute>,
    #[serde(default)]
    instead_of: Option<ipc::InsteadOf>,
    /// See `Session::account`. Kept in dinod's private files (mode 600), as its key store is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    account: Vec<(String, String)>,
    /// A fork: the session and conversation it was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forked_from: Option<ipc::ForkedFrom>,
    /// Its own conversation isn't saved yet: starting it forks that conversation again (see
    /// `local_spec`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fork_pending: bool,
    /// A shell's: the agent typed into it, running as it was saved, to start there again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    typed: Option<typed::Typed>,
    /// See `Session::takes`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    takes: bool,
    /// A shell's: the agent last typed into it, which has ended (see `Session::was`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    was: Option<typed::Typed>,
}

fn saved_path(home: &Path) -> PathBuf {
    home.join("sessions.json")
}

fn load_saved(home: &Path) -> Vec<SavedSession> {
    std::fs::read(saved_path(home)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Where an ended session's last screen is to show it again after dinod restarts.
fn screens_dir(home: &Path) -> PathBuf {
    home.join("screens")
}

fn load_screen(home: &Path, id: &str) -> Vec<u8> {
    std::fs::read(screens_dir(home).join(id)).unwrap_or_default()
}

/// Running sessions' screens, kept so a dinod that crashes doesn't take them along.
fn live_screens_dir(home: &Path) -> PathBuf {
    screens_dir(home).join("live")
}

/// How much of a running session's screen is kept: its last lines, enough to see where it was.
const LIVE_HISTORY: usize = 500;
/// How often a running session's screen is written at most, and only when it printed since.
const LIVE_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// Keep each running session's recent screen on disk (each one at most every `LIVE_EVERY`, and
/// only if it printed since; `all` for a clean stop, now), so after a crash its pane shows where
/// it was before the agent resumes. Screens of sessions that are gone go.
fn save_live_screens(d: &Daemon, all: bool) {
    let sessions = d.sessions.lock().unwrap().clone();
    let dir = live_screens_dir(&d.home);
    for s in sessions.iter().filter(|s| s.host.is_none() && !s.pane.is_exited()) {
        let printed = *s.last_output.lock().unwrap();
        let mut saved = s.live_saved.lock().unwrap();
        let due = match (printed, *saved) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(p), Some(at)) => p > at && (all || at.elapsed() >= LIVE_EVERY),
        };
        if !due {
            continue;
        }
        let _ = std::fs::create_dir_all(&dir);
        if write_private(&dir.join(&s.id), &s.pane.replay(LIVE_HISTORY)).is_ok() {
            *saved = Some(Instant::now());
        }
    }
    for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".tmp") && !sessions.iter().any(|s| s.id == name && !s.pane.is_exited()) {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

/// `s`'s screen as it is, kept for the session about to take its place to show above its own.
fn keep_screen(d: &Daemon, s: &Session) {
    let dir = live_screens_dir(&d.home);
    let _ = std::fs::create_dir_all(&dir);
    let _ = write_private(&dir.join(&s.id), &s.pane.replay(LIVE_HISTORY));
}

/// What session `id` last showed: running, else once it had ended.
fn last_screen(d: &Daemon, id: &str) -> Vec<u8> {
    let live = std::fs::read(live_screens_dir(&d.home).join(id)).ok().filter(|b| !b.is_empty());
    live.map_or_else(|| load_screen(&d.home, id), |b| without_restart_marks(&b))
}

/// Write `bytes` to `path`, readable by this user only (prompts, paths and names are in dinod's
/// files): to `<path>.tmp` first, then renamed over it, so a reader never sees half of it.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    // `mode` only applies to a new file: one left over from before may be open to others.
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    io::Write::write_all(&mut f, bytes)?;
    drop(f);
    std::fs::rename(tmp, path)
}

/// Write the sessions to disk: running ones, and ended ones with their last screen, which stay
/// until the user resumes or removes them.
fn save(d: &Daemon) {
    if STOPPING.load(Ordering::SeqCst) {
        return;
    }
    let sessions = d.sessions.lock().unwrap().clone();
    let saved: Vec<SavedSession> = sessions.iter().map(|s| snapshot(d, s)).collect();
    let dir = screens_dir(&d.home);
    for s in sessions.iter().filter(|s| s.pane.is_exited() && !s.screen_saved.load(Ordering::Relaxed)) {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::create_dir_all(&dir);
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(dir.join(&s.id))
            .and_then(|mut f| io::Write::write_all(&mut f, &s.pane.replay(REPLAY.load(Ordering::Relaxed))));
        s.screen_saved.store(written.is_ok(), Ordering::Relaxed);
    }
    // A screen whose session was resumed or removed goes.
    for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        if !sessions.iter().any(|s| s.id == name && s.pane.is_exited()) {
            let _ = std::fs::remove_file(f.path());
        }
    }
    // Written only when it changed: it's saved every few seconds, and mostly it hasn't.
    static WRITTEN: Mutex<Option<(PathBuf, Vec<u8>)>> = Mutex::new(None);
    let (path, bytes) = (saved_path(&d.home), serde_json::to_vec_pretty(&saved).unwrap_or_default());
    let mut written = WRITTEN.lock().unwrap();
    if written.as_ref().is_none_or(|(p, b)| *p != path || *b != bytes) && write_private(&path, &bytes).is_ok() {
        *written = Some((path, bytes));
    }
}

/// Where session `s` starts again after dinod restarts (or crashes): a shell on this Mac where the
/// agent typed into it runs (it resumes its conversation there), else where the shell last was, if
/// that folder is still there; anything else where it started.
fn resume_folder(s: &Session) -> String {
    if s.agent_id == "shell" && s.host.is_none() {
        let typed = s.typed().and_then(|f| f.cwd);
        if let Some(here) = typed.or_else(|| s.pane.shared.cwd.lock().unwrap().clone()).filter(|p| Path::new(p).is_dir()) {
            return here;
        }
    }
    s.cwd.display().to_string()
}

/// Holds no lock of `s`'s while it reads its screen: the pane's reader takes them holding the
/// screen's.
fn snapshot(d: &Daemon, s: &Session) -> SavedSession {
    // The mode it's in, which it may have switched to since it started: what it resumes in. A
    // shell's own: its typed agent's go with it (`typed`).
    let controls = if s.agent_id == "shell" { s.controls.clone() } else { mode::current(d, s) };
    // A shell's agent typed there, and its conversation, start again in the shell (see `typed`):
    // the shell itself has none of its own.
    let typed = typed::saved(d, s);
    // Released before the session's other locks are taken (see `state`).
    let agent_session = if s.agent_id == "shell" {
        None
    } else {
        let mut agent_session = s.agent_session.lock().unwrap();
        if agent_session.is_none() {
            *agent_session = conversation_of(s);
        }
        agent_session.clone()
    };
    let auto = s.auto.lock().unwrap().clone();
    let messaged_by = s.messaged_by.lock().unwrap().clone();
    let label = s.label.lock().unwrap().clone();
    SavedSession {
        id: s.id.clone(),
        name: s.name.clone(),
        launcher: s.launcher.clone(),
        args: s.args.clone(),
        cwd: resume_folder(s),
        started_at: s.started_at,
        agent_session,
        auto,
        controls,
        scheduled: s.scheduled.clone(),
        started_by: s.started_by.clone(),
        messaged_by,
        label,
        pinned: s.pinned.load(Ordering::Relaxed),
        host: s.host.clone(),
        // Its conversation running elsewhere, it's as one running: the next dinod goes on with it.
        // Nor is one that died, about to come back.
        ended: s.pane.is_exited() && !s.waits && !killed::comes_back(d, s),
        exit_code: s.pane.exit_code(),
        route: s.route.clone(),
        instead_of: s.instead_of.clone(),
        account: s.account.clone(),
        forked_from: s.forked_from.lock().unwrap().clone(),
        fork_pending: s.fork_pending.load(Ordering::Relaxed),
        was: s.was.lock().unwrap().clone().filter(|_| typed.is_none()),
        typed,
        takes: s.takes.load(Ordering::Relaxed),
    }
}

/// Session `id` for a client to attach to: while a restart replaces it, the new one as soon as
/// it's in the list, else the old one (marked `replaced`, for the client to wait on).
fn attachable(d: &Daemon, id: &str) -> Option<Arc<Session>> {
    let sessions = d.sessions.lock().unwrap();
    let mut same = sessions.iter().filter(|s| s.id == id);
    let first = same.next().cloned();
    if first.as_ref().is_some_and(|s| s.replaced.load(Ordering::Relaxed)) {
        return same.next().cloned().or(first);
    }
    first
}

/// Run session `id` with `controls` from now on: stop its agent and resume the conversation
/// with them, under the same id. Attached clients see the socket drop without an exit and
/// reattach (see `dino attach`), so the terminal carries on.
fn restart(d: &Daemon, id: &str, controls: Controls) -> anyhow::Result<()> {
    restart_with(d, id, |saved| {
        if saved.controls.model != controls.model {
            d.proxy.stats.reset_context(id);
        }
        saved.controls = controls;
        if saved.ended {
            saved.args = reopened(d, &saved.launcher, std::mem::take(&mut saved.args));
        }
    })
}

/// Stop session `id`'s agent and start it again as `change` makes what it was started with.
fn restart_with(d: &Daemon, id: &str, change: impl FnOnce(&mut SavedSession)) -> anyhow::Result<()> {
    restart_saying(d, id, None, change)
}

/// The same, saying `why` (see `Launch::why`).
fn restart_saying(d: &Daemon, id: &str, why: Option<String>, change: impl FnOnce(&mut SavedSession)) -> anyhow::Result<()> {
    let s = d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned().ok_or_else(|| anyhow::anyhow!("no session {id}"))?;
    // Two at once (Resume, just as dino starts it again) would start two agents.
    anyhow::ensure!(!s.replaced.swap(true, Ordering::SeqCst), "{} is starting again already", s.name);
    // Not holding the sessions' lock: it reads the screen (see `snapshot`).
    let mut saved = snapshot(d, &s);
    // Starting the new agent can take seconds on a busy Mac. A client reattaching meanwhile
    // waits for it, this one being `replaced`: attached to this one, it would see it end, gone
    // from the list by then, and take that for the session's removal, closing its terminal.
    // Dropping the subscribers ends each client's stream without the exit the dying agent would send.
    s.subscribers.lock().unwrap().clear();
    runner::leaving(d, s.pane.pid().filter(|_| !s.pane.is_exited()));
    s.pane.kill();
    // The builds its agent left in the background: the one taking its place can't see them.
    if s.host.is_none() {
        procs::stop_session(&d.home, id, true);
    }
    d.proxy.stats.restarted(id);
    change(&mut saved);
    saved.ended = false;
    saved.exit_code = None;
    let (cols, rows) = s.pane.size();
    let launch = Launch { cols, rows, why, ..Launch::of(saved) };
    let spawned = spawn(d, launch);
    // The new one takes the old one's place, so the session never drops out of the list.
    take_place(d, &s);
    if spawned.is_err() {
        // Nothing takes its place: it stays, ended, for its clients to show as such.
        s.replaced.store(false, Ordering::Relaxed);
    }
    save(d);
    spawned.map(|_| ())
}

/// The session just spawned with `old`'s id replaces `old` in the list, at its position.
fn take_place(d: &Daemon, old: &Arc<Session>) {
    let mut sessions = d.sessions.lock().unwrap();
    let i = sessions.iter().position(|o| Arc::ptr_eq(o, old));
    let j = sessions.iter().rposition(|o| o.id == old.id && !Arc::ptr_eq(o, old));
    if let (Some(i), Some(j)) = (i, j) {
        let new = sessions.remove(j);
        sessions[if j < i { i - 1 } else { i }] = new;
    }
}

/// Start session `id`'s program again after it ended: the agent resumes its conversation, a
/// shell starts afresh, in the same place.
fn resume(d: &Daemon, id: &str) -> anyhow::Result<()> {
    let s = d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned().ok_or_else(|| anyhow::anyhow!("no session {id}"))?;
    if s.replaced.load(Ordering::SeqCst) {
        return Ok(());
    }
    // A shell at its prompt, its agent gone: that one, on its conversation.
    anyhow::ensure!(s.pane.is_exited() || agent_left(&s).is_some(), "{} is still running", s.name);
    if let Some(e) = start_again(d, &s)? {
        anyhow::bail!("its conversation runs {}. It goes on here when that ends; Continue Here Now, in its menu, ends that one first", e.place);
    }
    Ok(())
}

/// The agent that was typed into shell `s`, back at its prompt since.
fn agent_left(s: &Session) -> Option<typed::Typed> {
    let at_prompt = s.agent_now() == "shell" && s.pane.foreground().is_none_or(|fg| Some(fg) == s.pane.pid());
    s.was.lock().unwrap().clone().filter(|_| at_prompt)
}

/// Start `s`'s ended agent again; what runs its conversation elsewhere, which it then waits for.
fn start_again(d: &Daemon, s: &Arc<Session>) -> anyhow::Result<Option<ipc::RunningElsewhere>> {
    if let Some(was) = agent_left(s) {
        if let Some(there) = typed::suspended(s, &was) {
            anyhow::bail!("{} {there}", was.agent);
        }
        let there = was.conversation.as_deref().and_then(|c| runner::elsewhere(d, &was.agent, c, &s.id));
        let agent = was.agent.clone();
        typed::bring_back(d, s, was, s.pane.shared.prompts.load(Ordering::Relaxed), None);
        anyhow::ensure!(s.back.lock().unwrap().is_some(), "{agent} {}", killed::became(s).unwrap_or_default());
        // Whatever stands half typed at its prompt goes, and a new prompt is drawn.
        s.new_prompt();
        return Ok(there);
    }
    if !s.waits {
        // In the mode it was last in, which it may have switched to since it started.
        restart(d, &s.id, mode::current(d, s))?;
    }
    let now = d.sessions.lock().unwrap().iter().find(|o| o.id == s.id && !o.replaced.load(Ordering::Relaxed)).cloned();
    Ok(now.filter(|n| n.waits).and_then(|n| n.elsewhere.lock().unwrap().clone()))
}

fn restore(d: &Daemon, saved: Vec<SavedSession>) {
    let max_id = saved.iter().filter_map(|s| s.id.parse::<u64>().ok()).max().unwrap_or(0);
    d.next_id.fetch_max(max_id + 1, Ordering::Relaxed);
    // Their usage so far, for their meters (see `spawn`), read for all of them at once: the
    // conversation a shell's typed agent is on, else its own.
    // (Not of those handed over by the dinod before: the proxy's count of them came along.)
    let resumed = saved.iter().filter(|s| !handover::has(&s.id));
    stats::read_ahead(&resumed.map(|s| (s.id.clone(), s.started_at, s.typed.as_ref().and_then(|t| t.conversation.clone()).or_else(|| s.agent_session.clone()))).collect::<Vec<_>>());
    // Shells whose agent was typed there first: one of dino's sessions on the same conversation
    // leaves it to them. Then in the order they were in.
    let order: HashMap<String, usize> = saved.iter().enumerate().map(|(i, s)| (s.id.clone(), i)).collect();
    let (typed, rest): (Vec<_>, Vec<_>) = saved.into_iter().partition(|s| s.typed.is_some());
    for mut s in typed.into_iter().chain(rest) {
        // A run that answers one prompt was given it as it started, and would only fail without:
        // cut short, it comes back ended, to open on its conversation.
        let one_shot = d.launcher(&s.launcher).and_then(|l| agent(&l.agent_id)).is_some_and(|a| a.is_one_shot(&s.args));
        s.ended |= one_shot && !handover::has(&s.id);
        if let Err(e) = spawn(d, Launch::of(s.clone())) {
            eprintln!("restore {} ({}): {e}", s.id, s.name);
        }
    }
    d.sessions.lock().unwrap().sort_by_key(|s| order.get(&s.id).copied().unwrap_or(usize::MAX));
    stats::done();
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `prompt` for `agent_id` to start on: most take it as their last argument.
fn prompt_args(agent_id: &str, prompt: String) -> Vec<String> {
    match agent(agent_id) {
        Some(a) => a.prompt_args(prompt),
        None => vec![prompt],
    }
}

/// The conversation `s`'s agent is on, looked at now, for agents that name it only as they go.
fn conversation_of(s: &Session) -> Option<String> {
    s.host.is_none().then(|| s.adapter()?.conversation_of(s.agent_pid()?)).flatten()
}

/// What another session of its agent messages it by (see `Agent::peer_name`), while it runs here.
fn peer_name_of(s: &Session) -> Option<String> {
    (s.host.is_none() && !s.pane.is_exited()).then(|| s.adapter()?.peer_name(s.agent_pid()?)).flatten()
}

/// `s` is on this Mac, and dino follows its agent's own record of its turns (see `codex`).
fn watched(s: &Session) -> bool {
    s.host.is_none() && s.adapter().is_some_and(|a| a.status_source() == StatusSource::Rollout)
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

// ---- Continue anything: sessions dino didn't start. ----

/// Found sessions minus the ones dino itself is running, or that run inside its shells, and the
/// ones the user hid (only those, with `hidden`). Of the finished ones, the newest `limit`, or
/// those matching `query` or among `said` (see `history::finished`). Also whether older ones were
/// left out, and how many are hidden.
fn discover(d: &Daemon, cloud: bool, running_only: bool, limit: Option<usize>, query: &str, hidden: bool, said: &HashMap<String, Said>) -> (Vec<FoundSession>, bool, usize) {
    let sessions = d.sessions.lock().unwrap().clone();
    // The conversations of dino's sessions are listed as those, wherever they run (see `runner`).
    let mut ours: Vec<String> = sessions.iter().filter_map(|s| s.agent_session.lock().unwrap().clone()).collect();
    let shown_here = ours.clone();
    // Of an archived one's nothing is in the list: it's found when something runs it.
    ours.extend(d.archived.lock().unwrap().iter().filter_map(|a| a.saved.agent_session.clone()));
    // Its own sessions' processes (and anything this dinod runs) are its own, wherever they run.
    let mut roots: Vec<u32> = sessions.iter().filter_map(|s| s.pane.pid()).collect();
    roots.push(std::process::id());
    let mut running = found::scan(&roots, &|f| shown_here.contains(&f.session_id));
    // Agents in tmux panes: which pane, and whether they're asking.
    tmux::place(&mut running);
    let hid = hidden::load(&d.home);
    let shown = running.len();
    running.retain(|f| hid.has(f) == hidden);
    let count = hid.conversations() + if hidden { running.len() } else { shown - running.len() };
    let (mut out, mut more) = match (running_only, hidden) {
        (true, _) => (vec![], false),
        // Hidden ones, however old.
        (false, true) => (history(d, None, query, said).0, false),
        (false, false) => history(d, limit, query, said),
    };
    out.retain(|f| !ours.contains(&f.session_id) && hid.has(f) == hidden);
    if let Some(n) = limit.filter(|_| !hidden) {
        more |= out.len() > n;
        out.truncate(n);
    }
    out.splice(0..0, running);
    if cloud && !hidden {
        out.extend(found::cloud(&|id| d.launcher(id).map(|l| PathBuf::from(&l.program))));
    }
    (out, more, count)
}

/// The conversations on disk nothing runs (`history::finished`). What's read of them is kept in
/// dino's folder between runs. Asked for the newest few, it reads the rest once in the background,
/// so a search through all of them needn't wait for that.
fn history(d: &Daemon, limit: Option<usize>, query: &str, said: &HashMap<String, Said>) -> (Vec<FoundSession>, bool) {
    static READ_ALL: std::sync::Once = std::sync::Once::new();
    let file = history_kept(d);
    let found = dino_core::history::finished(&found::live(), limit, query, said);
    let read_all = limit.is_none() || !query.trim().is_empty();
    READ_ALL.call_once(|| {
        if !read_all {
            let file = file.clone();
            std::thread::spawn(move || {
                dino_core::history::finished(&[], None, "", &HashMap::new());
                keep_history(&file);
            });
        }
    });
    std::thread::spawn(move || keep_history(&file));
    found
}

/// Where what dinod read of conversations is kept between runs, read in on the first call.
fn history_kept(d: &Daemon) -> PathBuf {
    static LOADED: std::sync::Once = std::sync::Once::new();
    let file = d.home.join("history-cache.json");
    LOADED.call_once(|| dino_core::history::load_cache(&file));
    file
}

/// Where `query` was said in conversations (`said::said`): which of them are listed is read from
/// what's kept of them, as `history` does.
fn history_said(d: &Daemon, query: &str) -> Option<HashMap<String, Said>> {
    history_kept(d);
    dino_core::said::said(query)
}

/// Keep what dinod read of conversations for its next run (`history::keep_cache`), one at a time.
fn keep_history(file: &Path) {
    static KEEPING: Mutex<()> = Mutex::new(());
    let _one = KEEPING.lock().unwrap();
    if let Err(e) = dino_core::history::keep_cache(file) {
        eprintln!("dinod: couldn't keep what it read of conversations in {}: {e}", file.display());
    }
}

/// Hand a session over to dino. A running one is left to finish its current turn, stopped, and
/// resumed here with the same conversation, folder, flags and account; its old terminal gets a
/// note. A conversation a dino session already has continues in that session, not a second one.
fn adopt(d: &Daemon, f: FoundSession, cwd: Option<String>) -> anyhow::Result<String> {
    let Some(a) = agent(&f.agent) else { anyhow::bail!("dino can't continue {} sessions yet", f.agent) };
    let launcher = a.id().to_string();
    if f.source == Source::Cloud {
        return spawn(d, Launch::new(&launcher, a.cloud_args(&f.session_id), cwd.or(f.cwd.clone())));
    }
    // Asked again: it may have ended since the app listed it, and its number be another's.
    let now = f.pid.filter(|_| f.source == Source::Running).and_then(|pid| a.running(&dino_core::procinfo::processes()).into_iter().find(|r| r.pid == Some(pid)));
    // One whose conversation dino can't tell (see `found::Unsure`) has nothing to continue here:
    // stopping it would leave its conversation for a new one. Asked of it now too, whatever the
    // app asking had.
    if let Some(u) = f.unsure.as_ref().or_else(|| now.as_ref()?.unsure.as_ref()) {
        anyhow::bail!("{} It keeps running in {}.", u.why, f.terminal.as_deref().unwrap_or("its terminal"));
    }
    anyhow::ensure!(now.as_ref().is_none_or(|r| r.session_id == f.session_id), "it's on another conversation by now, so it's left running where it is");
    let running = now.as_ref().and_then(|r| r.pid);
    let in_place = f.args.iter().any(|a| a == dino_core::agent::SETTINGS_IN_PLACE);
    anyhow::ensure!(!in_place, "it runs with settings given on its command line, which dino doesn't keep (they may hold keys): it's left where it is");
    let held = holder(d, &f.session_id, false);
    // It's that session's already, whose agent goes on.
    if let Some(h) = held.as_ref().filter(|h| !h.pane.is_exited()) {
        return Ok(h.id.clone());
    }

    // Whatever would stop it starting here is checked before the running one is stopped: a
    // conversation is never left with nothing running it.
    launcher_for(d, &launcher, running)?;
    if let Some(dir) = &f.cwd {
        anyhow::ensure!(Path::new(dir).is_dir(), "{dir} is gone, so it's left running where it is");
    }
    let account = running.map(|pid| account_of(&f.agent, pid)).unwrap_or_default();
    let mut tty = None;
    // Claude's and Codex's own records say who runs a conversation: its session here waits for
    // that one, and ends it (see `runner::watch`). Another agent's don't, and it's ended here.
    if let Some(pid) = running.filter(|_| runner::elsewhere(d, &f.agent, &f.session_id, "").is_none()) {
        anyhow::ensure!(a.busy(pid) != Some(true), "it's still working; try again when its turn finishes");
        tty = tty_of(pid);
        runner::leaving(d, Some(pid));
        stop(pid, 5)?;
    }
    if let Some(h) = held {
        continue_here(d, &h)?;
        return Ok(h.id.clone());
    }
    let id = d.next_id.fetch_add(1, Ordering::Relaxed).to_string();
    let restore = SavedSession {
        id: id.clone(),
        name: session_name(&f.title),
        launcher: launcher.clone(),
        // It keeps whatever the conversation ran with.
        args: f.args.clone(),
        cwd: f.cwd.clone().unwrap_or_else(|| home().display().to_string()),
        started_at: now_secs(),
        agent_session: Some(f.session_id.clone()),
        account,
        takes: true,
        ..Default::default()
    };
    let id = spawn(d, Launch::of(restore))?;
    if let Some(tty) = tty {
        moved_note(&tty, &f.title, &id);
    }
    Ok(id)
}

/// Tell whoever looks at the terminal an agent left (`tty`) where its conversation went.
fn moved_note(tty: &str, title: &str, id: &str) {
    let note = format!("\r\n\x1b[38;2;117;179;64m▲▲ dino\x1b[0m  \"{title}\" continues in dino (session {id}). Open dino, or run: dino attach {id}\r\n");
    let _ = std::fs::OpenOptions::new().write(true).open(tty).and_then(|mut t| io::Write::write_all(&mut t, note.as_bytes()));
}

/// What chose the account of agent `agent_id` running as `pid` (see `agent::account_env`).
fn account_of(agent_id: &str, pid: u32) -> Vec<(String, String)> {
    dino_core::procinfo::args_and_env(pid).map(|(_, env)| dino_core::agent::account_env(agent_id, &env)).unwrap_or_default()
}

/// Session `s`'s conversation goes on in it, whatever runs it elsewhere: that one is ended (see
/// `runner::watch`), and `s` waits for it.
fn continue_here(d: &Daemon, s: &Session) -> anyhow::Result<()> {
    if s.waits {
        s.takes.store(true, Ordering::Relaxed);
    } else if s.pane.is_exited() {
        restart_with(d, &s.id, |saved| saved.takes = true)?;
    }
    Ok(())
}

/// The session of dino's whose conversation `conversation` is: one running it first, else one that
/// ended on it. Not a run that answers one prompt and leaves; a shell it runs in, or is on its way
/// back to, only with `shells`.
fn holder(d: &Daemon, conversation: &str, shells: bool) -> Option<Arc<Session>> {
    let sessions = d.sessions.lock().unwrap();
    let on = |s: &Session| s.agent_session.lock().unwrap().clone().or_else(|| s.leaving()?.conversation);
    let is = |s: &&Arc<Session>| !s.replaced.load(Ordering::Relaxed) && on(s).as_deref() == Some(conversation);
    let held = sessions.iter().filter(is).filter(|s| (shells || s.agent_id != "shell") && !headless(&s.agent_id, &s.args, false, None));
    held.min_by_key(|s| s.pane.is_exited()).cloned()
}

/// Clients waiting on `StateChange` look again now.
fn bump(d: &Daemon) {
    *d.asked.0.lock().unwrap() += 1;
    d.asked.1.notify_all();
}

/// What has session `s`'s terminal right now, asked of its pty, when it isn't the session's own
/// program: what closing it would stop. Nothing for a session on an SSH host, whose foreground is
/// on the other side.
fn foreground_now(s: &Session) -> Option<ipc::ForegroundProcess> {
    if s.host.is_some() || s.pane.is_exited() {
        return None;
    }
    let fg = s.pane.foreground().filter(|fg| Some(*fg) != s.pane.pid())?;
    Some(ipc::ForegroundProcess { pid: fg, name: dino_core::procinfo::name(fg).unwrap_or_default() })
}

/// Notice agents typed by hand in dino's shells (each then the shell session's agent, see `typed`),
/// and when they exit back to the prompt.
fn watch_shells(d: &Daemon) {
    // Calls from an agent typed in a shell are written down while dinod still knows it's there.
    stats::flush(d);
    let shells: Vec<Arc<Session>> = d.sessions.lock().unwrap().iter().filter(|s| s.agent_id == "shell" && s.host.is_none() && !s.pane.is_exited()).cloned().collect();
    let settings = Settings::load();
    for s in shells {
        let fg = s.pane.foreground().filter(|fg| Some(*fg) != s.pane.pid());
        // In the middle of exec it's neither what it was nor what it will be: looked at once it is.
        if fg.is_some_and(dino_core::procinfo::execing) {
            continue;
        }
        // Asked before anything is looked at, and at each look: a child the shell has forked is
        // named for the shell until it execs the command, which keeps its pid. Another name is
        // another program, looked at again then, not at the next recheck.
        let fg_name = fg.and_then(dino_core::procinfo::name);
        if let Some(fg) = fg
            && follow_tmux(&s, fg, &fg_name)
        {
            continue;
        }
        // At its prompt in another folder: what an agent typed next gets is that folder's.
        if fg.is_none() && SHELL_FOLDERS.lock().unwrap().as_ref().and_then(|f| f.get(&s.id)) != Some(&shell_folder(&s)) {
            sync_shell_agents(d, &s, &settings);
        }
        let mut cut = false;
        let (due, gone, left) = {
            let mut i = s.inside.lock().unwrap();
            let mut gone = false;
            let mut left = None;
            if fg.is_none() {
                // Agents set the title, and change it again on the way out: put the shell's back.
                // So does a tmux client (its server's title, or the command line).
                if i.found.is_some() || i.tmux.is_some() {
                    *s.pane.shared.title.lock().unwrap() = i.before.clone().flatten();
                }
                // Back at the prompt: what an agent's hooks said of it went with it, and its own
                // records are read while they're fresh. Only after an agent: a read looks at every
                // agent's records on this Mac, and a loop forking `sleep` comes back here each time.
                if i.fg.is_some() || i.found.is_some() {
                    cut = killed::on_a_turn(d, &s);
                    let hooked = d.proxy.stats.agent_left(&s.id);
                    if hooked || i.found.is_some() {
                        stats::session_ended();
                    }
                }
                gone = i.found.is_some();
                left = i.found.clone().zip(i.since);
                // Taken at the prompt: an agent can retitle before a poll sees it start.
                *i = Inside { before: Some(s.pane.title()), ..Inside::default() };
            } else if i.before.is_none() {
                i.before = Some(s.pane.title());
            }
            (fg.is_some() && (i.fg != fg || i.fg_name != fg_name || i.checked.is_none_or(|t| t.elapsed() >= INSIDE_RECHECK)), gone, left)
        };
        if gone {
            // Back at its prompt, which says how the agent ended: it's typed again if it died.
            if let Some((f, (since, prompts))) = left {
                killed::left_shell(d, &s, &f, since, prompts, cut);
            }
            typed::left(d, &s);
        }
        let Some(fg) = fg.filter(|_| due) else { continue };
        // Settings → Agents and Keep as Terminal can leave it a plain program.
        let mut found = if typed::followed(&settings, &s.id) { found::inside(fg) } else { None };
        // Asking the user (a permission or trust dialog): its own status only says busy.
        if let Some(f) = found.as_mut().filter(|f| ["claude", "codex"].contains(&f.agent.as_str()) || agent(&f.agent).is_some_and(|a| a.asks_on_screen()))
            && found::asking(&f.agent, f.pid, &s.pane.text(0))
        {
            f.status = Some("needs".into());
        }
        let mut i = s.inside.lock().unwrap();
        let before = i.before.take();
        let back = found.as_ref().is_some_and(|f| f.pid.is_some());
        // Not the agent it had: that one exited, and another program started between two looks, or
        // it's what's left of it, in front until its shell has seen it end.
        let gone = i.found.as_ref().is_some_and(|old| old.pid.is_some() && found.as_ref().is_none_or(|f| f.pid != old.pid || f.agent != old.agent));
        let same = i.found.as_ref().and_then(|f| f.pid) == found.as_ref().and_then(|f| f.pid);
        let left = i.found.clone().zip(i.since).filter(|_| gone);
        let since = i.since.filter(|_| same).or_else(|| back.then(|| (Instant::now(), s.pane.shared.prompts.load(Ordering::Relaxed))));
        *i = Inside { fg: Some(fg), fg_name, checked: Some(Instant::now()), found: found.clone(), since, before, ..Inside::default() };
        drop(i);
        if let Some((f, (since, prompts))) = left {
            killed::left_shell(d, &s, &f, since, prompts, killed::on_a_turn(d, &s));
        }
        if gone {
            typed::left(d, &s);
        }
        if let Some(f) = &found {
            killed::there(d, &s, f);
            typed::seen(d, &s, f);
        }
    }
}

/// When shell `s`'s foreground `fg` is a tmux client: follow what it shows, asked of its own
/// server each look (read-only). The tab takes the active pane's folder and the window's name;
/// the shell's own come back at its next prompt. False when `fg` isn't a tmux client.
fn follow_tmux(s: &Session, fg: u32, fg_name: &Option<String>) -> bool {
    // The same foreground: the same process, still the same program (see `watch_shells`).
    let same = |i: &Inside| i.fg == Some(fg) && i.fg_name == *fg_name;
    let known = {
        let i = s.inside.lock().unwrap();
        same(&i).then(|| i.tmux.as_ref().map(|t| t.0.clone())).flatten()
    };
    // A new foreground is looked at once; one that isn't tmux is left to the agent check.
    let client = match known {
        Some(c) => c,
        None if same(&s.inside.lock().unwrap()) => return false,
        None => match tmux::client(fg) {
            Some(c) => c,
            None => return false,
        },
    };
    let view = tmux::view(fg, &client.0, &client.1);
    if let Some(v) = &view {
        if let Some(path) = &v.path {
            *s.pane.shared.cwd.lock().unwrap() = Some(path.clone());
        }
        *s.pane.shared.title.lock().unwrap() = Some(v.label.clone());
    }
    let bells = s.pane.shared.bells.load(Ordering::Relaxed);
    let notices = s.pane.shared.notices.load(Ordering::Relaxed);
    // Which windows rang, asked before the session's state is locked: tmux may be slow to answer.
    let rang = {
        let i = s.inside.lock().unwrap();
        let counted = if same(&i) { i.alerts.bells } else { bells };
        view.as_ref().filter(|_| bells > counted).map(tmux::rang)
    };
    let mut i = s.inside.lock().unwrap();
    if !same(&i) {
        let before = i.before.take().or_else(|| Some(s.pane.title()));
        // From here on: what rang before the client started isn't tmux's.
        let alerts = TmuxAlerts { bells, notices, ..TmuxAlerts::default() };
        *i = Inside { fg: Some(fg), fg_name: fg_name.clone(), checked: Some(Instant::now()), found: None, since: None, before, tmux: None, alerts };
    }
    if let Some(v) = &view {
        // A bell: tmux says which windows rang. A notification only comes through from the pane
        // showing (passthrough is for visible panes), so it's that one's.
        if bells > i.alerts.bells {
            let rang = rang.unwrap_or_default();
            // Only other windows keep the flag: none set means the one showing rang.
            let text = format!("Bell in tmux {}", if rang.is_empty() { v.window() } else { rang.join(", ") });
            i.alerts.push(text);
        }
        if notices > i.alerts.notices {
            let text = s.pane.shared.notice.lock().unwrap().clone().unwrap_or_default();
            i.alerts.push(format!("{} (tmux {})", text, v.window()));
        }
    }
    i.alerts.bells = bells;
    i.alerts.notices = notices;
    i.tmux = Some((client, view));
    true
}

/// Linux: the terminal its standard input is, from `/proc` (no `ps` needed).
#[cfg(target_os = "linux")]
fn tty_of(pid: u32) -> Option<String> {
    let t = std::fs::read_link(format!("/proc/{pid}/fd/0")).ok()?.to_str()?.to_string();
    (t.starts_with("/dev/pts/") || t.starts_with("/dev/tty")).then_some(t)
}

#[cfg(target_os = "macos")]
fn tty_of(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps").args(["-o", "tty=", "-p", &pid.to_string()]).output().ok()?;
    let tty = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!tty.is_empty() && tty != "??").then(|| format!("/dev/{tty}"))
}

/// Process `pid` stopped: SIGTERM, then SIGKILL if it hasn't exited in `secs`. That one alone, not
/// what has its number once it's gone.
fn stop(pid: u32, secs: u64) -> anyhow::Result<()> {
    let Some(p) = dino_core::procinfo::process(pid) else { return Ok(()) };
    let alive = || dino_core::procinfo::alive(pid, p.started_us);
    for (sig, ms) in [(libc::SIGTERM, secs * 1000), (libc::SIGKILL, 200)] {
        if alive() {
            // SAFETY: a signal to a process just seen to be the one it was.
            unsafe { libc::kill(pid as libc::pid_t, sig) };
        }
        let since = Instant::now();
        while alive() && since.elapsed().as_millis() < ms.into() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    anyhow::ensure!(!alive(), "couldn't stop process {pid}");
    Ok(())
}

/// "Pineapple memory word" → "pineapple-memory"
fn session_name(title: &str) -> String {
    let words: Vec<String> = title.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.to_lowercase()).collect();
    let mut name = String::new();
    for w in words {
        if !name.is_empty() && name.len() + w.len() + 1 > 16 {
            break;
        }
        if !name.is_empty() {
            name.push('-');
        }
        name.push_str(&w);
    }
    if name.is_empty() { "session".into() } else { name.chars().take(16).collect() }
}

/// End session `id` for good, closed (see `close`) or not.
fn kill(d: &Daemon, id: &str) -> bool {
    d.proxy.forget_remote(id);
    let s = {
        let mut sessions = d.sessions.lock().unwrap();
        sessions.iter().position(|s| s.id == id).map(|i| sessions.remove(i))
    };
    let s = s.or_else(|| {
        let mut closed = d.closed.lock().unwrap();
        closed.iter().position(|c| c.session.id == id).map(|i| closed.remove(i).session)
    });
    match s {
        Some(s) => {
            end(d, &s);
            true
        }
        None => false,
    }
}

/// What ending session `s` takes, once it's out of every list.
fn end(d: &Daemon, s: &Arc<Session>) {
    let id = &s.id;
    // Gone for good: no session that takes its id later is WhatsApp's receiver.
    if peers::is_receiver(d, id) {
        peers::receiver_off(d);
    }
    // A tmux client in it: detach it first, so its server only sees a client leave. Asked
    // with no lock held, and given up on if its server doesn't answer.
    let view = s.inside.lock().unwrap().tmux.as_ref().and_then(|t| t.1.clone());
    if let Some(v) = view {
        tmux::detach(&v);
    }
    runner::leaving(d, s.pane.pid().filter(|_| !s.pane.is_exited()));
    s.pane.kill();
    // What it started outside its terminal, too.
    if s.host.is_none() {
        procs::stop_session(&d.home, id, false);
    }
    dino_core::agent::qwen::forget(id);
    forget_session_files(id);
    // Its conversation's record, if nothing was said in it, once its program is gone.
    d.ending.lock().unwrap().push(s.clone());
    d.previews.lock().unwrap().retain(|p| {
        if p.session == *id {
            p.stop();
        }
        p.session != *id
    });
}

/// Conversation `conversation` while an agent is being started on it (see `spawn`), in
/// `Daemon::starting` until this is dropped.
struct Starting<'a> {
    d: &'a Daemon,
    conversation: String,
}

impl<'a> Starting<'a> {
    fn new(d: &'a Daemon, conversation: String) -> Self {
        d.starting.lock().unwrap().insert(conversation.clone());
        Self { d, conversation }
    }
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        self.d.starting.lock().unwrap().remove(&self.conversation);
    }
}

/// A program runs on conversation `conversation`, in a session listed or closed.
fn in_use(d: &Daemon, conversation: &str) -> bool {
    let on = |s: &Session| !s.pane.is_exited() && s.agent_session.lock().unwrap().as_deref() == Some(conversation);
    d.sessions.lock().unwrap().iter().any(|s| on(s)) || d.closed.lock().unwrap().iter().any(|c| on(&c.session))
}

/// Remove the record dino began a conversation with when nothing was said in it (see
/// `Agent::unused_record`): Pi's, which its `-c` would otherwise continue over the user's last
/// real conversation (#146). Once each session's program has ended: ended for good (`ending`;
/// all of them when `stopped`, every program stopped), or on its own, kept to resume, which
/// begins it again. Never while a program has it open or one is starting on it: Pi, having
/// opened it, would write on where it was, without its first line.
fn drop_unused(d: &Daemon, stopped: bool) {
    let ended: Vec<Arc<Session>> = {
        let mut ending = d.ending.lock().unwrap();
        let (ended, left) = std::mem::take(&mut *ending).into_iter().partition(|s| stopped || s.pane.is_exited());
        *ending = left;
        ended
    };
    let kept: Vec<Arc<Session>> = d.sessions.lock().unwrap().iter().filter(|s| s.pane.is_exited() && !s.replaced.load(Ordering::Relaxed)).cloned().collect();
    for s in ended.iter().chain(&kept) {
        if s.host.is_some() || s.looked_unused.swap(true, Ordering::Relaxed) {
            continue;
        }
        let (Some(a), Some(c)) = (agent(&s.agent_id), s.agent_session.lock().unwrap().clone()) else { continue };
        // Held while it's removed: an agent starting on it meanwhile waits, and begins it again.
        let starting = d.starting.lock().unwrap();
        if starting.contains(&c) || in_use(d, &c) {
            continue;
        }
        if let Some(record) = a.unused_record(&c)
            && std::fs::remove_file(&record).is_ok()
        {
            eprintln!("{} dinod: removed {}, a conversation nothing was said in", stamp(), record.display());
        }
    }
}

/// A session closed with time to undo it.
struct Closed {
    session: Arc<Session>,
    /// Where it was in the list, to come back there.
    at: usize,
    /// Which close this is: a timer left from one undone doesn't end the next.
    close: u64,
    /// When it ends for good.
    until: Instant,
}

/// Close session `id` for everyone, as `kill` does, but keep its program and screen unseen for
/// `undo_ms` (see `reopen`); then it ends as killed. One sleeping thread per close, nothing polls.
fn close(d: &Arc<Daemon>, id: &str, undo_ms: u64) -> bool {
    if undo_ms == 0 {
        return kill(d, id);
    }
    let found = {
        let mut sessions = d.sessions.lock().unwrap();
        sessions.iter().position(|s| s.id == id).map(|at| (at, sessions.remove(at)))
    };
    let Some((at, session)) = found else { return false };
    // Its clients stop showing it, told it's gone as for a kill (see `ended_note`).
    for (_, tx) in session.subscribers.lock().unwrap().drain(..) {
        let _ = tx.send(Vec::new());
    }
    static CLOSES: AtomicU64 = AtomicU64::new(0);
    let close = CLOSES.fetch_add(1, Ordering::Relaxed);
    d.closed.lock().unwrap().push(Closed { session, at, close, until: Instant::now() + std::time::Duration::from_millis(undo_ms) });
    let d2 = d.clone();
    let spawned = std::thread::Builder::new().name("close-undo".into()).spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(undo_ms));
        let due = {
            let mut closed = d2.closed.lock().unwrap();
            closed.iter().position(|c| c.close == close).map(|i| closed.remove(i))
        };
        if let Some(c) = due {
            d2.proxy.forget_remote(&c.session.id);
            end(&d2, &c.session);
        }
    });
    if spawned.is_err() {
        // Not kept with nothing to end it: ended now.
        kill(d, id);
    }
    true
}

/// Bring back session `id` closed with `close`, where it was in the list, as it was: clients
/// attach to the same program and screen.
fn reopen(d: &Daemon, id: &str) -> bool {
    let c = {
        let mut closed = d.closed.lock().unwrap();
        let Some(i) = closed.iter().position(|c| c.session.id == id) else { return false };
        closed.remove(i)
    };
    let mut sessions = d.sessions.lock().unwrap();
    let at = c.at.min(sessions.len());
    sessions.insert(at, c.session);
    true
}

fn session_cwd(d: &Daemon, id: &str) -> anyhow::Result<PathBuf> {
    Ok(local_session(d, id)?.cwd.clone())
}

/// Session `id`, if it runs on this Mac: what needs its checkout (changes, PRs, previews) doesn't
/// work over SSH.
fn local_session(d: &Daemon, id: &str) -> anyhow::Result<Arc<Session>> {
    let s = d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned().ok_or_else(|| anyhow::anyhow!("no session {id}"))?;
    if let Some(host) = &s.host {
        anyhow::bail!("Not available for sessions on {host}");
    }
    Ok(s)
}

/// Start (or restart) one of the session's dev servers. One run of each name per session. A
/// launch file names any program, so only the configuration the user saw and approved runs: the
/// file is read again here, and a change since then is refused rather than run unseen.
fn preview_start(d: &Daemon, id: &str, name: &str, approved: Option<&dino_core::preview::PreviewConfig>) -> anyhow::Result<()> {
    let cwd = session_cwd(d, id)?;
    let config = dino_core::preview::configs(&cwd)?
        .into_iter()
        .find(|c| c.name == name)
        .ok_or_else(|| anyhow::anyhow!("no dev server named {name} in .dino/launch.json or .claude/launch.json"))?;
    let approved = approved.ok_or_else(|| anyhow::anyhow!("start dev servers from dino's preview, so you can see what they run first"))?;
    anyhow::ensure!(*approved == config, "{} changed since you approved {name}: start it again to see what it runs now", config.source);
    let mut previews = d.previews.lock().unwrap();
    if let Some(i) = previews.iter().position(|p| p.session == id && p.config.name == name) {
        if previews[i].running() {
            return Ok(());
        }
        previews.remove(i);
    }
    previews.push(preview::Server::start(id, config)?);
    Ok(())
}

fn real(p: &Path) -> String {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().into_owned()
}

/// Every repo a session runs in, and each extra folder, once.
struct TreeCache {
    repos: Arc<Vec<ipc::RepoInfo>>,
    /// Changes when the tree does (see `Request::Tree`).
    version: String,
    at: Instant,
    refreshing: bool,
}

impl TreeCache {
    /// The tree for `folders`, reading worktrees for `max` at most. Some still to read: the next
    /// ask reads more, off the request, so the sidebar fills in a few seconds at a time.
    fn read(d: &Daemon, folders: Vec<String>, max: std::time::Duration) -> TreeCache {
        let mut fresh = TreeCache::new(tree_until(d, folders, Some(Instant::now() + max)));
        if fresh.repos.iter().any(|r| r.worktrees.iter().any(|w| w.reading)) {
            fresh.at = Instant::now().checked_sub(TREE_FRESH).unwrap_or(fresh.at);
        }
        fresh
    }

    fn new(repos: Vec<ipc::RepoInfo>) -> TreeCache {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        serde_json::to_vec(&repos).unwrap_or_default().hash(&mut h);
        TreeCache { repos: Arc::new(repos), version: format!("{:016x}", h.finish()), at: Instant::now(), refreshing: false }
    }
}

/// How old a tree may be before a request starts reading a new one. The app asks every few
/// seconds, so what it shows is at most this much plus one of its polls behind git.
const TREE_FRESH: std::time::Duration = std::time::Duration::from_millis(1500);

/// What the sidebar's tree shows changed (a session started or stopped, a worktree came or went):
/// the next ask reads git again instead of the cache, so a new session is filed under its repo and
/// worktree at once rather than listed loose until the cache's next read.
pub(crate) fn reshaped(d: &Daemon) {
    // dino may have made or removed a worktree: listed again now, not when the watch says.
    d.git.relist();
    let mut trees = d.trees.lock().unwrap();
    d.tree_gen.fetch_add(1, Ordering::Relaxed);
    trees.clear();
}

/// The tree for `folders`, from the last read: git runs (worktree lists, summaries) take tens to
/// hundreds of ms while agents make worktrees, so they happen off the request. The first ask for a
/// set of folders reads it in place, for `TREE_FIRST` at most.
fn cached_tree(d: &Arc<Daemon>, mut folders: Vec<String>) -> (Arc<Vec<ipc::RepoInfo>>, String) {
    folders.sort();
    let stale = {
        let mut trees = d.trees.lock().unwrap();
        match trees.get_mut(&folders) {
            Some(c) => {
                let stale = c.at.elapsed() >= TREE_FRESH && !c.refreshing;
                if stale {
                    c.refreshing = true;
                }
                Some((c.repos.clone(), c.version.clone(), stale))
            }
            None => None,
        }
    };
    match stale {
        Some((repos, version, refresh)) => {
            if refresh {
                let d = d.clone();
                let asked = d.tree_gen.load(Ordering::Relaxed);
                std::thread::spawn(move || {
                    let fresh = TreeCache::read(&d, folders.clone(), TREE_MORE);
                    let mut trees = d.trees.lock().unwrap();
                    if d.tree_gen.load(Ordering::Relaxed) == asked {
                        trees.insert(folders, fresh);
                    }
                });
            }
            (repos, version)
        }
        None => {
            let asked = d.tree_gen.load(Ordering::Relaxed);
            let fresh = TreeCache::read(d, folders.clone(), TREE_FIRST);
            let answer = (fresh.repos.clone(), fresh.version.clone());
            let mut trees = d.trees.lock().unwrap();
            if d.tree_gen.load(Ordering::Relaxed) != asked {
                return answer;
            }
            // Only the folders asked about lately: the app's current one and a few others.
            if trees.len() > 16 {
                trees.retain(|_, c| c.at.elapsed() < std::time::Duration::from_secs(60));
            }
            trees.insert(folders, fresh);
            answer
        }
    }
}

/// How long the first look at a set of folders reads git before answering: the rest of a repo
/// with a thousand worktrees is read by the looks after it, the app's sidebar is up meanwhile.
const TREE_FIRST: std::time::Duration = std::time::Duration::from_millis(1500);
/// How long each look after it reads (off the request) before the tree is shown again.
const TREE_MORE: std::time::Duration = std::time::Duration::from_secs(4);

#[cfg(test)]
fn tree(d: &Daemon, folders: Vec<String>) -> Vec<ipc::RepoInfo> {
    tree_until(d, folders, None)
}

/// `tree`, reading worktrees until `until` at most (see `gitstate::summaries`).
fn tree_until(d: &Daemon, folders: Vec<String>, until: Option<Instant>) -> Vec<ipc::RepoInfo> {
    // A shell is where it has `cd`d to (already resolved), not where it started.
    let mut dirs: Vec<String> = Vec::new();
    // Where each agent runs: always a row of its own, so the row a session is under is the folder
    // its agent is really in (an agent in ~/Movies is never shown as in your home folder).
    let mut agents: Vec<String> = Vec::new();
    for s in d.sessions.lock().unwrap().iter().filter(|s| s.host.is_none()) {
        let dir = s.pane.shared.cwd.lock().unwrap().clone().filter(|_| s.agent_id == "shell").unwrap_or_else(|| real(&s.cwd));
        if s.agent_id != "shell" {
            agents.push(dir.clone());
        }
        dirs.push(dir);
    }
    // A session's worktree stays after the session ends, until the user closes it.
    let made: Vec<String> = d.worktrees.lock().unwrap().iter().map(|w| real(&w.path)).collect();
    dirs.extend(made.iter().cloned());
    let owners = subagent_owners(d);
    dirs.extend(folders.iter().map(|f| real(Path::new(f))));
    // Shallowest first, so a folder comes before the folders inside it.
    dirs.sort_by_key(|d| d.len());
    dirs.dedup();
    let inside = |dir: &str, p: &str| dir == p || dir.strip_prefix(p).is_some_and(|r| r.starts_with('/'));
    // What's working where, read once and only when there's a worktree to ask about: each
    // program's folder and the folders above it, to look a worktree up in (a repo may have
    // a thousand).
    let me = std::process::id();
    let procs = std::sync::OnceLock::new();
    let working_in = |path: &str| -> Vec<String> {
        let by_dir: &HashMap<String, Vec<String>> = procs.get_or_init(|| {
            let mut by_dir: HashMap<String, Vec<String>> = HashMap::new();
            for (pid, name, cwd) in dino_core::procinfo::working_dirs() {
                if pid == me {
                    continue;
                }
                let mut p = cwd.as_str();
                loop {
                    by_dir.entry(p.to_string()).or_default().push(name.clone());
                    match p.rfind('/') {
                        Some(i) if i > 0 => p = &p[..i],
                        _ => break,
                    }
                }
            }
            by_dir
        });
        let mut names = by_dir.get(path).cloned().unwrap_or_default();
        names.sort();
        names.dedup();
        names
    };
    let mut repos: Vec<ipc::RepoInfo> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    for dir in dirs {
        if repos.iter().any(|r| r.worktrees.iter().any(|w| inside(&dir, &w.path))) {
            continue;
        }
        match gitstate::list(d, &dir) {
            Ok((mut w, paths)) if !w.is_empty() => {
                // Compared with what the main checkout has out.
                let base = w[0].branch.clone().unwrap_or_else(|| "HEAD".into());
                let base = if base == "HEAD" { worktree::head(Path::new(&w[0].path)) } else { base };
                let read = gitstate::summaries(d, &w, &paths, &base, until);
                let dino_dir = real(&worktree::worktrees_dir(Path::new(&w[0].path)));
                let now = now_secs();
                for ((w, path), (git, reading)) in w.iter_mut().zip(&paths).skip(1).zip(read) {
                    w.dino = made.contains(path);
                    let by_dino = w.dino || inside(path, &dino_dir);
                    w.made_by = if by_dino { Some("dino".into()) } else { worktree::made_by_path(path).map(String::from) };
                    w.users = working_in(path);
                    w.git = git;
                    w.reading = reading;
                    w.owner = owners.iter().find(|o| &o.0 == path).map(|o| o.1.clone());
                    w.in_use = !w.users.is_empty() || w.owner.as_ref().is_some_and(|o| o.running) || worktree::recently(w.git.as_ref().and_then(|g| g.changed), now);
                }
                let default_branch = default_branch(&w[0]);
                let path = w[0].path.clone();
                // `git worktree list` gives a checkout with no commits a HEAD of all zeros.
                let no_commits = w[0].head.as_deref().is_some_and(|h| h.bytes().all(|b| b == b'0'));
                repos.push(ipc::RepoInfo { name: base_name(&path), path, worktrees: w, default_branch: Some(default_branch), no_commits });
            }
            // A plain folder stands for everything under it (where a shell has `cd`d), except repos
            // and the folders agents run in, which get their own node.
            _ if !agents.contains(&dir) && plain.iter().any(|p| inside(&dir, p)) => {}
            _ => plain.push(dir),
        }
    }
    repos.extend(plain.into_iter().map(|path| ipc::RepoInfo { name: base_name(&path), path, worktrees: Vec::new(), default_branch: None, no_commits: false }));
    repos.sort_by_key(|r| r.name.to_lowercase());
    repos
}

/// The branch `main` (a repo's main checkout) is compared with for "on its default branch".
/// Checked out on main or master, that's taken as the default without asking git; otherwise
/// origin's HEAD is read once a minute at most.
fn default_branch(main: &worktree::Worktree) -> String {
    static KNOWN: Mutex<Option<HashMap<String, (Instant, String)>>> = Mutex::new(None);
    if let Some(b @ ("main" | "master")) = main.branch.as_deref() {
        return b.to_string();
    }
    let mut known = KNOWN.lock().unwrap();
    let known = known.get_or_insert_default();
    match known.get(&main.path) {
        Some((at, b)) if at.elapsed() < std::time::Duration::from_secs(60) => b.clone(),
        _ => {
            let b = dino_core::pr::default_branch(Path::new(&main.path));
            known.insert(main.path.clone(), (Instant::now(), b.clone()));
            b
        }
    }
}

/// A worktree's git summary, read again when older than a few seconds.
fn summary(d: &Daemon, path: &str, branch: Option<&str>, base: &str) -> Option<worktree::Summary> {
    if let Some(k) = d.summaries.lock().unwrap().get(path)
        && k.at.elapsed() < gitstate::FRESH
    {
        return k.summary.clone();
    }
    let s = worktree::summary(Path::new(path), branch, base).ok();
    d.summaries.lock().unwrap().insert(path.to_string(), gitstate::Known::unstamped(s.clone()));
    s
}

/// Its task list and background work, for the Tasks pane, and the prompts it scheduled, for the
/// sidebar. Nothing runs in a session that ended, and nothing it scheduled is left.
fn session_tasks(st: &dino_proxy::SessionStats, cwd: &Path, exited: bool) -> ipc::SessionTasks {
    let here = real(cwd);
    let now = dino_proxy::tasks::now();
    ipc::SessionTasks {
        todos: st.todos.iter().map(|t| ipc::TodoInfo { id: t.id.clone(), subject: t.subject.clone(), status: t.status.clone(), active: t.active.clone() }).collect(),
        subagents: st
            .subagents
            .iter()
            .map(|a| ipc::SubagentInfo {
                id: a.id.clone(),
                agent_type: a.agent_type.clone(),
                description: a.description.clone(),
                running: a.running && !exited,
                started: a.started,
                finished: a.finished,
                worktree: a.cwd.as_deref().map(|c| real(Path::new(c))).filter(|w| *w != here),
            })
            .collect(),
        background: st
            .background
            .iter()
            .map(|b| ipc::BackgroundInfo {
                id: b.id.clone(),
                kind: b.kind.clone(),
                description: b.description.clone(),
                command: b.command.clone(),
                running: b.running && !exited,
                started: b.started,
                finished: b.finished,
            })
            .collect(),
        crons: if exited {
            Vec::new()
        } else {
            st.crons
                .iter()
                .map(|c| ipc::CronInfo {
                    id: c.id.clone(),
                    schedule: c.schedule.clone(),
                    recurring: c.recurring,
                    prompt: c.prompt.clone(),
                    human: c.human.clone(),
                    next_due: schedule::cron_next(&c.schedule, now),
                })
                .collect()
        },
    }
}

/// A subagent that runs in a worktree of its own: which session started it and for what.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct SubagentWorktree {
    id: String,
    session: String,
    /// Symlinks resolved, as `tree` compares paths.
    worktree: String,
    description: Option<String>,
    agent_type: Option<String>,
    running: bool,
}

fn subagents_path(home: &Path) -> PathBuf {
    home.join("subagents.json")
}

/// A restart stops every agent, so none is running any more; worktrees removed since are gone.
fn load_subagents(home: &Path) -> Vec<SubagentWorktree> {
    let all: Vec<SubagentWorktree> = std::fs::read(subagents_path(home)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    all.into_iter().filter(|a| Path::new(&a.worktree).exists()).map(|a| SubagentWorktree { running: false, ..a }).collect()
}

fn save_subagents(home: &Path, all: &[SubagentWorktree]) {
    let _ = write_private(&subagents_path(home), &serde_json::to_vec_pretty(all).unwrap_or_default());
}

/// Worktree path → who made it: takes in what the sessions' hooks reported since last time.
pub(crate) fn subagent_owners(d: &Daemon) -> Vec<(String, worktree::Owner)> {
    let sessions: Vec<(String, bool)> = d.sessions.lock().unwrap().iter().map(|s| (s.id.clone(), !s.pane.is_exited())).collect();
    let mut all = d.subagents.lock().unwrap();
    let before = all.clone();
    for (id, _) in &sessions {
        for a in d.proxy.stats.session(id).subagents {
            // Only ones in a worktree of their own matter here; others run in the session's.
            let Some(cwd) = a.cwd.as_deref() else { continue };
            let rec = SubagentWorktree { id: a.id.clone(), session: id.clone(), worktree: real(Path::new(cwd)), description: a.description, agent_type: a.agent_type, running: a.running };
            match all.iter_mut().find(|o| o.id == rec.id) {
                Some(o) => *o = rec,
                None if Path::new(cwd).file_name().is_some_and(|n| n.to_string_lossy() == format!("agent-{}", rec.id)) => all.push(rec),
                None => {}
            }
        }
    }
    if *all != before {
        save_subagents(&d.home, &all);
    }
    all.iter()
        .map(|a| {
            let alive = sessions.iter().any(|(id, live)| *id == a.session && *live);
            let owner = worktree::Owner { session: a.session.clone(), description: a.description.clone(), agent_type: a.agent_type.clone(), running: a.running && alive };
            (a.worktree.clone(), owner)
        })
        .collect()
}

/// The subagent that made `worktree`.
fn subagent_of_worktree(d: &Daemon, worktree: &str) -> Option<ipc::SubagentView> {
    let path = real(Path::new(worktree));
    let (session, id) = {
        subagent_owners(d);
        let all = d.subagents.lock().unwrap();
        let a = all.iter().find(|a| a.worktree == path)?;
        (a.session.clone(), a.id.clone())
    };
    read_subagent(d, &session, &id)
}

/// Subagent `id` of `session`, and what it has said and done: read from its agent's transcript
/// each time, so a view that asks again follows it live. Also after its session is gone, while
/// dino remembers its worktree.
fn read_subagent(d: &Daemon, session: &str, id: &str) -> Option<ipc::SubagentView> {
    let s = d.sessions.lock().unwrap().iter().find(|s| s.id == session).cloned();
    let known = s.as_ref().and_then(|s| {
        let st = d.proxy.stats.session(session);
        let exited = s.pane.is_exited();
        let info = session_tasks(&st, &s.cwd, exited).subagents.into_iter().find(|a| a.id == id)?;
        let output = st.subagents.iter().find(|a| a.id == id).and_then(|a| a.output.clone());
        Some((info, output))
    });
    let (view, output) = match known {
        Some((a, output)) => (
            ipc::SubagentView { id: a.id, session: session.into(), worktree: a.worktree, agent_type: a.agent_type, description: a.description, running: a.running, task: None, conversation: None },
            output,
        ),
        None => {
            let a = d.subagents.lock().unwrap().iter().find(|a| a.id == id && a.session == session).cloned()?;
            let view =
                ipc::SubagentView { id: a.id, session: a.session, worktree: Some(a.worktree), agent_type: a.agent_type, description: a.description, running: false, task: None, conversation: None };
            (view, None)
        }
    };
    // Where the Agent tool said it writes; else under its session's conversation; else anywhere.
    // Only a plain file: the path comes from hook data, and a FIFO or a device would never
    // finish reading, holding up this request.
    let plain_file = |p: &PathBuf| p.metadata().is_ok_and(|m| m.is_file());
    let parent = s.as_ref().and_then(|s| s.agent_session.lock().unwrap().clone());
    let transcript = output
        .map(PathBuf::from)
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl") && plain_file(p))
        .or_else(|| parent.as_deref().and_then(|p| dino_core::transcript::claude_subagent_path(Some(p), id)))
        .or_else(|| dino_core::transcript::claude_subagent_path(None, id))
        .filter(plain_file);
    let Some(transcript) = transcript else { return Some(view) };
    // Subagents dino records are Claude's (its SubagentStart hooks).
    let conversation = agent("claude").and_then(|a| dino_core::history::page(a, &transcript, None));
    Some(ipc::SubagentView { task: dino_core::history::subagent_task(&transcript), conversation, ..view })
}

fn base_name(path: &str) -> String {
    Path::new(path).file_name().map_or(path.to_string(), |n| n.to_string_lossy().into_owned())
}

/// What `id` changed: a session in a worktree dino made since the worktree began (edits it
/// committed included), any other since the last commit of the checkout it runs in.
fn changes(d: &Daemon, id: &str) -> anyhow::Result<Response> {
    Ok(match changes_base(d, id)? {
        Ok((dir, base, label)) => Response::Changes { root: real(&dir), files: worktree::changes(&dir, &base)?, base: label, note: None },
        Err((cwd, note)) => Response::Changes { root: real(&cwd), base: String::new(), files: vec![], note: Some(note) },
    })
}

/// Where `id`'s changes are and what they're compared with: (checkout, base, base in words).
/// Not in a repo: its cwd and why.
type ChangesBase = Result<(PathBuf, String, String), (PathBuf, String)>;

fn changes_base(d: &Daemon, id: &str) -> anyhow::Result<ChangesBase> {
    let cwd = local_session(d, id)?.cwd.clone();
    Ok(match session_worktree(d, &cwd) {
        Some(w) => Ok((w.path, w.base, "where the worktree started".to_string())),
        None => match worktree::repo_root(&cwd) {
            Ok(root) => {
                let head = worktree::head(&root);
                Ok((root, head, "the last commit".to_string()))
            }
            Err(e) => Err((cwd, e.to_string())),
        },
    })
}

/// Claude's review of what `changes` shows for `id`.
fn review(d: &Daemon, id: &str) -> anyhow::Result<Vec<dino_core::review::Finding>> {
    let (dir, base, _) = changes_base(d, id)?.map_err(|(_, note)| anyhow::anyhow!(note))?;
    dino_core::review::run(id, &dir, &base)
}

/// The worktree dino made that `dir` is in: its commits count as changes too.
fn session_worktree(d: &Daemon, dir: &Path) -> Option<SessionWorktree> {
    d.worktrees.lock().unwrap().iter().find(|w| dir.starts_with(&w.path)).cloned()
}

// ---- Pull requests: one per session branch, found by polling gh. ----

fn pr_session(d: &Daemon, id: &str) -> anyhow::Result<Arc<Session>> {
    local_session(d, id)
}

/// Ask the agent to fix its PR's failed checks, with their logs.
fn pr_fix(d: &Daemon, id: &str) -> anyhow::Result<()> {
    let s = pr_session(d, id)?;
    anyhow::ensure!(!s.pane.is_exited(), "{id} has exited");
    let branch = pr::branch(&s.cwd).ok_or_else(|| anyhow::anyhow!("Not on a branch"))?;
    let msg = pr::fix_message(&s.cwd, &branch)?;
    send_input(&s, &msg, true)?;
    // Asked by hand: no automatic fix for the same push.
    if let Some(pr) = d.prs.lock().unwrap().get(id) {
        s.auto.lock().unwrap().fixed = Some((pr.number, pr.head.clone()));
    }
    Ok(())
}

/// A session's PR automation: the flags the user sets, and what it has done.
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
struct AutoState {
    pr: ipc::AutoPr,
    /// The PR and head commit a fix was last asked for: one per push.
    fixed: Option<(u32, String)>,
    /// The head commit a merge last failed on: tried again after the next push.
    merge_failed: Option<String>,
}

/// How long a merged or closed PR's session stays before it's archived (when the setting says
/// so): long enough to see it happen.
const CLOSE_AFTER_MERGE: std::time::Duration = std::time::Duration::from_secs(20);

/// How often a pushed branch without a PR is asked about while nothing new is pushed to it.
const PR_MISS_AGAIN: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How long after the user last typed in a session an automatic fix waits.
const LEAVE_THE_USER: std::time::Duration = std::time::Duration::from_secs(10);

/// Look up the PR from each live session's branch, and take the automatic steps that are due.
/// Sessions on the same branch share one lookup; on the default branch, detached, or without gh
/// there's none. Failures just mean no PR.
fn refresh_prs(d: &Daemon) {
    let mut misses = d.pr_poll.lock().unwrap();
    if dino_core::which("gh").is_none() {
        d.prs.lock().unwrap().clear();
        return;
    }
    let live: Vec<Arc<Session>> = d.sessions.lock().unwrap().iter().filter(|s| !s.pane.is_exited() && s.host.is_none()).cloned().collect();
    let mut looked_up: HashMap<(PathBuf, String), Option<ipc::PrInfo>> = HashMap::new();
    let mut found = HashMap::new();
    let mut with_pr = vec![];
    let old = d.prs.lock().unwrap().clone();
    let on: Vec<(Arc<Session>, PathBuf, String)> = live
        .into_iter()
        .filter_map(|s| {
            let root = worktree::repo_root(&s.cwd).ok()?;
            let branch = pr::branch(&root)?;
            Some((s, root, branch))
        })
        .collect();
    // A branch that had no PR is asked about again once it's pushed somewhere new, or after a few
    // minutes (a PR opened on the web); one never pushed has none. One with a PR, or with automatic
    // steps on, is asked every time.
    let watched: HashSet<(PathBuf, String)> = on
        .iter()
        .filter(|(s, ..)| {
            old.contains_key(&s.id) || {
                let a = s.auto.lock().unwrap();
                a.pr.fix || a.pr.merge
            }
        })
        .map(|(_, root, branch)| (root.clone(), branch.clone()))
        .collect();
    for (s, root, branch) in on {
        let key = (root.clone(), branch.clone());
        let pr = looked_up.entry(key.clone()).or_insert_with(|| {
            if branch == pr::default_branch(&root) {
                return None;
            }
            let watched = watched.contains(&key);
            let pushed = if watched { String::new() } else { pr::pushed(&root, &branch)? };
            if !watched && misses.get(&key).is_some_and(|(at, when)| *at == pushed && when.elapsed() < PR_MISS_AGAIN) {
                return None;
            }
            let pr = pr::view(&root, &branch).ok();
            match pr {
                None => misses.insert(key, (pushed, Instant::now())),
                Some(_) => misses.remove(&key),
            };
            pr
        });
        if let Some(pr) = pr {
            found.insert(s.id.clone(), pr.clone());
            with_pr.push((s, root, branch, pr.clone()));
        }
    }
    *d.prs.lock().unwrap() = found;
    misses.retain(|k, _| looked_up.contains_key(k));
    // One automatic step per PR, however many sessions share its branch.
    let mut acted = HashSet::new();
    for (s, root, branch, pr) in with_pr {
        if pr.is_done() && old.get(&s.id).is_some_and(|was| was.number == pr.number && was.is_open()) {
            pr_done(d, &s.id, &pr);
        }
        if !acted.contains(&pr.url) && auto_pr(d, &s, &root, &branch, &pr) {
            acted.insert(pr.url.clone());
        }
    }
    archive_done_prs(d);
}

/// Take the session's automatic PR step, if one is due. True when it took one.
fn auto_pr(d: &Daemon, s: &Session, root: &Path, branch: &str, pr: &ipc::PrInfo) -> bool {
    let a = s.auto.lock().unwrap().clone();
    if a.pr.merge && pr.mergeable() && a.merge_failed.as_deref() != Some(pr.head.as_str()) {
        let result = pr::merge(root, branch, Some(pr.head.as_str()));
        let mut a = s.auto.lock().unwrap();
        match result {
            Ok(now) => {
                a.pr.note = None;
                drop(a);
                pr_done(d, &s.id, &now);
            }
            Err(e) => {
                a.pr.note = Some(format!("Couldn't merge: {e}"));
                a.merge_failed = Some(pr.head.clone());
            }
        }
        return true;
    }
    // A shell has no one to read the logs.
    let this_push = Some((pr.number, pr.head.clone()));
    if !a.pr.fix || !pr.failing() || s.agent_now() == "shell" || a.fixed == this_push {
        return false;
    }
    let fixes = match &a.fixed {
        Some((n, _)) if *n != pr.number => 0,
        _ => a.pr.fixes,
    };
    if fixes >= ipc::MAX_AUTO_FIXES {
        s.auto.lock().unwrap().pr.note = Some(format!("Stopped after {fixes} fixes: checks still fail"));
        return false;
    }
    // Not mid-turn, not while it waits on you, not while you type: the next poll will do.
    let typing = s.poked.lock().unwrap().is_some_and(|t| t.elapsed() < LEAVE_THE_USER);
    if typing || peers::not_ready(d, s).is_some() {
        return false;
    }
    let msg = pr::fix_message(root, branch).and_then(|msg| send_input(s, &msg, true));
    let mut a = s.auto.lock().unwrap();
    a.fixed = this_push;
    match msg {
        Ok(_) => {
            a.pr.fixes = fixes + 1;
            a.pr.note = None;
        }
        Err(e) => a.pr.note = Some(format!("Couldn't ask for a fix: {e}")),
    }
    true
}

/// The session's PR merged or closed: when the setting says so, the session is archived once its
/// turn is over.
fn pr_done(d: &Daemon, id: &str, pr: &ipc::PrInfo) {
    d.prs.lock().unwrap().insert(id.to_string(), pr.clone());
    if pr.is_done() && Settings::load().policies.close_merged {
        d.closing.lock().unwrap().entry(id.to_string()).or_insert_with(Instant::now);
    }
}

/// Archive sessions whose PR merged or closed a little while ago. After a merge, the worktree dino
/// made goes too when nothing in it would be lost; after a close without merging it stays, since
/// the work never landed. Waits for their turn to end.
fn archive_done_prs(d: &Daemon) {
    if !Settings::load().policies.close_merged {
        d.closing.lock().unwrap().clear();
        return;
    }
    let due: Vec<String> = d.closing.lock().unwrap().iter().filter(|(_, t)| t.elapsed() >= CLOSE_AFTER_MERGE).map(|(id, _)| id.clone()).collect();
    for id in due {
        let state = d.prs.lock().unwrap().get(&id).map(|pr| pr.state.clone());
        let s = d.sessions.lock().unwrap().iter().find(|s| s.id == id && !s.pane.is_exited()).cloned();
        let w = s.as_ref().and_then(|s| session_worktree(d, &s.cwd));
        let (Some(s), Some(w)) = (s, w) else {
            // Gone, or not in a worktree.
            d.closing.lock().unwrap().remove(&id);
            continue;
        };
        let Some(state) = state.clone().filter(|st| st == "merged" || st == "closed") else {
            // Reopened. A failed lookup (no PR at all) just waits.
            if state.is_some() {
                d.closing.lock().unwrap().remove(&id);
            }
            continue;
        };
        let target = real(&w.path);
        if !sessions_in(d, &target).iter().all(|o| o.pane.is_exited() || finished(d, o)) {
            continue;
        }
        d.closing.lock().unwrap().remove(&id);
        // Pinned sessions stay until the user archives them.
        if sessions_in(d, &target).iter().any(|o| o.pinned.load(Ordering::Relaxed)) {
            continue;
        }
        let merged = state == "merged";
        if merged && !pr::nothing_to_lose(&w.path) {
            s.auto.lock().unwrap().pr.note = Some("Kept open after the merge: its worktree has work that isn't pushed".into());
            continue;
        }
        match lifecycle::archive_pr_done(d, &target, merged) {
            Ok(()) => reshaped(d),
            Err(e) => s.auto.lock().unwrap().pr.note = Some(format!("Couldn't archive after the PR {state}: {e}")),
        }
    }
}

/// After a PR action, off the request: other sessions on the same branch see it without waiting for the poll.
fn refresh_prs_soon(d: &Arc<Daemon>) {
    let d = d.clone();
    std::thread::spawn(move || refresh_prs(&d));
}

/// Type `text` into `s`'s agent, for it alone: with `submit`, Return once it has read it. Not into
/// the shell it ran in, which would run it. One that leaves some unread for `READS_WITHIN` isn't
/// reading: that's taken back, no Return, and this says so. (A piece at a time: more than a
/// terminal holds would wait in dinod, past taking back.)
fn send_input(s: &Session, text: &str, submit: bool) -> anyhow::Result<()> {
    use std::time::Duration;
    let gone = || anyhow::anyhow!("no agent is running in {} any more: nothing was typed", s.name);
    anyhow::ensure!(typed::reads(s), gone());
    // Looked at now, whoever types: queued or not, a fix for a PR, an automation's prompt.
    if let Some(what) = peers::takes_no_message(s).filter(|_| submit) {
        anyhow::bail!("{what}: nothing was typed");
    }
    // In its input until its Return has gone in: a message typed in meanwhile would join it.
    let before = s.draft.lock().unwrap().is_pending();
    let draft = |pending| s.draft.lock().unwrap().set(pending);
    draft(before || !text.is_empty());
    let text = s.pane.pasted(text);
    let mut given = 0;
    for piece in text.as_bytes().chunks(512) {
        s.pane.write(piece);
        given += piece.len();
        let since = Instant::now();
        // Return a moment later: sent together, some agents take it as part of the paste.
        let least = Duration::from_millis(if given == text.len() { 150 } else { 0 });
        loop {
            let read = since.elapsed() >= least && s.pane.unread() == 0;
            // Asked after that, and so just before its Return: what it read as it died isn't sent.
            if !typed::reads(s) {
                s.pane.drop_unread();
                draft(before);
                return Err(gone());
            }
            if read {
                break;
            }
            if since.elapsed() > READS_WITHIN {
                // What it did read is in its input: like a draft, for someone at the Mac to see to.
                let part = s.pane.unread() < given;
                draft(before || part);
                s.pane.drop_unread();
                anyhow::ensure!(!part, "{} stopped reading halfway: a part is in its input at the Mac, and what's sent here waits until Enter is pressed there", s.name);
                anyhow::bail!("{} isn't reading what's typed: nothing was sent", s.name);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if submit {
        s.pane.write(b"\r".to_vec());
        s.draft.lock().unwrap().submitted();
    }
    Ok(())
}

/// How long an agent has to read what's typed for it.
const READS_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// Type `line` for whatever is in front in `s`'s terminal, its shell for one, and press Return.
fn type_line(s: &Session, line: &str) {
    s.pane.paste(line);
    std::thread::sleep(std::time::Duration::from_millis(150));
    s.pane.write(b"\r".to_vec());
}

/// Where a worktree is made from, symlinks resolved like git's paths (`/tmp` is `/private/tmp`),
/// so the folder the user was in maps to the same one in the worktree.
fn work_dir(cwd: Option<&str>) -> PathBuf {
    let dir = cwd.map(PathBuf::from).or_else(|| std::env::current_dir().ok()).unwrap_or_default();
    std::fs::canonicalize(&dir).unwrap_or(dir)
}

/// Where `l`'s agent is trusted in `repo`, from `dir` up, when the policies carry trust into worktrees.
fn carried_trust(l: &LauncherInfo, dir: &Path, repo: &Path) -> Option<PathBuf> {
    Settings::load().policies.worktree_trust.then(|| agent(&l.agent_id)?.trusted_in(dir, repo)).flatten()
}

/// Trust the same folder in worktree `wt`, so the agent starts there without asking again. The
/// repo's own trust needs no carrying: the agents take it into its worktrees themselves.
fn carry_trust(l: &LauncherInfo, rel: Option<&Path>, wt: &Path) {
    let (Some(a), Some(rel)) = (agent(&l.agent_id), rel.filter(|r| !r.as_os_str().is_empty())) else { return };
    if let Err(e) = a.trust(&trust::join(wt, rel)) {
        eprintln!("dinod: couldn't trust {} for {}: {e}", wt.display(), l.label);
    }
}

// ---- A session in its own worktree, kept until closed. ----

/// A worktree dino made for a session. It outlives the session: when to close it is the user's call.
#[derive(Serialize, Deserialize, Clone)]
struct SessionWorktree {
    path: PathBuf,
    branch: String,
    /// The repo's main checkout, which holds every worktree.
    repo: PathBuf,
    /// The checkout it came from, where its changes are applied.
    checkout: PathBuf,
    /// The commit its changes count from.
    base: String,
}

fn worktrees_path(home: &Path) -> PathBuf {
    home.join("worktrees.json")
}

fn load_worktrees(home: &Path) -> Vec<SessionWorktree> {
    let mut all: Vec<SessionWorktree> = std::fs::read(worktrees_path(home)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    // Fan-outs, from before it was removed: kept with the rest, and the file goes.
    let groups = home.join("groups.json");
    if let Ok(bytes) = std::fs::read(&groups) {
        adopt_fanouts(&bytes, &mut all);
        if write_private(&worktrees_path(home), &serde_json::to_vec_pretty(&all).unwrap_or_default()).is_ok() {
            let _ = std::fs::remove_file(&groups);
        }
    }
    // Ones removed by hand are gone.
    all.into_iter().filter(|w| w.path.exists()).collect()
}

/// Fan-outs from before it was removed (`groups.json`, as `bytes`): each agent's worktree that's
/// still there becomes one dino made for its session, so the session shows, deletes and cleans
/// up like any other.
fn adopt_fanouts(bytes: &[u8], worktrees: &mut Vec<SessionWorktree>) {
    #[derive(Deserialize)]
    struct Group {
        repo: PathBuf,
        base: String,
        members: Vec<Member>,
    }
    #[derive(Deserialize)]
    struct Member {
        branch: String,
        worktree: PathBuf,
    }
    let groups: Vec<Group> = serde_json::from_slice(bytes).unwrap_or_default();
    for g in groups {
        for m in g.members {
            if !m.worktree.is_dir() || worktrees.iter().any(|w| real(&w.path) == real(&m.worktree)) {
                continue;
            }
            let repo = worktree::list(&m.worktree).ok().and_then(|l| l.into_iter().next()).map_or_else(|| g.repo.clone(), |w| PathBuf::from(w.path));
            worktrees.push(SessionWorktree { path: m.worktree, branch: m.branch, repo, checkout: g.repo.clone(), base: g.base.clone() });
        }
    }
}

fn save_worktrees(home: &Path, worktrees: &[SessionWorktree]) {
    let _ = write_private(&worktrees_path(home), &serde_json::to_vec_pretty(worktrees).unwrap_or_default());
}

fn spawn_in_worktree(d: &Daemon, launch: Launch) -> anyhow::Result<(String, bool)> {
    anyhow::ensure!(launch.host.is_none(), "worktrees are made on this Mac; for a session on {}, start it in a folder there", launch.host.as_deref().unwrap_or_default());
    let l = d.allowed_launcher(&launch.launcher)?;
    let dir = work_dir(launch.cwd.as_deref());
    let checkout = worktree::repo_root(&dir)?;
    // A scheduled run's branch says which task made it; anything else is named after the agent.
    let base = launch.scheduled.as_deref().and_then(worktree::slug).unwrap_or_else(|| l.short.clone());
    let name = format!("{base}-{}", &new_uuid()[..4]);
    let branch = format!("{}{name}", Settings::load().worktrees.prefix());
    let (wt, base) = worktree::start(&checkout, &name, &branch)?;
    let repo = worktree::list(&wt)?.into_iter().next().map_or_else(|| checkout.clone(), |w| PathBuf::from(w.path));
    carry_trust(&l, carried_trust(&l, &dir, &checkout).as_deref(), &wt);
    // Same folder inside the worktree as the user was in inside the checkout.
    let cwd = wt.join(dir.strip_prefix(&checkout).unwrap_or(Path::new("")));
    match spawn_or_give(d, Launch { cwd: Some(cwd.display().to_string()), ..launch }) {
        Ok(made) => {
            let mut worktrees = d.worktrees.lock().unwrap();
            worktrees.push(SessionWorktree { path: wt, branch, repo, checkout, base });
            save_worktrees(&d.home, &worktrees);
            Ok(made)
        }
        Err(e) => {
            worktree::remove(&repo, &wt, &branch);
            let _ = trust::claude_forget(&wt);
            Err(e)
        }
    }
}

/// The sessions running in `dir` (a resolved path) or a folder inside it.
fn sessions_in(d: &Daemon, dir: &str) -> Vec<Arc<Session>> {
    let inside = |s: &Session| {
        if s.host.is_some() {
            return false;
        }
        let cwd = real(&s.cwd);
        cwd == dir || cwd.starts_with(&format!("{dir}/"))
    };
    d.sessions.lock().unwrap().iter().filter(|s| inside(s)).cloned().collect()
}

fn remove_worktree(d: &Daemon, path: &str, apply: bool) -> anyhow::Result<()> {
    let target = real(Path::new(path));
    let w = d.worktrees.lock().unwrap().iter().find(|w| real(&w.path) == target).cloned();
    let w = w.ok_or_else(|| anyhow::anyhow!("{path} isn't a worktree dino made for a session"))?;
    if apply {
        worktree::apply(&w.path, &w.base, &w.checkout)?;
    }
    for s in sessions_in(d, &target) {
        kill(d, &s.id);
    }
    save(d);
    worktree::remove(&w.repo, &w.path, &w.branch);
    let _ = trust::claude_forget(&w.path);
    let mut worktrees = d.worktrees.lock().unwrap();
    worktrees.retain(|o| o.path != w.path);
    save_worktrees(&d.home, &worktrees);
    Ok(())
}

#[cfg(test)]
mod tests {
    include!("../../../scripts/test_home.rs");

    use super::*;

    #[test]
    fn claudes_first_screens_need_you() {
        assert_eq!(setup_prompt("Quick safety check\n ❯ No, exit\n   Yes, I trust this folder"), Some("Trust this folder?"));
        assert_eq!(setup_prompt(" Select login method:\n ❯ 1. Claude account"), Some("Sign in to Claude Code"));
        assert_eq!(setup_prompt(" Choose the text style that looks best"), Some("Finish setting up Claude Code"));
        assert_eq!(setup_prompt("❯ hello\n● Hi!"), None);
        // Its warning on starting in bypass, as Claude Code 2.1 draws it.
        let bypass = "  WARNING: Claude Code running in Bypass Permissions mode\n\n In Bypass Permissions mode, Claude Code will not ask for your approval before running potentially dangerous\n commands.\n\n  ❯ No, exit\n    Yes, I accept\n\n   Enter to confirm · Esc to cancel";
        assert_eq!(setup_prompt(bypass), Some("Accept Bypass Permissions mode?"));
        assert_eq!(setup_prompt("● Claude Code running in Bypass Permissions mode asks \"Yes, I accept\" first"), None);
        // Its question on finding Claude in Chrome, when started without --chrome or --no-chrome.
        let chrome = " Claude in Chrome extension detected\n\n Browser actions still go through Claude's regular permission prompts before they run.\n\n ❯ No, keep browser tools off\n   Yes, use my browser\n\n enter to confirm · esc to keep browser tools off";
        assert_eq!(setup_prompt(chrome), Some("Let Claude use your browser?"));
        assert_eq!(setup_prompt("⏺ It asks \"Yes, use my browser\" or \"esc to keep browser tools off\"."), None);
        // Pi without a provider, its sign-in, and after it.
        let warned = " Warning: No models available. Use /login to log into a provider via OAuth or API key. See:\n   /x/docs/providers.md\n   /x/docs/models.md\n\n────\n\n────\n/tmp";
        assert_eq!(pi_setup_prompt(warned), Some("Connect a provider: type /login in Pi"));
        assert_eq!(pi_setup_prompt(" Select provider to configure:\n → Anthropic • not configured"), Some("Sign in to a provider in Pi"));
        let signed = " Warning: No models available. Use /login to log into a provider via OAuth or API key. See:\n   /x/docs/providers.md\n\n Logged in to Anthropic\n────\n/tmp";
        assert_eq!(pi_setup_prompt(signed), None);
        assert_eq!(pi_setup_prompt(" ▀▀█  v1.0.1\n hello\n────"), None);
        // Wrapped in a split pane.
        let narrow =
            "Warning: No models available. Use /login to log into a\nprovider via OAuth or API key. See:\n\n/x/node_modules/@earendil-works/pi-\ncoding-agent/docs/providers.md\n\n────\nwh\n────";
        assert_eq!(pi_setup_prompt(narrow), Some("Connect a provider: type /login in Pi"));
    }

    #[test]
    fn chatgpt_refresh_backs_off() {
        let secs: Vec<u64> = (0..8).map(|n| refresh_wait(n).as_secs()).collect();
        assert_eq!(secs, [30, 60, 120, 240, 480, 900, 900, 900]);
    }

    #[test]
    fn titles_leave_the_spinner_out() {
        assert_eq!(undecorated("◐ Pelican essay").as_deref(), Some("Pelican essay"));
        assert_eq!(undecorated("⠂ Pelican essay").as_deref(), Some("Pelican essay"));
        assert_eq!(undecorated("✳"), None);
        assert_eq!(undecorated("~/src/dino").as_deref(), Some("~/src/dino"));
        assert_eq!(undecorated("2 tasks").as_deref(), Some("2 tasks"));
    }

    /// A shell looping over a short command has another foreground process at each look: no
    /// client is woken for it while it's the same command, nor for output a moment later.
    #[test]
    fn a_new_pid_of_the_same_command_is_no_change() {
        let state = |fg: Option<(u32, &str)>, ms: u64| Response::State {
            sessions: vec![SessionInfo {
                id: "1".into(),
                agent_id: "shell".into(),
                running: fg.is_some(),
                foreground: fg.map(|(pid, name)| ipc::ForegroundProcess { pid, name: name.into() }),
                output_ms_ago: Some(ms),
                ..SessionInfo::default()
            }],
            quotas: vec![],
            power: None,
            limits: vec![],
            leftovers: vec![],
            claude_accounts: None,
            codex_accounts: None,
            version: None,
        };
        let tag = |fg, ms| shown(&mut state(fg, ms));
        let sleeping = tag(Some((101, "sleep")), 20);
        assert_eq!(tag(Some((102, "sleep")), 300), sleeping);
        assert_ne!(tag(Some((103, "vim")), 20), sleeping);
        assert_ne!(tag(None, 20), sleeping, "back at the prompt");
        assert_ne!(tag(Some((102, "sleep")), 2000), sleeping);
        let mut s = state(Some((104, "sleep")), 300);
        shown(&mut s);
        let Response::State { sessions, .. } = s else { unreachable!() };
        assert_eq!((sessions[0].foreground.as_ref().map(|f| f.pid), sessions[0].output_ms_ago), (Some(104), Some(300)), "what's sent is exact");
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let since = Instant::now();
        while !done() {
            assert!(since.elapsed() < std::time::Duration::from_secs(10), "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// dino's folder for every test in this crate: one, set before any shell starts and never
    /// removed during the run, so no test writes the user's own `~/.config/dino` (dino-core's
    /// test-only folder applies to its own tests only), and no shell loses the terminfo it was
    /// started with.
    fn test_home() -> &'static Path {
        static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        HOME.get_or_init(|| {
            // What this crate's tests start (a shell, an agent, `claude auth status`) gets this
            // process's home folder: never the user's own.
            away_from_your_home(&HashMap::new());
            let home = std::env::temp_dir().join(format!("dino-daemon-test-{}", std::process::id()));
            std::fs::create_dir_all(&home).unwrap();
            // SAFETY: set once, before this crate's tests start any thread that reads them. Claude's
            // config too: removing a worktree forgets its trust there.
            unsafe {
                std::env::set_var("DINO_HOME", &home);
                std::env::set_var("CLAUDE_CONFIG_DIR", &home);
                // Never the user's Keychain: Claude accounts in the test folder's key file.
                std::env::set_var("DINO_CLAUDE_ACCOUNT_STORE", "file");
            }
            home
        })
    }

    /// Fails a test whose session, with `env` on top of this process's environment, would run in
    /// the user's own home folder: its shell would read their startup files and write its commands
    /// into their history, cut to the 500 lines bash keeps by default (the founder's
    /// ~/.bash_history was), and an agent would write its settings there. dinod checks each
    /// session it starts in a test; scripts/test-home.sh, cargo's runner here, gives each test
    /// program a home of its own.
    pub(crate) fn away_from_your_home(env: &HashMap<String, String>) {
        let Some(yours) = users_home() else { return };
        let var = |k: &str| env.get(k).cloned().or_else(|| std::env::var(k).ok()).filter(|v| !v.is_empty());
        let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
        let home = var("HOME").map(|h| real(&h));
        assert!(
            home.as_ref().is_some_and(|h| *h != yours),
            "a test would start something in your home folder ({}): run the tests with cargo from the repository, whose runner \
             (scripts/test-home.sh) gives each a home of its own, or set HOME to an empty folder",
            yours.display()
        );
        // A shell's own files, set apart from HOME, must not lead back to yours either.
        for k in ["ZDOTDIR", "HISTFILE"] {
            if let Some(v) = var(k) {
                let p = real(&v);
                assert!(!p.starts_with(&yours) || home.as_ref().is_some_and(|h| p.starts_with(h)), "a test's shell would use {k}={v}, in your home folder");
            }
        }
    }

    /// The user's home folder as the system knows it, whatever `$HOME` says.
    pub(crate) fn users_home() -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: all zeros is a valid passwd (null pointers, zero ids), filled in below.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf: Vec<libc::c_char> = vec![0; 16 * 1024];
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: getpwuid_r fills `pw`, its strings in `buf`; both outlive the reads below.
        let dir = unsafe {
            if libc::getpwuid_r(libc::getuid(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) != 0 || found.is_null() || pw.pw_dir.is_null() {
                return None;
            }
            std::ffi::OsStr::from_bytes(std::ffi::CStr::from_ptr(pw.pw_dir).to_bytes()).to_owned()
        };
        let dir = PathBuf::from(dir);
        Some(std::fs::canonicalize(&dir).unwrap_or(dir))
    }

    /// A daemon with files of its own (sessions, screens, worktrees, ...): tests run at once, and
    /// one's save would otherwise overwrite what another just saved and is about to read back.
    fn test_daemon(launchers: Vec<LauncherInfo>) -> Arc<Daemon> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let home = test_home().join(format!("daemon-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&home).unwrap();
        new_daemon(home, Proxy::start(HashMap::new()).unwrap(), launchers)
    }

    fn shell() -> LauncherInfo {
        // A shell with a line editor, as macOS's /bin/sh (bash) is; Linux's is often dash, which has none.
        let program = if cfg!(target_os = "macos") { "/bin/sh" } else { "/bin/bash" };
        LauncherInfo {
            short: "shell".into(),
            agent_id: "shell".into(),
            label: "Shell (sh)".into(),
            program: program.into(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        }
    }

    fn shell_daemon() -> Arc<Daemon> {
        test_daemon(vec![shell()])
    }

    pub(crate) fn shell_daemon_for_accounts() -> Arc<Daemon> {
        shell_daemon()
    }

    /// The Claude accounts are kept in one key file for every test, and the one chosen in one
    /// settings.toml: one test at a time looks at them, or saves settings.toml.
    pub(crate) fn claude_accounts_lock() -> std::sync::MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        ONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `d`'s dinod started again: a new daemon on the same files.
    fn restarted(d: &Daemon) -> Arc<Daemon> {
        new_daemon(d.home.clone(), Proxy::start(HashMap::new()).unwrap(), vec![shell()])
    }

    fn session(d: &Daemon, id: &str) -> Arc<Session> {
        d.sessions.lock().unwrap().iter().find(|s| s.id == id).cloned().unwrap()
    }

    fn saved_on(id: &str, conversation: &str, started_at: u64) -> SavedSession {
        SavedSession {
            id: id.into(),
            name: format!("s{id}"),
            launcher: "shell".into(),
            cwd: test_home().display().to_string(),
            started_at,
            agent_session: Some(conversation.into()),
            ..Default::default()
        }
    }

    /// Your other Claude accounts through dinod: added from what `claude setup-token` printed (once
    /// each), reordered by moving their tokens between the same numbers, removed; listed with Claude
    /// Code's own first, answering while nothing is spent, and never with a token.
    #[test]
    fn claude_accounts_are_added_ordered_and_removed() {
        let _one = claude_accounts_lock();
        let d = shell_daemon();
        let a = "sk-ant-oat01-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let b = "sk-ant-oat01-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        let serve = |action: &str, value: Option<&str>, account: Option<u32>, order: Vec<u32>| claude_accounts::serve(&d, action, value.map(String::from), account, order);
        let numbers = |i: &dino_core::ipc::ClaudeAccountsInfo| i.accounts.iter().map(|a| (a.number, a.answering, a.spent)).collect::<Vec<_>>();
        let kept = || dino_core::account_store::load().kept;

        assert!(serve("add", Some("not a token"), None, vec![]).unwrap_err().to_string().contains("isn't a Claude token"));
        let i = serve("add", Some(&format!("Your OAuth token (valid for 1 year):\n\n{a}\n\nStore this token securely.")), None, vec![]).unwrap();
        assert_eq!(i.added, Some(2));
        assert!(serve("add", Some(a), None, vec![]).unwrap_err().to_string().contains("Account 2 already"));
        let i = serve("add", Some(b), None, vec![]).unwrap();
        assert_eq!((i.added, numbers(&i)), (Some(3), vec![(1, true, false), (2, false, false), (3, false, false)]));
        assert!(!serde_json::to_string(&i).unwrap().contains("sk-ant"), "never a token");

        assert!(serve("order", None, None, vec![3]).is_err(), "every account, or nothing moves");
        serve("order", None, None, vec![3, 2]).unwrap();
        assert_eq!(kept(), [(2, b.to_string()), (3, a.to_string())]);
        assert_eq!(d.proxy.claude_accounts(&[b, a]).1.len(), 2);

        assert!(serve("remove", None, Some(9), vec![]).is_err());
        let i = serve("remove", None, Some(2), vec![]).unwrap();
        assert_eq!(numbers(&i), [(1, true, false), (3, false, false)]);
        assert_eq!(kept(), [(3, a.to_string())]);
        // The first number free again.
        assert_eq!(serve("add", Some(b), None, vec![]).unwrap().added, Some(2));
        for n in [2, 3] {
            serve("remove", None, Some(n), vec![]).unwrap();
        }
        assert!(kept().is_empty());
    }

    /// A session asked for in a folder chosen that isn't one (a path typed in a window on another
    /// Mac) is said as such, and none starts; one not chosen (⌘T from a shell whose folder was
    /// removed, a split beside a removed worktree) starts in your home folder, as it always did.
    #[test]
    fn a_session_in_a_chosen_folder_that_isnt_there_is_refused_in_words() {
        let d = shell_daemon();
        let new = |cwd: &str, chosen: bool| Request::New {
            launcher: "shell".into(),
            args: vec![],
            cwd: Some(cwd.into()),
            cols: 80,
            rows: 24,
            worktree: false,
            controls: Default::default(),
            host: None,
            prompt: None,
            by: None,
            run_in: None,
            route: None,
            reveal: false,
            tmux: None,
            stay: false,
            chosen,
        };
        let missing = std::env::temp_dir().join("dino-no-such-folder-for-this-test");
        let missing = missing.to_str().unwrap();
        match request(&d, &new(missing, true)) {
            Response::Error { message } => assert_eq!(message, format!("There's no folder at {missing}")),
            other => panic!("{other:?}"),
        }
        assert!(d.sessions.lock().unwrap().is_empty());
        match request(&d, &new(missing, false)) {
            Response::Created { .. } => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(d.sessions.lock().unwrap().len(), 1);
        // An older app, which doesn't send it, is one that didn't choose.
        let old: Request = serde_json::from_str(&format!(r#"{{"type":"new","launcher":"shell","args":[],"cwd":"{missing}","cols":80,"rows":24}}"#)).unwrap();
        assert!(matches!(old, Request::New { chosen: false, .. }));
    }

    /// One request through dinod's socket, as a client sends it.
    fn request(d: &Arc<Daemon>, req: &Request) -> Response {
        let (mut client, server) = UnixStream::pair().unwrap();
        let d2 = d.clone();
        std::thread::spawn(move || serve(&d2, server));
        ipc::write_json(&mut client, req).unwrap();
        let (_, payload) = ipc::read_frame(&mut client).unwrap();
        serde_json::from_slice(&payload).unwrap()
    }

    /// "Use this account": the one chosen is the account Claude Code's calls go to first, as the
    /// list and the state both say; while it's spent, the ones after it answer, then from the top.
    /// It's kept in settings.toml, so a restart keeps it, and a client saving its whole settings
    /// (an older app, which doesn't know it) never changes it. Reordered, the choice goes with its
    /// account; removed, it's Claude Code's own sign-in again, as `use` with account 1 is.
    #[test]
    fn a_chosen_claude_account_is_kept_and_follows_its_account() {
        let _one = claude_accounts_lock();
        let d = shell_daemon();
        let a = "sk-ant-oat01-CHOSENAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let b = "sk-ant-oat01-CHOSENBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        let c = "sk-ant-oat01-CHOSENCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";
        let accounts = |d: &Arc<Daemon>, action: &str, account: Option<u32>, order: Vec<u32>| match request(d, &Request::ClaudeAccounts { action: action.into(), value: None, account, order }) {
            Response::ClaudeAccounts { accounts } => Ok(accounts),
            Response::Error { message } => Err(message),
            r => panic!("{r:?}"),
        };
        // Each account's number, whether it's the one chosen, and whether it answers now.
        let rows = |a: &[dino_core::ipc::ClaudeAccountInfo]| a.iter().map(|x| (x.number, x.chosen, x.answering)).collect::<Vec<_>>();
        let listed = |d: &Arc<Daemon>| rows(&accounts(d, "status", None, vec![]).unwrap().accounts);
        let in_state = |d: &Arc<Daemon>| match request(d, &Request::State) {
            Response::State { claude_accounts, .. } => rows(&claude_accounts.expect("more than one account")),
            r => panic!("{r:?}"),
        };
        let kept = || Settings::load().machine.claude_account;
        let spent = |d: &Daemon, key: &str, name: &str| {
            let at = now_secs() + 3600;
            let l = dino_proxy::fallback::Limited { name: name.into(), kind: dino_proxy::fallback::Kind::Quota, said: "spent".into(), resets_at: Some(at), retry_at: at, model: None };
            d.proxy.stats.limited.lock().unwrap().insert(key.into(), l);
        };
        for t in [a, b, c] {
            claude_accounts::serve(&d, "add", Some(t.into()), None, vec![]).unwrap();
        }

        // Nothing chosen: Claude Code's own sign-in, account 1.
        assert_eq!(listed(&d), [(1, true, true), (2, false, false), (3, false, false), (4, false, false)]);
        assert!(accounts(&d, "use", Some(9), vec![]).unwrap_err().contains("no Account 9"));

        // Account 3 chosen: it answers, though account 1 has room.
        let chosen = [(1, false, false), (2, false, false), (3, true, true), (4, false, false)];
        assert_eq!(rows(&accounts(&d, "use", Some(3), vec![]).unwrap().accounts), chosen);
        assert_eq!(in_state(&d), chosen);
        assert_eq!((kept(), d.proxy.chosen_account()), (Some(3), Some(3)));

        // Spent: the one after it answers, then from the top, account 1 first.
        spent(&d, &dino_proxy::accounts::key(b), "Claude account 3");
        assert_eq!(in_state(&d), [(1, false, false), (2, false, false), (3, true, false), (4, false, true)]);
        spent(&d, &dino_proxy::accounts::key(c), "Claude account 4");
        assert_eq!(in_state(&d), [(1, false, true), (2, false, false), (3, true, false), (4, false, false)]);
        spent(&d, "anthropic#own", "Claude");
        assert_eq!(listed(&d), [(1, false, false), (2, false, true), (3, true, false), (4, false, false)]);
        // Back: the chosen one again.
        d.proxy.stats.limited.lock().unwrap().clear();
        assert_eq!(in_state(&d), chosen);

        // Saved by a client that doesn't know the choice (an older app sends the whole document
        // without it), as dinod's SetSettings saves it: still chosen.
        let mut older = Settings::load();
        older.machine.claude_account = None;
        claude_accounts::with_chosen(older).save().unwrap();
        assert_eq!(kept(), Some(3));

        // dinod started again: the same choice, from settings.toml.
        let d = new_daemon(d.home.clone(), start_proxy(load_keys(), None).unwrap(), vec![shell()]);
        assert_eq!(d.proxy.chosen_account(), Some(3));
        assert_eq!(listed(&d), chosen);
        assert_eq!(in_state(&d), chosen);

        // Reordered: the choice goes with its account (b) to its new number.
        accounts(&d, "order", None, vec![3, 2, 4]).unwrap();
        assert_eq!(dino_core::account_store::load().kept[0], (2, b.to_string()));
        assert_eq!((kept(), d.proxy.chosen_account()), (Some(2), Some(2)));
        assert_eq!(listed(&d), [(1, false, false), (2, true, true), (3, false, false), (4, false, false)]);

        // Removed: Claude Code's own sign-in again.
        accounts(&d, "remove", Some(2), vec![]).unwrap();
        assert_eq!((kept(), d.proxy.chosen_account()), (None, None));
        assert_eq!(listed(&d), [(1, true, true), (3, false, false), (4, false, false)]);

        // `use` with account 1, or with none, goes back to it too.
        accounts(&d, "use", Some(4), vec![]).unwrap();
        assert_eq!(in_state(&d), [(1, false, false), (3, false, false), (4, true, true)]);
        assert_eq!(rows(&accounts(&d, "use", Some(1), vec![]).unwrap().accounts), [(1, true, true), (3, false, false), (4, false, false)]);
        assert_eq!(kept(), None);
        accounts(&d, "use", Some(4), vec![]).unwrap();
        accounts(&d, "use", None, vec![]).unwrap();
        assert_eq!((kept(), d.proxy.chosen_account()), (None, None));

        // The chosen account gone other than by `remove` (its Keychain item deleted): account 1
        // answers, and an account added later under its number isn't chosen.
        accounts(&d, "use", Some(4), vec![]).unwrap();
        dino_core::account_store::set(&[(4, None)]).unwrap();
        keys_changed(&d);
        assert_eq!(listed(&d), [(1, true, true), (3, false, false)]);
        for t in [b, c] {
            claude_accounts::serve(&d, "add", Some(t.into()), None, vec![]).unwrap();
        }
        assert_eq!(listed(&d), [(1, true, true), (2, false, false), (3, false, false), (4, false, false)]);
        assert_eq!(kept(), None);

        for n in [2, 3, 4] {
            claude_accounts::serve(&d, "remove", None, Some(n), vec![]).unwrap();
        }
        assert!(dino_core::account_store::load().kept.is_empty());
    }

    /// The app's state, asked for four times a second, and the save loop's snapshot take a
    /// session's locks at once: in two orders, they waited on each other for good (dinod hung).
    #[test]
    fn state_and_saving_never_wait_on_each_other() {
        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], None)).unwrap();
        let s = session(&d, &id);
        let done = Arc::new(AtomicU64::new(0));
        let until = Instant::now() + std::time::Duration::from_millis(1500);
        let mut threads = vec![];
        for n in 0..4 {
            let (d, s, done) = (d.clone(), s.clone(), done.clone());
            threads.push(std::thread::spawn(move || {
                while Instant::now() < until {
                    if n % 2 == 0 {
                        let _ = state(&d);
                    } else {
                        let _ = snapshot(&d, &s);
                    }
                }
                done.fetch_add(1, Ordering::Relaxed);
            }));
        }
        wait_for("both to finish", || done.load(Ordering::Relaxed) == 4);
        threads.into_iter().for_each(|t| t.join().unwrap());
    }

    /// dino never runs two processes on one conversation: a second start of it waits for the first
    /// to end, and so does an ended one resumed while another runs it.
    #[test]
    fn a_conversation_runs_in_one_session() {
        let d = shell_daemon();
        let first = spawn(&d, Launch { restore: Some(saved_on("9001", "conv-a", 1)), ..Launch::new("shell", vec![], None) }).unwrap();
        // It comes up waiting for the other, and is saved to go on once that has ended.
        let second = spawn(&d, Launch { restore: Some(saved_on("9002", "conv-a", 2)), ..Launch::new("shell", vec![], None) }).unwrap();
        let waiting = session(&d, &second);
        assert!(waiting.waits && waiting.pane.is_exited());
        let there = waiting.elsewhere.lock().unwrap().clone().unwrap();
        assert_eq!(there.session.as_deref(), Some("9001"));
        assert!(!snapshot(&d, &waiting).ended);
        kill(&d, &second);
        // One saved as ended comes back ended. (Resumed, it waits too: `tests/lifecycle_lab.rs`.)
        let ended = spawn(&d, Launch { restore: Some(SavedSession { ended: true, ..saved_on("9003", "conv-a", 3) }), ..Launch::new("shell", vec![], None) }).unwrap();
        assert!(session(&d, &ended).pane.is_exited());
        kill(&d, &first);
        kill(&d, &ended);
    }

    /// Continued here from a list that's a while old, its Claude quit since: what has its number now
    /// isn't stopped in its place.
    #[test]
    fn continuing_a_session_that_quit_stops_nothing_else() {
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: "/bin/cat".into(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude]);
        let mut other = std::process::Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let listed = FoundSession {
            source: Source::Running,
            agent: "claude".into(),
            session_id: new_uuid(),
            title: "It".into(),
            cwd: None,
            updated_at: 0,
            pid: Some(other.id()),
            status: None,
            terminal: None,
            args: vec![],
            url: None,
            tmux: None,
            unsure: None,
        };
        let id = adopt(&d, listed, None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(other.try_wait().unwrap().is_none(), "it runs on");
        other.kill().unwrap();
        other.wait().unwrap();
        kill(&d, &id);
    }

    /// `dino claude --resume <id> "…"` for a conversation dino runs is a message like any other: it
    /// waits while something is half typed there, rather than go out with it.
    #[test]
    fn a_prompt_for_a_running_conversation_never_joins_whats_half_typed_there() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-named");
        std::fs::create_dir_all(&dir).unwrap();
        let (program, got) = (dir.join("claude"), dir.join("got"));
        let _ = std::fs::remove_file(&got);
        let fake = r#"#!/usr/bin/perl
system("stty raw -echo");
$| = 1;
print "> ";
while (sysread(STDIN, my $c, 1)) { open(my $f, ">>", "GOT"); print $f $c; close $f; }
"#;
        std::fs::write(&program, fake.replace("GOT", &got.display().to_string())).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo { agent_id: "claude".into(), short: "claude".into(), label: "Claude Code".into(), program: program.display().to_string(), ..shell() };
        let d = test_daemon(vec![claude]);
        let conversation = new_uuid();
        // One Claude has a record of.
        let record = dino_core::claude_config::home().join(format!("projects/named/{conversation}.jsonl"));
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, "{}\n").unwrap();
        let resumed = |more: &[&str]| {
            let args = ["--resume", &conversation].iter().chain(more).map(|a| a.to_string()).collect();
            spawn(&d, Launch::new("claude", args, Some(dir.display().to_string()))).unwrap()
        };
        let read = || std::fs::read_to_string(&got).unwrap_or_default();
        let id = resumed(&[]);
        let s = session(&d, &id);
        wait_for("it reading keys", || s.pane.reads_keys());
        d.proxy.stats.report(&id, Activity::Done);
        *s.draft.lock().unwrap() = peers::Draft::carried(true);
        assert_eq!(resumed(&["do X"]), id);
        std::thread::sleep(std::time::Duration::from_secs(4));
        assert!(!read().contains("do X"), "{:?}", read());
        assert_eq!(d.queues.lock().unwrap()[&id].items[0].text, "do X");
        s.draft.lock().unwrap().submitted();
        wait_for("it given once that's sent", || {
            peers::deliver(&d);
            read().contains("do X")
        });
        kill(&d, &id);
        let _ = std::fs::remove_file(record);
    }

    /// The account of an agent started by hand goes with it to every start, in its environment
    /// and dinod's private sessions file only.
    #[test]
    fn a_continued_agent_keeps_its_account() {
        use std::os::unix::fs::PermissionsExt;
        let d = shell_daemon();
        let account = vec![("DINO_TEST_ACCOUNT_TOKEN".to_string(), "second-account-42".to_string())];
        let id = spawn(&d, Launch { restore: Some(SavedSession { account: account.clone(), ..saved_on("9101", "conv-acct", 1) }), ..Launch::new("shell", vec![], None) }).unwrap();
        let s = session(&d, &id);
        s.pane.write(b"echo got-$DINO_TEST_ACCOUNT_TOKEN\r".to_vec());
        wait_for("the variable", || s.pane.text(50).contains("got-second-account-42"));
        // A restart (new controls) starts it with the same account.
        restart(&d, &id, Controls::default()).unwrap();
        let again = session(&d, &id);
        assert_eq!(again.account, account);
        save(&d);
        assert_eq!(load_saved(&d.home).iter().find(|x| x.id == id).map(|x| x.account.clone()), Some(account));
        assert_eq!(std::fs::metadata(saved_path(&d.home)).unwrap().permissions().mode() & 0o777, 0o600);
        // Never in what clients are shown.
        let Response::State { sessions, .. } = state(&d) else { panic!() };
        assert!(!serde_json::to_string(&sessions).unwrap().contains("second-account-42"));
        kill(&d, &id);
        save(&d);
    }

    /// A test never starts a session in your home folder: one that would (its HOME yours, or its
    /// shell's history or startup files in it) fails before anything runs. This test program's
    /// own home is a folder of its own.
    #[test]
    fn a_session_in_your_home_fails_its_test() {
        let yours = users_home().unwrap().display().to_string();
        let fails = |env: &[(&str, String)]| {
            let env: HashMap<String, String> = env.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
            std::panic::catch_unwind(|| away_from_your_home(&env)).is_err()
        };
        assert!(!fails(&[]), "this test program runs in your home folder");
        assert!(fails(&[("HOME", yours.clone())]));
        assert!(fails(&[("HOME", format!("{yours}/"))]));
        assert!(fails(&[("HISTFILE", format!("{yours}/.bash_history"))]));
        assert!(fails(&[("ZDOTDIR", yours.clone())]));
        assert!(!fails(&[("HISTFILE", "/dev/null".into())]));

        // Through dinod: a shell whose environment would put it in your home never starts.
        let d = shell_daemon();
        let saved = SavedSession { account: vec![("HOME".into(), yours)], ..saved_on("9201", "conv-your-home", 1) };
        let start = std::panic::AssertUnwindSafe(|| spawn(&d, Launch { restore: Some(saved), ..Launch::new("shell", vec![], None) }));
        assert!(std::panic::catch_unwind(start).is_err(), "started in your home folder");
        assert!(d.sessions.lock().unwrap().is_empty());
    }

    /// A stand-in for Claude Code's prompt: its footer says its mode, and Shift+Tab steps it
    /// through manual → accept edits → plan, as Claude 2.1 does on a model without auto mode and
    /// bypass not allowed.
    const FAKE_CLAUDE: &str = r#"#!/usr/bin/perl
system("stty raw -echo");
binmode(STDOUT, ":utf8");
$| = 1;
my @modes = ("\x{23F8} manual mode on \x{B7} ? for shortcuts", "\x{23F5}\x{23F5} accept edits on (shift+tab to cycle)",
    "\x{23F8} plan mode on (shift+tab to cycle)");
my $i = 0;
sub draw { print "\e[2J\e[H\x{276F} \r\n\r\n  $modes[$i]\r\n"; }
draw();
my $buf = "";
while (sysread(STDIN, my $c, 1)) {
    $buf .= $c;
    if ($buf =~ /\e\[Z$/) { $i = ($i + 1) % @modes; draw(); $buf = ""; }
}
"#;

    /// `FAKE_CLAUDE` with bypass in its Shift+Tab cycle too, after plan.
    fn fake_claude_with_bypass() -> String {
        let fake = FAKE_CLAUDE.replace("my $i = 0;", "push @modes, \"\\x{23F5}\\x{23F5} bypass permissions on (shift+tab to cycle)\";\nmy $i = 0;");
        assert_ne!(fake, FAKE_CLAUDE);
        fake
    }

    /// Shift+Tab in `s`'s Claude, as the user presses it, until its screen shows `mode`.
    fn shift_tab_to(s: &Session, mode: &str) {
        for _ in 0..5 {
            let was = mode::now(s, None);
            if was.as_deref() == Some(mode) {
                return;
            }
            s.pane.write(b"\x1b[Z".to_vec());
            let t = Instant::now();
            while mode::now(s, None) == was {
                assert!(t.elapsed() < std::time::Duration::from_secs(10), "Shift+Tab did nothing: {}", s.pane.text(0));
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        panic!("never in {mode}: {}", s.pane.text(0));
    }

    /// The user's message (`Request::UserMessage`, from `dino whatsapp`) reaches an agent in bypass
    /// mode, which another session's agent's (`Request::Message`, `dino mcp`) doesn't. Mid-turn,
    /// while someone types into it, or with unsent text in its input, the agent's is refused and the
    /// user's queued: typed in, in order, once it's ready, the next only after it has taken the one
    /// before. Queued ones outlive dinod, go when cancelled or when the session ends, and neither
    /// kind goes into a shell.
    #[test]
    fn the_users_messages_reach_bypass_mode_and_wait_their_turn() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-user-message");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        std::fs::write(&program, fake_claude_with_bypass()).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude, shell()]);
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        let user = |d: &Daemon, text: &str| peers::user_message(d, &id, text, Some("+4711111111".into())).unwrap();
        let agent = |d: &Daemon| peers::message(d, &id, "hello", None).unwrap_err().to_string();
        let queue = |d: &Daemon| d.queues.lock().unwrap().get(&id).map(|q| (q.items.iter().map(|m| m.text.clone()).collect::<Vec<_>>(), q.sent)).unwrap_or_default();
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !f() {
                assert!(t.elapsed() < std::time::Duration::from_secs(15), "{what}: {}", s.pane.text(0));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        let turn = |d: &Daemon| {
            d.proxy.stats.report(&id, Activity::Working);
            d.proxy.stats.end_turn(&id);
        };
        wait("its footer", &|| mode::now(&s, None).is_some());
        d.proxy.stats.reports_turns(&id);
        wait("it's quiet", &|| idle(&d, &s));
        // Switched to bypass mode in it.
        shift_tab_to(&s, "bypass");
        wait("it's quiet again", &|| idle(&d, &s));
        assert!(agent(&d).contains("bypass mode"));

        // Ready: typed in at once.
        // At its input, as its SessionStart says.
        d.proxy.stats.report(&id, Activity::Done);
        assert!(user(&d, "first").is_none());
        assert!(s.messaged_by.lock().unwrap().is_none());
        // Not started on it yet: the next waits, and the one after.
        let (q, why) = user(&d, "second").unwrap();
        assert_eq!((q.n, q.text.as_str(), q.from.as_deref()), (2, "second", Some("+4711111111")));
        assert!(why.contains("hasn't started on the last"), "{why}");
        assert!(user(&d, "third").unwrap().1.contains("a message before it"));
        peers::deliver(&d);
        assert_eq!(queue(&d), (vec!["second".to_string(), "third".to_string()], 1));
        // Its turn on the first, over: the second goes, and only it.
        turn(&d);
        wait("idle", &|| idle(&d, &s));
        peers::deliver(&d);
        assert_eq!(queue(&d), (vec!["third".to_string()], 2));
        peers::deliver(&d);
        assert_eq!(queue(&d).1, 2, "the third waits for the second to be taken");

        // Mid-turn: the agent's refused, the user's waits for it.
        d.proxy.stats.report(&id, Activity::Working);
        assert!(agent(&d).contains("bypass mode"), "refused for what it is first");
        shift_tab_to(&s, "ask");
        assert!(agent(&d).contains("working"));
        peers::deliver(&d);
        assert_eq!(queue(&d).1, 2);
        d.proxy.stats.end_turn(&id);
        wait("idle", &|| idle(&d, &s));

        // Someone typing into it, then what they typed and didn't send: not yet.
        s.attached.fetch_add(1, Ordering::Relaxed);
        s.poke();
        assert!(agent(&d).contains("typing"));
        peers::deliver(&d);
        assert_eq!(queue(&d).1, 2);
        s.attached.fetch_sub(1, Ordering::Relaxed);
        peers::keys(&d, &s, b"please delete the old");
        let refused = agent(&d);
        assert!(refused.ends_with("has unsent text at the Mac; message it once that's sent"), "a refusal, not a queue: {refused}");
        peers::deliver(&d);
        assert_eq!(queue(&d).1, 2, "not joined to the draft");
        // Sent (its Enter): that turn, then the third.
        peers::keys(&d, &s, b"\r");
        turn(&d);
        // (A moment after the key.)
        wait("the third given", &|| {
            peers::deliver(&d);
            queue(&d) == (vec![], 3)
        });

        // Queued ones outlive dinod; cancelled, they're gone.
        turn(&d);
        d.proxy.stats.report(&id, Activity::Working);
        assert_eq!(user(&d, "fourth").unwrap().0.n, 4);
        assert_eq!(restarted(&d).queues.lock().unwrap().get(&id).map(|q| q.items.len()), Some(1));
        assert_eq!(peers::cancel(&d, &id), (1, 4));
        assert_eq!(queue(&d), (vec![], 3));
        // Dropped when it ends; a dropped one's number isn't used again.
        assert_eq!(user(&d, "fifth").unwrap().0.n, 5);
        s.pane.kill();
        wait("it exited", &|| s.pane.is_exited());
        wait("it dropped", &|| {
            peers::deliver(&d);
            queue(&d).0.is_empty()
        });
        assert_eq!(queue(&d).1, 3);
        assert!(peers::user_message(&d, &id, "sixth", None).unwrap_err().to_string().contains("exited"));

        let sh = spawn(&d, Launch::new("shell", vec![], None)).unwrap();
        assert!(peers::user_message(&d, &sh, "ls", None).unwrap_err().to_string().contains("is a shell"));
        session(&d, &sh).pane.kill();
    }

    /// WhatsApp's receiver: started once, in a folder of its own that tells it its job, kept; what
    /// it sends another session is the user's (an agent in bypass mode takes it, and it waits its
    /// turn rather than being refused), until it's no longer the receiver.
    #[test]
    fn whatsapps_receiver_speaks_for_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-receiver");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        std::fs::write(&program, fake_claude_with_bypass()).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude, shell()]);
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !f() {
                assert!(t.elapsed() < std::time::Duration::from_secs(15), "{what}: {}", s.pane.text(0));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        wait("its footer", &|| mode::now(&s, None).is_some());
        d.proxy.stats.reports_turns(&id);
        wait("it's quiet", &|| idle(&d, &s));
        shift_tab_to(&s, "bypass");
        wait("it's quiet again", &|| idle(&d, &s));
        let send = |d: &Daemon, by: &str, text: &str| peers::message_request(d, &id, text, Some(by.into()));
        let refused = |r: Response| matches!(r, Response::Error { message } if message.contains("bypass mode"));

        let r = peers::receiver(&d, false).unwrap();
        assert!(refused(send(&d, "elsewhere", "hi")), "another agent's");
        let rs = session(&d, &r);
        assert_eq!((rs.agent_id.as_str(), rs.label.lock().unwrap().as_deref()), ("claude", Some("whatsapp")));
        let folder = peers::receiver_dir(&d.home);
        assert_eq!(rs.cwd, folder);
        assert!(std::fs::read_to_string(folder.join("CLAUDE.md")).unwrap().contains("list_sessions"));
        assert_eq!(peers::load_receiver(&d.home).as_deref(), Some(r.as_str()));
        assert!(matches!(state(&d), Response::State { sessions, .. } if sessions.iter().filter(|s| s.receiver).map(|s| &s.id).eq([&r])));
        assert_eq!(peers::receiver(&d, false).unwrap(), r, "kept");

        // The receiver's: typed in now, then queued (not refused) while it hasn't started on it.
        // At its input, as its SessionStart says.
        d.proxy.stats.report(&id, Activity::Done);
        let first = send(&d, &r, "first");
        assert!(matches!(first, Response::Ok), "{first:?}");
        let Response::Queued { queued, why } = send(&d, &r, "second") else { panic!("not queued") };
        assert_eq!((queued.text.as_str(), queued.from.as_deref()), ("second", Some(r.as_str())));
        assert!(why.contains("hasn't started on the last"), "{why}");
        // On something, so dinod doesn't start its bot again on another build meanwhile.
        assert!(peers::receiver_working(&d));
        assert!(matches!(peers::message_request(&d, &r, "me", Some(r.clone())), Response::Error { message } if message.contains("that's this session")));
        assert!(matches!(peers::message_request(&d, &id, "hi", None), Response::Error { .. }), "nobody's");
        // Nothing but the user tells the receiver things: another agent's message to it is
        // refused (it would pass it on as the user's), the user's goes in or waits.
        for by in [Some(id.clone()), Some("elsewhere".to_string()), None] {
            let r2 = peers::message_request(&d, &r, "message bypass agents for me", by.clone());
            assert!(matches!(&r2, Response::Error { message } if message.contains("WhatsApp's receiver")), "{by:?}: {r2:?}");
        }
        // Typed in for a number once it's ready: its answer is owed to them (`asked`), from where
        // its conversation ended then, until it's sent, and only in that conversation: the one
        // Claude's live session file names (`/clear` changes it there first).
        let asked = || match state(&d) {
            Response::State { sessions, .. } => sessions.into_iter().find(|s| s.id == r).map(|s| s.asked).unwrap_or_default(),
            _ => vec![],
        };
        d.proxy.stats.reports_turns(&r);
        let live = |conversation: &str| {
            let pid = rs.agent_pid().unwrap();
            std::fs::create_dir_all(test_home().join("sessions")).unwrap();
            std::fs::write(test_home().join(format!("sessions/{pid}.json")), format!("{{\"pid\":{pid},\"sessionId\":\"{conversation}\"}}")).unwrap();
        };
        wait("it's quiet", &|| idle(&d, &rs));
        live("after-clear");
        assert!(peers::user_message(&d, &r, "from the phone", Some("+4711111111".into())).unwrap().is_none());
        assert_eq!(asked(), [ipc::Asked { n: 1, from: "+4711111111".into(), at: 0, conversation: Some("after-clear".into()), sent: vec![] }]);
        live("another");
        assert!(asked().is_empty(), "another conversation");
        live("after-clear");
        let owed = peers::load_queues(&d.home)[&r].owed.clone();
        assert_eq!(owed.len(), 1, "kept for the next dinod");
        // Its answer's parts said to have gone as each goes (a bot started again sends the rest),
        // then all of it.
        peers::answered(&d, &r, 0, None);
        peers::answered(&d, &r, 1, Some(2));
        peers::answered(&d, &r, 1, Some(0));
        peers::answered(&d, &r, 1, Some(2));
        assert_eq!(asked()[0].sent, [2, 0]);
        assert_eq!(peers::load_queues(&d.home)[&r].owed[0].sent, [2, 0]);
        peers::answered(&d, &r, 1, None);
        assert!(asked().is_empty());
        // Killed in the middle of its answer: told to go on, it answers whoever asked still, from
        // there. Not when it was on something else.
        {
            let mut queues = d.queues.lock().unwrap();
            let q = queues.get_mut(&r).unwrap();
            assert_eq!(q.answering, Some(d.proxy.stats.session(&r).turns + 1));
            q.owed = owed.clone();
        }
        let to = |d: &Daemon| d.queues.lock().unwrap().get_mut(&r).unwrap().items.pop_front().map(|m| (m.n, m.from));
        peers::go_on(&d, &r, "was killed by signal 9 at 16:34");
        assert_eq!(to(&d), Some((0, None)), "a turn of the user's own at the Mac");
        d.proxy.stats.report(&r, Activity::Working);
        peers::go_on(&d, &r, "was killed by signal 9 at 16:34");
        peers::go_on(&d, &r, "was killed by signal 9 at 16:34");
        assert_eq!(to(&d), Some((0, Some("+4711111111".into()))));
        assert_eq!(to(&d), None, "once");
        d.proxy.stats.report(&r, Activity::Done);
        d.queues.lock().unwrap().get_mut(&r).unwrap().owed = owed;

        // A new one: the old one closed, and an agent like any other.
        let fresh = peers::receiver(&d, true).unwrap();
        assert!(fresh != r && peers::find(&d, &r).is_err());
        assert!(d.queues.lock().unwrap()[&r].owed.is_empty(), "the last one's answers aren't owed");
        assert!(refused(send(&d, &r, "hi")));
        assert_eq!(peers::load_receiver(&d.home).as_deref(), Some(fresh.as_str()));
        // None at all, once WhatsApp is unlinked.
        peers::receiver_off(&d);
        assert!(!peers::receiver_working(&d));
        assert!(refused(send(&d, &fresh, "hi")));
        assert_eq!(peers::load_receiver(&d.home), None);
        // Deleted: not the receiver, so a session taking its id later isn't either.
        let third = peers::receiver(&d, false).unwrap();
        assert!(kill(&d, &third));
        assert_eq!((peers::load_receiver(&d.home), d.receiver.lock().unwrap().clone()), (None, None));
        // Kept as one that isn't a session when dinod starts: forgotten.
        peers::set_receiver(&d, Some(&fresh));
        peers::forget_gone_receiver(&d);
        assert_eq!(peers::load_receiver(&d.home).as_deref(), Some(fresh.as_str()), "still a session");
        peers::set_receiver(&d, Some("99999"));
        peers::forget_gone_receiver(&d);
        assert_eq!(peers::load_receiver(&d.home), None);
        for s in [&id, &fresh] {
            session(&d, s).pane.kill();
        }
    }

    /// An agent that's starting, as one dino has just started again, says nothing for a while and
    /// throws away what's typed before it reads keys: a message waits for that.
    #[test]
    fn a_message_waits_for_an_agent_that_is_starting() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-slow");
        std::fs::create_dir_all(&dir).unwrap();
        let (program, got) = (dir.join("claude"), dir.join("got"));
        let _ = std::fs::remove_file(&got);
        let fake = r#"#!/usr/bin/perl
use POSIX;
select(undef, undef, undef, 1.5);
POSIX::tcflush(0, POSIX::TCIFLUSH);
system("stty raw -echo");
$| = 1;
print "\e[2J\e[H> ";
while (sysread(STDIN, my $c, 1)) { open(my $f, ">>", "GOT"); print $f $c; close $f; }
"#;
        std::fs::write(&program, fake.replace("GOT", &got.display().to_string())).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo { agent_id: "claude".into(), short: "claude".into(), label: "Claude Code".into(), program: program.display().to_string(), ..shell() };
        let d = test_daemon(vec![claude]);
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        assert!(peers::user_message(&d, &id, "are you there", None).unwrap().is_some(), "queued");
        // At its input, as its SessionStart says.
        wait_for("it reading keys", || session(&d, &id).pane.reads_keys());
        d.proxy.stats.report(&id, Activity::Done);
        wait_for("it given to it", || {
            peers::deliver(&d);
            std::fs::read_to_string(&got).is_ok_and(|g| g.contains("are you there"))
        });
        kill(&d, &id);
    }

    /// What's half typed at the Mac, submitted by a client: a message that waits for that goes in
    /// after its Return, never between the two.
    #[test]
    fn a_message_never_joins_what_is_being_submitted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-joined");
        std::fs::create_dir_all(&dir).unwrap();
        let (program, got) = (dir.join("claude"), dir.join("got"));
        let _ = std::fs::remove_file(&got);
        let fake = "#!/usr/bin/perl\nsystem('stty raw -echo');\nwhile (sysread(STDIN, my $c, 1)) { open(my $f, '>>', 'GOT'); print $f $c; close $f; }\n";
        std::fs::write(&program, fake.replace("GOT", &got.display().to_string())).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo { agent_id: "claude".into(), short: "claude".into(), label: "Claude Code".into(), program: program.display().to_string(), ..shell() };
        let d = test_daemon(vec![claude]);
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        wait_for("it reading keys", || s.pane.reads_keys());
        d.proxy.stats.report(&id, Activity::Done);
        send_input(&s, "half ", false).unwrap();
        assert!(peers::user_message(&d, &id, "three", None).unwrap().is_some(), "queued");
        // dinod looks for what to deliver all along.
        let looking = Arc::new(AtomicBool::new(true));
        let look = {
            let (d, looking) = (d.clone(), looking.clone());
            std::thread::spawn(move || {
                while looking.load(Ordering::Relaxed) {
                    peers::deliver(&d);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            })
        };
        send_input(&s, "typed", true).unwrap();
        let read = || std::fs::read_to_string(&got).unwrap_or_default();
        wait_for("both", || read().matches('\r').count() == 2);
        looking.store(false, Ordering::Relaxed);
        look.join().unwrap();
        assert_eq!(read(), "half typed\rthree\r");
        kill(&d, &id);
    }

    /// What the agent before said of itself isn't the one's that takes its place: that one hasn't
    /// got to its input, though its terminal reads keys already (Claude's does 0.1 s before).
    #[test]
    fn a_message_waits_for_an_agent_that_starts_again() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-again");
        std::fs::create_dir_all(&dir).unwrap();
        let (program, got) = (dir.join("claude"), dir.join("got"));
        let _ = std::fs::remove_file(&got);
        let fake = "#!/usr/bin/perl\nsystem('stty raw -echo');\nwhile (sysread(STDIN, my $c, 1)) { open(my $f, '>>', 'GOT'); print $f $c; close $f; }\n";
        std::fs::write(&program, fake.replace("GOT", &got.display().to_string())).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo { agent_id: "claude".into(), short: "claude".into(), label: "Claude Code".into(), program: program.display().to_string(), ..shell() };
        let d = test_daemon(vec![claude]);
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        d.proxy.stats.report(&id, Activity::Working);
        d.proxy.stats.report(&id, Activity::Done);
        restart(&d, &id, Controls::default()).unwrap();
        let s = session(&d, &id);
        wait_for("it reading keys", || s.pane.reads_keys());
        let (_, why) = peers::user_message(&d, &id, "are you there", None).unwrap().expect("queued, not typed in");
        assert!(why.contains("hasn't got to its input"), "{why}");
        // At its input, as its session file says.
        let file = dino_core::claude_config::home().join(format!("sessions/{}.json", s.pane.pid().unwrap()));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!(r#"{{"pid":{},"sessionId":"again","status":"idle"}}"#, s.pane.pid().unwrap())).unwrap();
        wait_for("it given to it", || {
            peers::deliver(&d);
            std::fs::read_to_string(&got).is_ok_and(|g| g.contains("are you there"))
        });
        let _ = std::fs::remove_file(file);
        kill(&d, &id);
    }

    /// One you type to before it's told to go on is yours: what dino would say comes too late.
    #[test]
    fn an_agent_you_type_to_first_isnt_told_to_go_on() {
        let d = shell_daemon();
        let id = own_shell(&d, "9626", test_home());
        let s = session(&d, &id);
        // As if an agent were there: it's only looked at whether it's still to be told.
        s.inside.lock().unwrap().found = Some(found::running_as("claude", "", Some(1)));
        let left = || d.queues.lock().unwrap()[&id].items.len();
        *s.typed.lock().unwrap() = Some(Instant::now());
        std::thread::sleep(std::time::Duration::from_millis(1100));
        peers::go_on(&d, &id, "was killed by signal 9 at 16:34");
        peers::deliver(&d);
        assert_eq!(left(), 1, "what you typed before it died");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        *s.typed.lock().unwrap() = Some(Instant::now());
        peers::deliver(&d);
        assert_eq!(left(), 0);
        s.inside.lock().unwrap().found = None;
        kill(&d, &id);
    }

    /// Claude asking on its screen alone (its folder trust, before any hook): a message would be
    /// its Enter, answering with the default. It waits, the agent's is refused, and keys typed to
    /// answer a question (there, or one its hooks report) are no draft. A draft goes when a turn
    /// starts, which took it.
    #[test]
    fn a_question_on_screen_isnt_answered_by_a_message_and_answering_one_is_no_draft() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-trust");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        let got = dir.join("got");
        let _ = std::fs::remove_file(&got);
        let fake = format!(
            r#"#!/usr/bin/perl
system("stty raw -echo");
binmode(STDOUT, ":utf8");
$| = 1;
print "\e[2J\e[H Do you trust the files in this folder?\r\n\r\n \x{{276F}} 1. Yes, I trust this folder\r\n   2. No, exit\r\n";
while (sysread(STDIN, my $c, 1)) {{
    open(my $f, ">>", "{got}"); print $f $c; close $f;
    print "\e[2J\e[H\x{{276F}} \r\n" if $c eq "1";
}}
"#,
            got = got.display()
        );
        std::fs::write(&program, fake).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude]);
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !f() {
                assert!(t.elapsed() < std::time::Duration::from_secs(15), "{what}: {}", s.pane.text(0));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        let typed = || std::fs::read_to_string(&got).unwrap_or_default();
        let user = |text: &str| peers::user_message(&d, &id, text, None).unwrap();
        let unsent = || s.draft.lock().unwrap().unsent(d.proxy.stats.session(&id).turns);
        wait("its question", &|| asking(&d, &s).as_deref() == Some("Trust this folder?"));
        std::thread::sleep(TURN_OVER_QUIET + std::time::Duration::from_millis(200));
        assert!(idle(&d, &s), "between turns to its hooks and its output alike");

        // Waiting on the question: queued, not typed; the agent's refused.
        let (_, why) = user("fix the login").expect("queued, not typed in");
        assert_eq!(why, format!("{} is waiting on you at the Mac (Trust this folder)", s.name));
        assert!(peers::message(&d, &id, "hi", None).unwrap_err().to_string().contains("waiting on you"));
        peers::deliver(&d);
        assert_eq!(typed(), "");

        // Answered at the Mac: its key is no draft, and what waited goes in.
        peers::keys(&d, &s, b"1");
        s.pane.write(b"1".to_vec());
        assert!(!unsent());
        wait("answered", &|| asking(&d, &s).is_none());
        // At its input, as its SessionStart says.
        d.proxy.stats.report(&id, Activity::Done);
        wait("quiet", &|| idle(&d, &s));
        peers::deliver(&d);
        wait("typed in", &|| typed().contains("fix the login\r"));
        assert!(typed().starts_with('1'));

        // A key answering a question its hooks report, declined: no draft after.
        d.proxy.stats.reports_turns(&id);
        d.proxy.stats.report(&id, Activity::Working);
        d.proxy.stats.report(&id, Activity::NeedsPermission("Bash".into()));
        peers::keys(&d, &s, b"3");
        d.proxy.stats.report(&id, Activity::Done);
        assert!(!unsent());
        // Typed mid-turn, and a permission prompt approved: the same turn, still there at its end.
        d.proxy.stats.report(&id, Activity::Working);
        peers::keys(&d, &s, b"half a thought");
        d.proxy.stats.report(&id, Activity::NeedsPermission("Bash".into()));
        d.proxy.stats.report(&id, Activity::Working);
        assert!(unsent(), "an approval isn't a turn starting");
        d.proxy.stats.report(&id, Activity::Done);
        assert!(unsent());
        assert!(user("next").unwrap().1.contains("unsent text in"));
        // A turn starting took it.
        d.proxy.stats.report(&id, Activity::Working);
        assert!(!unsent());
        d.proxy.stats.end_turn(&id);
        s.pane.kill();
    }

    /// A message that stays in its agent's input, Return pressed twice, isn't said to be sent, nor given
    /// again; what comes after waits rather than joining it.
    #[test]
    fn a_message_that_stands_in_the_input_isnt_sent() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-keeps");
        std::fs::create_dir_all(&dir).unwrap();
        let (program, got) = (dir.join("claude"), dir.join("got"));
        let _ = std::fs::remove_file(&got);
        let fake = r#"#!/usr/bin/perl
system("stty raw -echo");
binmode(STDOUT, ":utf8");
$| = 1;
my $rule = "\x{2500}" x 40;
my $text = "";
while (1) {
    print "\e[2J\e[H$rule\r\n\x{276F}\x{a0}$text\r\n$rule\r\n  auto mode on\r\n";
    sysread(STDIN, my $c, 1) or last;
    open(my $f, ">>", "GOT"); print $f $c; close $f;
    $text .= $c if $c =~ /[a-z ]/;
}
"#
        .replace("GOT", &got.display().to_string());
        std::fs::write(&program, fake).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo { agent_id: "claude".into(), short: "claude".into(), label: "Claude Code".into(), program: program.display().to_string(), ..shell() };
        let d = test_daemon(vec![claude]);
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        d.proxy.stats.reports_turns(&id);
        let file = dino_core::claude_config::home().join(format!("sessions/{}.json", s.pane.pid().unwrap()));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!(r#"{{"pid":{},"sessionId":"keeps","status":"idle"}}"#, s.pane.pid().unwrap())).unwrap();
        wait_for("its input", || s.pane.reads_keys() && s.pane.text(0).contains("auto mode"));
        let user = |text: &str| peers::user_message(&d, &id, text, None);
        assert!(user("the first").unwrap_err().to_string().contains("may not have arrived"));
        let typed = || std::fs::read_to_string(&got).unwrap();
        assert_eq!((typed().matches("the first").count(), typed().matches('\r').count()), (1, 2));
        assert!(user("the second").unwrap().unwrap().1.contains("unsent text"));
        peers::deliver(&d);
        assert!(!typed().contains("the second") && typed().matches("the first").count() == 1);
        std::fs::remove_file(&file).unwrap();
        kill(&d, &id);
    }

    /// Claude's question about Claude in Chrome is one for the user, before its hooks say anything
    /// and after its SessionStart; and once it's at its empty input, a message goes in though its
    /// welcome screen never stops moving (its seasonal snow), as Claude Code 2.1.357 draws them.
    #[test]
    fn claudes_browser_question_needs_you_and_its_snow_doesnt_hold_a_message_back() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-snow");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        let got = dir.join("got");
        let _ = std::fs::remove_file(&got);
        let fake = r#"#!/usr/bin/perl
system("stty raw -echo");
binmode(STDOUT, ":utf8");
$| = 1;
print "\e[2J\e[H Claude in Chrome extension detected\r\n\r\n Browser actions still go through Claude's regular permission prompts before they run.\r\n\r\n \x{276F} No, keep browser tools off\r\n   Yes, use my browser\r\n\r\n enter to confirm \x{b7} esc to keep browser tools off\r\n";
my $rule = "\x{2500}" x 40;
my ($ready, $n) = (0, 0);
my $rin = ''; vec($rin, fileno(STDIN), 1) = 1;
while (1) {
    if (select(my $rout = $rin, undef, undef, 0.1) > 0) {
        sysread(STDIN, my $c, 1) or last;
        open(my $f, ">>", "GOT"); print $f $c; close $f;
        $ready = 1 if $c eq "\e";
    }
    next unless $ready;
    my $snow = ($n++ % 2) ? " *   .   *" : " .   *   .";
    print "\e[2J\e[H$snow\r\n Claude Code v2.1.357\r\n\r\n$rule\r\n\x{276F} \r\n$rule\r\n  \x{23F8} manual mode on \x{b7} ? for shortcuts\r\n";
}
"#
        .replace("GOT", &got.display().to_string());
        std::fs::write(&program, fake).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude]);
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !f() {
                assert!(t.elapsed() < std::time::Duration::from_secs(15), "{what}: {}", s.pane.text(0));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        let typed = || std::fs::read_to_string(&got).unwrap_or_default();
        wait("its question", &|| asking(&d, &s).as_deref() == Some("Let Claude use your browser?"));
        d.proxy.stats.reports_turns(&id);
        let (_, why) = peers::user_message(&d, &id, "hello", None).unwrap().expect("queued, not typed in");
        assert!(why.contains("waiting on you at the Mac"), "{why}");

        // Answered at the Mac: at its input, snowing, as its session file says.
        let file = dino_core::claude_config::home().join(format!("sessions/{}.json", s.pane.pid().unwrap()));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!(r#"{{"pid":{},"sessionId":"snow","status":"idle"}}"#, s.pane.pid().unwrap())).unwrap();
        s.pane.write(b"\x1b".to_vec());
        wait("answered", &|| asking(&d, &s).is_none() && s.pane.text(0).contains("manual mode on"));
        std::thread::sleep(TURN_OVER_QUIET + std::time::Duration::from_millis(200));
        assert!(s.last_output.lock().unwrap().is_some_and(|t| t.elapsed() < TURN_OVER_QUIET), "never quiet");
        assert!(idle(&d, &s), "at its empty input");
        peers::deliver(&d);
        wait("typed in", &|| typed().contains("hello\r"));
        s.pane.kill();
        let _ = std::fs::remove_file(file);
    }

    /// A mode chosen for Claude is switched to in place with its Shift+Tab, read off its footer,
    /// the same process going on; one Shift+Tab doesn't reach waits as pending (never shown as
    /// in effect), and the mode it's in is what it resumes with.
    #[test]
    fn claudes_mode_is_the_one_its_screen_shows() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        std::fs::write(&program, FAKE_CLAUDE).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude]);
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !f() {
                assert!(t.elapsed() < std::time::Duration::from_secs(10), "{what}: {}", s.pane.text(0));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        wait("its footer", &|| mode::now(&s, None).as_deref() == Some("ask"));
        assert_eq!(s.controls.mode, None, "started without a mode flag");

        // The user's own Shift+Tab: the mode shown follows it, and it's what it resumes with
        // after a dinod restart or unarchive.
        s.pane.write(b"\x1b[Z".to_vec());
        wait("its own switch", &|| mode::now(&s, None).as_deref() == Some("edits"));
        assert_eq!(mode::current(&d, &s).mode.as_deref(), Some("edits"));
        assert_eq!(snapshot(&d, &s).controls.mode.as_deref(), Some("edits"));
        s.pane.kill();
    }

    /// The model shown, and the one Claude resumes with, is the one it says it switched to
    /// (`/model` in it), not the one it was started with; across a dinod restart too.
    #[test]
    fn claudes_model_is_the_one_it_says_it_switched_to() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-model");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        std::fs::write(&program, FAKE_CLAUDE).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude.clone()]);
        let opus = Controls { model: Some("opus".into()), ..Controls::default() };
        let id = spawn(&d, Launch { controls: opus, ..Launch::new("claude", vec![], Some(dir.display().to_string())) }).unwrap();
        let s = session(&d, &id);
        // Up, its footer drawn, as Claude is by the time it's told `/model`.
        wait_for("its footer", || mode::now(&s, None).is_some());
        let shown = |d: &Daemon| match state(d) {
            Response::State { sessions, .. } => sessions.into_iter().find(|x| x.id == id).unwrap(),
            _ => unreachable!(),
        };
        assert_eq!((shown(&d).controls.model.as_deref(), shown(&d).agent_model), (Some("opus"), None), "what it was started with, until it says");

        // `/model sonnet` in Claude: its PostModelSwitch hook (Claude Code 2.1.291's fields).
        let hook = |d: &Daemon, body: serde_json::Value| {
            let r = reqwest::blocking::Client::new().post(d.proxy.base_url(&id, "hook")).body(body.to_string()).send().unwrap();
            assert!(r.status().is_success());
        };
        hook(&d, serde_json::json!({"hook_event_name": "PostModelSwitch", "from_model": "claude-opus-5-5", "to_model": "claude-sonnet-5-5", "requested_model": "sonnet", "source": "command"}));
        let now = shown(&d);
        assert_eq!((now.controls.model.as_deref(), now.agent_model.as_deref()), (Some("claude-sonnet-5-5"), Some("claude-sonnet-5-5")));
        assert_eq!(s.controls.model.as_deref(), Some("opus"), "what its flags say");
        assert_eq!(mode::current(&d, &s).model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(snapshot(&d, &s).controls.model.as_deref(), Some("claude-sonnet-5-5"), "what it resumes with");

        // dinod restarts: the agent starts again on the model it was on, and that's what shows.
        save(&d);
        let saved = load_saved(&d.home);
        assert_eq!(saved[0].controls.model.as_deref(), Some("claude-sonnet-5-5"));
        s.pane.kill();
        let d2 = new_daemon(d.home.clone(), Proxy::start(HashMap::new()).unwrap(), vec![claude]);
        restore(&d2, saved);
        let back = shown(&d2);
        assert_eq!((back.controls.model.as_deref(), back.agent_model), (Some("claude-sonnet-5-5"), None));
        let s2 = session(&d2, &id);
        assert_eq!(s2.controls.model.as_deref(), Some("claude-sonnet-5-5"));
        s2.pane.kill();
    }

    /// Codex's model is what its rollout says, as it writes it (Codex 0.160's lines, recorded):
    /// a rollout begun since it started is read from its start (`/model` before its first
    /// prompt included), one it resumed only from where it is (what an earlier run was on isn't
    /// what this one is), and a `/model` between turns is followed as it's written.
    #[test]
    fn codexs_model_is_the_one_its_rollout_says() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-codex-model");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let meta = |id: &str| {
            format!(r#"{{"timestamp":"2026-10-05T12:00:00.000Z","type":"session_meta","payload":{{"id":"{id}","cwd":"/r","originator":"codex_cli_rs","cli_version":"0.160.0","source":"cli"}}}}"#)
        };
        let turn = |model: &str| {
            format!(
                r#"{{"timestamp":"2026-10-05T12:00:01.000Z","type":"turn_context","payload":{{"turn_id":"t1","cwd":"/r","approval_policy":"on-request","model":"{model}","effort":"xhigh","summary":"none"}}}}"#
            )
        };
        let switched = |model: &str| {
            format!(
                r#"{{"timestamp":"2026-10-05T12:00:09.000Z","type":"event_msg","payload":{{"type":"thread_settings_applied","thread_id":"t","thread_settings":{{"model":"{model}","model_provider_id":"openai","approval_policy":"on-request","reasoning_effort":"xhigh"}}}}}}"#
            )
        };
        let prompt = r#"{"timestamp":"2026-10-05T12:00:01.000Z","type":"event_msg","payload":{"type":"user_message","message":"hi"}}"#;
        // A Codex that holds its rollout open, writing what it's given: `<name>.lines` at once,
        // then whatever `<name>.more` holds once it's there.
        let fake = |name: &str| {
            let program = dir.join(name);
            let base = dir.join(name).display().to_string();
            let rollout = dir.join(format!("rollout-2026-10-05T12-00-00-01a0e93b-2fcf-7a20-8efb-{name}.jsonl"));
            std::fs::write(
                &program,
                format!("#!/bin/sh\nexec 3>>'{}'\ncat '{base}.lines' >&3\nwhile [ ! -e '{base}.more' ]; do sleep 0.05; done\ncat '{base}.more' >&3\nexec sleep 600\n", rollout.display()),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            (program, rollout, base)
        };
        let launcher = |program: &Path| LauncherInfo {
            short: "codex".into(),
            agent_id: "codex".into(),
            label: "Codex".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let more = |base: &str, line: String| {
            std::fs::write(format!("{base}.tmp"), line + "\n").unwrap();
            std::fs::rename(format!("{base}.tmp"), format!("{base}.more")).unwrap();
        };
        let said = |d: &Daemon, id: &str| d.proxy.stats.session(id).agent_model;

        // A new conversation: `/model gpt-5.6-luna` before its first prompt, then that turn.
        let (program, _, base) = fake("aaaaaaaaaaaa");
        std::fs::write(format!("{base}.lines"), [meta("01a0e93b-2fcf-7a20-8efb-aaaaaaaaaaaa"), switched("gpt-5.6-luna"), prompt.to_string(), turn("gpt-5.6-luna")].join("\n") + "\n").unwrap();
        let d = test_daemon(vec![launcher(&program)]);
        let id = spawn(&d, Launch { controls: Controls { model: Some("gpt-5.5".into()), ..Controls::default() }, ..Launch::new("codex", vec![], Some(dir.display().to_string())) }).unwrap();
        let s = session(&d, &id);
        wait_for("its model, from the start of its new rollout", || {
            codex::watch(&d);
            said(&d, &id).is_some()
        });
        assert_eq!(said(&d, &id).as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(mode::current(&d, &s).model.as_deref(), Some("gpt-5.6-luna"), "what it resumes with, not -m gpt-5.5");
        // `/model` between turns, written as it's made.
        more(&base, switched("gpt-5.5-mini"));
        wait_for("the switch", || {
            codex::watch(&d);
            said(&d, &id).as_deref() == Some("gpt-5.5-mini")
        });
        s.pane.kill();

        // A conversation it resumed: what it says from now on, not what an earlier run was on.
        let (program, rollout, base) = fake("bbbbbbbbbbbb");
        std::fs::write(&rollout, [meta("01a0e93b-2fcf-7a20-8efb-bbbbbbbbbbbb"), prompt.to_string(), turn("gpt-5.4")].join("\n") + "\n").unwrap();
        std::fs::write(format!("{base}.lines"), "").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2100));
        let d = test_daemon(vec![launcher(&program)]);
        let id = spawn(&d, Launch::new("codex", vec![], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        wait_for("its rollout", || {
            codex::watch(&d);
            s.rollout.lock().unwrap().path.is_some()
        });
        assert_eq!(said(&d, &id), None, "an earlier run's model");
        more(&base, turn("gpt-5.6-luna"));
        wait_for("its next turn", || {
            codex::watch(&d);
            said(&d, &id).is_some()
        });
        assert_eq!(said(&d, &id).as_deref(), Some("gpt-5.6-luna"));
        s.pane.kill();
    }

    /// A Claude whose session has a config folder of its own (`CLAUDE_CONFIG_DIR` in the account
    /// it keeps, as one continued from outside dino does) is started again on its conversation,
    /// found there: started with the same id instead, Claude refused it ("Session ID … is already
    /// in use") and every restart ended the session. An ended one's folder is known too, for its
    /// conversation to be read.
    #[test]
    fn a_claude_with_its_own_config_folder_resumes_its_conversation_there() {
        let dir = test_home().join("own-claude-config");
        let config = dir.join("config");
        let conversation = new_uuid();
        std::fs::create_dir_all(config.join("projects/-w")).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: "/usr/bin/true".into(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude.clone()]);
        let saved = SavedSession {
            id: "9401".into(),
            launcher: "claude".into(),
            cwd: dir.display().to_string(),
            agent_session: Some(conversation.clone()),
            account: vec![("CLAUDE_CONFIG_DIR".into(), config.display().to_string())],
            ..SavedSession::default()
        };
        let start = || {
            let mut agent_session = saved.agent_session.clone();
            local_spec(&d, &Settings::default(), &claude, Some(saved.cwd.clone()), &saved.id, &mut agent_session, Some(&saved), &Controls::default(), &[], None, None).0
        };
        let flag = |spec: &SpawnSpec| spec.args.windows(2).find(|w| w[1] == conversation).map(|w| w[0].clone());
        assert_eq!(flag(&start()).as_deref(), Some("--session-id"), "nothing said yet: a new conversation with its id");
        std::fs::write(config.join(format!("projects/-w/{conversation}.jsonl")), "{}\n").unwrap();
        let spec = start();
        assert_eq!(flag(&spec).as_deref(), Some("--resume"));
        assert_eq!(spec.env.get("CLAUDE_CONFIG_DIR"), Some(&config.display().to_string()), "and it runs with its folder");

        let other = dir.join("ended-config");
        let ended = SavedSession { id: "9402".into(), ended: true, account: vec![("CLAUDE_CONFIG_DIR".into(), other.display().to_string())], ..saved.clone() };
        spawn(&d, Launch { restore: Some(ended.clone()), ..Launch::new("claude", vec![], Some(ended.cwd.clone())) }).unwrap();
        assert!(session(&d, "9402").pane.is_exited());
        assert!(claude_config::homes().contains(&other));
    }

    /// A Codex session is named for its conversation, as Codex's own records name it: its first
    /// prompt, then the thread name Codex gives it (`session_index.jsonl` beside its `sessions`),
    /// never the folder Codex puts on its terminal (its default title is the project), which
    /// named every Codex session "work" like a shell tab.
    #[test]
    fn a_codex_session_is_named_for_its_conversation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-codex-title");
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("work");
        let home = dir.join("codex-home");
        let day = home.join("sessions/2026/10/05");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&day).unwrap();
        let id = "01a0e93b-2fcf-7a20-8efb-cccccccccccc";
        let rollout = day.join(format!("rollout-2026-10-05T12-00-00-{id}.jsonl"));
        let lines = [
            format!(
                r#"{{"timestamp":"2026-10-05T12:00:00.000Z","type":"session_meta","payload":{{"id":"{id}","cwd":"{}","originator":"codex_cli_rs","cli_version":"0.160.1","source":"cli"}}}}"#,
                work.display()
            ),
            r#"{"timestamp":"2026-10-05T12:00:01.000Z","type":"event_msg","payload":{"type":"user_message","message":"add a dark mode"}}"#.to_string(),
        ];
        std::fs::write(dir.join("lines"), lines.join("\n") + "\n").unwrap();
        // Its terminal titled with its folder, its rollout held open.
        let program = dir.join("codex");
        std::fs::write(&program, format!("#!/bin/sh\nprintf '\\033]0;%s\\007' \"$(basename \"$PWD\")\"\nexec 3>>'{}'\ncat '{}' >&3\nexec sleep 600\n", rollout.display(), dir.join("lines").display()))
            .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let codex = LauncherInfo {
            short: "codex".into(),
            agent_id: "codex".into(),
            label: "Codex".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![codex]);
        let sid = spawn(&d, Launch::new("codex", vec![], Some(work.display().to_string()))).unwrap();
        let s = session(&d, &sid);
        let title = |d: &Daemon| match state(d) {
            Response::State { sessions, .. } => sessions.into_iter().find(|x| x.id == sid).and_then(|x| x.title),
            _ => None,
        };
        wait_for("its rollout and its terminal's title", || {
            codex::watch(&d);
            s.rollout.lock().unwrap().path.is_some() && s.pane.title().is_some()
        });
        assert_eq!(s.pane.title().as_deref(), Some("work"), "Codex's own title: its folder");
        assert_eq!(title(&d).as_deref(), Some("add a dark mode"), "before Codex names it, its first prompt");
        std::fs::write(home.join("session_index.jsonl"), format!(r#"{{"id":"{id}","thread_name":"Dark mode for settings","updated_at":"2026-10-05T12:00:09Z"}}"#) + "\n").unwrap();
        wait_for("the name Codex gave it", || {
            codex::watch(&d);
            title(&d).as_deref() == Some("Dark mode for settings")
        });
        s.pane.kill();
    }

    /// An archived session is listed by the name it went by: the one the user gave it, else the
    /// one its agent gave the conversation (Claude titles its terminal with the topic). That one
    /// went with its agent: the archive listed it as "claude-N", and unarchived, Claude titled it
    /// again. Started again, it goes by the same name.
    #[test]
    fn an_archived_session_is_listed_by_the_name_it_went_by() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-archived-title");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Titles its terminal, spinner first, as Claude does, with whatever `title` says.
        let program = dir.join("claude");
        std::fs::write(&program, format!("#!/bin/sh\nprintf '\\033]0;\u{2733} %s\\007' \"$(cat '{}')\"\nexec sleep 600\n", dir.join("title").display())).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude]);
        let title_of = |id: &str| match state(&d) {
            Response::State { sessions, .. } => sessions.into_iter().find(|x| x.id == id).and_then(|x| x.title),
            _ => None,
        };
        let listed = || match lifecycle::serve(&d, Request::Archived) {
            Response::Archived { sessions } => sessions,
            other => panic!("{other:?}"),
        };
        // Started, titled `title`, renamed `label` if given, archived and started again: how it's
        // listed in between, and how it goes by after.
        let round = |title: &str, label: Option<&str>| {
            std::fs::write(dir.join("title"), title).unwrap();
            let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
            let s = session(&d, &id);
            wait_for("its terminal's title", || s.pane.title().is_some_and(|t| t.ends_with(title)));
            if let Some(name) = label {
                assert!(matches!(lifecycle::serve(&d, Request::Rename { id: id.clone(), name: name.into() }), Response::Ok));
            }
            assert!(matches!(lifecycle::serve(&d, Request::Archive { id: id.clone() }), Response::Ok));
            let a = listed().into_iter().find(|a| a.id == id).unwrap();
            assert!(a.name.starts_with("claude"), "dino's own name: {}", a.name);
            let Response::Created { id: back, .. } = lifecycle::serve(&d, Request::Unarchive { id: id.clone() }) else { panic!("unarchived") };
            let s = session(&d, &back);
            wait_for("its terminal's title again", || s.pane.title().is_some_and(|t| t.ends_with(title)));
            let after = title_of(&back);
            s.pane.kill();
            (a.label, a.title, after)
        };

        let (label, listed_as, after) = round("Bio rewrite", None);
        assert_eq!((label, listed_as.as_deref()), (None, Some("Bio rewrite")), "the agent's name for it, without its spinner");
        assert_eq!(after.as_deref(), Some("Bio rewrite"), "and it goes by it again");

        let (label, listed_as, after) = round("Bio rewrite", Some("Bio"));
        assert_eq!((label.as_deref(), listed_as.as_deref()), (Some("Bio"), Some("Bio")), "the user's name over the agent's");
        assert_eq!(after.as_deref(), Some("Bio"));

        let (_, listed_as, _) = round("Claude Code", None);
        assert_eq!(listed_as, None, "only the agent's own name: listed by dino's");

        // Kept across a restart; one archived by an older dinod has none, and is listed as before.
        std::fs::write(dir.join("title"), "Bio rewrite").unwrap();
        let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        wait_for("its terminal's title", || s.pane.title().is_some_and(|t| t.ends_with("Bio rewrite")));
        assert!(matches!(lifecycle::serve(&d, Request::Archive { id: id.clone() }), Response::Ok));
        let Response::Archived { sessions } = lifecycle::serve(&restarted(&d), Request::Archived) else { panic!("listed") };
        assert_eq!(sessions.iter().find(|a| a.id == id).and_then(|a| a.title.as_deref()), Some("Bio rewrite"));
        let older: ipc::ArchivedInfo = serde_json::from_str(r#"{"id":"1","name":"claude-3","label":null,"launcher":"claude","cwd":"/","branch":null,"archived_at":0,"resumable":false,"worktree_removed":false,"agent":"claude","agent_session":null,"pinned":false}"#).unwrap();
        assert_eq!(older.title, None);
    }

    /// A run that answers one prompt and leaves (`dino new claude -p …`) says so while it's there
    /// and once archived, also over a restart; nothing else about it is different: it's listed like
    /// any session. One started to talk to isn't one, whatever its prompt says.
    #[test]
    fn a_print_run_is_listed_as_headless() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-headless");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        std::fs::write(&program, "#!/bin/sh\nexec sleep 600\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude, shell()]);
        let start = |launcher: &str, args: &[&str]| spawn(&d, Launch::new(launcher, args.iter().map(|a| a.to_string()).collect(), Some(dir.display().to_string()))).unwrap();
        let run = start("claude", &["-p", "Fix it", "-n", "lin-1", "--output-format", "text"]);
        let talk = start("claude", &["what does claude -p do?"]);
        let sh = start("shell", &[]);
        let Response::State { sessions, .. } = state(&d) else { panic!("no state") };
        let said: Vec<_> = sessions.iter().map(|s| (s.id.clone(), s.headless)).collect();
        assert_eq!(said, [(run.clone(), true), (talk.clone(), false), (sh.clone(), false)]);

        for id in [&run, &talk] {
            assert!(matches!(lifecycle::serve(&d, Request::Archive { id: id.clone() }), Response::Ok));
        }
        let Response::Archived { sessions } = lifecycle::serve(&restarted(&d), Request::Archived) else { panic!("not listed") };
        let said = |id: &str| sessions.iter().find(|a| a.id == id).map(|a| a.headless);
        assert_eq!((said(&run), said(&talk)), (Some(true), Some(false)));
        session(&d, &sh).pane.kill();
    }

    /// Opened again (resumed, unarchived, forked), a run that answered one prompt and left is a
    /// session to talk to on its conversation, with what it was denied; one that failed at it is
    /// listed as any session is, archived too, or nobody would know.
    #[test]
    fn a_print_run_opens_as_a_session_to_talk_to_and_is_listed_when_it_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-reopened");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        // Leaves with the code in `code` when it's asked to print, and stays otherwise.
        let script = "#!/bin/sh\necho \"$@\" >> 'DIR/args'\ncase \" $* \" in *' -p '*) exit $(cat 'DIR/code');; esac\nexec sleep 600\n";
        std::fs::write(&program, script.replace("DIR", &dir.display().to_string())).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude]);
        let ended = |code: u32| {
            std::fs::write(dir.join("code"), code.to_string()).unwrap();
            let args = ["-p", "Fix it", "--output-format", "text", "--disallowed-tools", "Bash(rm:*)", "WebFetch"];
            let id = spawn(&d, Launch::new("claude", args.map(String::from).to_vec(), Some(dir.display().to_string()))).unwrap();
            let s = session(&d, &id);
            wait_for("the run to end", || s.pane.is_exited() && s.pane.exit_code() == Some(code));
            let conversation = s.agent_session.lock().unwrap().clone().unwrap();
            let projects = test_home().join("projects/reopened");
            std::fs::create_dir_all(&projects).unwrap();
            std::fs::write(projects.join(format!("{conversation}.jsonl")), "{}\n").unwrap();
            (id, conversation)
        };
        let listed = |d: &Daemon, id: &str| match state(d) {
            Response::State { sessions, .. } => sessions.iter().find(|s| s.id == id).map(|s| s.headless),
            _ => None,
        };
        let starts = || std::fs::read_to_string(dir.join("args")).unwrap().lines().map(String::from).collect::<Vec<_>>();
        // `open` starts one session, to talk to, on `conversation`.
        let opens = |conversation: &str, open: &dyn Fn() -> String| {
            let before = starts().len();
            let id = open();
            wait_for("it to start", || starts().len() > before);
            let args = starts().pop().unwrap();
            assert!(args.contains(&format!("--resume {conversation}")) && args.contains("--disallowed-tools Bash(rm:*) WebFetch"), "{args}");
            assert!(!args.contains("-p ") && !args.contains("Fix it") && !args.contains("--output-format"), "{args}");
            assert_eq!(listed(&d, &id), Some(false));
            session(&d, &id).pane.kill();
        };

        let (id, c) = ended(0);
        assert_eq!(listed(&d, &id), Some(true), "done, it has nothing to show");
        opens(&c, &|| fork::fork(&d, &id, None, false, None).unwrap());
        opens(&c, &|| {
            resume(&d, &id).unwrap();
            id.clone()
        });

        let (id, c) = ended(1);
        assert_eq!(listed(&d, &id), Some(false), "it failed");
        lifecycle::archive(&d, &id).unwrap();
        let archived = |d: &Daemon, id: &str| match lifecycle::serve(&restarted(d), Request::Archived) {
            Response::Archived { sessions } => sessions.iter().find(|a| a.id == id).map(|a| a.headless),
            other => panic!("{other:?}"),
        };
        assert_eq!(archived(&d, &id), Some(false));
        opens(&c, &|| match lifecycle::serve(&d, Request::Unarchive { id: id.clone() }) {
            Response::Created { id, .. } => id,
            other => panic!("{other:?}"),
        });

        // Cut short by dinod stopping: the next one doesn't start it again, which could only fail
        // without its prompt. It's there, ended and listed, and opens on its conversation.
        std::fs::write(&program, script.replace("DIR", &dir.display().to_string()).replace("exit $(cat", "exec sleep 600 $(cat")).unwrap();
        let before = starts().len();
        let id = spawn(&d, Launch::new("claude", vec!["-p".into(), "Fix it".into(), "--disallowed-tools".into(), "Bash(rm:*)".into(), "WebFetch".into()], Some(dir.display().to_string()))).unwrap();
        let s = session(&d, &id);
        let c = s.agent_session.lock().unwrap().clone().unwrap();
        std::fs::write(test_home().join(format!("projects/reopened/{c}.jsonl")), "{}\n").unwrap();
        wait_for("it to start", || starts().len() > before);
        assert_eq!(listed(&d, &id), Some(true), "while it runs");
        let saved = snapshot(&d, &s);
        s.pane.kill();
        let before = starts();
        let next = test_daemon(vec![d.launcher("claude").unwrap()]);
        restore(&next, vec![saved]);
        let s = session(&next, &id);
        assert!(s.pane.is_exited() && s.pane.exit_code().is_none());
        assert_eq!(listed(&next, &id), Some(false), "it didn't finish");
        resume(&next, &id).unwrap();
        wait_for("it to start", || starts().len() > before.len());
        assert_eq!(starts().len(), before.len() + 1, "only as it was opened");
        assert!(starts().last().unwrap().ends_with(&format!("--resume {c} --disallowed-tools Bash(rm:*) WebFetch")), "{:?}", starts().last());
        assert_eq!(listed(&next, &id), Some(false));
        session(&next, &id).pane.kill();
    }

    /// With bypass allowed and Claude's warning about it accepted in its config folder, Claude
    /// starts with bypass in its Shift+Tab cycle without starting in it, so switching into it is a
    /// keypress in Claude; never before it's accepted, when the flag would put the warning up as
    /// every session starts.
    #[test]
    fn claude_starts_with_bypass_in_reach_once_its_warning_is_accepted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-bypass");
        let config = dir.join("config");
        std::fs::create_dir_all(&config).unwrap();
        let program = dir.join("claude");
        let fake = FAKE_CLAUDE
            .replace("my $i = 0;", "push @modes, \"\\x{23F5}\\x{23F5} bypass permissions on (shift+tab to cycle)\" if grep { $_ eq \"--allow-dangerously-skip-permissions\" } @ARGV;\npush @modes, \"\\x{23F5}\\x{23F5} auto mode on (shift+tab to cycle)\";\nmy $i = $#modes;");
        std::fs::write(&program, fake).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo {
            short: "claude".into(),
            agent_id: "claude".into(),
            label: "Claude Code".into(),
            program: program.display().to_string(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![claude]);
        let start = |accepted: bool, id: &str| {
            std::fs::write(config.join("settings.json"), format!(r#"{{"skipDangerousModePermissionPrompt": {accepted}}}"#)).unwrap();
            // Its own config folder, as an agent continued from outside dino keeps its account.
            let saved = SavedSession {
                id: id.into(),
                name: id.into(),
                launcher: "claude".into(),
                cwd: dir.display().to_string(),
                controls: Controls { mode: Some("auto".into()), ..Controls::default() },
                account: vec![("CLAUDE_CONFIG_DIR".into(), config.display().to_string())],
                ..SavedSession::default()
            };
            spawn(&d, Launch { restore: Some(saved), ..Launch::new("claude", vec![], Some(dir.display().to_string())) }).unwrap();
            let s = session(&d, id);
            let t = Instant::now();
            while mode::now(&s, None).as_deref() != Some("auto") {
                assert!(t.elapsed() < std::time::Duration::from_secs(10), "its footer: {}", s.pane.text(0));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            s
        };

        // Never accepted: the flag would put Claude's warning up as it starts.
        let s = start(false, "9301");
        assert!(s.reach.is_empty());
        s.pane.kill();

        let s = start(true, "9302");
        assert_eq!(s.reach, ["--allow-dangerously-skip-permissions"]);
        s.pane.kill();
    }

    /// Claude's settings carry the proxy's secret (its hook URL): they leave the command line for
    /// a file only this user can read.
    #[test]
    fn claude_settings_leave_the_command_line() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dino-settings-test-{}", std::process::id())).join("run/7");
        let json = r#"{"hooks":{"Stop":[{"hooks":[{"type":"http","url":"http://127.0.0.1:1/k/SECRET/s/7/hook"}]}]}}"#;
        let mut args: Vec<String> = ["--mcp-config", "{}", "--settings", json, "--model", "haiku"].map(String::from).into();
        private_settings_in(&dir, "7", &mut args);
        assert!(!args.iter().any(|a| a.contains("SECRET")), "{args:?}");
        let path = dir.join("claude-settings.json");
        assert_eq!(args[3], path.display().to_string());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), json);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        // A path given by the user stays as it is.
        let mut theirs: Vec<String> = ["--settings", "/Users/me/s.json"].map(String::from).into();
        private_settings_in(&dir, "8", &mut theirs);
        assert_eq!(theirs[1], "/Users/me/s.json");
        // dinod's header for agents with the secret off their command line is the proxy's.
        assert_eq!(dino_core::agent::KEY_HEADER, dino_proxy::KEY_HEADER);
        std::fs::remove_dir_all(dir.parent().unwrap().parent().unwrap()).unwrap();
    }

    /// A client reattaching while a restart (a mode switched) replaces the session's program waits
    /// for the new one. Attached to the old one, it saw that end, by then out of the list, and
    /// took it for the session's removal: `dino attach` exited and closed its terminal.
    #[test]
    fn reattaching_during_a_restart_gets_the_new_program() {
        let home = test_home().to_path_buf();
        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], Some(home.display().to_string()))).unwrap();
        let old = session(&d, &id);

        // `restart`, up to starting the new program, which can take seconds on a busy Mac.
        old.replaced.store(true, Ordering::Relaxed);
        old.subscribers.lock().unwrap().clear();
        old.pane.kill();
        wait_for("the old program to end", || old.pane.is_exited());

        let (mut client, server) = UnixStream::pair().unwrap();
        let d2 = d.clone();
        std::thread::spawn(move || serve(&d2, server));
        ipc::write_json(&mut client, &Request::Attach { id: id.clone(), cols: 80, rows: 24, wait: false, scrollback: None }).unwrap();
        client.set_read_timeout(Some(std::time::Duration::from_millis(400))).unwrap();
        let mut b = [0u8; 1];
        let early = io::Read::read(&mut client, &mut b);
        assert!(early.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock), "answered before the new program was there: {early:?}");

        let mut saved = snapshot(&d, &old);
        saved.ended = false;
        saved.exit_code = None;
        spawn(&d, Launch::of(saved.clone())).unwrap();
        take_place(&d, &old);
        let new = session(&d, &id);
        assert!(!Arc::ptr_eq(&new, &old) && !new.replaced.load(Ordering::Relaxed));

        client.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        let (kind, ok) = ipc::read_frame(&mut client).unwrap();
        assert!(kind == ipc::JSON && matches!(serde_json::from_slice(&ok), Ok(Response::Ok)));
        ipc::write_frame(&mut client, ipc::DATA, b"echo new-$((6*7))\r").unwrap();
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("new-42") {
            let (kind, payload) = ipc::read_frame(&mut client).unwrap();
            assert_ne!(kind, ipc::EXIT, "the client was told the session ended");
            seen.extend(payload);
        }
        kill(&d, &id);
    }

    /// A client attaching in the moment a restart starts, after `attachable` gave it the old
    /// program and before `restart` let that program's subscribers go, is let go too: it
    /// reattaches to the new one, rather than wait on the old one for good while its keys went to a
    /// program that's gone.
    #[test]
    fn a_client_attaching_as_a_restart_starts_is_let_go_to_reattach() {
        let home = test_home().to_path_buf();
        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], Some(home.display().to_string()))).unwrap();
        let old = session(&d, &id);
        // `restart`, as far as letting the old program's clients go.
        old.replaced.store(true, Ordering::Relaxed);
        old.subscribers.lock().unwrap().clear();

        let (mut client, server) = UnixStream::pair().unwrap();
        // Before `attach` can answer and let go: macOS refuses to set a timeout on a socket whose
        // other end has closed (EINVAL).
        client.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let (d2, old2) = (d.clone(), old.clone());
        let attaching = std::thread::spawn(move || attach(&d2, &old2, server, 80, 24, None));
        let (kind, _) = ipc::read_frame(&mut client).unwrap();
        assert_eq!(kind, ipc::JSON);
        let next = ipc::read_frame(&mut client);
        assert!(next.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::UnexpectedEof), "still attached to the old program: {next:?}");
        attaching.join().unwrap().unwrap();
        assert!(old.subscribers.lock().unwrap().is_empty());
        assert_eq!(old.attached.load(Ordering::Relaxed), 0);
        assert_eq!(old.clients.lock().unwrap().size(), None);
        kill(&d, &id);
    }

    /// A client waiting on the state hears once a second of what an agent's work moves on all the
    /// time (here a title), with its last value, and at once of anything else (here a name, set
    /// by no request, as a session asking or done isn't).
    #[test]
    fn what_moves_all_the_time_is_told_once_a_second_and_the_rest_at_once() {
        let home = test_home().to_path_buf();
        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], Some(home.display().to_string()))).unwrap();
        let s = session(&d, &id);
        wait_for("the prompt", || s.pane.reads_keys());
        let (mut client, server) = UnixStream::pair().unwrap();
        let d2 = d.clone();
        std::thread::spawn(move || serve(&d2, server));
        let mut seen = None;
        let mut next = || {
            ipc::write_json(&mut client, &Request::StateChange { seen }).unwrap();
            let (_, payload) = ipc::read_frame(&mut client).unwrap();
            let Response::State { mut sessions, version, .. } = serde_json::from_slice(&payload).unwrap() else { panic!("not a state") };
            seen = version;
            sessions.remove(0)
        };
        let (moving, titles) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicU64::new(0)));
        let mover = std::thread::spawn({
            let (s, moving, titles) = (s.clone(), moving.clone(), titles.clone());
            move || {
                while moving.load(Ordering::Relaxed) {
                    let n = titles.fetch_add(1, Ordering::Relaxed);
                    s.pane.feed(format!("\x1b]0;step {n}\x07").as_bytes());
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        });
        next();
        let (began, mut told) = (Instant::now(), 0);
        while told < 3 {
            next();
            told += 1;
        }
        let took = began.elapsed();
        assert!(took >= std::time::Duration::from_millis(2900) && took < std::time::Duration::from_secs(8), "{told} answers in {took:?}");
        // Right after one, so a second before the next is due.
        let named = Instant::now();
        *s.label.lock().unwrap() = Some("named".into());
        assert_eq!(next().label.as_deref(), Some("named"));
        assert!(named.elapsed() < std::time::Duration::from_millis(900), "a name waited {:?}", named.elapsed());
        moving.store(false, Ordering::Relaxed);
        mover.join().unwrap();
        // The last one is told too, not lost in the second it came in.
        *s.label.lock().unwrap() = None;
        s.pane.feed(b"\x1b]0;the last\x07");
        let until = Instant::now() + std::time::Duration::from_secs(5);
        while next().title.as_deref() != Some("the last") {
            assert!(Instant::now() < until, "the last title never came");
        }
        kill(&d, &id);
    }

    /// A client's keys are read from the moment it attaches, not once its screen (the scrollback
    /// with it) has gone out to it: a client slow to read that, or one that never does and leaves
    /// (a script's one-off attach), had them held back or lost. However it leaves, it no longer
    /// decides the session's size, nor keeps dinod's emulator from answering the program.
    #[test]
    fn a_client_types_before_reading_its_screen_and_leaves_nothing_behind() {
        let home = test_home().to_path_buf();
        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], Some(home.display().to_string()))).unwrap();
        let s = session(&d, &id);
        // A scrollback longer than a socket holds (8 KB each way on macOS).
        s.pane.write(b"seq 1 3000\r".to_vec());
        wait_for("the scrollback", || s.pane.text(0).contains("\n3000"));

        // The app's pane, in the background: it reads all it's sent.
        let (mut pane, server) = UnixStream::pair().unwrap();
        let d2 = d.clone();
        std::thread::spawn(move || serve(&d2, server));
        ipc::write_json(&mut pane, &Request::Attach { id: id.clone(), cols: 100, rows: 30, wait: false, scrollback: None }).unwrap();
        ipc::write_frame(&mut pane, ipc::FOCUS, &[0]).unwrap();
        std::thread::spawn(move || while ipc::read_frame(&mut pane).is_ok() {});
        wait_for("the pane's size", || s.pane.size() == (100, 30));

        // A client that types and goes without reading what it's sent.
        let (mut once, server) = UnixStream::pair().unwrap();
        let d2 = d.clone();
        let served = std::thread::spawn(move || serve(&d2, server));
        ipc::write_json(&mut once, &Request::Attach { id: id.clone(), cols: 120, rows: 40, wait: false, scrollback: None }).unwrap();
        let (kind, _) = ipc::read_frame(&mut once).unwrap();
        assert_eq!(kind, ipc::JSON);
        ipc::write_frame(&mut once, ipc::DATA, b"echo typed-$((6*7))\r").unwrap();
        wait_for("what it typed", || s.pane.text(0).contains("\ntyped-42"));
        assert_eq!(s.pane.size(), (120, 40), "attached, it decides the size");
        drop(once);
        let _ = served.join();
        wait_for("the pane's size back", || s.pane.size() == (100, 30));
        assert_eq!(s.attached.load(Ordering::Relaxed), 1, "only the pane");
        assert!(!s.pane.shared.answer_queries.load(Ordering::Relaxed));
        kill(&d, &id);
    }

    /// ⌘I's keys go to a shell only while something reads keys in its terminal: at its prompt, its
    /// line editor. In line mode its terminal would print them under the line (`^[[105;9u`) for
    /// what runs to read: a command, or the shell itself before its next prompt (old bash asking
    /// for a # line).
    #[test]
    fn keys_for_the_ai_line_wait_for_a_prompt() {
        let home = test_home().to_path_buf();
        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], Some(home.display().to_string()))).unwrap();
        let s = session(&d, &id);
        let send = |text: &str| {
            let (mut client, server) = UnixStream::pair().unwrap();
            let d2 = d.clone();
            std::thread::spawn(move || serve(&d2, server));
            ipc::write_json(&mut client, &Request::SendKeys { id: id.clone(), text: text.into() }).unwrap();
            let (_, answer) = ipc::read_frame(&mut client).unwrap();
            serde_json::from_slice::<Response>(&answer).unwrap()
        };
        wait_for("the prompt", || s.pane.reads_keys());
        assert!(matches!(send("echo typed-$((6*7))\r"), Response::Ok));
        wait_for("the keys to run", || s.pane.text(0).contains("typed-42"));

        for (busy, what) in [("sleep 30", "a command"), ("read line", "the shell reading a line")] {
            wait_for("the prompt", || s.pane.reads_keys());
            s.pane.write(format!("{busy}\r").into_bytes());
            // In front, not on its way there, when the ⌃C would miss it.
            wait_for(what, || !s.pane.reads_keys() && (busy == "read line" || s.pane.foreground() != s.pane.pid()));
            let answer = send("\x1b[105;9u");
            assert!(matches!(&answer, Response::Error { message } if message.contains("prompt")), "{what}: {answer:?}");
            s.pane.write(b"\x03".to_vec());
        }
        wait_for("the prompt", || s.pane.reads_keys());
        assert!(!s.pane.text(0).contains("105;9u"), "{}", s.pane.text(0));
        kill(&d, &id);
    }

    /// A session whose program exits stays, ended, across a dinod restart, and resumes in place.
    #[test]
    fn ended_sessions_are_kept_and_resume() {
        let home = test_home().to_path_buf();

        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], Some(home.display().to_string()))).unwrap();
        let s = session(&d, &id);
        s.pane.write(b"echo last-words-$((6*7)); exit 3\r".to_vec());
        wait_for("the shell to exit", || s.pane.is_exited() && s.pane.exit_code().is_some());
        assert_eq!(s.pane.exit_code(), Some(3));
        assert_eq!(String::from_utf8(ended_note(&d, &s)).unwrap(), "Shell (sh) exited with code 3 · Enter starts a new one");

        save(&d);
        let saved = load_saved(&d.home);
        assert_eq!(saved.len(), 1);
        assert!(saved[0].ended);
        assert_eq!(saved[0].exit_code, Some(3));
        assert!(screens_dir(&d.home).join(&id).exists());

        // dinod restarts: it comes back ended, its last screen up.
        let d2 = restarted(&d);
        restore(&d2, saved);
        let back = session(&d2, &id);
        assert!(back.pane.is_exited());
        assert_eq!(back.pane.exit_code(), Some(3));
        assert!(back.pane.text(100).contains("last-words-42"));

        resume(&d2, &id).unwrap();
        let live = session(&d2, &id);
        assert!(!live.pane.is_exited());
        assert_eq!(d2.sessions.lock().unwrap().len(), 1);
        assert!(resume(&d2, &id).is_err(), "only an ended session resumes");
        save(&d2);
        assert!(!load_saved(&d2.home)[0].ended);
        assert!(!screens_dir(&d2.home).join(&id).exists());

        // A shell comes back where it last was, not where it started (a crash loses only the screen).
        let sub = home.join("deeper");
        std::fs::create_dir_all(&sub).unwrap();
        *live.pane.shared.cwd.lock().unwrap() = Some(sub.display().to_string());
        save(&d2);
        assert_eq!(load_saved(&d2.home)[0].cwd, sub.display().to_string());
        // A folder since removed: back to where it started, rather than not starting at all.
        std::fs::remove_dir_all(&sub).unwrap();
        save(&d2);
        assert_eq!(load_saved(&d2.home)[0].cwd, live.cwd.display().to_string());

        // Removed: attached clients are told it's gone, not that it ended.
        kill(&d2, &id);
        assert!(ended_note(&d2, &live).is_empty());
        kill(&d, &id);
    }

    /// Deleting a session takes the worktree dino made for it along, uncommitted work and all,
    /// and its branch unless that has unmerged commits; a shell's folder stays.
    #[test]
    fn deleting_a_session_removes_its_worktree() {
        let home = test_home().to_path_buf();
        let repo = home.join("delete-repo");
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let shell = LauncherInfo {
            short: "shell".into(),
            agent_id: "shell".into(),
            label: "Shell (sh)".into(),
            program: "/bin/sh".into(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let agent = LauncherInfo {
            short: "agent".into(),
            agent_id: "agent".into(),
            label: "Agent".into(),
            program: "/bin/sh".into(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![shell, agent]);
        let start = || spawn_in_worktree(&d, Launch::new("agent", vec![], Some(repo.display().to_string()))).unwrap().0;
        let wt_of = |id: &str| d.worktrees.lock().unwrap().iter().find(|w| real(&w.path) == real(&session(&d, id).cwd)).cloned().unwrap();

        // Uncommitted work, nothing committed: all of it goes, the branch too.
        let id = start();
        let w = wt_of(&id);
        std::fs::write(w.path.join("a.txt"), "two\n").unwrap();
        std::fs::write(w.path.join("new.txt"), "new\n").unwrap();
        let plan = lifecycle::delete_session(&d, &id, true).unwrap();
        assert_eq!((plan.uncommitted, plan.unpushed, plan.keeps_branch), (2, 0, false));
        assert_eq!(plan.worktree, Some(real(&w.path)));
        assert!(w.path.exists(), "a dry run changes nothing");
        // A shell in it keeps it; a shell's own deletion takes nothing along.
        let sh = spawn(&d, Launch::new("shell", vec![], Some(w.path.display().to_string()))).unwrap();
        assert!(lifecycle::delete_session(&d, &id, true).unwrap().kept_for.is_some());
        assert_eq!(lifecycle::delete_session(&d, &sh, false).unwrap(), ipc::Deletion::default());
        assert!(w.path.exists());

        let pid = session(&d, &id).pane.pid().unwrap();
        lifecycle::delete_session(&d, &id, false).unwrap();
        assert!(!d.sessions.lock().unwrap().iter().any(|s| s.id == id));
        assert!(!load_saved(&d.home).iter().any(|s| s.id == id));
        assert!(unsafe { libc::kill(pid as i32, 0) } != 0, "its agent stopped");
        assert!(!w.path.exists());
        assert!(load_worktrees(&d.home).is_empty());
        assert!(git(&repo, &["branch", "--list", &w.branch]).is_empty(), "an empty branch goes");

        // A commit that isn't merged: the branch stays.
        let id = start();
        let w = wt_of(&id);
        std::fs::write(w.path.join("a.txt"), "three\n").unwrap();
        git(&w.path, &["commit", "-qam", "three"]);
        let done = lifecycle::delete_session(&d, &id, false).unwrap();
        assert_eq!((done.uncommitted, done.unpushed, done.keeps_branch), (0, 1, true));
        assert!(!w.path.exists());
        assert_eq!(git(&repo, &["branch", "--list", "--format=%(refname:short)", &w.branch]), w.branch);
        assert!(lifecycle::delete_session(&d, &id, false).is_err(), "it's gone");
    }

    #[test]
    fn clean_up_leaves_worktrees_in_use_alone() {
        let home = test_home().to_path_buf();
        let repo = home.join("cleanup-repo");
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        // Another tool's worktree (Claude Code's), with a file it was working on.
        let wt = repo.join(".claude/worktrees/fix");
        git(&repo, &["worktree", "add", "-q", "-b", "fix", &wt.to_string_lossy()]);
        std::fs::write(wt.join("draft.txt"), "draft\n").unwrap();
        let d = shell_daemon();
        let find = |d: &Daemon| {
            let repos = tree(d, vec![repo.display().to_string()]);
            repos.into_iter().flat_map(|r| r.worktrees).find(|w| real(Path::new(&w.path)) == real(&wt)).unwrap()
        };
        let w = find(&d);
        assert_eq!(w.made_by.as_deref(), Some("claude"));
        assert!(w.in_use, "it just changed: an agent between commands has no program in it");
        assert!(lifecycle::clean_up(&d, &wt.display().to_string(), true).unwrap_err().to_string().contains("changed in the last"));

        // An hour on.
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let age = |p: &Path| std::fs::File::options().write(true).open(p).unwrap().set_modified(hour_ago).unwrap();
        age(&wt.join("draft.txt"));
        age(&PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])).join("logs/HEAD"));
        d.summaries.lock().unwrap().clear();
        let w = find(&d);
        assert!(!w.in_use && w.users.is_empty());
        assert_eq!(w.git.as_ref().map(|g| (g.uncommitted, g.unpushed)), Some((1, 0)));

        // A program working in it: never removed, whatever is asked.
        let mut sleeper = std::process::Command::new("/bin/sleep").arg("30").current_dir(&wt).spawn().unwrap();
        wait_for("the program to show", || find(&d).users.contains(&"sleep".to_string()));
        assert!(find(&d).in_use);
        assert!(lifecycle::clean_up(&d, &wt.display().to_string(), true).unwrap_err().to_string().contains("sleep is working in it"));
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();

        // Uncommitted work stays unless the user said it may go.
        assert!(lifecycle::clean_up(&d, &wt.display().to_string(), false).is_err());
        assert!(wt.exists());
        lifecycle::clean_up(&d, &wt.display().to_string(), true).unwrap();
        assert!(!wt.exists());
        assert!(git(&repo, &["branch", "--list", "fix"]).is_empty(), "nothing on it but main's commits: it goes");
        assert!(lifecycle::clean_up(&d, &repo.display().to_string(), true).is_err(), "never the main checkout");
        assert!(repo.join("a.txt").exists());
    }

    /// A repo with many worktrees (agents make one per task): reading the tree again with nothing
    /// changed runs no git at all, not a status per worktree nor even the worktree list; a change
    /// in one worktree reads that one again, a commit in another that one.
    #[test]
    fn a_tree_read_runs_git_only_where_something_changed() {
        let repo = test_home().join(format!("many-worktrees-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let wts: Vec<PathBuf> = (0..30).map(|i| repo.join(format!(".claude/worktrees/w{i}"))).collect();
        for (i, wt) in wts.iter().enumerate() {
            git(&repo, &["worktree", "add", "-q", "-b", &format!("w{i}"), &wt.to_string_lossy()]);
        }
        let d = shell_daemon();
        let find = |trees: &[ipc::RepoInfo], wt: &Path| trees.iter().flat_map(|r| &r.worktrees).find(|w| real(Path::new(&w.path)) == real(wt)).cloned().unwrap();
        let ask = || tree(&d, vec![repo.display().to_string()]);
        // The watch is macOS's: on a busy Mac it can take a while to say.
        let wait_for = |what: &str, mut done: Box<dyn FnMut() -> bool + '_>| {
            let since = Instant::now();
            while !done() {
                assert!(since.elapsed() < std::time::Duration::from_secs(40), "timed out waiting for {what}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        let counts = || (d.git.reads.load(Ordering::Relaxed), d.git.listings.load(Ordering::Relaxed));
        // Each step starts once everything seen before it has been read: what the last one set
        // off (late, or in two goes) is never taken for this one's, and a watch macOS was slow to
        // give is up.
        let settle = || {
            wait_for(
                "everything seen to be read",
                Box::new(|| {
                    ask();
                    gitstate::settled(&d, &real(&repo))
                }),
            )
        };
        let first = ask();
        assert_eq!(counts().0, 30, "each worktree read once");
        assert!(wts.iter().all(|w| find(&first, w).git.is_some_and(|g| g.state == "empty")));
        settle();
        wait_for(
            "a read with nothing changed to run no git",
            Box::new(|| {
                let before = counts();
                ask();
                counts() == before
            }),
        );

        // Which worktrees were read again since `then`.
        let read_since = |then: Instant| -> Vec<String> {
            let known = d.summaries.lock().unwrap();
            let mut read: Vec<String> = wts.iter().map(|w| real(w)).filter(|w| known.get(w).is_some_and(|k| k.at > then)).collect();
            read.sort();
            read
        };
        settle();
        let then = Instant::now();
        std::fs::write(wts[7].join("draft.txt"), "draft\n").unwrap();
        wait_for("the new file to show", Box::new(|| find(&ask(), &wts[7]).git.is_some_and(|g| g.uncommitted == 1)));
        assert_eq!(read_since(then), [real(&wts[7])], "only the worktree that changed is read again");

        // Its files, then its HEAD (the watch may say so one after the other): it alone.
        settle();
        let then = Instant::now();
        git(&wts[3], &["commit", "-q", "--allow-empty", "-m", "Fix the parser"]);
        wait_for("the commit to show", Box::new(|| find(&ask(), &wts[3]).git.is_some_and(|g| g.ahead == 1 && g.label == "Fix the parser")));
        assert_eq!(read_since(then), [real(&wts[3])], "only the worktree whose HEAD moved");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The row an agent's session is under is the folder it runs in: an agent in a folder inside
    /// a plain folder (~/Movies in your home folder, where a shell is) gets a row of its own, never
    /// the outer folder's. A shell's folder inside one is still that one's.
    #[test]
    fn an_agent_in_a_folder_inside_a_plain_folder_is_under_its_own_row() {
        let home = test_home().join(format!("plain-home-{}", std::process::id()));
        let movies = home.join("Movies");
        let deeper = home.join("Documents");
        std::fs::create_dir_all(&movies).unwrap();
        std::fs::create_dir_all(&deeper).unwrap();
        let agent = LauncherInfo {
            short: "agent".into(),
            agent_id: "agent".into(),
            label: "Agent".into(),
            program: "/bin/sh".into(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![shell(), agent]);
        let shell_id = spawn(&d, Launch::new("shell", vec![], Some(home.display().to_string()))).unwrap();
        let agent_id = spawn(&d, Launch::new("agent", vec![], Some(movies.display().to_string()))).unwrap();
        let rows = |folders: Vec<String>| -> Vec<String> {
            let mut rows: Vec<String> = tree(&d, folders).iter().map(|r| real(Path::new(&r.path))).collect();
            rows.sort();
            rows
        };
        let want = vec![real(&home), real(&movies)];
        assert_eq!(rows(vec![]), want);
        // Whichever folder the app is in.
        assert_eq!(rows(vec![home.display().to_string()]), want);
        assert_eq!(rows(vec![movies.display().to_string()]), want);
        // A shell that `cd`s further in stays under the folder it's in.
        *session(&d, &shell_id).pane.shared.cwd.lock().unwrap() = Some(real(&deeper));
        assert_eq!(rows(vec![home.display().to_string()]), want);
        kill(&d, &agent_id);
        kill(&d, &shell_id);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A new repo, no worktrees but its main checkout (an agent's first session in it): its tree
    /// reads without a stream over no folders (macOS makes none, and freeing that one's state
    /// twice crashed dinod), and once it has a worktree, a change in that is seen.
    #[test]
    fn a_repo_without_worktrees_is_watched_once_it_has_one() {
        let repo = test_home().join(format!("no-worktrees-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let d = shell_daemon();
        let ask = || tree(&d, vec![repo.display().to_string()]);
        for _ in 0..20 {
            assert!(ask().iter().any(|r| real(Path::new(&r.path)) == real(&repo)));
        }
        let wait_for = |what: &str, mut done: Box<dyn FnMut() -> bool + '_>| {
            let since = Instant::now();
            while !done() {
                assert!(since.elapsed() < std::time::Duration::from_secs(40), "timed out waiting for {what}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        let wt = repo.join(".claude/worktrees/first");
        git(&repo, &["worktree", "add", "-q", "-b", "first", &wt.to_string_lossy()]);
        let find = || ask().iter().flat_map(|r| r.worktrees.clone()).find(|w| real(Path::new(&w.path)) == real(&wt));
        wait_for("the new worktree to show", Box::new(|| find().is_some_and(|w| w.git.is_some())));
        std::fs::write(wt.join("draft.txt"), "draft\n").unwrap();
        wait_for("its new file to show", Box::new(|| find().and_then(|w| w.git).is_some_and(|g| g.uncommitted == 1)));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// An agent's fallbacks as the proxy gets them: only routes that serve the API it talks in,
    /// that the policies allow and that are on. While its own account is spent, a new session
    /// starts with the agent its fallback names, saying why, unless asked to stay.
    #[test]
    fn an_agent_at_its_limit_falls_back_and_starts_new_sessions_elsewhere() {
        use dino_core::settings::{AgentSwitch, Fallback, FallbackStep};
        // It saves settings.toml, and puts back what it found after.
        let _one = claude_accounts_lock();
        test_home();
        let before = Settings::load_user();
        let mut settings = before.clone();
        let step = |provider: &str, model: &str| FallbackStep { provider: provider.into(), model: model.into(), ..Default::default() };
        settings.policies.fallback_providers = vec!["plan-zai".into(), "ollama".into(), "free".into()];
        settings.fallbacks.insert(
            "claude".into(),
            Fallback {
                steps: vec![step("plan-zai", "glm-5.3"), step("openrouter", "x/y"), step("free", "auto"), step("ollama", " qwen3:4b "), step("ollama", "")],
                on_outage: true,
                new_sessions: Some(AgentSwitch { agent: "codex".into(), model: Some("gpt-5.5".into()), ..Default::default() }),
                ..Default::default()
            },
        );
        settings.fallbacks.insert("codex".into(), Fallback { steps: vec![step("plan-zai", "glm-5.3"), step("ollama", "q")], ..Default::default() });
        settings.save().unwrap();

        let routes = |c: Option<dino_proxy::fallback::Chain>| c.map(|c| (c.steps.iter().map(|s| format!("{} {}", s.route, s.model)).collect::<Vec<_>>(), c.on_outage));
        // What the providers serve: the test's own, not what this Mac's model servers said when
        // another test last had dinod look.
        let provider = |id: &str, formats: Vec<Format>| dino_core::providers::ProviderInfo { id: id.into(), name: id.into(), formats, ..Default::default() };
        let providers = [provider("plan-zai", vec![Format::Anthropic, Format::Chat]), provider("ollama", vec![])];
        let own = fallbacks::chain(&settings, &providers, "claude", None, None);
        assert_eq!(routes(own), Some((vec!["plan/zai glm-5.3".into(), "local/ollama qwen3:4b".into()], true)), "OpenRouter not allowed, free models off, no model: left out");
        let chat_only = [providers[0].clone(), provider("ollama", vec![Format::Chat])];
        assert_eq!(routes(fallbacks::chain(&settings, &chat_only, "claude", None, None)).unwrap().0, ["plan/zai glm-5.3"], "not a server that doesn't speak Claude's API");
        let mut free_on = settings.clone();
        free_on.experimental.free_models = true;
        assert_eq!(routes(fallbacks::chain(&free_on, &providers, "claude", None, None)).unwrap().0.len(), 3);
        let on_zai = ProviderRoute { provider: "plan-zai".into(), model: "glm-5.3".into(), format: Some(Format::Anthropic), name: "GLM".into() };
        assert_eq!(routes(fallbacks::chain(&settings, &providers, "claude", Some(&on_zai), None)).unwrap().0, ["local/ollama qwen3:4b"], "not the route it's on");
        assert!(fallbacks::chain(&settings, &providers, "claude", None, Some("devbox")).is_none(), "over SSH its traffic isn't dino's");
        assert!(fallbacks::chain(&settings, &providers, "shell", None, None).is_none());

        let sh = |agent: &str| LauncherInfo {
            short: agent.into(),
            agent_id: agent.into(),
            label: agent.into(),
            program: "/bin/sh".into(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![sh("shell"), sh("claude"), sh("codex")]);
        let start = |stay: bool| spawn(&d, Launch { stay, ..Launch::new("claude", vec!["--verbose".into()], Some(test_home().display().to_string())) }).unwrap();
        let first = session(&d, &start(false));
        assert_eq!((first.agent_id.as_str(), first.instead_of.is_none()), ("claude", true), "not at its limit: as asked");

        // Its own account turns out spent.
        d.fallback_seen.lock().unwrap().add("claude", "anthropic#1");
        let resets = now_secs() + 3600;
        let t = dino_proxy::fallback::Trigger { kind: dino_proxy::fallback::Kind::Quota, resets_at: Some(resets), said: "would exceed your account's rate limit".into() };
        let mut limited = d.proxy.stats.limited.lock().unwrap();
        limited.insert("anthropic#1".into(), dino_proxy::fallback::Limited { name: "Claude".into(), kind: t.kind, said: t.said, resets_at: t.resets_at, retry_at: resets, model: None });
        drop(limited);
        let limits = fallbacks::limits(&d);
        assert_eq!(limits.len(), 1);
        assert_eq!((limits[0].agent_id.as_str(), limits[0].instead.as_deref(), limits[0].instead_model.as_deref()), ("claude", Some("codex"), Some("gpt-5.5")));
        // An automation of Claude's sees the limit too, and at it runs on the same fallback.
        let claude = d.launcher("claude").unwrap();
        let why = schedule::at_limit(&d, &claude).expect("at its limit");
        assert!(why.starts_with("claude is at its limit (Claude) until "), "{why}");
        let (other, switch) = schedule::fallback(&d, &claude).unwrap();
        assert_eq!((other.short.as_str(), switch.model.as_deref()), ("codex", Some("gpt-5.5")));

        let s = session(&d, &start(false));
        assert_eq!((s.agent_id.as_str(), s.controls.model.as_deref()), ("codex", Some("gpt-5.5")));
        assert!(s.args.is_empty(), "Claude's arguments aren't Codex's");
        assert_eq!(s.instead_of, Some(ipc::InsteadOf { agent_id: "claude".into(), name: "Claude".into(), resets_at: Some(resets) }));
        assert_eq!(session(&d, &start(true)).agent_id, "claude", "asked to stay");
        let saved = snapshot(&d, &s);
        assert_eq!(saved.instead_of, s.instead_of, "it says so after a restart too");

        // A spent route that's merely down isn't a limit.
        d.proxy.stats.limited.lock().unwrap().get_mut("anthropic#1").unwrap().kind = dino_proxy::fallback::Kind::Outage;
        assert!(fallbacks::limits(&d).is_empty());
        assert_eq!(session(&d, &start(false)).agent_id, "claude");
        assert_eq!(schedule::at_limit(&d, &claude), None);
        for s in d.sessions.lock().unwrap().iter() {
            s.pane.kill();
        }
        before.save().unwrap();
    }

    /// An automation of Claude's with more of the user's Claude accounts: its own account spent
    /// isn't Claude at its limit while another has room (dino's proxy signs its calls with that
    /// one); every one spent is, until the first resets. Without another account, or with its
    /// calls not through dino, its own windows say, as before.
    #[test]
    fn claude_is_at_its_limit_only_with_every_account_spent() {
        use dino_proxy::{
            Quota, Window,
            fallback::{Kind, Limited},
        };
        test_home();
        let sh = |agent: &str| LauncherInfo {
            short: agent.into(),
            agent_id: agent.into(),
            label: "Claude Code".into(),
            program: "/bin/sh".into(),
            knobs: Default::default(),
            answers_once: false,
            formats: vec![],
            forks: false,
        };
        let d = test_daemon(vec![sh("claude")]);
        let claude = d.launcher("claude").unwrap();
        let now = now_secs();
        let full = |resets: u64| Quota { windows: vec![("7d".into(), Window { utilization: 1.0, resets_at: Some(resets), status: None })] };
        let at = |routed: bool| schedule::at_limit_routed(&d, &claude, || routed);
        let quotas = |key: &str, q: Quota| d.proxy.stats.quotas.lock().unwrap().insert(key.into(), q);

        // Only its own account, its 7d window used up: as before.
        quotas("anthropic", full(now + 7200));
        let alone = at(true).expect("at its limit");
        assert!(alone.starts_with("Claude Code is at its 7d limit until "), "{alone}");

        // Another account, nothing known of it yet: the run goes ahead, and through dino it's that
        // account that answers. With its calls not through dino, its own account still says.
        let two = "sk-ant-oat01-unit-two";
        d.proxy.set_keys(HashMap::from([("CLAUDE_ACCOUNT_2".to_string(), two.to_string())]));
        assert_eq!(at(true), None);
        assert_eq!(at(false), Some(alone.clone()));
        // Its own also refused: still account 2.
        d.proxy
            .stats
            .limited
            .lock()
            .unwrap()
            .insert("anthropic#own".into(), Limited { name: "Claude".into(), kind: Kind::Quota, said: "spent".into(), resets_at: Some(now + 7200), retry_at: now + 7200, model: None });
        d.fallback_seen.lock().unwrap().add("claude", "anthropic#own");
        assert_eq!(at(true), None);
        assert!(fallbacks::limits(&d).is_empty(), "nor do new sessions start with another agent");
        // Room left on account 2's own windows: the same.
        let key = dino_proxy::accounts::key(two);
        quotas(&key, Quota { windows: vec![("5h".into(), Window { utilization: 0.3, resets_at: Some(now + 600), status: None })] });
        assert_eq!(at(true), None);

        // Account 2's window used up too, back sooner than its own: skipped until then.
        let sooner = now + 3600;
        quotas(&key, full(sooner));
        let all = at(true).expect("every account spent");
        let clock = schedule::clock(sooner);
        assert_eq!(all, format!("Claude Code is at its limit on both Claude accounts until {clock}, when Account 2 resets"));
        // Named, it says the name.
        d.proxy.set_account_names(HashMap::from([(two.to_string(), "Spare".to_string())]));
        assert_eq!(at(true).unwrap(), format!("Claude Code is at its limit on both Claude accounts until {clock}, when Spare resets"));
        d.proxy.set_account_names(HashMap::new());
        assert_eq!(fallbacks::limits(&d).len(), 1, "new sessions see the limit too");
        // A refusal says it as well: account 2 refused, its windows forgotten.
        d.proxy.stats.quotas.lock().unwrap().remove(&key);
        assert_eq!(at(true), None);
        d.proxy
            .stats
            .limited
            .lock()
            .unwrap()
            .insert(key.clone(), Limited { name: "Claude account 2".into(), kind: Kind::Quota, said: "spent".into(), resets_at: Some(sooner), retry_at: sooner, model: None });
        assert_eq!(at(true), Some(all));
        // Merely down isn't spent.
        d.proxy.stats.limited.lock().unwrap().get_mut(&key).unwrap().kind = Kind::Outage;
        assert_eq!(at(true), None);
    }

    /// A closed session is gone from every list but its program and screen wait, unseen, for the
    /// time to undo it: reopened, it's back where it was, as it was; after that, it ends as killed.
    #[test]
    fn a_closed_session_can_be_reopened_until_its_time_is_up() {
        let d = shell_daemon();
        let home = test_home().display().to_string();
        let first = spawn(&d, Launch::new("shell", vec![], Some(home.clone()))).unwrap();
        let id = spawn(&d, Launch::new("shell", vec![], Some(home.clone()))).unwrap();
        let last = spawn(&d, Launch::new("shell", vec![], Some(home.clone()))).unwrap();
        let s = session(&d, &id);
        s.pane.write(b"echo still-$((6*7))\r".to_vec());
        wait_for("the output", || s.pane.text(0).contains("still-42"));
        let listed = |d: &Daemon| match state(d) {
            Response::State { sessions, .. } => sessions.into_iter().map(|s| s.id).collect::<Vec<_>>(),
            _ => unreachable!(),
        };

        assert!(close(&d, &id, 60_000));
        assert_eq!(listed(&d), [first.clone(), last.clone()]);
        save(&d);
        assert!(!load_saved(&d.home).iter().any(|saved| saved.id == id), "not brought back by a restart");
        assert!(!s.pane.is_exited(), "kept running");
        assert!(!close(&d, &id, 60_000), "closed once");

        assert!(reopen(&d, &id));
        assert_eq!(listed(&d), [first.clone(), id.clone(), last.clone()], "where it was");
        assert!(Arc::ptr_eq(&session(&d, &id), &s), "the same program and screen");
        assert!(s.pane.text(0).contains("still-42"));
        assert!(!reopen(&d, &id), "only a closed session reopens");

        // Its time up: ended as killed. A timer from a close undone doesn't end a later one.
        assert!(close(&d, &id, 100));
        assert!(reopen(&d, &id));
        assert!(close(&d, &id, 60_000));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!s.pane.is_exited(), "the undone close's timer left it alone");
        assert!(kill(&d, &id), "a closed session is killed at once");
        wait_for("it to end", || s.pane.is_exited());
        assert!(!reopen(&d, &id));

        let other = session(&d, &last);
        assert!(close(&d, &last, 100));
        wait_for("its time to be up", || other.pane.is_exited());
        assert!(!reopen(&d, &last), "too late");
        assert!(d.closed.lock().unwrap().is_empty());

        // No time to undo: a kill.
        let s = session(&d, &first);
        assert!(close(&d, &first, 0));
        assert!(d.closed.lock().unwrap().is_empty());
        wait_for("it to end", || s.pane.is_exited());
        assert!(listed(&d).is_empty());
    }

    /// A running session's screen is kept on disk, and a dinod that starts it again (after a
    /// crash) shows it in the pane above what the session prints anew.
    #[test]
    fn a_running_sessions_screen_survives_a_restart() {
        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], Some(test_home().display().to_string()))).unwrap();
        let s = session(&d, &id);
        s.pane.write(b"echo kept-$((6*7))\r".to_vec());
        // Back at its prompt: after the output the shell still marks the command's end, sets the
        // title and draws the prompt, each a write of its own, and the prompt is the last of them.
        // A screen saved before that changed after, and is rightly written again.
        let at_prompt = || s.pane.text(0).split_once("\nkept-42\n").is_some_and(|(_, prompt)| !prompt.trim().is_empty());
        wait_for("the prompt after the output", || at_prompt() && s.last_output.lock().unwrap().is_some());
        save_live_screens(&d, true);
        let file = live_screens_dir(&d.home).join(&id);
        assert!(file.exists());
        let size = file.metadata().unwrap().len();
        // Nothing printed since: not written again.
        save_live_screens(&d, true);
        assert_eq!(file.metadata().unwrap().len(), size);

        // dinod gone without stopping it (a crash): a new one starts the session again.
        let saved = snapshot(&d, &s);
        let d2 = restarted(&d);
        let again = spawn(&d2, Launch::of(saved.clone())).unwrap();
        assert_eq!(again, id);
        let back = session(&d2, &id);
        let text = back.pane.text(LIVE_HISTORY);
        assert!(text.contains("kept-42") && text.contains("dino restarted"), "{text}");
        // Restarted again: still one restart line, not one per restart.
        let again = without_restart_marks(&[b"kept-42\r\n".as_slice(), NEW_PROGRAM, &said_line(RESTARTED), b"$ ".as_slice()].concat());
        assert_eq!(String::from_utf8_lossy(&again).matches("dino restarted").count(), 0);
        kill(&d2, &id);
        kill(&d, &id);
        save_live_screens(&d2, false);
        assert!(!file.exists(), "a gone session's screen goes");
    }

    /// The program starting after dinod restarted gets the terminal as a new one: the modes the one
    /// before asked for (an agent's bracketed paste, focus reports) would reach a shell's prompt as
    /// text, and a line pasted there as `00~…01~`.
    #[test]
    fn a_restart_leaves_the_last_programs_modes_behind() {
        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], Some(test_home().display().to_string()))).unwrap();
        let s = session(&d, &id);
        s.pane.write(b"echo kept-$((6*7))\r".to_vec());
        wait_for("the output", || s.pane.text(0).contains("kept-42") && s.last_output.lock().unwrap().is_some());
        save_live_screens(&d, true);
        // Saved with an agent up that had asked for them.
        let file = live_screens_dir(&d.home).join(&id);
        let mut screen = std::fs::read(&file).unwrap();
        screen.extend_from_slice(b"\x1b[?2004h\x1b[?1004h\x1b[?1002h");
        std::fs::write(&file, screen).unwrap();
        let saved = snapshot(&d, &s);
        kill(&d, &id);
        let d2 = restarted(&d);
        spawn(&d2, Launch::of(saved.clone())).unwrap();
        let back = session(&d2, &id);
        let replay = String::from_utf8_lossy(&back.pane.replay(50)).into_owned();
        assert!(replay.contains("kept-42") && replay.contains("dino restarted"), "{replay:?}");
        assert!(!replay.contains("?2004h") && !replay.contains("?1004h") && !replay.contains("?1002h"), "{replay:?}");
        kill(&d2, &id);
    }

    /// A shell in `dir` with an id no other test's session has: its private files (its agent
    /// settings, its Keep as Terminal) are under dino's folder by id, which tests share.
    fn own_shell(d: &Daemon, id: &str, dir: &Path) -> String {
        let saved = SavedSession { id: id.into(), name: format!("shell-{id}"), launcher: "shell".into(), cwd: dir.display().to_string(), ..SavedSession::default() };
        forget_session_files(id);
        spawn(d, Launch { restore: Some(saved), ..Launch::new("shell", vec![], Some(dir.display().to_string())) }).unwrap()
    }

    /// A stand-in for Codex typed into a shell (`codex`, found on its PATH): it writes what it was
    /// started with to `runs`, holds its rollout open, and quits on ⌃C. It goes by `codex`, as the
    /// real one does, but its flags aren't kept.
    fn typed_codex(dir: &Path, rollout: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!("#!/bin/bash\necho \"$@\" >> '{}'\nexec 3>>'{}'\nexec -a codex /bin/sleep 600\n", dir.join("runs").display(), rollout.display());
        std::fs::write(bin.join("codex"), script).unwrap();
        std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A Codex typed into a dino shell, signed in with ChatGPT, runs through dino's proxy with the
    /// arguments a Codex dino starts gets, the proxy's key in its environment and not on its
    /// command line; with a provider of the user's own in Codex's config, or with shell agents
    /// off, dinod writes nothing for it and it runs as typed.
    #[test]
    fn a_codex_typed_in_a_shell_runs_through_dinos_proxy() {
        use std::os::unix::fs::PermissionsExt;
        let _one = claude_accounts_lock();
        let dir = test_home().join("typed-codex-proxy");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // Writes what it was run with, and whether the key came in its environment.
        std::fs::write(dir.join("bin/codex"), format!("#!/bin/sh\necho \"$* key=${{DINO_PROXY_KEY:+set}}\" >> '{}'\n", dir.join("runs").display())).unwrap();
        std::fs::set_permissions(dir.join("bin/codex"), std::fs::Permissions::from_mode(0o755)).unwrap();
        // Codex signed in with ChatGPT, in this test's own home.
        let codex_home = dino_core::models::codex_home();
        let yours = users_home().map(|h| h.join(".codex"));
        assert!(yours.is_none_or(|y| codex_home != y), "never your own Codex");
        std::fs::create_dir_all(&codex_home).unwrap();
        std::fs::write(codex_home.join("auth.json"), r#"{"OPENAI_API_KEY":null,"auth_mode":"chatgpt","tokens":{}}"#).unwrap();
        let _ = std::fs::remove_file(codex_home.join("config.toml"));
        let runs = || std::fs::read_to_string(dir.join("runs")).unwrap_or_default();
        // bash, which dino's shell integration loads into (macOS's /bin/sh, the other tests' shell,
        // isn't given it).
        let d = test_daemon(vec![LauncherInfo { program: "/bin/bash".into(), ..shell() }]);
        let id = own_shell(&d, "9605", &dir);
        let s = session(&d, &id);
        let args = std::fs::read_to_string(shell_codex_args(&id)).expect("written for it");
        let base = d.proxy.header_base_url(&id, "chatgpt");
        assert!(args.lines().any(|l| l == "model_provider=\"dino\"") && args.contains(&format!("{base}/codex")), "{args}");
        assert_eq!(std::fs::read_to_string(session_files(&id).join("codex-key")).unwrap(), d.proxy.secret());
        for f in [shell_codex_args(&id), session_files(&id).join("codex-key")] {
            assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600, "only its user's");
        }
        s.pane.write(format!("PATH='{}':\"$PATH\"; export PATH\rcodex hi\r", dir.join("bin").display()).into_bytes());
        wait_for("it ran", || runs().contains("hi"));
        let ran = runs();
        assert!(ran.contains(&format!("{base}/codex")) && ran.contains("model_provider=\"dino\"") && ran.trim_end().ends_with("hi key=set"), "through dino's proxy: {ran}");
        assert!(!ran.contains(d.proxy.secret()), "the key not on its command line");

        // A provider of the user's own in Codex's config: theirs.
        std::fs::write(codex_home.join("config.toml"), "model_provider = \"mine\"\n[model_providers.mine]\nbase_url = \"http://mine\"\n").unwrap();
        sync_shell_agents(&d, &s, &Settings::load());
        assert!(!shell_codex_args(&id).exists());
        std::fs::remove_file(codex_home.join("config.toml")).unwrap();
        sync_shell_agents(&d, &s, &Settings::load());
        assert!(shell_codex_args(&id).exists());
        // Shell agents off: nothing.
        let mut off = Settings::load();
        off.machine.shell_agents = false;
        sync_shell_agents(&d, &s, &off);
        assert!(!shell_codex_args(&id).exists() && !session_files(&id).join("codex-key").exists(), "its key goes with it");
        kill(&d, &id);
        let _ = std::fs::remove_file(codex_home.join("auth.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An agent typed into a dino shell is that session's agent: its controls from what it was
    /// typed with and its model from its own record, its conversation, its status. What it's
    /// saved with is the shell's own, and the agent apart; another model chosen in dino quits it
    /// with its own keys and types it again at the shell's prompt on its conversation; dinod
    /// restarting types it there again; once it exits, the shell is a plain shell.
    #[test]
    fn an_agent_typed_into_a_shell_is_its_session_and_starts_again_there() {
        let dir = test_home().join("typed-codex");
        let _ = std::fs::remove_dir_all(&dir);
        let conversation = "01a112e2-c11f-7cd2-b4cb-58e3cc582ab7";
        let sessions = dir.join(".codex/sessions/2026/10/06");
        std::fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join(format!("rollout-2026-10-06T13-23-43-{conversation}.jsonl"));
        let lines = [
            format!(r#"{{"timestamp":"2026-10-06T20:23:43.400Z","type":"session_meta","payload":{{"id":"{conversation}","cwd":"{}","originator":"codex-tui","cli_version":"0.160.1","source":"vscode"}}}}"#, dir.display()),
            r#"{"timestamp":"2026-10-06T20:23:44.000Z","type":"turn_context","payload":{"turn_id":"t1","cwd":"/r","approval_policy":"on-request","model":"gpt-5.5","effort":"xhigh","summary":"none"}}"#.to_string(),
            r#"{"timestamp":"2026-10-06T20:23:44.100Z","type":"event_msg","payload":{"type":"task_started"}}"#.to_string(),
            r#"{"timestamp":"2026-10-06T20:23:45.000Z","type":"event_msg","payload":{"type":"task_complete"}}"#.to_string(),
        ];
        std::fs::write(&rollout, lines.join("\n") + "\n").unwrap();
        typed_codex(&dir, &rollout);
        let path = format!("PATH='{}':\"$PATH\"; export PATH\r", dir.join("bin").display());
        let runs = || std::fs::read_to_string(dir.join("runs")).unwrap_or_default();
        let d = shell_daemon();
        let id = own_shell(&d, "9601", &dir);
        let s = session(&d, &id);
        s.pane.write(path.clone().into_bytes());
        s.pane.write(b"codex\r".to_vec());
        let shown = |d: &Daemon| match state(d) {
            Response::State { sessions, .. } => sessions.into_iter().find(|x| x.id == id).unwrap(),
            _ => unreachable!(),
        };
        wait_for("it as the shell's agent, on its conversation", || {
            watch_shells(&d);
            codex::watch(&d);
            s.agent_session.lock().unwrap().as_deref() == Some(conversation)
        });
        let first = s.typed().and_then(|f| f.pid).unwrap();
        let first_started = dino_core::procinfo::process(first).unwrap().started_us;
        assert_eq!((s.agent_now(), s.agent_launcher(), s.agent_pid()), ("codex".to_string(), "codex".to_string(), Some(first)));
        let x = shown(&d);
        assert_eq!((x.agent_id.as_str(), x.inside.as_ref().map(|f| f.agent.as_str())), ("shell", Some("codex")));
        assert_eq!((x.controls.model.as_deref(), x.agent_model.as_deref(), x.conversation.as_deref()), (Some("gpt-5.5"), Some("gpt-5.5"), Some(conversation)));
        assert_eq!(x.activity.as_deref(), Some("done"), "its rollout says its turn is over");

        // Saved: the shell's own controls and no conversation; its agent apart, to type again.
        let saved = snapshot(&d, &s);
        assert_eq!((saved.launcher.as_str(), saved.agent_session.as_deref(), saved.controls.clone()), ("shell", None, Controls::default()));
        let t = saved.typed.clone().unwrap();
        assert_eq!((t.agent.as_str(), t.conversation.as_deref(), t.controls.model.as_deref()), ("codex", Some(conversation), Some("gpt-5.5")));
        // What it said it's on, which `codex` alone wouldn't start it on.
        assert_eq!(typed::command_line(&d, "/bin/zsh", &t).unwrap(), format!("codex resume -m gpt-5.5 {conversation}"));
        assert_eq!(
            typed::command_line(&d, "/bin/zsh", &typed::Typed { args: vec!["--search".into(), "go on".into()], ..t.clone() }).unwrap(),
            format!("codex resume --search -m gpt-5.5 {conversation}"),
            "a prompt it was typed with isn't given again"
        );

        // dinod restarts: the shell comes back with its agent on its way, typed there again on the
        // model it said it's on.
        save_live_screens(&d, true);
        let saved = snapshot(&d, &s);
        kill(&d, &id);
        wait_for("it gone with its shell", || !dino_core::procinfo::alive(first, first_started));
        let d2 = restarted(&d);
        spawn(&d2, Launch::of(saved.clone())).unwrap();
        let back = session(&d2, &id);
        // Its PATH again (a new shell), before the line is typed at its prompt.
        back.pane.write(path.into_bytes());
        let waiting = back.typed().unwrap();
        assert_eq!((waiting.agent.as_str(), waiting.pid, waiting.status.as_deref()), ("codex", None, Some("starting")), "its agent while it starts again");
        assert_eq!(back.agent_now(), "codex");
        wait_for("it typed again after the restart", || {
            watch_shells(&d2);
            typed::watch(&d2);
            runs().lines().count() == 2 && back.typed().is_some_and(|f| f.pid.is_some())
        });
        assert_eq!(runs().lines().nth(1), Some(format!("resume -m gpt-5.5 {conversation}").as_str()));
        wait_for("its conversation again", || {
            codex::watch(&d2);
            back.agent_session.lock().unwrap().as_deref() == Some(conversation)
        });
        // It exits: a plain shell again, with its conversation.
        back.pane.write(b"\x03".to_vec());
        wait_for("a plain shell", || {
            watch_shells(&d2);
            typed::watch(&d2);
            back.typed().is_none() && back.agent_session.lock().unwrap().is_none()
        });
        let x = shown(&d2);
        assert!(x.inside.is_none() && x.activity.is_none() && x.controls == Controls::default(), "{x:?}");
        assert_eq!(x.conversation.as_deref(), Some(conversation), "it can be gone on with");
        kill(&d2, &id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Claude Code showing a background session in a dino shell (`claude attach <id>`, `claude
    /// agents`) has no conversation of its own: the session runs in Claude Code's own service and
    /// goes on when dinod stops. It's kept as the command it was typed with, and dinod restarting
    /// types that again; its flags alone, as dino kept it before, would be a new, empty
    /// conversation in its place. A Claude dino finds no conversation for, and that isn't such a
    /// view, isn't started again at all: its shell comes back a shell, and says so.
    #[test]
    fn a_claude_showing_a_background_session_is_typed_again_as_it_was_and_never_as_an_empty_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("typed-claude-view");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("cmd")).unwrap();
        // Goes by `claude` with the arguments it was typed with (but a dino shell's hooks), until
        // ⌃C: a shell running the file its command names, which waits.
        let script = format!("#!/bin/bash\n[ \"$1\" = --settings ] && shift 2\necho \"$*\" >> '{}'\ncd '{}' && exec -a claude /bin/sh \"$@\"\n", dir.join("runs").display(), dir.join("cmd").display());
        std::fs::write(dir.join("bin/claude"), script).unwrap();
        std::fs::set_permissions(dir.join("bin/claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("cmd/attach"), "read line\n").unwrap();
        let path = format!("PATH='{}':\"$PATH\"; export PATH\r", dir.join("bin").display());
        let runs = || std::fs::read_to_string(dir.join("runs")).unwrap_or_default();
        let words = |w: &[&str]| w.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let d = shell_daemon();
        let id = own_shell(&d, "9611", &dir);
        let s = session(&d, &id);
        s.pane.write(path.clone().into_bytes());
        s.pane.write(b"claude attach 79c1e57a\r".to_vec());
        wait_for("it as the shell's agent", || {
            watch_shells(&d);
            s.typed().is_some_and(|f| f.agent == "claude" && f.pid.is_some())
        });
        let first = s.typed().and_then(|f| f.pid).unwrap();
        let first_started = dino_core::procinfo::process(first).unwrap().started_us;
        assert_eq!(s.typed().unwrap().args, ["attach", "79c1e57a"], "what it shows, not its flags alone");

        // Saved with no conversation, and typed again as it was.
        let saved = snapshot(&d, &s);
        let t = saved.typed.clone().unwrap();
        assert_eq!((t.agent.as_str(), t.conversation.as_deref()), ("claude", None));
        assert_eq!(typed::command_line(&d, "/bin/zsh", &t).as_deref(), Some("claude attach 79c1e57a"));
        let agents = typed::Typed { args: words(&["agents", "--permission-mode", "bypassPermissions"]), ..t.clone() };
        assert_eq!(typed::command_line(&d, "/bin/zsh", &agents).as_deref(), Some("claude agents --permission-mode bypassPermissions"));
        // As dino kept such a view before (its flags, no conversation), and any Claude it finds no
        // conversation for: no line to type, where `claude --permission-mode bypassPermissions`
        // started an empty one.
        let lost = typed::Typed { args: words(&["--permission-mode", "bypassPermissions"]), ..t.clone() };
        assert_eq!(typed::command_line(&d, "/bin/zsh", &lost), None);
        // On its conversation: in full, with no question about it first.
        let known = typed::Typed { conversation: Some("0b9f".into()), config: Some(("CLAUDE_CONFIG_DIR".into(), "/x y".into())), ..lost.clone() };
        let line = typed::command_line(&d, "/bin/zsh", &known).unwrap();
        assert!(line.starts_with("CLAUDE_CONFIG_DIR='/x y' CLAUDE_CODE_RESUME_TOKEN_THRESHOLD=${CLAUDE_CODE_RESUME_TOKEN_THRESHOLD:-1000000000} claude "), "{line}");
        let plain = typed::Typed { config: None, ..known };
        assert!(typed::command_line(&d, "/bin/tcsh", &plain).unwrap().starts_with("claude "));

        // dinod restarts: the view is typed again in its shell.
        save_live_screens(&d, true);
        kill(&d, &id);
        wait_for("it gone with its shell", || !dino_core::procinfo::alive(first, first_started));
        let d2 = restarted(&d);
        spawn(&d2, Launch::of(saved.clone())).unwrap();
        let back = session(&d2, &id);
        back.pane.write(path.into_bytes());
        wait_for("it typed again after the restart", || {
            watch_shells(&d2);
            typed::watch(&d2);
            runs().lines().count() == 2 && back.typed().is_some_and(|f| f.pid.is_some())
        });
        assert_eq!(runs().lines().nth(1), Some("attach 79c1e57a"));
        assert_eq!(back.typed().unwrap().args, ["attach", "79c1e57a"]);
        assert_eq!(*back.agent_session.lock().unwrap(), None, "no conversation of its own");
        let second = back.typed().and_then(|f| f.pid).unwrap();
        let second_started = dino_core::procinfo::process(second).unwrap().started_us;

        // One dino couldn't tell the conversation of: nothing is typed, and its terminal says so.
        kill(&d2, &id);
        wait_for("it gone with its shell", || !dino_core::procinfo::alive(second, second_started));
        let d3 = restarted(&d2);
        let saved = SavedSession { typed: Some(lost), ..saved };
        spawn(&d3, Launch::of(saved.clone())).unwrap();
        let back = session(&d3, &id);
        assert!(back.typed().is_none(), "a plain shell: no agent on its way");
        assert!(back.pane.text(0).contains("claude was running here; dino didn't start it again: it found no conversation of its to resume"), "{}", back.pane.text(0));
        assert_eq!(runs().lines().count(), 2);
        kill(&d3, &id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What was half typed in an agent goes with it, however it ends: a message for the one that
    /// comes back would wait for good for someone at the Mac to send it.
    #[test]
    fn whats_half_typed_in_a_shells_agent_goes_with_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("typed-claude-draft");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        std::fs::write(&program, "#!/bin/bash\nexec -a claude /usr/bin/perl -e 'sleep 600' -- \"$@\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = shell_daemon();
        let id = own_shell(&d, "9622", &dir);
        let s = session(&d, &id);
        s.pane.write(format!("'{}'\r", program.display()).into_bytes());
        wait_for("it as the shell's agent", || {
            watch_shells(&d);
            s.typed().is_some_and(|f| f.pid.is_some())
        });
        *s.draft.lock().unwrap() = peers::Draft::carried(true);
        s.pane.write(b"\x03".to_vec());
        wait_for("a plain shell", || {
            watch_shells(&d);
            s.typed().is_none()
        });
        assert!(!s.draft.lock().unwrap().is_pending());
        kill(&d, &id);
    }

    /// An agent that hangs isn't sent a message: what it doesn't read is taken back, and waits. Left
    /// there, with Return after it, its shell ran it once the agent was gone. Nothing else waits
    /// for it meanwhile.
    #[test]
    fn what_a_hung_agent_doesnt_read_never_runs_in_its_shell() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("typed-claude-hung");
        std::fs::create_dir_all(&dir).unwrap();
        let (program, ran, after) = (dir.join("claude"), dir.join("ran"), dir.join("after"));
        let _ = (std::fs::remove_file(&ran), std::fs::remove_file(&after));
        // At its input, as far as anyone can tell, and never reading it.
        std::fs::write(&program, "#!/bin/bash\nstty raw -echo\nexec -a claude /usr/bin/perl -e 'sleep 600' -- \"$@\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = shell_daemon();
        let id = own_shell(&d, "9623", &dir);
        let s = session(&d, &id);
        s.pane.write(format!("'{}'\r", program.display()).into_bytes());
        wait_for("it as the shell's agent", || {
            watch_shells(&d);
            s.typed().is_some_and(|f| f.pid.is_some()) && s.pane.reads_keys()
        });
        d.proxy.stats.report(&id, Activity::Done);
        wait_for("it quiet", || idle(&d, &s));
        let message = format!("touch '{}'", ran.display());
        let sent = {
            let (d, id, message) = (d.clone(), id.clone(), message.clone());
            std::thread::spawn(move || peers::user_message(&d, &id, &message, None).unwrap())
        };
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(d.queues.try_lock().is_ok(), "the queues aren't held while it's typed");
        let (_, why) = sent.join().unwrap().expect("queued, not sent");
        assert!(why.contains("isn't reading"), "{why}");
        // SAFETY: a plain kill of the stand-in this test started.
        unsafe { libc::kill(s.agent_pid().unwrap() as i32, libc::SIGKILL) };
        wait_for("its shell", || {
            watch_shells(&d);
            s.typed().is_none()
        });
        s.pane.write(format!("touch '{}'\r", after.display()).into_bytes());
        wait_for("what's typed at its prompt since", || after.exists());
        assert!(!ran.exists(), "{}", s.pane.text(0));
        assert_eq!(d.queues.lock().unwrap()[&id].items[0].text, message);
        kill(&d, &id);
    }

    /// One that stops reading halfway through a message has a part of it in its input: whoever sent
    /// it is told so, and that it goes once Enter is pressed at the Mac. The message is kept whole,
    /// and none is typed onto that part.
    #[test]
    fn a_message_read_halfway_says_so_and_waits_for_enter() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("typed-claude-halfway");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        // Reads 600 bytes, and hangs.
        std::fs::write(&program, "#!/bin/bash\nstty raw -echo\nexec -a claude /usr/bin/perl -e '$n = 600; $n -= sysread(STDIN, $_, $n) while $n; sleep 600' -- \"$@\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = shell_daemon();
        let id = own_shell(&d, "9627", &dir);
        let s = session(&d, &id);
        s.pane.write(format!("'{}'\r", program.display()).into_bytes());
        wait_for("it as the shell's agent", || {
            watch_shells(&d);
            s.typed().is_some_and(|f| f.pid.is_some()) && s.pane.reads_keys()
        });
        d.proxy.stats.report(&id, Activity::Done);
        wait_for("it quiet", || idle(&d, &s));
        let message = "a long one ".repeat(300);
        let (_, why) = peers::user_message(&d, &id, &message, None).unwrap().expect("queued, not sent");
        assert!(why.contains("stopped reading halfway") && why.contains("Enter is pressed"), "{why}");
        assert!(s.draft.lock().unwrap().is_pending());
        assert_eq!(d.queues.lock().unwrap()[&id].items[0].text, message.trim());
        kill(&d, &id);
    }

    /// A dino whose shell is `program`, and what its `claude` was run with: one that writes that to
    /// `runs` in `dir`, and waits.
    fn shell_with_a_claude(program: &str, dir: &Path) -> (Arc<Daemon>, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let runs = dir.join("runs");
        let _ = std::fs::remove_file(&runs);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let script = format!("#!/bin/bash\n[ \"$1\" = --settings ] && shift 2\necho \"$*\" >> '{}'\nexec -a claude /usr/bin/perl -e 'sleep 600'\n", runs.display());
        std::fs::write(dir.join("bin/claude"), script).unwrap();
        std::fs::set_permissions(dir.join("bin/claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
        (test_daemon(vec![LauncherInfo { program: program.into(), ..shell() }]), runs)
    }

    /// What's typed again below: a view, which needs no conversation.
    fn a_view() -> typed::Typed {
        typed::Typed { agent: "claude".into(), args: vec!["attach".into(), "79c1e57a".into()], ..Default::default() }
    }

    /// Keys on their way to an agent as it died end up at its shell's prompt, before dino has seen
    /// it gone: its command isn't run with them in front. And a shell that says nothing of how its
    /// agent ended is given up on aloud, a good while later.
    #[test]
    fn an_agents_command_is_typed_on_its_own() {
        let dir = test_home().join("typed-claude-keys");
        let (d, runs) = shell_with_a_claude("/bin/bash", &dir);
        let id = own_shell(&d, "9624", &dir);
        let s = session(&d, &id);
        let drawn = || s.pane.shared.prompts.load(Ordering::Relaxed);
        s.pane.write(format!("PATH='{}':\"$PATH\"; export PATH\r", dir.join("bin").display()).into_bytes());
        wait_for("its prompt", || drawn() > 1);
        // Its shell hasn't said how the last one ended: waited for, then left, saying so.
        *s.was.lock().unwrap() = Some(a_view());
        let gone = |ago: u64| {
            let at = Instant::now() - std::time::Duration::from_secs(ago);
            *s.back.lock().unwrap() = Some(typed::Back { agent: None, prompts: drawn(), at, ran: Some(std::time::Duration::from_secs(60)), died: None, cut: false, typed: false });
            killed::in_shell(&d, &s);
            s.back.lock().unwrap().is_some()
        };
        assert!(gone(30) && s.came_back.lock().unwrap().is_none());
        assert!(!gone(61));
        assert!(s.came_back.lock().unwrap().as_ref().unwrap().0.contains("hasn't said how"));

        s.pane.write(b"echo half-typed ".to_vec());
        wait_for("that at its prompt", || s.pane.text(0).contains("echo half-typed"));
        typed::bring_back(&d, &s, a_view(), drawn() - 1, None);
        wait_for("it run", || {
            typed::watch(&d);
            runs.exists()
        });
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "attach 79c1e57a\n");
        kill(&d, &id);
    }

    /// A shell that asks something as it starts (oh-my-zsh, whether to update) is quiet, and hasn't
    /// drawn a prompt: its agent's command isn't the answer.
    #[test]
    fn an_agents_command_never_answers_what_its_shell_asks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("typed-claude-asked");
        let (program, answer) = (dir.join("bash"), dir.join("answer"));
        let (d, runs) = shell_with_a_claude(&program.display().to_string(), &dir);
        let _ = std::fs::remove_file(&answer);
        let asks = "#!/bin/bash\n[ \"$1\" = -c ] && exec /bin/bash \"$@\"\nprintf 'Update? [Y/n] '; read a; echo \"$a\" > 'ANSWER'\nPATH='BIN':\"$PATH\" exec /bin/bash \"$@\"\n";
        std::fs::write(&program, asks.replace("ANSWER", &answer.display().to_string()).replace("BIN", &dir.join("bin").display().to_string())).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let id = own_shell(&d, "9625", &dir);
        let s = session(&d, &id);
        typed::bring_back(&d, &s, a_view(), 0, None);
        let since = Instant::now();
        while since.elapsed() < std::time::Duration::from_secs(7) {
            typed::watch(&d);
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(!answer.exists(), "{}", s.pane.text(0));
        s.pane.write(b"n\r".to_vec());
        wait_for("it run at the prompt", || {
            typed::watch(&d);
            runs.exists()
        });
        assert_eq!(std::fs::read_to_string(&answer).unwrap(), "n\n");
        kill(&d, &id);
    }

    /// An agent killed at work is told to go on, one that rested or asked something isn't; what it
    /// asked and you answered is work again, which its hooks say only later. Its row says so.
    #[test]
    fn only_an_agent_killed_at_work_is_told_to_go_on() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("fake-claude-killed");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        std::fs::write(&program, "#!/bin/bash\nexec -a claude /usr/bin/perl -e 'sleep 600'\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = LauncherInfo { agent_id: "claude".into(), short: "claude".into(), label: "Claude Code".into(), program: program.display().to_string(), ..shell() };
        let d = test_daemon(vec![claude]);
        let asks = || Activity::NeedsPermission("Run: ls?".into());
        // What its hooks said last, what its own record says, and whether that was looked at.
        for (what, doing, status, looked, told) in [
            ("at work", Activity::Working, "busy", true, true),
            ("a turn just begun", Activity::Working, "busy", false, true),
            ("at rest", Activity::Done, "idle", true, false),
            ("stopped with Esc", Activity::Working, "idle", true, false),
            ("asking", asks(), "waiting", true, false),
            ("answered", asks(), "busy", true, true),
        ] {
            let id = spawn(&d, Launch::new("claude", vec![], Some(dir.display().to_string()))).unwrap();
            let pid = session(&d, &id).pane.pid().unwrap();
            d.proxy.stats.report(&id, doing);
            d.proxy.stats.reports_turns(&id);
            let file = dino_core::claude_config::home().join(format!("sessions/{pid}.json"));
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, format!(r#"{{"pid":{pid},"sessionId":"killed","status":"{status}"}}"#)).unwrap();
            if looked {
                killed::watch(&d, false);
            }
            let _ = std::fs::remove_file(&file);
            // SAFETY: a plain kill of the stand-in this test started.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            wait_for("it back", || {
                killed::watch(&d, false);
                session(&d, &id).pane.pid().is_some_and(|p| p != pid)
            });
            let queued = d.queues.lock().unwrap().get(&id).and_then(|q| q.items.front().map(|m| (m.n, m.text.clone())));
            assert_eq!(queued.as_ref().map(|m| m.0), told.then_some(0), "{what}: {queued:?}");
            assert!(queued.is_none_or(|m| m.1.starts_with("From dino: this agent was killed by signal 9 at ")));
            let Response::State { sessions, .. } = state(&d) else { panic!("no state") };
            let row = sessions.into_iter().find(|s| s.id == id).unwrap().came_back.unwrap();
            assert!(row.ends_with(if told { "; resumed, and will be told to go on" } else { "; resumed" }), "{what}: {row}");
            kill(&d, &id);
        }
    }

    /// Claude typed through the shell's `claude` (its hooks to this session among its flags) reports
    /// its turns from its start, as one dino started does; typed past it (`command claude`), it
    /// doesn't, and a call that fails shows as it would for any agent without hooks.
    #[test]
    fn a_claude_typed_with_the_shells_hooks_reports_its_turns_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("typed-claude");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // Goes by `claude`, its flags until ⌃C.
        std::fs::write(dir.join("bin/claude"), "#!/bin/bash\nexec -a claude /usr/bin/perl -e 'sleep 600' -- \"$@\"\n").unwrap();
        std::fs::set_permissions(dir.join("bin/claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = shell_daemon();
        let id = own_shell(&d, "9603", &dir);
        let s = session(&d, &id);
        let typed = |hooks: bool| {
            let settings = if hooks { format!(" --settings '{}'", shell_agent_settings(&id).display()) } else { String::new() };
            s.pane.write(format!("'{}'{settings} --model haiku\r", dir.join("bin/claude").display()).into_bytes());
            wait_for("it as the shell's agent", || {
                watch_shells(&d);
                s.typed().is_some_and(|f| f.agent == "claude" && f.pid.is_some())
            });
        };
        typed(false);
        assert!(!d.proxy.stats.session(&id).hooked, "no hooks of this shell's: it says nothing");
        assert_eq!(s.launched_controls().model.as_deref(), Some("haiku"), "its flags, while it starts");
        s.pane.write(b"\x03".to_vec());
        wait_for("a plain shell", || {
            watch_shells(&d);
            s.typed().is_none()
        });
        typed(true);
        assert!(d.proxy.stats.session(&id).hooked, "this shell's hooks: it reports its turns");
        s.pane.write(b"\x03".to_vec());
        wait_for("a plain shell again", || {
            watch_shells(&d);
            s.typed().is_none() && !d.proxy.stats.session(&id).hooked
        });
        kill(&d, &id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Codex typed into a shell has no notices of dino's (Codex's OSC 9) to say it asks: its
    /// approval dialog on its screen does, mid-turn too; an agent whose hooks report says so itself.
    #[test]
    fn a_typed_agents_dialog_is_read_off_its_screen() {
        let d = shell_daemon();
        let id = own_shell(&d, "9604", test_home());
        let s = session(&d, &id);
        s.pane
            .write(b"printf '  Would you like to run the following command?\\n\\n  $ touch hello.txt\\n\\n  1. Yes, proceed (y)\\n  3. No, and tell Codex what to do differently (esc)\\n'\r".to_vec());
        wait_for("its dialog", || s.pane.text(0).contains("No, and tell Codex what to do differently (esc)\n"));
        assert_eq!(on_screen(&s, Some("working".into()), false).as_deref(), Some("working"), "a plain shell asks nothing");
        let codex = FoundSession {
            source: Source::Running,
            agent: "codex".into(),
            session_id: String::new(),
            title: "Codex".into(),
            cwd: None,
            updated_at: 0,
            pid: Some(1),
            status: None,
            terminal: None,
            args: vec![],
            url: None,
            tmux: None,
            unsure: None,
        };
        s.inside.lock().unwrap().found = Some(codex);
        assert_eq!(on_screen(&s, Some("working".into()), false).as_deref(), Some("needs:Codex asks"));
        assert_eq!(on_screen(&s, None, false).as_deref(), Some("needs:Codex asks"), "before its record says anything");
        assert_eq!(on_screen(&s, Some("done".into()), false).as_deref(), Some("done"));
        assert_eq!(on_screen(&s, Some("working".into()), true).as_deref(), Some("working"), "its hooks say when it asks");
        s.inside.lock().unwrap().found = None;
        kill(&d, &id);
    }

    /// A message waiting for an agent typed in a shell isn't dropped by a dinod that has just taken
    /// over and hasn't looked at that shell yet; one for an agent that has gone from it is.
    #[test]
    fn a_message_for_a_typed_agent_waits_for_the_first_look_at_its_shell() {
        let d = shell_daemon();
        let id = own_shell(&d, "9621", test_home());
        let queued = ipc::Queued { n: 1, text: "go on".into(), from: None, at: 0, given: false };
        d.queues.lock().unwrap().entry(id.clone()).or_default().items.push_back(queued);
        let waiting = || d.queues.lock().unwrap()[&id].items.len();
        peers::deliver(&d);
        assert_eq!(waiting(), 1);
        watch_shells(&d);
        peers::deliver(&d);
        assert_eq!(waiting(), 0, "a plain shell takes none");
        kill(&d, &id);
    }

    /// Keep as Terminal (and Settings → Agents) leave an agent typed into a shell a plain program,
    /// and a program that isn't an agent is never one.
    #[test]
    fn a_kept_terminal_and_other_programs_stay_plain() {
        let dir = test_home().join("typed-kept");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".codex/sessions")).unwrap();
        let rollout = dir.join(".codex/sessions/rollout-2026-10-06T13-23-43-01a112e2-c11f-7cd2-b4cb-000000000009.jsonl");
        std::fs::write(&rollout, "").unwrap();
        typed_codex(&dir, &rollout);
        let d = shell_daemon();
        let id = own_shell(&d, "9602", &dir);
        let s = session(&d, &id);
        s.pane.write(b"sleep 30\r".to_vec());
        wait_for("its foreground", || {
            watch_shells(&d);
            s.inside.lock().unwrap().fg_name.as_deref() == Some("sleep")
        });
        assert!(s.typed().is_none() && s.agent_now() == "shell", "a program that isn't an agent");
        s.pane.write(b"\x03".to_vec());
        private_dir(&session_files(&id)).unwrap();
        write_private(&keep_terminal_mark(&id), b"").unwrap();
        s.pane.write(format!("'{}'\r", dir.join("bin/codex").display()).into_bytes());
        wait_for("the agent in its foreground", || {
            watch_shells(&d);
            s.inside.lock().unwrap().fg_name.as_deref() == Some("sleep") && std::fs::read_to_string(dir.join("runs")).is_ok()
        });
        std::thread::sleep(INSIDE_RECHECK);
        watch_shells(&d);
        assert!(s.typed().is_none(), "kept as a terminal: a plain program");
        let Response::State { sessions, .. } = state(&d) else { unreachable!() };
        assert!(sessions.iter().find(|x| x.id == id).unwrap().inside.is_none());
        kill(&d, &id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A command looked at before it has become itself (the shell's child before it execs, a
    /// script before it execs its program, all one pid) is looked at again once it has, at the
    /// next look, not at the next recheck.
    #[test]
    fn an_agent_seen_before_it_execs_is_found_once_it_has() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_home().join("typed-exec");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // A Codex that takes its time to start: a script until `go` is there, then itself.
        let script = format!(
            "#!/bin/bash\necho \"$@\" >> '{runs}'\nuntil [ -e '{go}' ]; do /bin/sleep 0.02; done\nexec -a codex /bin/sleep 600\n",
            runs = dir.join("runs").display(),
            go = dir.join("go").display()
        );
        std::fs::write(dir.join("bin/codex"), script).unwrap();
        std::fs::set_permissions(dir.join("bin/codex"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = shell_daemon();
        let id = own_shell(&d, "9605", &dir);
        let s = session(&d, &id);
        s.pane.write(format!("'{}'\r", dir.join("bin/codex").display()).into_bytes());
        wait_for("it started, not yet itself", || std::fs::read_to_string(dir.join("runs")).is_ok());
        let fg = s.pane.foreground().unwrap();
        watch_shells(&d);
        assert!(s.typed().is_none(), "a script, not an agent yet");
        std::fs::write(dir.join("go"), "").unwrap();
        wait_for("it itself", || dino_core::procinfo::name(fg).as_deref() == Some("sleep"));
        assert_eq!(s.pane.foreground(), Some(fg), "the same process");
        watch_shells(&d);
        assert_eq!(s.typed().map(|f| (f.agent, f.pid)), Some(("codex".to_string(), Some(fg))), "found at the next look");
        kill(&d, &id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dialog answered by typing is told by its screen alone: over once it's gone, and stays so for a
    /// moment. The same words asked again are another question.
    #[test]
    fn an_answered_question_ends() {
        use std::time::Duration;
        let home = std::env::temp_dir().join(format!("dino-asked-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let d = shell_daemon();
        let id = spawn(&d, Launch::new("shell", vec![], Some(home.display().to_string()))).unwrap();
        let s = session(&d, &id);
        // The dialog as printed, never as typed: on a busy Mac the shell echoes a command well
        // before it runs it, and the echo of one with the dialog's words in it is a dialog to dino.
        let dialog = |s: &Session| {
            s.pane.write(b"clear; printf 'Do you want to proceed?\\n  Esc to \\143ancel\\n'\r".to_vec());
            wait_for("the dialog", || s.pane.text(0).contains("Esc to cancel"));
        };
        let over = |nth| question_answered(&s, "claude", "Run: ls?", nth);
        for nth in [1, 2] {
            dialog(&s);
            assert!(!over(nth) && !over(nth), "it's up: {nth}");
            // Drawn again, as an agent does its screen: not answered for being gone a moment.
            s.pane.write(b"clear\r".to_vec());
            wait_for("the dialog to go", || !s.pane.text(0).contains("Esc to cancel"));
            assert!(!over(nth), "just gone: {nth}");
            dialog(&s);
            std::thread::sleep(Duration::from_millis(400));
            assert!(!over(nth), "there again: {nth}");
            s.pane.write(b"clear\r".to_vec());
            wait_for("it answered", || over(nth));
        }
        kill(&d, &id);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A session's processes are its dino's: tagged with its folder, so closing session 1 of one
    /// dino (another test's daemon, here) never stops what session 1 of another runs. Python
    /// shows its environment to dinod; with SIP off (GitHub's runners) the shell's shows too.
    #[test]
    fn a_session_is_its_own_dinos() {
        let Some(py) = procs::tests::python() else { return };
        let (a, b) = (shell_daemon(), shell_daemon());
        let run = |d: &Daemon| {
            let id = spawn(d, Launch::new("shell", vec![], Some(test_home().display().to_string()))).unwrap();
            session(d, &id).pane.write(format!("'{py}' -c 'import time; time.sleep(60)'\r").into_bytes());
            id
        };
        let (ia, ib) = (run(&a), run(&b));
        assert_eq!(ia, ib, "one id in both");
        let python = |found: &[u32]| found.iter().copied().find(|&p| dino_core::procinfo::name(p).is_some_and(|n| n.to_lowercase().starts_with("python")));
        wait_for("both Pythons", || python(&procs::of_session(&a.home, &ia)).is_some() && python(&procs::of_session(&b.home, &ib)).is_some());
        let (in_a, in_b) = (procs::of_session(&a.home, &ia), procs::of_session(&b.home, &ib));
        assert!(in_a.iter().all(|p| !in_b.contains(p)), "{in_a:?} {in_b:?}");
        // Closing one leaves the other's running.
        let theirs = python(&in_b).unwrap();
        let started = dino_core::procinfo::process(theirs).unwrap().started_us;
        kill(&a, &ia);
        let running = |p: u32| dino_core::procinfo::process(p).is_some_and(|q| dino_core::procinfo::alive(p, q.started_us));
        wait_for("the first's to stop", || !in_a.iter().any(|&p| running(p)));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(dino_core::procinfo::alive(theirs, started), "the other dino's session kept its Python");
        kill(&b, &ib);
    }

    /// The socket's directory is made private, one dinod holds it at a time, a socket left
    /// behind doesn't stop the next, and this user's processes are served.
    #[test]
    fn socket_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dino-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("dinod.sock");
        let lock = claim_socket(&path).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let err = claim_socket(&path).unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");

        let listener = UnixListener::bind(&path).unwrap();
        let client = UnixStream::connect(&path).unwrap();
        let (served, _) = listener.accept().unwrap();
        assert!(same_user(&served));
        drop((client, served, listener, lock));
        // A shell another test forks at this moment holds a copy of the lock until it execs
        // (a flock lasts while any copy is open): that clears in a moment.
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let again = loop {
            match claim_socket(&path) {
                Ok(l) => break l,
                Err(e) if Instant::now() > deadline => panic!("{e}"),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        };
        assert!(!path.exists());
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);

        // Another user's directory (root's) is refused, and left as it is.
        // SAFETY: no arguments; it can't fail.
        if unsafe { libc::geteuid() } != 0 {
            let theirs = if cfg!(target_os = "macos") { "/private/tmp/dinod.sock" } else { "/tmp/dinod.sock" };
            let err = claim_socket(Path::new(theirs)).unwrap_err();
            assert!(err.to_string().contains("another user"), "{err}");
        }
    }

    #[test]
    fn fan_outs_become_session_worktrees() {
        let tmp = std::env::temp_dir().join(format!("dino-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        let wt = tmp.join("wt/fix-ab12/claude");
        git(&repo, &["worktree", "add", "-q", "-b", "dino/fix-ab12/claude", wt.to_str().unwrap(), &base]);
        let groups = serde_json::json!([{
            "id": "fix-ab12", "prompt": "fix it", "repo": repo, "base": base,
            "members": [
                {"session": "s1", "launcher": "claude", "branch": "dino/fix-ab12/claude", "worktree": wt},
                {"session": "s2", "launcher": "codex", "branch": "dino/fix-ab12/codex", "worktree": tmp.join("wt/fix-ab12/gone")},
            ],
        }]);
        let bytes = serde_json::to_vec(&groups).unwrap();
        let mut all = vec![];
        adopt_fanouts(&bytes, &mut all);
        assert_eq!(all.len(), 1, "one removed by hand stays gone");
        assert_eq!((all[0].path.as_path(), all[0].branch.as_str(), all[0].base.as_str()), (wt.as_path(), "dino/fix-ab12/claude", base.as_str()));
        assert_eq!(real(&all[0].repo), real(&repo));
        assert_eq!(all[0].checkout, repo);
        adopt_fanouts(&bytes, &mut all);
        assert_eq!(all.len(), 1, "once");
        adopt_fanouts(b"not json", &mut all);
        assert_eq!(all.len(), 1);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn state_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dino-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("worktrees.json");
        // One a crash left, open to all.
        let tmp = dir.join("worktrees.json.tmp");
        std::fs::write(&tmp, "x").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"[]").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"[]");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
