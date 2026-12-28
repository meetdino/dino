mod account;
mod ai;
mod automations;
mod client;
mod complete;
#[cfg(target_os = "macos")]
mod launchd;
mod mcp;
mod out;
#[cfg(target_os = "macos")]
mod permissions;
mod search;
mod shell;
mod stats;
#[cfg(target_os = "linux")]
mod systemd;
mod tui;
mod whatsapp;

use std::time::Instant;

use crossterm::terminal;

use dino_core::discover;
use dino_core::ipc::{Request, Response, SessionInfo};
use dino_core::providers::ProviderRoute;
use dino_core::status::{self, Status as SessionStatus};
use out::{Cell, Column, Paint};

fn duration(secs: u64) -> String {
    match secs {
        0..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d{}h", secs / 86400, secs % 86400 / 3600),
    }
}

/// `s` safe to print to a terminal: control characters (C0, DEL and C1), with which a title or
/// a folder name could move the cursor, retitle the window or write to the clipboard, become `?`.
fn printable(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// What `dino --help` says before the full list: what dino is, and where to start.
const INTRO: &str = "dino runs your coding agents (Claude Code, Codex, …) and keeps them running,
in the dino app or in this terminal.

  dino                open the dino app (inside a dino session or piped: list sessions)
  dino claude         start Claude Code (or another agent) in this folder
  dino .              open a shell in this folder in the dino app
  dino status         show which agents are working and which need you
  dino found          list agent sessions started outside dino
";

const USAGE: &str = "Sessions
  dino [<agent> [args...]]          open the app, or start an agent in this folder
  dino <folder> [<agent> [args...]] open a shell or an agent in that folder, in the app
  dino ls [--usage] [--json]        list sessions, the ones that need you first
  dino status                       sum up agents in a line
  dino new [--worktree] [--stay] <agent> [--on <provider> <model>] [args...]
                                    start a session in the background and print its id; `claude -p
                                    --resume <id> \"…\"` on a conversation a session has open is given
                                    to that session, only the prompt, and prints its id (piped, says
                                    so on stderr)
  dino attach | resume | kill <id>  open a session here, resume an ended one, or close one into
                                    Archived, where the app and dino-tui bring it back
  dino tui [args...]                open dino-tui, dino's terminal UI, here (installed first if missing)
  dino fork [--no-worktree] [--name <name>] <id> [-- <prompt>]
                                    start a new session on a copy of a session's conversation
  dino rm [--force] <id>            delete a session and the worktree dino made for it
  dino found [--all] [--json]       list agent sessions started outside dino
  dino continue <id>                continue one of those in dino
  dino stats [--range 7d|30d|all] [--json]
                                    show usage across all agents: tokens, models, streaks

Automations: agents and commands that run on their own
  dino automations [show|add|edit|run|pause|resume|rm] …
                                    on a schedule, a PR, failed CI, changed files, …

Setup
  dino login [--email | --device] | logout | sync [status|now|resolve|undo]
  dino login openrouter|chatgpt     connect a provider in your browser
  dino login <plan> [--base <url>]  connect a coding plan; reads its API key from stdin
  dino claude-token [status|create|set|remove|add-account [--browser]|remove-account <n>]
  dino codex-accounts [add|rename <n> <name>|use <n>|remove <n>]
                                    more ChatGPT accounts Codex switches to at its limit
  dino fallback [<agent> [<provider>:<model>... | off] [--outages] [--new-sessions <agent>[:<model>]]]
                                    choose what an agent switches to when it hits a limit
  dino power [status|setup|remove]  see what keeps your Mac awake; run agents with the lid closed
  dino permissions [--json]         see what macOS lets programs here do: Screen Recording, …
  dino build-cache [on|off|size <GB>|install]
                                    share one Rust build cache across sessions
  dino init zsh|bash|fish | shell install|uninstall [zsh|bash|fish]
  dino completions zsh|bash|fish    Tab completion, also in what `dino init` loads
  dino ai suggest|agent -- <request> | search [--json|--pick]
                                    the shell's AI line and history search
  dino mcp [--read-only]            serve dino's sessions to agents over MCP (stdio)
  dino whatsapp [status]|on|off|link|allow <number>|disallow <number>|allowed|unlink|run
                                    check on and message your agents from WhatsApp
  dino ping | stop | restart | daemon | --version

Every command accepts `-h` or `--help` for its usage.";

/// `INTRO` on Linux: plain `dino` opens dino-tui, not an app.
#[cfg(target_os = "linux")]
fn linux_intro() -> String {
    INTRO.replace("open the dino app (inside", "open dino-tui, dino's terminal UI (inside")
}

/// `USAGE` on Linux: macOS's `power` and `permissions` out, the systemd service in, and plain
/// `dino` opening dino-tui.
#[cfg(target_os = "linux")]
fn linux_usage() -> String {
    let mut out = String::new();
    let usage = USAGE.replace("open the app, or start an agent", "open dino-tui, or start an agent");
    for l in usage.lines().filter(|l| !l.starts_with("  dino power") && !l.starts_with("  dino permissions")) {
        if l.starts_with("  dino ping") {
            out.push_str("  dino service install|uninstall|status\n                                    run dinod as a systemd user service\n");
        }
        out.push_str(l);
        out.push('\n');
    }
    out.trim_end().to_string()
}

const COMMAND_USAGE: &[(&str, &str)] = &[
    ("status", "dino status"),
    ("new", "dino new [--worktree] [--stay] <agent> [--on <provider> <model>] [args...]"),
    ("attach", "dino attach <id>"),
    ("tui", "dino tui [args...]"),
    ("resume", "dino resume <id>"),
    ("kill", "dino kill <id>"),
    ("continue", "dino continue <id>"),
    ("logout", "dino logout [<provider>]"),
    ("sync", "dino sync [status|now|resolve|undo]"),
    ("claude-token", "dino claude-token [status|create|set|remove|add-account [--browser]|remove-account <n>]"),
    ("codex-accounts", "dino codex-accounts [add|rename <n> <name>|use <n>|remove <n>]"),
    ("power", "dino power [status|setup|remove]"),
    ("permissions", "dino permissions [--json]"),
    ("init", "dino init zsh|bash|fish"),
    ("shell", "dino shell install|uninstall [zsh|bash|fish]"),
    ("completions", "dino completions zsh|bash|fish"),
    ("mcp", "dino mcp [--read-only]"),
    ("ping", "dino ping"),
    ("stop", "dino stop"),
    ("restart", "dino restart [--or-stop]"),
    ("daemon", "dino daemon"),
    ("version", "dino version"),
];

/// Commands with help text maintained alongside their parser or implementation.
fn detailed_command_help(command: &str) -> Option<&'static str> {
    match command {
        "ls" => Some(LS_HELP),
        "rm" => Some(RM_HELP),
        "found" => Some(FOUND_HELP),
        "fallback" => Some(FALLBACK_USAGE),
        "fork" => Some(FORK_HELP),
        "stats" => Some(stats::HELP),
        "automations" | "automation" => Some(automations::HELP),
        "login" => Some(account::USAGE),
        "ai" => Some(ai::USAGE),
        "search" => Some(search::USAGE),
        "build-cache" => Some(BUILD_CACHE_USAGE),
        "whatsapp" => Some(whatsapp::USAGE),
        _ => None,
    }
}

/// Help is handled before dispatch: some commands start or stop dinod before looking at their args.
fn command_help(cli: &[String]) -> Option<String> {
    let command = cli.first()?.as_str();
    let detailed_help = detailed_command_help(command);
    let usage = COMMAND_USAGE.iter().find(|(name, _)| *name == command).map(|(_, usage)| *usage);
    if detailed_help.is_none() && usage.is_none() {
        return None;
    }
    let args = &cli[1..];
    let asks_for_help = if command == "new" {
        // After the agent name, args belong to the agent (for example, `dino new codex --help`).
        args.iter().take_while(|arg| arg.starts_with('-') && arg.as_str() != "--").any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    } else {
        args.iter().take_while(|arg| arg.as_str() != "--").any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    };
    asks_for_help.then(|| detailed_help.map(str::to_string).unwrap_or_else(|| format!("Usage: {}\n\nRun `dino --help` to list all commands.", usage.unwrap())))
}

/// The build this is: the commit app/build.sh and scripts/release.sh built it from. Read here, in
/// the crate built last, so a new commit recompiles only this one.
const BUILD: Option<&str> = option_env!("DINO_BUILD");

fn main() {
    // Run by Cargo for every rustc call, in sessions with the build cache (see
    // `dino_core::build_cache`): first, before anything else, and with arguments as they are (a
    // path needn't be UTF-8).
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "rustc-wrapper") {
        std::process::exit(dino_core::build_cache::wrap(&args[1..]));
    }
    // Piped into `head`, stop quietly when it has enough, as other commands do; Rust otherwise
    // ignores SIGPIPE and the next print panics. Not dinod: a client hanging up mustn't end it.
    if !matches!(std::env::args().nth(1).as_deref(), Some("daemon" | "lid-watchdog")) {
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    if let Err(e) = dino() {
        out::error(&e);
        std::process::exit(1);
    }
}

fn dino() -> anyhow::Result<()> {
    let cli: Vec<String> = std::env::args().skip(1).collect();
    if let Some(help) = command_help(&cli) {
        println!("{help}");
        return Ok(());
    }
    match cli.first().map(String::as_str) {
        Some("daemon") => return dino_daemon::run(BUILD),
        // The form of the record a dinod hands the dino replacing it in place (asked by that dinod).
        Some("handover-format") => {
            println!("{}", dino_daemon::HANDOVER_FORMAT);
            return Ok(());
        }
        Some("lid-watchdog") => {
            dino_daemon::lid_watchdog(cli.get(1).and_then(|p| p.parse().ok()).unwrap_or(0));
            return Ok(());
        }
        Some("build-cache") => return cmd_build_cache(&cli[1..]),
        #[cfg(target_os = "macos")]
        Some("permissions") => return permissions::run(&cli[1..]),
        #[cfg(target_os = "macos")]
        Some("power") => return cmd_power(cli.get(1).map(String::as_str).unwrap_or("status")),
        // macOS's privacy permissions and `pmset` sleep have no counterpart here yet.
        #[cfg(not(target_os = "macos"))]
        Some("permissions" | "power") => {
            println!("dino {} is macOS-only for now: on Linux there's nothing to check or set up.", cli[0]);
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        Some("service") => return systemd::run(&cli[1..]),
        Some("claude-token") => return cmd_claude_token(cli.get(1).map(String::as_str).unwrap_or("status"), cli.get(2).map(String::as_str), cli.get(3..).unwrap_or_default()),
        Some("codex-accounts") => return cmd_codex_accounts(cli.get(1).map(String::as_str).unwrap_or("list"), cli.get(2).map(String::as_str), cli.get(3..).unwrap_or_default()),
        Some("fallback") => return cmd_fallback(&cli[1..]),
        Some("attach") => {
            let fresh = cli.iter().any(|a| a == "--fresh");
            let id = cli.iter().skip(1).find(|a| *a != "--fresh").ok_or_else(|| anyhow::anyhow!("usage: dino attach <id>\n`dino ls` lists the sessions."))?;
            return client::attach_raw(id, fresh);
        }
        Some("ls") => return cmd_ls(&cli[1..]),
        Some("tui") => return tui::run(&cli[1..]),
        Some("status") => return cmd_status(),
        Some("mcp") => return mcp::serve(cli.iter().any(|a| a == "--read-only")),
        Some("whatsapp") => return whatsapp::run(&cli[1..]),
        // Wired in by dinod around the user's own statusline (see `dino_core::statusline`).
        Some("statusline") => std::process::exit(dino_core::statusline::run(cli.get(1..).unwrap_or_default())),
        Some("--version" | "-V" | "version") => {
            match BUILD {
                Some(build) => println!("dino {} ({build})", env!("CARGO_PKG_VERSION")),
                None => println!("dino {}", env!("CARGO_PKG_VERSION")),
            }
            return Ok(());
        }
        Some("found") => return cmd_found(&cli[1..]),
        Some("stats") => return stats::run(&cli[1..]),
        Some("ai") => return ai::run(&cli[1..]),
        Some("search") => return search::run(&cli[1..]),
        Some("init") => return shell::init(cli.get(1).map(String::as_str)),
        Some("shell") => return shell::run(&cli[1..]),
        Some("completions") => return complete::completions(cli.get(1).map(String::as_str)),
        // What the completion scripts ask: never starts dinod.
        Some("__complete") => return complete::run(&cli[1..]),
        Some("login") if matches!(cli.get(1).map(String::as_str), Some("openrouter" | "chatgpt")) => return cmd_login(cli.get(1).map(String::as_str)),
        Some("login") if cli.get(1).is_some_and(|p| plan_id(p).is_some()) => return cmd_login_plan(&cli[1..]),
        Some("login") => return account::login(&cli[1..]),
        Some("logout") => {
            let Some(provider) = cli.get(1).cloned() else { return account::logout() };
            let provider = plan_id(&provider).unwrap_or(provider);
            done(client::request(&Request::DisconnectProvider { provider: provider.clone() })?)?;
            say(&format!("Disconnected {}.", printable(&provider)));
            return Ok(());
        }
        Some("sync") => return account::sync(&cli[1..]),
        Some("automations" | "automation") => return automations::run(&cli[1..]),
        Some("continue") => return cmd_continue(cli.get(1).filter(|p| !p.is_empty()).ok_or_else(|| anyhow::anyhow!("usage: dino continue <id>\n`dino found` lists the sessions you can continue."))?),
        // Start dinod if needed; used by the app before it attaches surfaces.
        Some("ping") => {
            client::connect()?;
            println!("{}", dino_core::ipc::socket_path().display());
            return Ok(());
        }
        Some("new") => {
            // Its own flags, before the agent: everything after the agent is the agent's.
            let flags = cli[1..].iter().take_while(|a| matches!(a.as_str(), "-w" | "--worktree" | "--stay")).count();
            let worktree = cli[1..=flags].iter().any(|a| a == "-w" || a == "--worktree");
            let stay = cli[1..=flags].iter().any(|a| a == "--stay");
            let rest = &cli[1 + flags..];
            let agent = rest.first().ok_or_else(|| anyhow::anyhow!("usage: dino new [--worktree] [--stay] <agent> [--on <provider> <model>] [args...]"))?.clone();
            let (cols, rows) = terminal::size().unwrap_or((120, 40));
            let cwd = std::env::current_dir().ok().map(|p| p.display().to_string());
            // `--on <provider> <model>`: a provider's model instead of the agent's own account.
            let (route, args) = match &rest[1..] {
                [on, provider, model, args @ ..] if on == "--on" => (Some(ProviderRoute { provider: provider.clone(), model: model.clone(), format: None, name: String::new() }), args.to_vec()),
                args => (None, args.to_vec()),
            };
            let req = Request::New {
                launcher: agent.clone(),
                args,
                cwd,
                cols,
                rows,
                worktree,
                controls: Default::default(),
                host: None,
                prompt: None,
                by: None,
                run_in: client::session(),
                route,
                reveal: false,
                stay,
                chosen: false,
            };
            let made = client::request(&req)?;
            let given = matches!(made, Response::Created { given: true, .. });
            let id = created(made)?;
            // Piped, only the id, for `id=$(dino new claude)`.
            if given {
                let there = format!("to session {id}, which has that conversation open");
                if out::tty() {
                    println!("Given {there}. `dino attach {id}` opens it here.");
                } else {
                    eprintln!("given {there}");
                    println!("{id}");
                }
            } else if out::tty() {
                // Its agent was at its limit: another one started (Settings → Agents).
                if let Ok(Response::State { sessions, .. }) = client::request(&Request::State)
                    && let Some(s) = sessions.iter().find(|s| s.id == id)
                    && let Some(why) = &s.instead_of
                {
                    let until = why.resets_at.map(|t| format!(", back in {}", duration(t.saturating_sub(out::now())))).unwrap_or_default();
                    println!(
                        "{} is at its limit ({}{until}): started {} instead. `dino new --stay {}` starts it anyway.",
                        agent_name(&why.agent_id),
                        printable(&why.name),
                        agent_name(&s.agent_id),
                        printable(&agent)
                    );
                }
                println!("Started {} as session {id}. `dino attach {id}` opens it here.", printable(&agent));
            } else {
                println!("{id}");
            }
            return Ok(());
        }
        Some("kill") => {
            let id = cli.get(1).ok_or_else(|| anyhow::anyhow!("usage: dino kill <id>\n`dino ls` lists the sessions."))?.clone();
            // Archived, as the app's Archive does: its agent stops and it's kept, by its name, to
            // bring back on its conversation. `dino rm` deletes one.
            done(client::request(&Request::Archive { id: id.clone() })?)?;
            say(&format!("Closed session {}. It's in Archived, to bring back from there.", printable(&id)));
            return Ok(());
        }
        Some("rm") => return cmd_rm(&cli[1..]),
        Some("resume") => {
            let id = cli.get(1).ok_or_else(|| anyhow::anyhow!("usage: dino resume <id>\n`dino ls` lists the sessions; only ended ones can be resumed."))?.clone();
            done(client::request(&Request::Resume { id: id.clone() })?)?;
            say(&format!("Resumed session {id}. `dino attach {id}` opens it here.", id = printable(&id)));
            return Ok(());
        }
        Some("fork") => return cmd_fork(&cli[1..]),
        Some("stop") => {
            if std::os::unix::net::UnixStream::connect(dino_core::ipc::socket_path()).is_err() {
                println!("dino's background service isn't running.");
                return Ok(());
            }
            // A dinod that became another dino just then (an update) let the connection go: the
            // dino it is now is asked.
            let mut stopped = client::request(&Request::Shutdown);
            for _ in 0..20 {
                if !stopped.as_ref().is_err_and(client::dropped) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
                match client::Control::open_existing() {
                    Ok(mut dinod) => stopped = dinod.request(&Request::Shutdown),
                    Err(_) => stopped = Ok(Response::Ok),
                }
            }
            done(stopped?)?;
            say("Stopped dino's background service. Your sessions resume the next time you open dino or run a dino command.");
            return Ok(());
        }
        // What an update runs once the new dino is in place (the app, `dino`'s own update).
        Some("restart") => {
            // Said piped too: how it went is what the command is asked for.
            let said = match client::restart(cli.iter().any(|a| a == "--or-stop"))? {
                client::Restarted::Started => "Started dino's background service.".to_string(),
                client::Restarted::Kept => "dino's background service is this dino now. Your sessions kept running.".to_string(),
                client::Restarted::Resumed(why) => format!("Restarted dino's background service: your sessions resume. They couldn't be kept running: {}.", printable(&why)),
                client::Restarted::Left(None) => "dino's background service isn't running.".to_string(),
                client::Restarted::Left(Some(why)) => format!("Stopped dino's background service: it couldn't become this dino ({}). Your sessions resume when it starts.", printable(&why)),
                client::Restarted::Stopped => "dino's background service was asked to stop meanwhile, and stops. It starts as this dino the next time you open dino or run a dino command.".to_string(),
            };
            println!("{said}");
            return Ok(());
        }
        Some(arg) if is_folder(arg) => return cmd_open(arg, &cli[1..]),
        Some("-h" | "--help" | "help") => {
            #[cfg(target_os = "linux")]
            println!("{}\n{}", linux_intro(), linux_usage());
            #[cfg(not(target_os = "linux"))]
            println!("{INTRO}\n{USAGE}");
            return Ok(());
        }
        _ => {}
    }
    let Some((agent, args)) = cli.split_first() else { return cmd_home() };
    // `dino claude`: that agent in this folder, as `dino . claude`.
    let Response::Launchers { launchers } = client::request(&Request::Launchers)? else { return Err(unexpected()) };
    let agent = agent.to_lowercase();
    let launcher = launchers.iter().find(|l| l.short == agent).or_else(|| launchers.iter().find(|l| l.label.to_lowercase().starts_with(&agent)));
    let Some(launcher) = launcher else { return Err(unknown_agent(&agent, true)) };
    cmd_open(".", &[std::slice::from_ref(&launcher.short), args].concat())
}

/// `dino` on its own opens the app, as `code` and `zed` open theirs; on Linux, in a terminal, it
/// opens dino-tui, installed first if it's missing. Inside a dino session (the app is in front
/// already), piped, or with no app to open: the sessions, and where to go from there.
fn cmd_home() -> anyhow::Result<()> {
    let inside = std::env::var_os("DINO_SESSION").is_some_and(|s| !s.is_empty());
    if !inside && out::tty() && open_app() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if !inside
        && out::tty()
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && let Err(e) = tui::run(&[])
    {
        eprintln!("{}", out::paint(&format!("{e}: the sessions instead."), Paint::Dim));
    }
    let sessions = sessions()?;
    if sessions.is_empty() {
        println!("No sessions.");
    } else {
        let (cols, rows) = ls_table(&sessions, false);
        print!("{}", out::grid(&cols, &rows));
    }
    println!();
    let w = HOME_COMMANDS.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
    for (command, what) in HOME_COMMANDS {
        println!("  {command:w$}  {what}");
    }
    println!("\n{}", out::paint("`dino --help` lists all commands.", Paint::Dim));
    Ok(())
}

/// What plain `dino` suggests under the sessions: the commands used most.
const HOME_COMMANDS: &[(&str, &str)] = &[
    ("dino claude", "start Claude Code (or another agent) in this folder"),
    ("dino .", "open a shell in this folder"),
    ("dino attach <id>", "open a session in this terminal"),
    ("dino status", "show which agents are working and which need you"),
    ("dino found", "list agent sessions started outside dino"),
];

/// Open `url` in the browser: `open` on macOS; on Linux `xdg-open`, when there's a desktop to open
/// it on. Headless, the URL printed beside it is the way.
pub(crate) fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).status();
    #[cfg(not(target_os = "macos"))]
    if std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let _ = std::process::Command::new("xdg-open").arg(url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    }
}

/// Bring the dino app to the front, opening it if it isn't running. False without one installed.
fn open_app() -> bool {
    cfg!(target_os = "macos")
        && std::process::Command::new("open")
            .args(["-b", "dev.dino.app"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

/// `.`, `~/x`, `a/b`: a folder, not an agent's name. A bare word is one only when it's a folder
/// here and no agent is called that.
fn is_folder(arg: &str) -> bool {
    if arg == "." || arg == ".." || arg.starts_with('~') || arg.contains('/') {
        return true;
    }
    !arg.starts_with('-') && std::path::Path::new(arg).is_dir() && !matches!(client::request(&Request::Launchers), Ok(Response::Launchers { launchers }) if launchers.iter().any(|l| l.short == arg))
}

/// `dino <folder> [agent [args...]]`: a session in that folder, shown in the terminal app. Inside
/// it, the app switches to it; elsewhere this opens the app, or attaches here if there isn't one.
fn cmd_open(folder: &str, rest: &[String]) -> anyhow::Result<()> {
    let expanded = match folder.strip_prefix('~') {
        Some(tail) => format!("{}{tail}", std::env::var("HOME").unwrap_or_default()),
        None => folder.to_string(),
    };
    let path = std::fs::canonicalize(&expanded).map_err(|e| anyhow::anyhow!("{folder}: {e}"))?;
    anyhow::ensure!(path.is_dir(), "{folder} isn't a folder");
    let (cols, rows) = terminal::size().unwrap_or((120, 40));
    let req = Request::New {
        launcher: rest.first().cloned().unwrap_or_else(|| "shell".into()),
        args: rest.get(1..).unwrap_or_default().to_vec(),
        cwd: Some(path.display().to_string()),
        cols,
        rows,
        worktree: false,
        controls: Default::default(),
        host: None,
        prompt: None,
        by: None,
        run_in: client::session(),
        route: None,
        reveal: true,
        stay: false,
        chosen: false,
    };
    let id = match client::request(&req)? {
        Response::Created { id, .. } => id,
        Response::Error { message } => return Err(hinted(message)),
        _ => return Err(unexpected()),
    };
    if std::env::var_os("DINO_SESSION").is_some_and(|s| !s.is_empty()) {
        return Ok(());
    }
    if open_app() { Ok(()) } else { client::attach_raw(&id, false) }
}

/// What a command did, in a sentence, on a terminal; piped, it says nothing, the way `cp` doesn't.
fn say(what: &str) {
    if out::tty() {
        println!("{what}");
    }
}

/// dinod's answer to a command that makes something: its id.
fn created(resp: Response) -> anyhow::Result<String> {
    match resp {
        Response::Created { id, .. } => Ok(id),
        Response::Error { message } => Err(hinted(message)),
        _ => Err(unexpected()),
    }
}

/// dinod's answer to a command that only does something.
fn done(resp: Response) -> anyhow::Result<()> {
    match resp {
        Response::Ok => Ok(()),
        Response::Error { message } => Err(hinted(message)),
        _ => Err(unexpected()),
    }
}

/// A reply this dino doesn't know: dinod is a different version.
fn unexpected() -> anyhow::Error {
    anyhow::anyhow!("dino's background service is running a different version of dino.\nRun `dino restart`, then run this command again. Your sessions keep running.")
}

/// dinod's error, with what to do about it when the command line knows better.
fn hinted(message: String) -> anyhow::Error {
    if message.starts_with("no session ") {
        return anyhow::anyhow!("{message}\n`dino ls` lists your sessions.");
    }
    if let Some(name) = message.strip_prefix("unknown agent ") {
        return unknown_agent(name, false);
    }
    anyhow::anyhow!(message)
}

/// An agent fallbacks are for: one of the agents dino knows. A shell has no account to run out of
/// and takes no prompt, so it's neither a chain's agent nor one to start new sessions with.
fn fallback_agent(name: &str) -> anyhow::Result<String> {
    if let Some(k) = dino_core::KNOWN_AGENTS.iter().find(|k| k.id == name || k.bin == name) {
        return Ok(k.id.to_string());
    }
    let agents = match client::request(&Request::Launchers) {
        Ok(Response::Launchers { launchers }) => launchers.into_iter().map(|l| l.short).filter(|s| dino_core::KNOWN_AGENTS.iter().any(|k| k.id == s)).collect::<Vec<_>>().join(", "),
        _ => String::new(),
    };
    Err(anyhow::anyhow!("`{}` can't be used as a fallback. Agents you can use: {agents}.", printable(name)))
}

/// `name` isn't an agent dino can start: how to install it, when it's one dino knows, or the ones it
/// can. `command`: it was the first word, so it could have been meant as a command.
fn unknown_agent(name: &str, command: bool) -> anyhow::Error {
    let name = printable(name);
    if let Some(k) = dino_core::KNOWN_AGENTS.iter().find(|k| k.id == name || k.bin == name || k.was.contains(&&*name)) {
        let hint = discover::install_hint(k.id);
        return anyhow::anyhow!("{} isn't installed (there's no `{}` on your PATH). Install it with:\n\n    {hint}\n\nThen run this command again.", k.name, k.bin);
    }
    let agents = match client::request(&Request::Launchers) {
        Ok(Response::Launchers { launchers }) => launchers.into_iter().map(|l| l.short).collect::<Vec<_>>().join(", "),
        _ => String::new(),
    };
    if command {
        anyhow::anyhow!("`{name}` isn't a dino command or a known agent.\nAgents you can start: {agents}. `dino --help` lists the commands.")
    } else {
        anyhow::anyhow!("`{name}` isn't a known agent. Agents you can start: {agents}.")
    }
}

/// What the agents are up to, in a line, and under it those that need you, with what they ask, and
/// those working. It never starts dinod.
fn cmd_status() -> anyhow::Result<()> {
    if std::os::unix::net::UnixStream::connect(dino_core::ipc::socket_path()).is_err() {
        println!("No agents are running. Start one with `dino claude`.");
        return Ok(());
    }
    let Response::State { sessions, power, .. } = client::request(&Request::State)? else { return Err(unexpected()) };
    let mut agents: Vec<_> = sessions.iter().filter(|s| status::is_agent(s) && !s.exited).map(|s| (SessionStatus::of(s), s)).collect();
    agents.sort_by_key(|(st, s)| (*st, id_order(&s.id)));
    let count = |want: SessionStatus| agents.iter().filter(|(st, _)| *st == want).count();
    let line = status_line(agents.len(), count(SessionStatus::NeedsYou), count(SessionStatus::Working));
    let cols = [Column::keep("ID"), Column::keep("STATUS"), Column::end("NAME", 12), Column::end("ASKS", 12)];
    let rows: Vec<_> = agents
        .iter()
        .filter(|(st, _)| matches!(st, SessionStatus::NeedsYou | SessionStatus::Working))
        .map(|(st, s)| vec![Cell::new(printable(&s.id)), Cell::status(*st), Cell::new(name(s)), Cell::new(printable(status::needs(s).unwrap_or("")))])
        .collect();
    if out::tty() {
        println!("{line}");
        if !rows.is_empty() {
            print!("\n{}", out::table(&cols, &rows, false).lines().map(|l| format!("  {l}\n")).collect::<String>());
        }
        let asking: Vec<_> = agents.iter().filter(|(st, _)| *st == SessionStatus::NeedsYou).collect();
        match asking.as_slice() {
            [] => {}
            [(_, s)] => println!("\n{}", out::paint(&format!("Run `dino attach {}` to answer it.", printable(&s.id)), Paint::Dim)),
            _ => println!("\n{}", out::paint("Run `dino attach <id>` to answer one.", Paint::Dim)),
        }
        // What keeps the Mac awake, as the sidebar's foot says it; `dino power` lists them all.
        let session_name = |id: &str| sessions.iter().find(|s| s.id == id).map(awake_session_name);
        if let Some(awake) = power.and_then(|p| p.awake_line(session_name)) {
            println!("\n{}", out::paint(&format!("{awake}  (`dino power` for details)"), Paint::Dim));
        }
    } else {
        println!("{line}");
        print!("{}", out::table(&cols, &rows, false));
    }
    Ok(())
}

fn status_line(agents: usize, needs: usize, working: usize) -> String {
    let mut parts = vec![];
    if needs > 0 {
        parts.push(format!("{needs} {}", if needs == 1 { "needs you" } else { "need you" }));
    }
    if working > 0 {
        parts.push(format!("{working} working"));
    }
    let of = format!("{agents} {}", if agents == 1 { "agent" } else { "agents" });
    if !parts.is_empty() {
        format!("{of}: {}", parts.join(", "))
    } else if agents == 0 {
        "No agents running. Start one with `dino claude`.".into()
    } else {
        format!("{of}, none working")
    }
}

/// Sessions in the order dinod numbered them: `10` after `9`.
fn id_order(id: &str) -> (usize, String) {
    (id.parse().unwrap_or(usize::MAX), id.to_string())
}

/// What the app calls a session: the name you gave it, else what its agent calls the conversation,
/// else its own name (`claude-2`).
fn name(s: &SessionInfo) -> String {
    let title = |t: &str| {
        let t = t.trim_start_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '~' | '/' | '.'))).trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    // Until it has a topic, an agent's title is only its own name ("Claude Code").
    let topic = |t: String| {
        let words: Vec<_> = t.split_whitespace().collect();
        let only_agent = words.len() <= 2 && words.first().is_some_and(|w| s.agent_id.to_lowercase().starts_with(&w.to_lowercase()));
        (!only_agent).then_some(t)
    };
    let shown = s.label.clone().or_else(|| match &s.inside {
        Some(f) => title(&f.title),
        None if s.agent_id != "shell" => s.title.as_deref().and_then(title).and_then(topic),
        None => None,
    });
    printable(&shown.unwrap_or_else(|| s.name.clone()))
}

/// Where a session runs: its folder (a shell's, where it is now), `host:` before it over SSH.
fn folder(s: &SessionInfo) -> String {
    let path = s.shell_cwd.as_deref().unwrap_or(&s.cwd);
    printable(&match &s.host {
        Some(h) => format!("{h}:{path}"),
        None => out::short_path(path),
    })
}

const LS_HELP: &str = "usage: dino ls [--usage] [--json]

List every session: the ones that need you first, then working, done, idle and ended.
Statuses match the app's. A session shows Done after its turn ends, until the next turn starts.

  -u, --usage   add each session's input and output tokens
      --json    print a JSON array, one object per session, with
                  id, name, agent, status (needs_you, working, done, idle, ended, exited),
                  needs (what it asks for, or null), folder, host (or null),
                  last_active (ISO 8601 UTC, or null), input_tokens, output_tokens
                Fields may be added; these keep their names and meanings.

When piped, it prints one tab-separated line per session, with no header: id, name, agent,
status, folder (in full) and last active, with the values --json has.";

/// `dino ls [--usage] [--json]`: every session, what wants you first.
fn cmd_ls(args: &[String]) -> anyhow::Result<()> {
    let usage = args.iter().any(|a| a == "-u" || a == "--usage");
    let json = args.iter().any(|a| a == "--json");
    if let Some(a) = args.iter().find(|a| !matches!(a.as_str(), "-u" | "--usage" | "--json")) {
        if matches!(a.as_str(), "-h" | "--help") {
            println!("{LS_HELP}");
            return Ok(());
        }
        anyhow::bail!("dino ls doesn't take `{}`\n`dino ls --help` lists its options.", printable(a));
    }
    let sessions = sessions()?;
    if json {
        let list: Vec<_> = sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.id,
                    "name": name(s),
                    "agent": s.agent(),
                    "status": SessionStatus::of(s).key(),
                    "needs": status::needs(s),
                    "folder": s.shell_cwd.as_deref().unwrap_or(&s.cwd),
                    "host": s.host,
                    "last_active": last_active(s).map(out::iso),
                    "input_tokens": s.input_tokens,
                    "output_tokens": s.output_tokens,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    if sessions.is_empty() {
        eprintln!("No sessions. Start one with `dino claude`, or `dino .` for a shell here.");
        return Ok(());
    }
    let (cols, rows) = ls_table(&sessions, usage);
    print!("{}", out::table(&cols, &rows, true));
    Ok(())
}

/// Every session dinod runs, what needs you first. Never starts dinod: without it there are none.
fn sessions() -> anyhow::Result<Vec<SessionInfo>> {
    if std::os::unix::net::UnixStream::connect(dino_core::ipc::socket_path()).is_err() {
        return Ok(vec![]);
    }
    let Response::State { mut sessions, .. } = client::request(&Request::State)? else { return Err(unexpected()) };
    sessions.sort_by_key(|s| (SessionStatus::of(s), id_order(&s.id)));
    Ok(sessions)
}

/// When a session last printed something, in seconds since the epoch.
fn last_active(s: &SessionInfo) -> Option<u64> {
    s.output_ms_ago.map(|ms| (out::now() * 1000).saturating_sub(ms) / 1000)
}

/// `dino ls`'s table: plain `dino` shows it too.
fn ls_table(sessions: &[SessionInfo], usage: bool) -> (Vec<Column>, Vec<Vec<Cell>>) {
    let mut cols = vec![Column::keep("ID"), Column::end("NAME", 12), Column::keep("AGENT"), Column::keep("STATUS"), Column::path("FOLDER", 12), Column::keep("ACTIVE")];
    if usage {
        cols.extend([Column::right("IN"), Column::right("OUT")]);
    }
    let rows: Vec<_> = sessions
        .iter()
        .map(|s| {
            let st = SessionStatus::of(s);
            let agent = printable(s.agent());
            let when = last_active(s).map_or_else(|| Cell::new("-").raw(""), |t| Cell::new(out::ago(out::now().saturating_sub(t))).raw(out::iso(t)));
            let mut row = vec![
                Cell::new(printable(&s.id)),
                Cell::new(name(s)).paint(if st == SessionStatus::NeedsYou { Paint::Bold } else { Paint::Plain }),
                Cell::new(agent),
                Cell::status(st),
                Cell::new(folder(s)).raw(printable(s.shell_cwd.as_deref().unwrap_or(&s.cwd))),
                when.paint(Paint::Dim),
            ];
            if usage {
                row.push(Cell::new(stats::tokens(s.input_tokens)).raw(s.input_tokens.to_string()));
                row.push(Cell::new(stats::tokens(s.output_tokens)).raw(s.output_tokens.to_string()));
            }
            row
        })
        .collect();
    (cols, rows)
}

/// `dino power [status|setup|remove]`: what keeps the Mac awake, and keeping agents running with
/// the lid closed.
#[cfg(target_os = "macos")]
fn cmd_power(action: &str) -> anyhow::Result<()> {
    if !matches!(action, "status" | "setup" | "remove") {
        println!(
            "usage: dino power [status|setup|remove]\n\n  status   show what's keeping your Mac awake now: dino, an agent, or another app\n  setup    let dino keep your Mac awake with the lid closed while agents work\n           (asks for an administrator password once; same as Settings → Power)\n  remove   take that permission back"
        );
        return Ok(());
    }
    let p = match client::request(&Request::Power { action: action.into() })? {
        Response::Power { power } => power,
        Response::Error { message } => return Err(hinted(message)),
        _ => return Err(unexpected()),
    };
    let sessions = match client::request(&Request::State) {
        Ok(Response::State { sessions, .. }) => sessions,
        _ => vec![],
    };
    let session_name = |id: &str| sessions.iter().find(|s| s.id == id).map(awake_session_name);
    let machine = dino_core::settings::Settings::load().machine;
    let mut rows = vec![
        ("Now", p.awake_line(session_name).unwrap_or_else(|| "nothing; your Mac sleeps when idle".into())),
        ("While agents work", if machine.awake_while_working { "dino keeps your Mac awake".to_string() } else { "your Mac can sleep; turn this on in Settings → Power".into() }),
        ("Lid closed", if machine.lid.enabled { "agents keep running".to_string() } else { "your Mac sleeps; turn this on in Settings → Power to keep agents running".into() }),
        ("Permission", if p.ready == Some(true) { "set up".into() } else { "not set up: `dino power setup`".into() }),
    ];
    if p.external {
        rows.push(("Sleep", "turned off by something other than dino".into()));
    }
    if let Some(note) = &p.note {
        rows.push(("Last time", printable(note)));
    }
    if let Some(e) = &p.error {
        rows.push(("Error", printable(e)));
    }
    print!("{}", out::fields(&rows));
    if !p.awake.is_empty() {
        let cols = [Column::keep("PROCESS"), Column::right("PID"), Column::end("SESSION", 10), Column::keep("PREVENTS"), Column::keep("SINCE"), Column::end("SAYS", 12)];
        let now = out::now();
        let rows: Vec<_> = p
            .awake
            .iter()
            .map(|h| {
                // macOS's own, dim: not something you started.
                let paint = if h.system { Paint::Dim } else { Paint::Plain };
                vec![
                    Cell::new(printable(&h.process)).paint(if h.ours { Paint::Green } else { paint }),
                    Cell::new(h.pid.to_string()).paint(paint),
                    Cell::new(h.session.as_deref().and_then(session_name).unwrap_or_default()).raw(h.session.clone().unwrap_or_default()),
                    Cell::new(h.kind_label()).raw(h.kind.clone()).paint(paint),
                    Cell::new(h.since.map(|t| out::ago(now.saturating_sub(t))).unwrap_or_default()).raw(h.since.map(out::iso).unwrap_or_default()).paint(paint),
                    Cell::new(printable(&h.name)).paint(paint),
                ]
            })
            .collect();
        if out::tty() {
            print!("\n{}", out::table(&cols, &rows, true).lines().map(|l| format!("  {l}\n")).collect::<String>());
        } else {
            print!("{}", out::table(&cols, &rows, false));
        }
    }
    Ok(())
}

/// A session as the staying-awake line names it: "Claude Code: Fix the build", a shell by its name.
fn awake_session_name(s: &SessionInfo) -> String {
    let agent = s.agent();
    if agent == "shell" { name(s) } else { format!("{}: {}", agent_name(agent), name(s)) }
}

const BUILD_CACHE_USAGE: &str = "usage: dino build-cache [on|off|size <GB>|install]

Rust builds in every dino session and shell share one sccache cache on your Mac, so a new worktree
only compiles what no other worktree has compiled yet. Each worktree keeps its own target/. If the
cache is missing, broken or full, builds still work without it. The same setting is in
Settings → Workspaces → Worktrees. Changes apply to sessions you start afterwards.

  on, off    turn the build cache on or off
  size <GB>  set how much disk space the cache may use
  install    install sccache in a new dino shell, where you can watch it run";

/// `dino build-cache`: the build cache's hits and misses, and turning it on and off.
fn cmd_build_cache(args: &[String]) -> anyhow::Result<()> {
    use dino_core::settings::BuildCache;
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    // On or off, or a size.
    let change: Option<(Option<bool>, Option<u32>)> = match words.as_slice() {
        [] | ["status"] => None,
        ["on"] => Some((Some(true), None)),
        ["off"] => Some((Some(false), None)),
        ["size", gb] => {
            let gb: u32 = gb
                .trim_end_matches(['G', 'g'])
                .parse()
                .ok()
                .filter(|g| BuildCache::SIZES_GB.contains(g))
                .ok_or_else(|| anyhow::anyhow!("the size must be from {} to {} GB, not {}", BuildCache::SIZES_GB.start(), BuildCache::SIZES_GB.end(), printable(gb)))?;
            Some((None, Some(gb)))
        }
        ["install"] => {
            let id = match client::request(&Request::BuildCacheInstall)? {
                Response::Created { id, .. } => id,
                Response::Error { message } => return Err(hinted(message)),
                _ => return Err(unexpected()),
            };
            say(&format!("Installing sccache in session {id}. Run `dino attach {id}` to watch."));
            return Ok(());
        }
        _ => {
            println!("{BUILD_CACHE_USAGE}");
            return Ok(());
        }
    };
    if let Some((on, size)) = change {
        let (mut settings, locked) = match client::request(&Request::Settings)? {
            Response::Settings { settings, locked, .. } => (settings, locked),
            Response::Error { message } => return Err(hinted(message)),
            _ => return Err(unexpected()),
        };
        let before = settings.machine.build_cache.clone();
        let b = &mut settings.machine.build_cache;
        b.enabled = on.unwrap_or(b.enabled);
        b.size_gb = size.unwrap_or(b.size_gb);
        let lock = |field: &str| locked.iter().any(|p| ["machine", "machine.build_cache"].contains(&p.as_str()) || *p == format!("machine.build_cache.{field}"));
        anyhow::ensure!(before.enabled == settings.machine.build_cache.enabled || !lock("enabled"), "the build cache is turned {} by your organization", if before.enabled { "on" } else { "off" });
        anyhow::ensure!(before.size_gb == settings.machine.build_cache.size_gb || !lock("size_gb"), "the build cache's size is set by your organization");
        match client::request(&Request::SetSettings { settings })? {
            Response::Ok => {}
            Response::Error { message } => return Err(hinted(message)),
            _ => return Err(unexpected()),
        }
    }
    let info = match client::request(&Request::BuildCache)? {
        Response::BuildCache { info } => info,
        Response::Error { message } => return Err(hinted(message)),
        _ => return Err(unexpected()),
    };
    print!("{}", out::fields(&build_cache_rows(&info)));
    Ok(())
}

/// The build cache as `dino build-cache` shows it.
fn build_cache_rows(i: &dino_core::ipc::BuildCacheInfo) -> Vec<(&'static str, String)> {
    let gb = |b: u64| {
        let g = b as f64 / f64::from(1u32 << 30);
        if g >= 10.0 || g.fract() == 0.0 { format!("{g:.0} GB") } else { format!("{g:.1} GB") }
    };
    let mut rows = vec![];
    let state = match (&i.sccache, i.enabled) {
        (_, false) => out::paint("off", Paint::Dim) + "  (`dino build-cache on` turns it on)",
        (None, true) => out::paint("needs sccache", Paint::Orange) + &format!(": `{}`, or `dino build-cache install`", i.install),
        (Some(_), true) => match &i.unused {
            Some(why) => out::paint("not used", Paint::Orange) + &format!(": {}", printable(why)),
            None => out::paint("on", Paint::Green) + "  for sessions you start from now on",
        },
    };
    rows.push(("Build cache", state));
    if let Some(p) = &i.sccache {
        rows.push(("sccache", format!("{}{}", i.version.as_deref().map(|v| format!("{} ", printable(v))).unwrap_or_default(), printable(&search::tilde(p)))));
    }
    if i.enabled && i.sccache.is_some() && i.unused.is_none() {
        let s = i.stats.clone().unwrap_or_default();
        rows.push((
            "Hits",
            match s.hit_rate() {
                Some(r) => format!("{} of {} compiles ({r:.0}%)", s.hits, s.hits + s.misses),
                None if i.running => "none yet".into(),
                None => "none yet; the cache starts with your next session".into(),
            },
        ));
        if s.not_cacheable > 0 {
            rows.push(("Not cacheable", format!("{} (programs, build scripts, incremental builds: always compiled)", s.not_cacheable)));
        }
        rows.push((
            "Size",
            match i.size_bytes {
                Some(b) => format!("{} of {}", gb(b), gb(i.max_bytes)),
                None => format!("up to {}", gb(i.max_bytes)),
            },
        ));
        rows.push(("Folder", printable(&search::tilde(&i.dir))));
    }
    rows
}

/// An agent's name as people know it: "Claude Code" for `claude`.
fn agent_name(id: &str) -> String {
    dino_core::KNOWN_AGENTS.iter().find(|k| k.id == id).map_or_else(|| printable(id), |k| k.name.to_string())
}

const FALLBACK_USAGE: &str = "usage: dino fallback [<agent> [<provider>:<model>... | off] [--outages] [--new-sessions <agent>[:<model>]]]

When an agent hits a usage limit (its plan's window, its subscription's limit or its balance), dino
sends its requests to these providers, in order, until the limit resets. The agent keeps working.
Providers are the ones in Settings → Models & Providers (`dino login` connects one): plan-zai,
openrouter, ollama, chatgpt, …, and free (the free models pool, when it's on). Each must support the
API the agent uses. --outages also falls back when the agent's provider is down. --new-sessions starts
new sessions and automations with another agent while this one is at its limit.

  dino fallback claude plan-zai:glm-4.6 ollama:qwen3:4b --new-sessions codex
  dino fallback codex off";

/// `dino fallback`: Settings → Agents' \"When it hits a limit\", for scripts.
fn cmd_fallback(args: &[String]) -> anyhow::Result<()> {
    use dino_core::settings::{AgentSwitch, Fallback, FallbackStep};
    if args.first().is_some_and(|a| a == "--help" || a == "-h") {
        println!("{FALLBACK_USAGE}");
        return Ok(());
    }
    let (mut settings, locked) = match client::request(&Request::Settings)? {
        Response::Settings { settings, locked, .. } => (settings, locked),
        Response::Error { message } => return Err(hinted(message)),
        _ => return Err(unexpected()),
    };
    let names: std::collections::HashMap<String, String> = match client::request(&Request::Providers)? {
        Response::Providers { providers } => providers.into_iter().map(|p| (p.id, p.name)).chain([("free".to_string(), "free models".to_string())]).collect(),
        _ => Default::default(),
    };
    let provider_name = |id: &str| names.get(id).cloned().unwrap_or_else(|| printable(id));
    let Some(agent) = args.first() else {
        if settings.fallbacks.values().all(|f| f.steps.is_empty() && f.new_sessions.is_none()) {
            println!("No fallbacks are set. {}", FALLBACK_USAGE.lines().next().unwrap_or_default());
        }
        for id in settings.fallbacks.keys() {
            print!("{}", show_fallback(&settings, id, &provider_name));
        }
        return Ok(());
    };
    let agent = fallback_agent(agent)?;
    let rest = &args[1..];
    if rest.is_empty() {
        print!("{}", show_fallback(&settings, &agent, &provider_name));
        return Ok(());
    }
    anyhow::ensure!(
        !locked.iter().any(|p| p == "fallbacks" || *p == format!("fallbacks.{agent}") || p.starts_with(&format!("fallbacks.{agent}."))),
        "{}'s fallbacks are set by your organization",
        agent_name(&agent)
    );
    if rest == ["off"] {
        settings.fallbacks.remove(&agent);
    } else {
        let mut f = Fallback { extra: settings.fallbacks.get(&agent).map(|f| f.extra.clone()).unwrap_or_default(), ..Default::default() };
        let mut words = rest.iter();
        while let Some(w) = words.next() {
            match w.as_str() {
                "--outages" => f.on_outage = true,
                "--new-sessions" => {
                    let to = words.next().ok_or_else(|| anyhow::anyhow!("--new-sessions needs an agent: --new-sessions codex[:<model>]"))?;
                    let (id, model) = to.split_once(':').map_or((to.as_str(), None), |(a, m)| (a, Some(m.to_string())));
                    let id = fallback_agent(id)?;
                    anyhow::ensure!(id != agent, "--new-sessions needs a different agent from this one");
                    f.new_sessions = Some(AgentSwitch { agent: id, model, ..Default::default() });
                }
                step => {
                    // Models have colons of their own (qwen3:4b); provider ids don't.
                    let (provider, model) =
                        step.split_once(':').filter(|(p, m)| !p.is_empty() && !m.is_empty()).ok_or_else(|| anyhow::anyhow!("{} isn't <provider>:<model>\n\n{FALLBACK_USAGE}", printable(step)))?;
                    anyhow::ensure!(names.contains_key(provider), "there's no provider called {}. `dino login` connects one.", printable(provider));
                    anyhow::ensure!(settings.policies.allows_fallback(provider), "agents aren't allowed to fall back to {} (Settings → Agents → Limits)", provider_name(provider));
                    f.steps.push(FallbackStep { provider: provider.into(), model: model.into(), ..Default::default() });
                }
            }
        }
        settings.fallbacks.insert(agent.clone(), f);
    }
    match client::request(&Request::SetSettings { settings: settings.clone() })? {
        Response::Ok => {}
        Response::Error { message } => return Err(hinted(message)),
        _ => return Err(unexpected()),
    }
    print!("{}", show_fallback(&settings, &agent, &provider_name));
    Ok(())
}

/// One agent's fallbacks, and whether it's at its limit now.
fn show_fallback(settings: &dino_core::settings::Settings, agent: &str, provider_name: &dyn Fn(&str) -> String) -> String {
    let f = settings.fallbacks.get(agent).cloned().unwrap_or_default();
    let steps = if f.steps.is_empty() {
        "nothing (the agent gets the limit error)".to_string()
    } else {
        f.steps.iter().enumerate().map(|(i, s)| format!("{}. {} · {}", i + 1, provider_name(&s.provider), printable(&s.model))).collect::<Vec<_>>().join("  ")
    };
    let mut rows = vec![("When it hits a limit", steps), ("Also when it's down", if f.on_outage { "yes".into() } else { "no".into() })];
    if let Some(n) = &f.new_sessions {
        let model = n.model.as_deref().map(|m| format!(" · {}", printable(m))).unwrap_or_default();
        rows.push(("New sessions at its limit", format!("{}{model}", agent_name(&n.agent))));
    }
    if let Ok(Response::State { limits, .. }) = client::request(&Request::State)
        && let Some(l) = limits.iter().find(|l| l.agent_id == agent)
    {
        let back = l.resets_at.map(|t| format!(", back in {}", duration(t.saturating_sub(out::now())))).unwrap_or_default();
        rows.push(("Now", format!("at its limit ({}{back})", printable(&l.name))));
    }
    format!("{}\n{}", out::paint(&agent_name(agent), out::Paint::Bold), out::fields(&rows))
}

/// The Claude subscription token (`claude setup-token`), for the Claude Code dino starts where it
/// isn't signed in. `set` reads the token from stdin, so it never sits on a command line.
fn cmd_claude_token(action: &str, arg: Option<&str>, rest: &[String]) -> anyhow::Result<()> {
    // Another of your Claude accounts, for when the one Claude Code signed in with is at its limit.
    if matches!(action, "add-account" | "remove-account" | "rename-account" | "use-account") {
        return cmd_claude_account(action, arg, rest);
    }
    if !matches!(action, "status" | "create" | "set" | "remove") {
        println!(
            "usage: dino claude-token [status|create|set|remove|add-account [--browser]|rename-account <n> <name>|use-account <n>|remove-account <n>]\n\n\
             A Claude subscription token lets Claude Code use your Claude plan on SSH hosts, and on this Mac\n\
             when Claude Code isn't signed in here (Settings → Agents). No other agent gets it.\n\n\
             \x20 create              run `claude setup-token` in a dino shell and keep the token it prints\n\
             \x20 set                 read a token from stdin\n\
             \x20 remove              forget the token\n\
             \x20 add-account         add another of your Claude accounts: sign in to it in your browser (or\n\
             \x20                     pipe in a token claude setup-token printed); when one account hits its\n\
             \x20                     limit, Claude Code switches to the next until it resets\n\
             \x20 rename-account <n> <name>\n\
             \x20                     call account <n> <name> (no name: back to \"Account <n>\")\n\
             \x20 use-account <n>     send Claude Code's calls to account <n> first, from each session's\n\
             \x20                     next turn (1: the account Claude Code signed in with)\n\
             \x20 remove-account <n>  forget account <n>"
        );
        return Ok(());
    }
    let value = if action == "set" {
        let mut t = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut t)?;
        Some(t.trim().to_string())
    } else {
        None
    };
    let t = match client::request(&Request::ClaudeToken { action: action.into(), value })? {
        Response::ClaudeToken { token } => token,
        Response::Error { message } => return Err(hinted(message)),
        _ => return Err(unexpected()),
    };
    let when = |s: u64| match s.saturating_sub(out::now()) / 86_400 {
        0 => "today".to_string(),
        1 => "tomorrow".into(),
        days => format!("in {days} days"),
    };
    let mut rows = vec![(
        "Token",
        match (&t.masked, t.expires) {
            (Some(m), Some(e)) => format!("{} (runs out {})", printable(m), when(e)),
            (Some(m), None) => printable(m),
            _ => "none: `dino claude-token create` makes one".into(),
        },
    )];
    if let Some(s) = t.signed_in {
        rows.push(("Claude Code here", if s { "signed in".into() } else { "not signed in: sessions here use the token".into() }));
    }
    if let Some(id) = t.creating {
        rows.push(("Creating", format!("in session {}: finish signing in in your browser", printable(&id))));
    }
    if let Some(e) = t.error {
        rows.push(("Error", printable(&e)));
    }
    // Your Claude accounts, each by name with what it's doing; what that means, once, after.
    let accounts = match client::request(&Request::ClaudeAccounts { action: "status".into(), value: None, account: None, order: vec![] }) {
        Ok(Response::ClaudeAccounts { accounts }) if accounts.accounts.len() > 1 => accounts.accounts,
        _ => vec![],
    };
    let names: Vec<String> = accounts.iter().map(|a| account_row_name(a, "your Claude Code login")).collect();
    for (a, name) in accounts.iter().zip(&names) {
        rows.push((name.as_str(), account_state(a)));
    }
    print!("{}", out::fields(&rows));
    if let Some(a) = accounts.iter().find(|a| a.chosen && a.number != 1) {
        println!("\nClaude Code's calls go to {} first, as you chose. When it hits its limit, the accounts after it", printable(&a.label()));
        println!("answer, then the ones before it, until its limit resets.");
    } else if !accounts.is_empty() {
        println!("\nWhen an account hits its limit, Claude Code switches to the next one until the limit resets.");
    }
    Ok(())
}

/// An account as `dino claude-token` and `dino codex-accounts` list it: "Work (2)",
/// "you@example.com (your Claude Code login)", "Account 3"; account 1 is the agent's `own` login.
fn account_row_name(a: &dino_core::ipc::AccountInfo, own: &str) -> String {
    let name = a.name.as_deref().map(printable);
    match (a.number, name) {
        (1, Some(n)) => format!("{n} ({own})"),
        (1, None) => format!("{}{}", own[..1].to_uppercase(), &own[1..]),
        (n, Some(name)) => format!("{name} ({n})"),
        (n, None) => format!("Account {n}"),
    }
}

/// What an account is doing now, and what dino knows of its use: "answering now, 27% of its week
/// used, resets Fri 14:00", "at its limit until today 14:00", "use not known yet"; "chosen, …" for
/// the one the user chose to answer first. The app's `ClaudeAccountInfo.state` says the same.
fn account_state(a: &dino_core::ipc::ClaudeAccountInfo) -> String {
    let when = automations::when;
    let again = a.retry_at.map(|t| format!(", tried again {}", when(t))).unwrap_or_default();
    let mut said: Vec<String> = vec![];
    if a.chosen && a.number != 1 {
        said.push("chosen".into());
    }
    if a.answering {
        said.push("answering now".into());
    }
    let limit = |of: &str, at: Option<u64>| format!("at {of} limit{}", at.map(|t| format!(" until {}", when(t))).unwrap_or_default());
    // What it can't do now, which says it all; or else how much of it is used.
    if a.signed_out {
        said.push("signed out: sign in to it again (`dino codex-accounts add`)".into());
    } else if let Some(t) = &a.trouble {
        said.push(format!("didn't answer ({}){again}", printable(t)));
    } else if a.turned_off {
        said.push(format!("turned off{again}"));
    } else if a.spent {
        said.push(if a.resets_at.is_some() { limit("its", a.resets_at) } else { format!("at its limit{again}") });
    } else {
        // At the limit of one model alone, it still answers the others.
        if let Some(m) = &a.model_limit {
            said.push(limit(&format!("{}'s", printable(m)), a.retry_at.or(a.resets_at)));
        }
        said.push(account_use(a));
    }
    said.join(", ")
}

/// How much of its week an account has used and when that resets, as last reported, or that dino
/// doesn't know: "91% of its week used as of 2d ago, resets Fri 14:00", "use not known since its
/// week reset 3d ago", "use not known yet".
fn account_use(a: &dino_core::ipc::ClaudeAccountInfo) -> String {
    // Never a weekday, which could be last week's or the next.
    let ago = |t: u64| format!(" {}", out::ago(out::now().saturating_sub(t)));
    let Some((w, holds)) = a.week(out::now()) else { return "use not known yet".into() };
    let span = match w.hours().unwrap_or_default() {
        168 => "week".to_string(),
        h if h % 24 == 0 => format!("{} days", h / 24),
        h => format!("{h} hours"),
    };
    if !holds {
        return format!("use not known since its {span} reset{}", w.resets_at.map(ago).unwrap_or_default());
    }
    let as_of = w.as_of.map(|t| format!(" as of{}", ago(t))).unwrap_or_default();
    let resets = w.resets_at.map(|t| format!(", resets {}", automations::when(t))).unwrap_or_default();
    format!("{:.0}% of its {span} used{as_of}{resets}", w.utilization * 100.0)
}

/// `dino claude-token add-account` (token on stdin), `rename-account`, `use-account` and
/// `remove-account <n>`: your other Claude accounts, which dinod keeps in its key store as
/// `CLAUDE_ACCOUNT_<n>`, never synced or shown.
fn cmd_claude_account(action: &str, arg: Option<&str>, rest: &[String]) -> anyhow::Result<()> {
    // At a terminal, nothing piped in: sign in in the browser.
    if action == "add-account" && (arg == Some("--browser") || (arg.is_none() && std::io::IsTerminal::is_terminal(&std::io::stdin()))) {
        return add_claude_account_in_browser();
    }
    if action == "add-account" && arg.is_some_and(|a| a != "--paste") {
        anyhow::bail!("usage: dino claude-token add-account [--browser | --paste < token]");
    }
    let ask = |action: &str, value: Option<String>, account: Option<u32>| match client::request(&Request::ClaudeAccounts { action: action.into(), value, account, order: vec![] })? {
        Response::ClaudeAccounts { accounts } => Ok(accounts),
        Response::Error { message } => Err(hinted(message)),
        _ => Err(unexpected()),
    };
    if action == "add-account" {
        let mut t = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut t)?;
        let info = ask("add", Some(t), None)?;
        if let Some(n) = info.added {
            println!("{} added. When an account hits its limit, Claude Code switches to the next one until the limit resets.", added_name(&info, n));
            println!("{}", name_hint(n));
        }
        return Ok(());
    }
    let usage = match action {
        "rename-account" => "usage: dino claude-token rename-account <n> <name>",
        "use-account" => "usage: dino claude-token use-account <n>",
        _ => "usage: dino claude-token remove-account <n>",
    };
    let n: u32 = arg.and_then(|a| a.parse().ok()).ok_or_else(|| anyhow::anyhow!(usage))?;
    change_account(ask, "Claude Code", action.trim_end_matches("-account"), n, rest)
}

/// Rename (`rest`: the name), use first or remove account `n` of `agent`'s, as `ask` asks dinod.
fn change_account(ask: impl Fn(&str, Option<String>, Option<u32>) -> anyhow::Result<dino_core::ipc::AccountsInfo>, agent: &str, action: &str, n: u32, rest: &[String]) -> anyhow::Result<()> {
    // As the user knows it, before it changes.
    let before = ask("status", None, None)?.accounts.into_iter().find(|a| a.number == n).map(|a| a.label()).unwrap_or_else(|| format!("Account {n}"));
    if action == "rename" {
        let name = rest.join(" ");
        let info = ask("rename", Some(name), Some(n))?;
        let after = info.accounts.iter().find(|a| a.number == n).map(|a| a.label()).unwrap_or_else(|| format!("Account {n}"));
        println!("{} is now called {}.", printable(&before), printable(&after));
    } else if action == "use" {
        ask("use", None, Some(n))?;
        if n == 1 {
            println!("{agent}'s calls go to {} again, from each session's next turn.", printable(&before));
        } else {
            println!("{agent}'s calls go to {} from each session's next turn. The first answer there can't use", printable(&before));
            println!("the prompt cache, so it's slower and uses more of {}'s limit.", printable(&before));
        }
    } else {
        ask("remove", None, Some(n))?;
        println!("{} removed.", printable(&before));
    }
    Ok(())
}

/// `dino codex-accounts`: Codex's ChatGPT accounts. Account 1 is the login Codex has itself; `add`
/// signs in to another with Codex's own sign-in, in the browser, and dinod keeps it in a Codex
/// home of its own. When the account answering hits its limit, Codex's calls go on with the next.
fn cmd_codex_accounts(action: &str, arg: Option<&str>, rest: &[String]) -> anyhow::Result<()> {
    let ask = |action: &str, value: Option<String>, account: Option<u32>| match client::request(&Request::Accounts { provider: "codex".into(), action: action.into(), value, account, order: vec![] })?
    {
        Response::Accounts { accounts, .. } => Ok(accounts),
        Response::Error { message } => Err(hinted(message)),
        _ => Err(unexpected()),
    };
    match action {
        "list" | "status" => {
            let accounts = ask("status", None, None)?.accounts;
            let names: Vec<String> = accounts.iter().map(|a| account_row_name(a, "your Codex login")).collect();
            let rows: Vec<(&str, String)> = accounts.iter().zip(&names).map(|(a, name)| (name.as_str(), account_state(a))).collect();
            print!("{}", out::fields(&rows));
            if accounts.len() == 1 {
                println!(
                    "
`dino codex-accounts add` signs in to another ChatGPT account, for Codex to switch to when this one hits its limit."
                );
            } else if let Some(a) = accounts.iter().find(|a| a.chosen && a.number != 1) {
                println!(
                    "
Codex's calls go to {} first, as you chose. When it hits its limit, the accounts after it",
                    printable(&a.label())
                );
                println!("answer, then the ones before it, until its limit resets.");
            } else {
                println!(
                    "
When an account hits its limit, Codex switches to the next one until the limit resets."
                );
            }
            Ok(())
        }
        "add" => add_codex_account(&ask),
        // To try switching without a real limit, in a dinod started with DINO_TEST_LIMITS=1.
        "spend" => {
            let n: u32 = arg.and_then(|a| a.parse().ok()).ok_or_else(|| anyhow::anyhow!("usage: dino codex-accounts spend <n> [minutes]"))?;
            let minutes = rest.first().cloned().unwrap_or_else(|| "5".into());
            ask("spend", Some(minutes.clone()), Some(n))?;
            println!("Account {n} is treated as spent for {minutes} minutes: Codex's calls signed as it are refused as at its limit, and go on with the next account.");
            Ok(())
        }
        "rename" | "use" | "remove" => {
            let n: u32 = arg.and_then(|a| a.parse().ok()).ok_or_else(|| anyhow::anyhow!("usage: dino codex-accounts {action} <n>{}", if action == "rename" { " <name>" } else { "" }))?;
            change_account(ask, "Codex", action, n, rest)
        }
        _ => {
            println!(
                "usage: dino codex-accounts [add|rename <n> <name>|use <n>|remove <n>]\n\n\
                 Codex's ChatGPT accounts: account 1 is the one Codex signed in with. When the one answering hits\n\
                 its limit, Codex's calls go on with the next until its limit resets.\n\n\
                 \x20 add                 sign in to another ChatGPT account, in your browser\n\
                 \x20 rename <n> <name>   call account <n> <name> (no name: back to its email)\n\
                 \x20 use <n>             send Codex's calls to account <n> first, from each session's next turn\n\
                 \x20 remove <n>          forget account <n>"
            );
            Ok(())
        }
    }
}

/// `dino codex-accounts add`: dinod has Codex start its sign-in; the page opens in the browser (and
/// is printed, for another browser signed in to the account to add), and the account is added once
/// Codex has signed in. Ctrl-C stops the sign-in too.
fn add_codex_account(ask: &impl Fn(&str, Option<String>, Option<u32>) -> anyhow::Result<dino_core::ipc::AccountsInfo>) -> anyhow::Result<()> {
    static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    extern "C" fn stop(_: libc::c_int) {
        STOP.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let started = ask("login", None, None)?.login.ok_or_else(unexpected)?;
    unsafe {
        libc::signal(libc::SIGINT, stop as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
    let mut opened = false;
    loop {
        if STOP.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = ask("login_cancel", None, None);
            println!();
            anyhow::bail!("Cancelled.");
        }
        let info = ask("status", None, None)?;
        let Some(l) = info.login.clone().filter(|l| l.id == started.id) else { anyhow::bail!("Another sign-in took this one's place.") };
        match l.stage.as_str() {
            "browser" if !opened => {
                if let Some(url) = &l.url {
                    opened = true;
                    println!("Opening your browser to sign in to ChatGPT. Sign in with the account you want to add.");
                    println!("Signed in to another one there? Open this in a private window instead:\n\n{}\n", printable(url));
                    open_url(url);
                }
            }
            "added" => {
                let n = l.account.unwrap_or_default();
                let name = info.accounts.iter().find(|a| a.number == n).map_or_else(|| format!("Account {n}"), |a| a.label());
                if l.again {
                    println!("Signed in to {} again, in its place in the list.", printable(&name));
                } else {
                    println!("{} added. When an account hits its limit, Codex switches to the next one until the limit resets.", printable(&name));
                }
                return Ok(());
            }
            "failed" => anyhow::bail!("{}", printable(l.error.as_deref().unwrap_or("The sign-in failed."))),
            "cancelled" => anyhow::bail!("The sign-in was cancelled."),
            _ => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

/// The account `info` just added, as the user will know it: "Account 3" until they name it.
fn added_name(info: &dino_core::ipc::ClaudeAccountsInfo, n: u32) -> String {
    printable(&info.accounts.iter().find(|a| a.number == n).map_or_else(|| format!("Account {n}"), |a| a.label()))
}

/// How to name account `n`: Anthropic tells dino nothing of whose an added account is.
fn name_hint(n: u32) -> String {
    format!("Name it so you know which it is: dino claude-token rename-account {n} \"Work\"")
}

/// `dino claude-token add-account` at a terminal: dinod runs Claude Code's own `claude setup-token`,
/// the browser opens on claude.ai, and the account is added once the user signs in there. Where
/// the browser can't open (SSH) or is signed in to another account, the link is printed, and the
/// code claude.ai shows at the end is pasted here.
fn add_claude_account_in_browser() -> anyhow::Result<()> {
    static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    extern "C" fn stop(_: libc::c_int) {
        STOP.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let ask = |action: &str, value: Option<String>| match client::request(&Request::ClaudeAccounts { action: action.into(), value, account: None, order: vec![] })? {
        Response::ClaudeAccounts { accounts } => Ok(accounts),
        Response::Error { message } => Err(hinted(message)),
        _ => Err(unexpected()),
    };
    let started = ask("login", None)?.login.ok_or_else(unexpected)?;
    // Ctrl-C stops the sign-in too, not only this command.
    unsafe {
        libc::signal(libc::SIGINT, stop as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
    println!("Opening your browser on claude.ai. Sign in with the Claude account you want to add.");
    // A pasted code, read off the terminal while dinod waits.
    let (tx, codes) = std::sync::mpsc::channel::<String>();
    let mut shown_url = None;
    loop {
        if STOP.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = ask("login_cancel", None);
            println!();
            anyhow::bail!("Cancelled.");
        }
        if let Ok(code) = codes.try_recv()
            && !code.trim().is_empty()
            && let Err(e) = ask("login_code", Some(code))
        {
            eprint!("{e}\nCode: ");
        }
        let info = ask("status", None)?;
        let Some(l) = info.login.clone().filter(|l| l.id == started.id) else { anyhow::bail!("Another sign-in took this one's place.") };
        match l.stage.as_str() {
            "browser" if l.url.is_some() && shown_url != l.url => {
                let first = shown_url.is_none();
                shown_url = l.url.clone();
                println!(
                    "\nBrowser didn't open, or it's signed in to a different account? Open this link in a browser\n\
                     signed in to the account you want (a private window works), then paste the code it shows:\n\n{}\n",
                    printable(l.url.as_deref().unwrap_or_default())
                );
                print!("Code: ");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                if first {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        for line in std::io::stdin().lines().map_while(Result::ok) {
                            if tx.send(line).is_err() {
                                break;
                            }
                        }
                    });
                }
            }
            "checking" if shown_url.is_some() => {
                shown_url = None;
                println!("\nSigned in. Checking the account…");
            }
            "added" => {
                let n = l.account.unwrap_or_default();
                if let Some(note) = &l.error {
                    println!("{}", printable(note));
                }
                let row = info.accounts.iter().find(|a| a.number == n);
                let used = row.filter(|a| a.week(out::now()).is_some_and(|(_, holds)| holds)).map(|a| format!(" ({})", account_use(a))).unwrap_or_default();
                println!("{} added{used}. When an account hits its limit, Claude Code switches to the next one until the limit resets.", added_name(&info, n));
                println!("{}", name_hint(n));
                return Ok(());
            }
            "failed" => anyhow::bail!("{}", printable(l.error.as_deref().unwrap_or("The sign-in failed."))),
            "cancelled" => anyhow::bail!("The sign-in was cancelled."),
            _ => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

const RM_HELP: &str = "usage: dino rm [--force] <id>

Delete a session: its agent stops and the session leaves dino. If dino made a worktree for it, the
worktree is removed too, and so is its branch unless the branch has unmerged commits (pushed or
not). A shell's folder and your own checkouts are never removed. The agent's conversation is kept:
`dino found --all` lists it.

  -f, --force   delete even if the worktree has uncommitted changes (they are lost)";

const FORK_HELP: &str = "usage: dino fork [--no-worktree] [--name <name>] <id> [-- <prompt>]
Start a new session on a copy of session <id>'s conversation, made by its agent (Claude Code or
Codex), with the same mode, model and account. The original session doesn't change. The new
session gets its own git worktree unless you pass --no-worktree. Words after -- are its first prompt.";

/// `dino fork [--no-worktree] [--name <name>] <id> [-- <prompt>]`: a new session on a copy of session
/// `id`'s conversation, by the agent's own fork, in a new worktree unless told otherwise.
fn cmd_fork(args: &[String]) -> anyhow::Result<()> {
    let (opts, prompt) = match args.iter().position(|a| a == "--") {
        Some(i) => (&args[..i], Some(args[i + 1..].join(" ")).filter(|p| !p.trim().is_empty())),
        None => (args, None),
    };
    let (mut id, mut name, mut worktree) = (None, None, true);
    let mut it = opts.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{FORK_HELP}");
                return Ok(());
            }
            "--no-worktree" => worktree = false,
            "--name" => name = Some(it.next().ok_or_else(|| anyhow::anyhow!("--name takes a name\n{FORK_HELP}"))?.clone()),
            other if other.starts_with('-') => anyhow::bail!("unknown option {}\n{FORK_HELP}", printable(other)),
            other if id.is_none() => id = Some(other.to_string()),
            _ => anyhow::bail!("{FORK_HELP}"),
        }
    }
    let id = id.ok_or_else(|| anyhow::anyhow!("{FORK_HELP}\n`dino ls` lists the sessions."))?;
    let new = created(client::request(&Request::Fork { id: id.clone(), name, worktree, prompt })?)?;
    if out::tty() {
        let place = if worktree { " in a new worktree" } else { "" };
        println!("Forked session {} as session {new}{place}. `dino attach {new}` opens it here.", printable(&id));
    } else {
        println!("{new}");
    }
    Ok(())
}

/// `dino rm [--force] <id>`: delete a session, and the worktree dino made for it.
fn cmd_rm(args: &[String]) -> anyhow::Result<()> {
    let force = args.iter().any(|a| a == "-f" || a == "--force");
    let mut ids = args.iter().filter(|a| !matches!(a.as_str(), "-f" | "--force"));
    let id = match ids.next() {
        Some(a) if matches!(a.as_str(), "-h" | "--help") => {
            println!("{RM_HELP}");
            return Ok(());
        }
        Some(a) if a.starts_with('-') => anyhow::bail!("dino rm doesn't take `{}`\n`dino rm --help` lists its options.", printable(a)),
        Some(a) => a.clone(),
        None => anyhow::bail!("usage: dino rm [--force] <id>\n`dino ls` lists the sessions."),
    };
    if let Some(a) = ids.next() {
        anyhow::bail!("dino rm takes one session, not `{}` too\n`dino rm --help` lists its options.", printable(a));
    }
    let deletion = |dry_run| match client::request(&Request::Delete { id: id.clone(), dry_run })? {
        Response::Deletion { deletion } => Ok(deletion),
        Response::Error { message } => Err(hinted(message)),
        _ => Err(unexpected()),
    };
    let shown = printable(&id);
    if !force {
        let plan = deletion(true)?;
        if let (true, Some(path)) = (plan.uncommitted > 0, &plan.worktree) {
            anyhow::bail!(
                "session {shown}'s worktree {} has {}. Deleting it would lose them.\n`dino rm --force {shown}` deletes it anyway.",
                printable(path),
                count(plan.uncommitted, "uncommitted change")
            );
        }
    }
    let done = deletion(false)?;
    let mut said = match &done.worktree {
        Some(path) => format!("Deleted session {shown} and its worktree {}.", printable(path)),
        None => format!("Deleted session {shown}."),
    };
    if let (true, Some(branch)) = (done.keeps_branch, &done.branch) {
        let unpushed = if done.unpushed > 0 { format!(", with {}", count(done.unpushed, "unpushed commit")) } else { String::new() };
        said += &format!(" Kept its branch {}{unpushed}, because it isn't merged.", printable(branch));
    }
    if let Some(other) = &done.kept_for {
        said += &format!(" Kept its worktree, because {} is using it.", printable(other));
    }
    say(&said);
    Ok(())
}

/// `n thing` or `n things`.
fn count(n: u32, thing: &str) -> String {
    format!("{n} {thing}{}", if n == 1 { "" } else { "s" })
}

const FOUND_HELP: &str = "usage: dino found [--all] [--json]

List agent sessions dino didn't start: running in other terminals, recent ones on this
Mac, and Claude Code on the web. `dino continue <id>` continues one in dino.

  --all    list every recent session, not only the newest 25
  --json   print a JSON array, one object per session

When piped, it prints one tab-separated line per session, with no header: where it was found
(running, recent or cloud), its full id, agent, title, folder, status and when it last changed.";

/// Agent sessions outside dino that it can continue: running elsewhere, recent, cloud.
fn cmd_found(args: &[String]) -> anyhow::Result<()> {
    use dino_core::found::Source;
    let all = args.iter().any(|a| a == "--all");
    let json = args.iter().any(|a| a == "--json");
    if let Some(a) = args.iter().find(|a| !matches!(a.as_str(), "--all" | "--json")) {
        if matches!(a.as_str(), "-h" | "--help") {
            println!("{FOUND_HELP}");
            return Ok(());
        }
        anyhow::bail!("dino found doesn't take `{}`\n`dino found --help` lists its options.", printable(a));
    }
    // Through dinod, so its own sessions aren't listed as "elsewhere".
    // The whole history: piped or `--all`, every conversation is listed.
    let every = Request::Found { cloud: true, running_only: false, limit: None, query: None, hidden: false, said: false };
    let Response::Found { sessions, .. } = client::request(&every)? else { return Err(unexpected()) };
    if json {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
        return Ok(());
    }
    let now = out::now();
    let shown = |f: &dino_core::found::FoundSession| f.session_id.get(..8).unwrap_or(&f.session_id).to_string();
    if !out::tty() {
        for f in &sessions {
            let source = match f.source {
                Source::Running => "running",
                Source::Recent => "recent",
                Source::Cloud => "cloud",
            };
            let when = if f.updated_at > 0 { out::iso(f.updated_at) } else { String::new() };
            // One whose conversation dino can't tell says so where its state goes.
            let status = if f.unsure.is_some() { "unsure" } else { f.status.as_deref().unwrap_or("") };
            let fields = [source, &f.session_id, &f.agent, &f.title, f.cwd.as_deref().unwrap_or(""), status, &when];
            println!("{}", fields.map(printable).join("\t"));
        }
        return Ok(());
    }
    // The rest are in the app's session browser, and `dino continue` finds them all.
    const NEWEST: usize = 25;
    let mut first = true;
    let mut section = |heading: &str| {
        if !first {
            println!();
        }
        first = false;
        println!("{}", out::paint(heading, Paint::Bold));
    };
    let row = |f: &dino_core::found::FoundSession| {
        vec![Cell::new(printable(&shown(f))), Cell::new(printable(&f.agent)), Cell::new(printable(&f.title)), Cell::new(printable(&out::short_path(f.cwd.as_deref().unwrap_or(""))))]
    };
    let running: Vec<_> = sessions.iter().filter(|f| f.source == Source::Running).collect();
    if !running.is_empty() {
        section("Running in other terminals");
        // Which terminal, when dino can tell for any of them.
        let any_place = running.iter().any(|f| f.terminal.is_some());
        let mut cols = vec![Column::keep("ID"), Column::keep("AGENT"), Column::end("TITLE", 16), Column::path("FOLDER", 12), Column::keep("STATUS")];
        if any_place {
            cols.push(Column::end("TERMINAL", 8));
        }
        let rows: Vec<_> = running
            .iter()
            .map(|f| {
                let state = match f.status.as_deref() {
                    Some("busy") => SessionStatus::Working,
                    Some("needs") => SessionStatus::NeedsYou,
                    _ => SessionStatus::Idle,
                };
                let mut r = row(f);
                // Which conversation it's on, and so what it's doing, dino can't tell.
                if f.unsure.is_some() {
                    r[2] = Cell::new("can't tell which conversation").paint(Paint::Dim);
                    r.push(Cell::new("unsure").paint(Paint::Dim));
                } else {
                    r.push(Cell::status(state));
                }
                if any_place {
                    r.push(Cell::new(printable(f.terminal.as_deref().unwrap_or_default())).paint(Paint::Dim));
                }
                r
            })
            .collect();
        print!("{}", out::table(&cols, &rows, true));
        let mut said = vec![];
        for f in running.iter().filter(|f| f.unsure.is_some()) {
            let why = f.unsure.as_ref().map(|u| u.why.as_str()).unwrap_or_default();
            let line = format!("{} in {}: {}", printable(&f.agent), printable(&out::short_path(f.cwd.as_deref().unwrap_or(""))), printable(why));
            if !said.contains(&line) {
                println!("{}", out::paint(&line, Paint::Dim));
                said.push(line);
            }
        }
    }
    let recent: Vec<_> = sessions.iter().filter(|f| f.source == Source::Recent).collect();
    if !recent.is_empty() {
        section("Recent");
        let more = if all { 0 } else { recent.len().saturating_sub(NEWEST) };
        let cols = [Column::keep("ID"), Column::keep("AGENT"), Column::end("TITLE", 16), Column::path("FOLDER", 12), Column::keep("UPDATED")];
        let rows: Vec<_> = recent
            .iter()
            .take(recent.len() - more)
            .map(|f| {
                let mut r = row(f);
                r.push(Cell::new(out::ago(now.saturating_sub(f.updated_at))).paint(Paint::Dim));
                r
            })
            .collect();
        print!("{}", out::table(&cols, &rows, true));
        if more > 0 {
            println!("{}", out::paint(&format!("… and {more} older: dino found --all"), Paint::Dim));
        }
    }
    let cloud: Vec<_> = sessions.iter().filter(|f| f.source == Source::Cloud).collect();
    if !cloud.is_empty() {
        section("Claude Code on the web");
        for f in cloud {
            // Not a session yet: the app's session browser lists the web's to pick from.
            let what = if f.session_id.is_empty() {
                "To continue a web session, open the dino app and choose File → Continue a Session… (⇧⌘K)".into()
            } else {
                format!("{}  {}", printable(&shown(f)), printable(&f.title))
            };
            println!("{what}");
        }
    }
    if first {
        println!("No agent sessions outside dino on this Mac.");
    } else {
        println!("\n{}", out::paint("`dino continue <id>` continues one in dino.", Paint::Dim));
    }
    Ok(())
}

/// Connect a hosted provider in the browser (OpenRouter's sign-in, or Sign in with ChatGPT; no key
/// to paste), then wait until dinod has what it gave.
fn cmd_login(provider: Option<&str>) -> anyhow::Result<()> {
    let Some(provider) = provider else {
        println!(
            "usage: dino login openrouter|chatgpt\n\n  openrouter  connect OpenRouter in your browser; dino stores the key and never shows it\n  chatgpt     sign in with ChatGPT, so agents in dino can use your ChatGPT plan (up to the weekly\n              cap you set for dino in ChatGPT → Settings → Usage)"
        );
        return Ok(());
    };
    if let Response::Providers { providers } = client::request(&Request::Providers)?
        && let Some(p) = providers.iter().find(|p| p.id == provider && p.connected)
    {
        println!("{} is already connected (dino logout {provider} disconnects it).", p.name);
        return Ok(());
    }
    let Response::Connect { url } = client::request(&Request::ConnectProvider { provider: provider.into() })? else { return Err(unexpected()) };
    println!("Opening your browser to connect {provider}. If it doesn't open, go to:\n\n  {url}\n");
    open_url(&url);
    let until = Instant::now() + std::time::Duration::from_secs(10 * 60);
    while Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let Response::Providers { providers } = client::request(&Request::Providers)? else { continue };
        let Some(p) = providers.into_iter().find(|p| p.id == provider) else { continue };
        if p.connected {
            match p.account.and_then(|a| a.label) {
                Some(label) if provider == "chatgpt" => println!("Signed in with ChatGPT. {label}."),
                _ => println!("Connected {}.", p.name),
            }
            return Ok(());
        }
        if let Some(e) = p.error {
            anyhow::bail!("{e}");
        }
    }
    anyhow::bail!("timed out waiting for you to finish in the browser")
}

/// The provider id of coding plan `name` (`zai` or `plan-zai`), if it is one.
fn plan_id(name: &str) -> Option<String> {
    let id = if name.starts_with(dino_core::plans::PREFIX) { name.to_string() } else { format!("{}{name}", dino_core::plans::PREFIX) };
    dino_core::plans::preset(&id).map(|_| id)
}

/// Connect a coding plan with its key, read from stdin so it's never on a command line; the
/// generic entry takes `--base <url>` too.
fn cmd_login_plan(args: &[String]) -> anyhow::Result<()> {
    let id = plan_id(&args[0]).ok_or_else(unexpected)?;
    let base = match &args[1..] {
        [flag, url] if flag == "--base" => Some(url.clone()),
        [] => None,
        _ => anyhow::bail!("usage: dino login {} [--base <url>] < key", args[0]),
    };
    let preset = dino_core::plans::preset(&id).ok_or_else(unexpected)?;
    anyhow::ensure!(base.is_some() || preset.id != dino_core::plans::OTHER, "`other` needs a base URL: dino login other --base <url> < key");
    if out::tty() {
        eprintln!("Paste {}'s API key, then press Return and Ctrl-D:", preset.name);
    }
    let mut key = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut key)?;
    done(client::request(&Request::ConnectPlan { plan: id, key, base })?)?;
    say(&format!("Connected {}. dino keeps its key on this Mac and never shows it.", preset.name));
    Ok(())
}

/// The session `prefix` names: an exact id, else the only one it starts.
fn continue_target(sessions: &[dino_core::found::FoundSession], prefix: &str) -> Result<usize, String> {
    if prefix.is_empty() {
        return Err("a session ID prefix cannot be empty\n`dino found` lists the ones dino can continue.".into());
    }
    if let Some(index) = sessions.iter().position(|f| f.session_id == prefix) {
        return Ok(index);
    }

    let matches: Vec<_> = sessions.iter().enumerate().filter(|(_, f)| !f.session_id.is_empty() && f.session_id.starts_with(prefix)).collect();
    match matches.as_slice() {
        [] => Err(format!("no session found starting with {}\n`dino found` lists the ones dino can continue.", printable(prefix))),
        [(index, _)] => Ok(*index),
        _ => {
            let details = matches
                .iter()
                .map(|(_, f)| {
                    let mut location = f.cwd.as_deref().map(out::short_path).unwrap_or_else(|| "unknown folder".into());
                    if let Some(terminal) = &f.terminal {
                        location.push_str(&format!(" ({terminal})"));
                    }
                    format!("  {} | {} | {} | {}", printable(&f.session_id), printable(&f.agent), printable(&f.title), printable(&location))
                })
                .collect::<Vec<_>>()
                .join("\n");
            Err(format!("{} matches several sessions; use a longer ID prefix:\n{details}", printable(prefix)))
        }
    }
}

/// Continue a session dino didn't start (see `dino found`).
fn cmd_continue(prefix: &str) -> anyhow::Result<()> {
    // Hidden ones too: hiding only keeps a session out of the lists.
    let mut sessions = vec![];
    for hidden in [false, true] {
        let every = Request::Found { cloud: false, running_only: false, limit: None, query: None, hidden, said: false };
        let Response::Found { sessions: found, .. } = client::request(&every)? else { return Err(unexpected()) };
        sessions.extend(found);
    }
    let index = continue_target(&sessions, prefix).map_err(anyhow::Error::msg)?;
    let session = sessions.remove(index);
    let (title, running) = (printable(&session.title), session.pid.is_some());
    let id = created(client::request(&Request::Adopt { session, cwd: None })?)?;
    if out::tty() {
        let then = if running { ", once its turn there is over" } else { "" };
        println!("Continuing “{title}” as session {id}{then}. `dino attach {id}` opens it here.");
    } else {
        println!("{id}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    include!("../../../scripts/test_home.rs");

    use super::*;

    fn found_session(id: &str, agent: &str, title: &str, cwd: &str) -> dino_core::found::FoundSession {
        dino_core::found::FoundSession {
            source: dino_core::found::Source::Recent,
            agent: agent.into(),
            session_id: id.into(),
            title: title.into(),
            cwd: Some(cwd.into()),
            updated_at: 0,
            pid: None,
            status: None,
            terminal: None,
            args: Vec::new(),
            url: None,
            unsure: None,
        }
    }

    /// What an account's line says: only what dino knows. Never "ready".
    #[test]
    fn an_account_says_what_is_known_of_it() {
        let now = out::now();
        let when = automations::when;
        let state = |json: serde_json::Value| {
            let mut a = serde_json::json!({ "number": 2, "answering": false, "spent": false });
            a.as_object_mut().unwrap().extend(json.as_object().unwrap().clone());
            account_state(&serde_json::from_value(a).unwrap())
        };
        let week = |used: f32, resets: u64| serde_json::json!([{ "name": "5h", "utilization": 0.9, "resets_at": now - 60 }, { "name": "7d", "utilization": used, "resets_at": resets }]);
        let (back, past, seen) = (now + 7200, now - 2 * 86400, now - 7200);
        assert_eq!(state(serde_json::json!({ "windows": week(0.91, back) })), format!("91% of its week used, resets {}", when(back)));
        let old = serde_json::json!({ "windows": [{ "name": "7d", "utilization": 0.91, "resets_at": back, "as_of": seen }] });
        assert_eq!(state(old), format!("91% of its week used as of 2h ago, resets {}", when(back)));
        assert_eq!(state(serde_json::json!({ "windows": week(1.0, past) })), "use not known since its week reset 2d ago");
        assert_eq!(state(serde_json::json!({})), "use not known yet");
        assert_eq!(state(serde_json::json!({ "spent": true, "resets_at": back, "windows": week(1.0, back) })), format!("at its limit until {}", when(back)));
        let full = serde_json::json!({ "answering": true, "spent": true, "resets_at": back, "windows": week(0.4, back + 86400) });
        assert_eq!(state(full), format!("answering now, at its limit until {}", when(back)), "its 5h window, not only 40% of its week");
        assert_eq!(state(serde_json::json!({ "spent": true, "retry_at": back })), format!("at its limit, tried again {}", when(back)));
        assert_eq!(state(serde_json::json!({ "spent": true, "turned_off": true, "retry_at": back })), format!("turned off, tried again {}", when(back)));
        assert_eq!(state(serde_json::json!({ "answering": true, "chosen": true, "windows": week(0.27, back) })), format!("chosen, answering now, 27% of its week used, resets {}", when(back)));
        assert_eq!(state(serde_json::json!({ "model_limit": "claude-fable-5-2", "retry_at": back })), format!("at claude-fable-5-2's limit until {}, use not known yet", when(back)));
        assert_eq!(state(serde_json::json!({ "windows": [{ "name": "30d", "utilization": 0.5, "resets_at": null }] })), "50% of its 30 days used");
    }

    #[test]
    fn continue_prefers_exact_ids_and_accepts_unique_prefixes() {
        let sessions = [found_session("session-1234", "claude", "Long", "/work/long"), found_session("session", "codex", "Exact", "/work/exact")];
        assert_eq!(continue_target(&sessions, "session"), Ok(1));
        assert_eq!(continue_target(&sessions, "session-1"), Ok(0));
        assert!(continue_target(&sessions, "zzzz").unwrap_err().starts_with("no session found starting with zzzz"));
    }

    #[test]
    fn continue_rejects_empty_and_ambiguous_prefixes_with_choices() {
        let mut first = found_session("deadbeef-one", "claude", "First task", "/workspace/one");
        first.terminal = Some("iTerm2".into());
        let second = found_session("deadbeef-two", "codex", "Second task", "/workspace/two");
        let sessions = [first, second];

        assert!(continue_target(&sessions, "").unwrap_err().contains("cannot be empty"));
        let error = continue_target(&sessions, "deadbeef").unwrap_err();
        for detail in ["deadbeef-one", "claude", "First task", "/workspace/one (iTerm2)", "deadbeef-two", "codex", "Second task", "/workspace/two"] {
            assert!(error.contains(detail), "missing {detail:?} in {error:?}");
        }
    }

    #[test]
    fn control_characters_are_not_printed() {
        assert_eq!(printable("fix \x1b]0;pwned\x07login\r\n\x7f\u{9b}2J done"), "fix ?]0;pwned?login????2J done");
        assert_eq!(printable("~/src/app · café ✓\t"), "~/src/app · café ✓?");
    }

    #[test]
    fn status_says_what_needs_saying() {
        assert_eq!(status_line(1, 0, 0), "1 agent, none working");
        assert_eq!(status_line(4, 0, 1), "4 agents: 1 working");
        assert_eq!(status_line(4, 1, 2), "4 agents: 1 needs you, 2 working");
        assert_eq!(status_line(3, 2, 0), "3 agents: 2 need you");
    }

    /// On Linux, plain `dino` opens dino-tui: the help says so, not that it opens an app.
    #[cfg(target_os = "linux")]
    #[test]
    fn on_linux_plain_dino_opens_dino_tui() {
        assert!(linux_intro().contains("  dino                open dino-tui, dino's terminal UI (inside a dino session") && !linux_intro().contains("open the dino app"));
        assert!(linux_usage().contains("open dino-tui, or start an agent") && linux_usage().contains("  dino tui [args...]"));
    }

    #[test]
    fn command_help_does_not_consume_agent_args_or_prompt_text() {
        let cli = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert!(command_help(&cli(&["stop", "--help"])).is_some());
        assert!(command_help(&cli(&["new", "--worktree", "-h"])).is_some());
        assert!(command_help(&cli(&["new", "codex", "--help"])).is_none());
        assert!(command_help(&cli(&["ai", "suggest", "--", "--help"])).is_none());
    }
}
