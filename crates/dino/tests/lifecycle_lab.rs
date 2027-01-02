//! The agent-session lifecycle, end to end, from the lifecycle lab: a dinod of its own, the real
//! Claude Code, and a stand-in for Anthropic's API that answers each turn the same way, for free.
//!
//! Each test says what the user should get. The ones dino gets wrong today are ignored with
//! `lifecycle-lab: <what goes wrong>` (`-- --ignored` runs them). They need tmux and Claude Code at
//! `LAB_CLAUDE`, and say so and pass without it: CI runs them, in parts. One, on your Mac:
//! `LAB_CLAUDE=$(command -v claude) cargo test -p dino --test lifecycle_lab -- <its name>`.
//!
//! The stand-in answers "pong <n>: <what was said>", n counting the user's turns in the
//! conversation it was sent: a turn that comes back as pong 3 went on from the two before it, on
//! the same conversation. "SLEEP <s>" asks for a Bash tool call of `sleep <s>`: a turn under way
//! with no request out. Nothing here touches the user's own dino or Claude: each test has its own
//! HOME, DINO_HOME, CLAUDE_CONFIG_DIR and tmux socket, under /tmp.

include!("../../../scripts/test_home.rs");

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dino_core::{ipc, procinfo};
use serde_json::{Value, json};

// ---- the stand-in for Anthropic's API ----

/// Answers `/v1/messages` as described at the top, each on a thread of its own.
fn fake_api() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = answer(conn);
            });
        }
    });
    port
}

/// An id no other answer has: with one for all, Claude Code takes two branches of a conversation
/// for one, and hides what's missing from it.
fn uid(kind: &str) -> String {
    static LAST: AtomicU64 = AtomicU64::new(0);
    format!("{kind}_01lab{}x{}", std::process::id(), LAST.fetch_add(1, Ordering::Relaxed))
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match b["type"].as_str() {
                Some("text") => b["text"].as_str().unwrap_or_default().to_string(),
                Some("tool_result") => "<<tool_result>>".into(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The turn is a tool's result; one with the user's words after it is theirs.
fn ends_on_a_result(text: &str) -> bool {
    text.trim_end().ends_with("<<tool_result>>")
}

fn answer(conn: TcpStream) -> std::io::Result<()> {
    let mut r = BufReader::new(conn.try_clone()?);
    let mut first = String::new();
    r.read_line(&mut first)?;
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        r.read_line(&mut h)?;
        if h == "\r\n" || h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    let mut w = conn;
    let path = first.split_whitespace().nth(1).unwrap_or_default().split('?').next().unwrap_or_default().to_string();
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if !path.ends_with("/v1/messages") {
        let b = if path.ends_with("count_tokens") { r#"{"input_tokens":100}"# } else { "{}" };
        return write!(w, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}", b.len());
    }
    let msgs = req["messages"].as_array().cloned().unwrap_or_default();
    let last = msgs.iter().rev().find(|m| m["role"] == "user").map(|m| text_of(&m["content"])).unwrap_or_default();
    let turns = msgs.iter().filter(|m| m["role"] == "user" && !ends_on_a_result(&text_of(&m["content"]))).count();
    // Titles and the like: no tools, a message or two.
    let side = req["tools"].is_null() && msgs.len() <= 2;
    let words = last.trim().lines().last().unwrap_or_default().chars().take(60).collect::<String>();
    // Told by dino to go on, in a conversation that asked for it: a long turn again.
    let long = last.trim_start().starts_with("From dino:") && msgs.iter().any(|m| text_of(&m["content"]).contains("LONG"));
    let last = if long { "SLEEP 40".to_string() } else { last };
    let sleep = last.split("SLEEP ").nth(1).and_then(|s| s.split_whitespace().next()).filter(|_| !side && !ends_on_a_result(&last));
    let usage = json!({"input_tokens": 100, "output_tokens": 10, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0});
    let model = req["model"].as_str().unwrap_or("claude-lab").to_string();
    let ask = json!({"questions": [{"question": "Which one?", "header": "Pick", "multiSelect": false, "options": [{"label": "Red", "description": "r"}, {"label": "Blue", "description": "b"}]}]});
    let calling = msgs.first().is_some_and(|m| text_of(&m["content"]).contains("KEEP CALLING"));
    let results = msgs.iter().filter(|m| ends_on_a_result(&text_of(&m["content"]))).count();
    let (block, stop) = match sleep {
        // What it's to suggest in its empty input.
        _ if last.contains("[SUGGESTION MODE") => (json!({"type": "text", "text": "run the tests again"}), "end_turn"),
        _ if !side && words.split(' ').next() == Some("ASK") => (json!({"type": "tool_use", "id": uid("toolu"), "name": "AskUserQuestion", "input": ask}), "tool_use"),
        _ if !side && words == "BACKGROUND AGENT" => (
            json!({"type": "tool_use", "id": uid("toolu"), "name": "Agent", "input": {"description": "lab agent", "prompt": "THINK 8", "subagent_type": "general-purpose", "run_in_background": true}}),
            "tool_use",
        ),
        // Subagents in the background: one always at its model, one on a long command.
        _ if !side && matches!(words.as_str(), "CALLING AGENT" | "SLEEPING AGENT") => {
            let prompt = if words == "CALLING AGENT" { "KEEP CALLING" } else { "SLEEP 45" };
            let input = json!({"description": words, "prompt": prompt, "subagent_type": "general-purpose", "run_in_background": true});
            (json!({"type": "tool_use", "id": uid("toolu"), "name": "Agent", "input": input}), "tool_use")
        }
        _ if calling && results < 25 => {
            std::thread::sleep(Duration::from_millis(1500));
            (json!({"type": "tool_use", "id": uid("toolu"), "name": "Bash", "input": {"command": "true", "description": "lab"}}), "tool_use")
        }
        _ if !side && matches!(words.as_str(), "BACKGROUND COMMAND" | "LONG COMMAND LINE") => (
            json!({"type": "tool_use", "id": uid("toolu"), "name": "Bash", "input": {"command": format!("sleep {}", if words.ends_with("COMMAND") { 8 } else { 40 }), "description": "lab", "run_in_background": true}}),
            "tool_use",
        ),
        Some(secs) => (json!({"type": "tool_use", "id": uid("toolu"), "name": "Bash", "input": {"command": format!("sleep {secs}"), "description": "lab sleep"}}), "tool_use"),
        None if ends_on_a_result(&last) => (json!({"type": "text", "text": "tool done"}), "end_turn"),
        None if side => (json!({"type": "text", "text": "lab conversation"}), "end_turn"),
        None => (json!({"type": "text", "text": format!("pong {turns}: {words}")}), "end_turn"),
    };
    if req["stream"] != true {
        let b = json!({"id": uid("msg"), "type": "message", "role": "assistant", "model": model, "content": [block], "stop_reason": stop, "stop_sequence": null, "usage": usage}).to_string();
        return write!(w, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}", b.len());
    }
    // Asked to, it says how much of the account's week is used: 42%, for another day.
    let week = if words.ends_with("SAY USE") {
        let day = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400;
        format!("anthropic-ratelimit-unified-7d-utilization: 0.42\r\nanthropic-ratelimit-unified-7d-reset: {day}\r\n")
    } else {
        String::new()
    };
    write!(w, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n{week}cache-control: no-cache\r\nconnection: close\r\n\r\n")?;
    let mut ev = |name: &str, data: Value| write!(w, "event: {name}\ndata: {data}\n\n").and_then(|_| w.flush());
    ev(
        "message_start",
        json!({"type": "message_start", "message": {"id": uid("msg"), "type": "message", "role": "assistant", "model": model, "content": [], "stop_reason": null, "stop_sequence": null, "usage": usage}}),
    )?;
    // Asked to think: its answer begun, and nothing more for a while. (A turn stopped with Esc
    // comes along with the next.)
    let asked = last.rsplit("[Request interrupted").next().unwrap_or_default();
    if let Some(secs) = asked.split("THINK ").nth(1).and_then(|s| s.split_whitespace().next()?.parse().ok()).filter(|_| !side) {
        std::thread::sleep(Duration::from_secs(secs));
    }
    let (start, delta) = if block["type"] == "tool_use" {
        (json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}), json!({"type": "input_json_delta", "partial_json": block["input"].to_string()}))
    } else {
        (json!({"type": "text", "text": ""}), json!({"type": "text_delta", "text": block["text"]}))
    };
    ev("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": start}))?;
    ev("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": delta}))?;
    ev("content_block_stop", json!({"type": "content_block_stop", "index": 0}))?;
    ev("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": 10}}))?;
    ev("message_stop", json!({"type": "message_stop"}))
}

// ---- the lab ----

/// Claude Code to run: `LAB_CLAUDE`.
fn claude_bin() -> Option<PathBuf> {
    std::env::var_os("LAB_CLAUDE").map(PathBuf::from)
}

fn tmux_bin() -> Option<PathBuf> {
    ["/opt/homebrew/bin/tmux", "/usr/local/bin/tmux", "/usr/bin/tmux"].iter().map(PathBuf::from).find(|p| p.exists())
}

struct Lab {
    /// The user's shell.
    shell: &'static str,
    dir: PathBuf,
    port: u16,
    dinod: Option<Child>,
}

thread_local! {
    /// The shell a test's lab runs in (see `in_both_shells`).
    static SHELL: std::cell::Cell<&'static str> = const { std::cell::Cell::new("/bin/zsh") };
}

/// Each test once in zsh and once in macOS's own bash (3.2), which differ in what they leave of, and
/// make of, what a killed program did to the terminal.
macro_rules! in_both_shells {
    ($($test:ident)*) => {
        mod zsh {
            $(#[test] fn $test() { super::SHELL.set("/bin/zsh"); super::$test(); })*
        }
        mod bash {
            $(#[test] fn $test() { super::SHELL.set("/bin/bash"); super::$test(); })*
        }
    };
}

in_both_shells! {
    a_claude_typed_in_a_shell_comes_back_there_on_its_conversation
    a_claude_typed_in_a_shell_is_an_agent_to_the_other_agents
    continuing_a_typed_claude_in_dino_keeps_its_conversation_running
    a_typed_claude_that_exits_can_be_resumed
    flags_a_wrapper_adds_dont_pile_up_across_restarts
    keep_as_terminal_doesnt_lose_the_claude_running_there
    one_conversation_runs_in_one_session_however_it_was_started
    a_typed_claude_comes_back_in_a_slow_shell
    a_typed_claude_with_its_own_config_folder_comes_back_on_its_conversation
    a_typed_claude_opened_elsewhere_meanwhile_comes_back_after
    continue_here_now_leaves_the_shell_it_ran_in_alone
    agents_killed_all_at_once_come_back_each_on_its_conversation
    an_agent_ended_on_purpose_stays_ended
    agents_ended_by_a_shutdown_wait_for_the_next_dinod
    a_claude_ended_to_go_on_here_doesnt_come_back_in_its_shell
    a_claude_without_hooks_says_when_it_asks
    text_for_an_agent_never_runs_in_its_shell
    a_message_never_answers_an_open_dialog
    a_shell_is_kept_when_its_agent_starts_again
    a_typed_agents_keys_are_never_saved
    a_question_stands_until_its_answered
    a_killed_agent_comes_back_in_a_shell_slow_to_its_prompt
    an_agent_on_its_way_back_comes_back_under_the_next_dinod
    killed_agents_that_were_at_work_go_on_with_it
    a_turn_cut_off_twice_is_gone_on_with_once
    only_a_turn_that_was_cut_off_is_gone_on_with
    a_claude_killed_while_its_model_answers_goes_on
    a_typed_agent_killed_outright_comes_back_like_any_other
    a_suspended_agent_isnt_started_a_second_time
    of_two_suspended_in_a_shell_neither_is_started_again
    a_message_to_an_agent_that_doesnt_come_back_is_dropped_and_said
    a_message_is_given_once_and_told_of_if_it_may_not_have_arrived
    a_command_that_ends_its_own_agent_runs_once
    a_message_on_its_way_in_as_dinod_hands_over_is_given_whole_or_not_at_all
    an_agent_that_keeps_dying_is_left_and_its_row_says_so
    a_run_on_a_conversation_dino_has_open_goes_to_its_session
    an_agent_at_rest_isnt_told_to_go_on_for_an_earlier_cut
    an_agent_never_comes_back_without_the_users_own_settings
    a_message_whose_agent_dies_before_its_return_isnt_lost
    an_old_long_conversation_comes_back_in_full
    a_message_goes_in_while_subagents_work
    a_draft_is_one_until_its_sent_or_deleted
    what_claude_suggests_in_its_input_is_no_draft
    a_message_waits_while_the_input_is_for_something_else
    what_an_agent_sends_another_is_a_message
    a_message_from_a_phone_arrives_by_itself
    a_slow_claude_is_given_a_message_once
}

impl Lab {
    /// A lab, or none (said) without `LAB_CLAUDE`: they're many Claudes at once, more than a Mac
    /// someone works on should run unasked. CI runs them (the `agents` job).
    fn if_installed(name: &str) -> Option<Self> {
        let Some(claude) = claude_bin() else {
            eprintln!("skipped: runs with LAB_CLAUDE=<path to claude>, as CI does");
            return None;
        };
        assert!(claude.exists() && tmux_bin().is_some(), "needs Claude Code at {} and tmux", claude.display());
        Some(Self::new(name))
    }

    fn new(name: &str) -> Self {
        // They run beside each other, mostly waiting: each in a folder no other has.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let shell = SHELL.get();
        let dir = PathBuf::from("/tmp").join(format!("dino-lifecycle-{name}-{}-{}-{}", shell.rsplit('/').next().unwrap(), std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home/Library", "home/.claude", "dino", "bin", "work/proj", "work/other", "tmux"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let dir = dir.canonicalize().unwrap();
        // Nothing started here registers with launchd.
        std::fs::write(dir.join("home/Library/LaunchAgents"), "").unwrap();
        std::fs::write(dir.join("home/.zshrc"), "").unwrap();
        // Not macOS's word, at each start, on zsh being the default now.
        std::fs::write(dir.join("home/.bash_profile"), "").unwrap();
        // No compiler cache: its server would outlive a dinod killed here.
        std::fs::write(dir.join("dino/settings.toml"), "[machine]\ncomputer_use = false\n[machine.build_cache]\nenabled = false\n").unwrap();
        std::os::unix::fs::symlink(claude_bin().expect("Claude Code"), dir.join("bin/claude")).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_dino"), dir.join("bin/dino")).unwrap();
        // Never the user's own Codex, which dinod asks for its models as it starts, and looks for in
        // Homebrew's folder when it isn't on the PATH.
        std::fs::write(dir.join("bin/codex"), "#!/bin/sh\necho \"$*\" >> \"$HOME/codex-stub.log\"\nexit 1\n").unwrap();
        std::fs::set_permissions(dir.join("bin/codex"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // Claude set up, signed in with a placeholder, trusting the project folders.
        let trusted = |p: &str| (dir.join(p).display().to_string(), json!({"hasTrustDialogAccepted": true, "hasCompletedProjectOnboarding": true}));
        let projects: serde_json::Map<String, Value> = [trusted("work/proj"), trusted("work/other"), trusted("home")].into_iter().collect();
        let config = json!({"hasCompletedOnboarding": true, "theme": "dark", "numStartups": 5, "autoUpdates": false, "bypassPermissionsModeAccepted": true, "lastOnboardingVersion": "2.1.357", "projects": projects});
        std::fs::write(dir.join("home/.claude/.claude.json"), config.to_string()).unwrap();
        std::fs::write(dir.join("home/.claude/settings.json"), r#"{"permissions": {"allow": ["Bash"]}, "skipDangerousModePermissionPrompt": true, "autoUpdates": false}"#).unwrap();
        let mut lab = Lab { shell, dir, port: fake_api(), dinod: None };
        lab.start();
        lab
    }

    /// What the user's shell reads as it starts.
    fn startup_file(&self, text: &str) {
        std::fs::write(self.dir.join(if self.shell.ends_with("zsh") { "home/.zshrc" } else { "home/.bash_profile" }), text).unwrap();
    }

    fn proj(&self) -> String {
        self.dir.join("work/proj").display().to_string()
    }

    fn env(&self, cmd: &mut Command) {
        let d = &self.dir;
        cmd.env_clear()
            .env("HOME", d.join("home"))
            .env("ZDOTDIR", d.join("home"))
            .env("HISTFILE", "/dev/null")
            .env("DINO_HOME", d.join("dino"))
            .env("CLAUDE_CONFIG_DIR", d.join("home/.claude"))
            .env("DINO_CLAUDE_ACCOUNT_STORE", "file")
            .env("DINO_ANTHROPIC_UPSTREAM", format!("http://127.0.0.1:{}", self.port))
            .env("ANTHROPIC_AUTH_TOKEN", "lab-not-a-key")
            // Nothing here reaches the real API, or anything else outside this Mac: a Claude that
            // goes past dino's proxy finds no way out.
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            // It goes by the flags it has stored, all the same (see `asks_in_full`).
            .env("CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF", "1")
            .env("DISABLE_AUTOUPDATER", "1")
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", d.join("bin").display()))
            .env("SHELL", self.shell)
            .env("TERM", "xterm-256color")
            .env("TMUX_TMPDIR", d.join("tmux"))
            .current_dir(d.join("home"))
            .stdin(Stdio::null());
    }

    fn dino(&self, args: &[&str]) -> std::process::Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dino"));
        self.env(&mut c);
        c.args(args).output().unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("dino").join(ipc::SOCKET_NAME)
    }

    fn start(&mut self) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dino"));
        self.env(&mut c);
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("dinod.log")).unwrap();
        c.arg("daemon").stdout(log.try_clone().unwrap()).stderr(log);
        self.dinod = Some(c.spawn().unwrap());
        wait(90, "dinod answering", || UnixStream::connect(self.socket()).is_ok().then_some(()));
    }

    /// `dino stop`: every session saved and stopped, for the next dinod to resume.
    fn stop(&mut self) {
        let out = self.dino(&["stop"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        if let Some(mut c) = self.dinod.take() {
            let _ = c.wait();
        }
    }

    /// dinod killed with SIGKILL; `everything`: what runs under it too, as at a reboot.
    fn crash(&mut self, everything: bool) {
        let mut c = self.dinod.take().expect("a dinod");
        let kids: Vec<procinfo::Proc> = if everything { descendants(c.id()).into_iter().filter_map(procinfo::process).collect() } else { vec![] };
        let _ = c.kill();
        let _ = c.wait();
        // Those that were under this lab's own dinod, still.
        for k in kids.iter().filter(|k| procinfo::alive(k.pid, k.started_us)) {
            // SAFETY: a process just seen to be the one it was.
            unsafe { libc::kill(k.pid as i32, libc::SIGKILL) };
        }
    }

    fn ask(&self, r: Value) -> Value {
        let mut s = UnixStream::connect(self.socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        ipc::write_json(&mut s, &r).unwrap();
        let (_, body) = ipc::read_frame(&mut s).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn sessions(&self) -> Vec<Value> {
        self.ask(json!({"type": "state"}))["sessions"].as_array().cloned().unwrap_or_default()
    }

    fn session(&self, id: &str) -> Value {
        self.sessions().into_iter().find(|s| s["id"] == id).unwrap_or(Value::Null)
    }

    fn new_session(&self, launcher: &str, args: &[&str]) -> String {
        let r = self.ask(json!({"type": "new", "launcher": launcher, "args": args, "cwd": self.proj(), "cols": 100, "rows": 30}));
        r["id"].as_str().unwrap_or_else(|| panic!("no session: {r}")).to_string()
    }

    /// Press `keys` in session `id`, as an attached terminal sends them, 0.4 s apart.
    fn keys(&self, id: &str, keys: &[&str]) {
        let mut s = UnixStream::connect(self.socket()).unwrap();
        ipc::write_json(&mut s, &json!({"type": "attach", "id": id, "cols": 100, "rows": 30, "wait": false})).unwrap();
        let _ = ipc::read_frame(&mut s).unwrap();
        for k in keys {
            ipc::write_frame(&mut s, ipc::DATA, k.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(400));
        }
    }

    /// `text` and Enter: to `id`'s agent, or typed at its shell's prompt.
    fn send(&self, id: &str, text: &str) {
        let s = self.session(id);
        let agent = s["agent_id"] != "shell" || !s["inside"].is_null();
        wait(20, "it taking what's typed", || {
            let r = if agent { json!({"type": "send_input", "id": id, "text": text, "submit": true}) } else { json!({"type": "send_keys", "id": id, "text": format!("{text}\r")}) };
            (self.ask(r)["type"] == "ok").then_some(())
        });
    }

    fn screen(&self, id: &str) -> String {
        let t = self.ask(json!({"type": "read_session", "id": id, "lines": 60}));
        t["text"].as_str().unwrap_or_default().rsplit("## Screen now").next().unwrap_or_default().to_string()
    }

    /// The last "pong <n>: <words>" on session `id`'s screen.
    fn pong(&self, id: &str) -> Option<(u32, String)> {
        let screen = self.screen(id);
        let at = screen.rfind("pong ")?;
        let (n, rest) = screen[at + 5..].split_once(": ")?;
        Some((n.parse().ok()?, rest.lines().next().unwrap_or_default().trim().to_string()))
    }

    /// Say `text` in session `id` once its agent's prompt is up; the turn number it was answered as.
    fn turn(&self, id: &str, text: &str) -> u32 {
        wait(60, "the agent's prompt", || self.screen(id).contains('❯').then_some(()));
        std::thread::sleep(Duration::from_secs(2));
        self.send(id, text);
        let answer = within(60, || self.pong(id).filter(|(_, w)| w.starts_with(text)).map(|(n, _)| n));
        answer.unwrap_or_else(|| panic!("no answer to {text:?}; its screen:\n{}", self.screen(id)))
    }

    /// Claude processes of this lab alive now: pid → (conversation, status), from Claude's own files.
    fn claudes(&self) -> Vec<(u32, String, String)> {
        let mut out = vec![];
        for e in std::fs::read_dir(self.dir.join("home/.claude/sessions")).into_iter().flatten().flatten() {
            let Some(v) = std::fs::read_to_string(e.path()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
            let pid = v["pid"].as_u64().unwrap_or(0) as u32;
            if self.ours(pid) {
                out.push((pid, v["sessionId"].as_str().unwrap_or_default().to_string(), v["status"].as_str().unwrap_or_default().to_string()));
            }
        }
        out
    }

    fn on(&self, conversation: &str) -> Vec<u32> {
        self.claudes().into_iter().filter(|c| c.1 == conversation).map(|c| c.0).collect()
    }

    fn tmux(&self, args: &[&str]) -> String {
        let mut c = Command::new(tmux_bin().expect("tmux"));
        // The lab's environment only: nothing of the test runner's (a token of its own) reaches it.
        self.env(&mut c);
        let out = c.arg("-S").arg(self.dir.join("tmux/lab.sock")).args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Claude in a terminal of its own outside dino (a tmux window), straight at the stand-in.
    fn outside(&self, name: &str, args: &[&str]) {
        let d = &self.dir;
        let cmd = format!(
            "env HOME={} CLAUDE_CONFIG_DIR={} HTTPS_PROXY=http://127.0.0.1:9 NO_PROXY=127.0.0.1,localhost ANTHROPIC_BASE_URL=http://127.0.0.1:{} ANTHROPIC_AUTH_TOKEN=lab-not-a-key CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF=1 {} {}",
            d.join("home").display(),
            d.join("home/.claude").display(),
            self.port,
            d.join("bin/claude").display(),
            args.join(" ")
        );
        let has = {
            let mut c = Command::new(tmux_bin().expect("tmux"));
            self.env(&mut c);
            c.arg("-S").arg(d.join("tmux/lab.sock")).args(["has-session", "-t", "lab"]).output().is_ok_and(|o| o.status.success())
        };
        let proj = self.proj();
        if has {
            self.tmux(&["new-window", "-t", "lab", "-n", name, "-c", &proj, &cmd]);
        } else {
            self.tmux(&["new-session", "-d", "-s", "lab", "-x", "120", "-y", "40", "-n", name, "-c", &proj, &cmd]);
        }
        wait(60, "Claude outside", || self.outside_screen(name).contains('❯').then_some(()));
        std::thread::sleep(Duration::from_secs(2));
    }

    fn outside_screen(&self, name: &str) -> String {
        self.tmux(&["capture-pane", "-p", "-t", &format!("lab:{name}")])
    }

    fn outside_say(&self, name: &str, text: &str) {
        self.tmux(&["send-keys", "-t", &format!("lab:{name}"), "-l", text]);
        std::thread::sleep(Duration::from_millis(300));
        self.tmux(&["send-keys", "-t", &format!("lab:{name}"), "Enter"]);
    }

    /// A shell session with `line` typed at its prompt (a Claude started by hand).
    /// A tool's headless run on `conversation`, for `secs`.
    fn headless_run(&self, conversation: &str, secs: u32) -> Child {
        let mut c = Command::new(self.dir.join("bin/claude"));
        self.env(&mut c);
        c.env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{}", self.port)).current_dir(self.proj());
        c.args(["-p", "--resume", conversation, &format!("SLEEP {secs}")]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    }

    /// Session `id`'s conversation and its Claude's pid, once it's idle on it.
    fn idle_on(&self, id: &str) -> (String, u32) {
        let idle = within(60, || {
            let c = self.session(id)["conversation"].as_str()?.to_string();
            self.claudes().into_iter().find(|x| x.1 == c && x.2 == "idle").map(|x| (c, x.0))
        });
        let log = || std::fs::read_to_string(self.dir.join("dinod.log")).unwrap_or_default();
        idle.unwrap_or_else(|| panic!("session {id}'s Claude isn't idle: {}\n{:?}\n{}\n{}", self.session(id), self.claudes(), self.screen(id), log()))
    }

    /// Continue Here Now on row `id`.
    fn continue_here(&self, id: &str) {
        let r = self.ask(json!({"type": "continue_here", "id": id}));
        assert_eq!(r["type"], "ok", "{r}");
    }

    /// End row `id`'s own agent, have `other` run its conversation, and Resume the row: it waits.
    fn waits_for<T>(&self, id: &str, other: impl FnOnce(&str) -> T) -> (String, T) {
        let (conversation, _) = self.idle_on(id);
        self.send(id, "/exit");
        wait(30, "it ended", || (self.session(id)["exited"] == true && self.on(&conversation).is_empty()).then_some(()));
        let other = other(&conversation);
        wait(30, "the other one on it", || (self.on(&conversation).len() == 1).then_some(()));
        let said = self.ask(json!({"type": "resume", "id": id}));
        assert!(said["message"].as_str().unwrap_or_default().contains("goes on here when that ends"), "{said}");
        assert_eq!(self.session(id)["running_elsewhere"]["then_here"], true);
        (conversation, other)
    }

    /// What the user said in conversation `c`, as Claude keeps it.
    fn prompts(&self, c: &str) -> Vec<String> {
        let dirs = std::fs::read_dir(self.dir.join("home/.claude/projects")).into_iter().flatten().flatten();
        let file = dirs.map(|d| d.path().join(format!("{c}.jsonl"))).find(|p| p.exists());
        let text = file.map(|p| std::fs::read_to_string(p).unwrap()).unwrap_or_default();
        let entries = text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v["type"] == "user");
        entries.map(|v| text_of(&v["message"]["content"])).filter(|t| !ends_on_a_result(t) && !t.starts_with('[')).collect()
    }

    /// How many times `c`'s agent was told to go on.
    fn told(&self, c: &str) -> usize {
        self.prompts(c).iter().filter(|p| p.trim_start().starts_with("From dino: this agent was killed")).count()
    }

    /// Claude Code asks, as it resumes an old, long conversation, whether to go on from a summary,
    /// where Anthropic turned that on: its flags for it. Before any Claude runs here: one that does
    /// saves its config as it had it, without them.
    fn asks_in_full(&self) {
        let config = self.dir.join("home/.claude/.claude.json");
        let mut v: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        let flags = json!({"tengu_amber_packet": true, "tengu_gleaming_fair_reuse": true, "tengu_sepia_moth": true});
        (v["cachedFeatureFlags"], v["cachedGrowthBookFeatures"]) = (flags.clone(), flags);
        std::fs::write(config, v.to_string()).unwrap();
    }

    /// Conversation `c` as it is after seven hours away, 250,000 tokens long, with the summary Claude
    /// Code writes of a long one in the background: from here on it asks, as it's resumed, whether to
    /// go on from that summary or in full, where that's on (see `asks_in_full`).
    fn long_ago(&self, c: &str) {
        let projects = std::fs::read_dir(self.dir.join("home/.claude/projects")).unwrap().flatten();
        let file = projects.map(|d| d.path().join(format!("{c}.jsonl"))).find(|p| p.exists()).unwrap();
        let mut rows: Vec<Value> = std::fs::read_to_string(&file).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let then = Command::new("/bin/date").args(["-u", "-v-7H", "+%FT%T.000Z"]).output().unwrap().stdout;
        let then = String::from_utf8(then).unwrap().trim().to_string();
        for r in rows.iter_mut() {
            if r["timestamp"].is_string() {
                r["timestamp"] = then.clone().into();
            }
            if r["message"]["usage"].is_object() {
                r["message"]["usage"]["cache_read_input_tokens"] = 250_000.into();
            }
        }
        std::fs::write(&file, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        let last = rows.iter().rfind(|r| r["type"] == "assistant").unwrap();
        let message = json!({"type": "user", "message": {"role": "user", "content": "THE SUMMARY"}, "isVisibleInTranscriptOnly": true, "isCompactSummary": true, "uuid": last["uuid"], "timestamp": last["timestamp"]});
        let summary = json!({"version": 7, "sessionId": c, "agentKey": "main", "model": last["message"]["model"], "cliVersion": last["version"], "createdAt": last["timestamp"], "precomputedAtUuid": last["uuid"], "preCompactTokens": 250_000, "readyDurationMs": 1000, "summaryText": "THE SUMMARY", "summaryMessages": [message], "preserveUuids": [last["uuid"]], "attempt": 1, "groupsPreserved": 1, "totalGroups": 2, "forkAssistantMessageCount": 1, "totalUsage": {"input_tokens": 1, "output_tokens": 1}});
        std::fs::create_dir_all(file.with_extension("")).unwrap();
        std::fs::write(file.with_extension("").join("precompact.json"), summary.to_string()).unwrap();
    }

    /// How many messages wait for `id`'s agent.
    fn queued(&self, id: &str) -> usize {
        self.session(id)["queued"].as_array().map_or(0, |q| q.len())
    }

    /// `id`'s agent on a long turn, for long enough that dino has seen it.
    fn long_turn(&self, id: &str, text: &str) -> (String, u32) {
        let own = self.idle_on(id);
        self.send(id, text);
        wait(30, "it on its turn", || self.claudes().iter().any(|c| c.0 == own.1 && c.2 == "busy").then_some(()));
        std::thread::sleep(Duration::from_secs(4));
        own
    }

    fn came_back(&self, id: &str) -> String {
        self.session(id)["came_back"].as_str().unwrap_or_default().to_string()
    }

    /// Where row `id` says its conversation runs besides.
    fn place(&self, id: &str) -> String {
        self.session(id)["running_elsewhere"]["place"].as_str().unwrap_or_default().to_string()
    }

    fn shell_with(&self, line: &str) -> String {
        let id = self.new_session("shell", &[]);
        wait(30, "the shell's prompt", || self.session(&id)["shell_cwd"].as_str().map(|_| ()));
        std::thread::sleep(Duration::from_secs(1));
        self.send(&id, line);
        wait(60, "the Claude typed there", || self.session(&id)["inside"]["pid"].as_u64().map(|_| ()));
        id
    }

    /// `dino mcp` as session `me`'s agent runs it: each call's text.
    fn mcp(&self, me: &str, calls: &[(&str, Value)]) -> Vec<String> {
        let mut input = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}}}).to_string() + "\n";
        for (i, (name, args)) in calls.iter().enumerate() {
            input += &(json!({"jsonrpc": "2.0", "id": i + 1, "method": "tools/call", "params": {"name": name, "arguments": args}}).to_string() + "\n");
        }
        let mut c = Command::new(env!("CARGO_BIN_EXE_dino"));
        self.env(&mut c);
        let mut child = c.arg("mcp").env("DINO_SESSION", me).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        let replies: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        (1..=calls.len())
            .map(|i| {
                let r = replies.iter().find(|r| r["id"] == i).cloned().unwrap_or(Value::Null);
                let texts = r["result"]["content"].as_array().map(|c| c.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join(" "));
                texts.unwrap_or_else(|| r["error"].to_string())
            })
            .collect()
    }
}

impl Lab {
    /// Process `pid` is one of this lab's, as it is now: its program is in the lab's folder, or that
    /// is its home. A number read a moment ago, or from a file of Claude's, may be any other process's
    /// by now, the user's own or another lab's among them; and one that only names the folder (a
    /// `tail` of its log) isn't.
    fn ours(&self, pid: u32) -> bool {
        in_lab(&self.dir, pid)
    }

    /// Signal `pid`, one of this lab's own: nothing, and a failure, when it isn't.
    fn signal(&self, pid: u32, sig: i32) {
        assert!(self.ours(pid), "{pid} isn't this lab's any more");
        // SAFETY: a process of this lab's, just seen to be.
        assert_eq!(unsafe { libc::kill(pid as i32, sig) }, 0, "{pid}");
    }
}

fn in_lab(dir: &std::path::Path, pid: u32) -> bool {
    let here = |path: &str| path.split('/').any(|w| dir.file_name().is_some_and(|d| d == w));
    procinfo::args_and_env(pid).is_some_and(|(args, env)| args.first().is_some_and(|a| here(a)) || env.iter().any(|e| e.strip_prefix("HOME=").is_some_and(here)))
}

impl Drop for Lab {
    fn drop(&mut self) {
        if UnixStream::connect(self.socket()).is_ok() {
            let _ = self.dino(&["stop"]);
        }
        if let Some(mut c) = self.dinod.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.tmux(&["kill-server"]);
        // Whatever runs from this lab's folder still: a Claude, a helper Codex leaves to itself.
        for pid in procinfo::processes().into_keys().filter(|p| self.ours(*p)) {
            // SAFETY: a process of this lab's, just seen to be.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn descendants(pid: u32) -> Vec<u32> {
    let out = Command::new("/bin/ps").args(["-axo", "pid=,ppid="]).output().unwrap();
    let pairs: Vec<(u32, u32)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.parse().ok()?, w.next()?.parse().ok()?))
        })
        .collect();
    let (mut all, mut todo) = (vec![], vec![pid]);
    while let Some(p) = todo.pop() {
        for &(c, parent) in &pairs {
            if parent == p {
                all.push(c);
                todo.push(c);
            }
        }
    }
    all
}

fn wait<T>(secs: u64, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn within<T>(secs: u64, f: impl FnMut() -> Option<T>) -> Option<T> {
    let until = Instant::now() + Duration::from_secs(secs);
    let mut f = f;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() > until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

// ---- what works today ----

/// An agent dino started comes back on its own conversation, as the only Claude on it, whichever
/// way dinod went away: `dino stop`, `dino restart` (the same process goes on), a crash, a reboot.
#[test]
fn an_agent_dino_started_comes_back_on_its_conversation() {
    let Some(mut lab) = Lab::if_installed("agent") else { return };
    let id = lab.new_session("claude", &[]);
    assert_eq!(lab.turn(&id, "one"), 1);
    let conversation = lab.session(&id)["conversation"].as_str().unwrap().to_string();

    lab.stop();
    lab.start();
    assert_eq!(lab.turn(&id, "after stop"), 2);

    let before = lab.on(&conversation);
    let said = String::from_utf8_lossy(&lab.dino(&["restart"]).stdout).into_owned();
    assert!(said.contains("kept running"), "{said}");
    assert_eq!(lab.on(&conversation), before, "the same Claude, still running");
    assert_eq!(lab.turn(&id, "after restart"), 3);

    lab.crash(false);
    lab.start();
    assert_eq!(lab.turn(&id, "after crash"), 4);

    lab.crash(true);
    lab.start();
    assert_eq!(lab.turn(&id, "after reboot"), 5);
    assert_eq!(lab.session(&id)["conversation"], conversation.as_str());
    assert_eq!(lab.on(&conversation).len(), 1);
}

/// A Claude typed into a dino shell comes back there, on its conversation, after dinod stops or
/// crashes.
fn a_claude_typed_in_a_shell_comes_back_there_on_its_conversation() {
    let Some(mut lab) = Lab::if_installed("typed") else { return };
    let sh = lab.shell_with("claude");
    assert_eq!(lab.turn(&sh, "one"), 1);
    let conversation = lab.session(&sh)["inside"]["session_id"].as_str().unwrap().to_string();
    lab.stop();
    lab.start();
    wait(60, "it typed again", || lab.session(&sh)["inside"]["pid"].as_u64());
    assert_eq!(lab.turn(&sh, "after stop"), 2);
    lab.crash(false);
    lab.start();
    wait(60, "it typed again", || lab.session(&sh)["inside"]["pid"].as_u64());
    assert_eq!(lab.turn(&sh, "after crash"), 3);
    assert_eq!(lab.session(&sh)["conversation"], conversation.as_str());
}

// ---- what goes wrong today ----

/// Claude typed into a dino shell is an agent like any other to the other agents:
/// listed as Claude, and it takes their messages, as dino's MCP tools give them.
fn a_claude_typed_in_a_shell_is_an_agent_to_the_other_agents() {
    let Some(lab) = Lab::if_installed("peers") else { return };
    let peer = lab.new_session("claude", &[]);
    let sh = lab.shell_with("claude");
    lab.turn(&sh, "one");
    lab.idle_on(&sh);
    let said = lab.mcp(&peer, &[("list_sessions", json!({})), ("send_message", json!({"session": sh, "text": "from a peer"}))]);
    let line = said[0].lines().find(|l| l.starts_with(&format!("id {sh} "))).unwrap_or_default().to_string();
    assert!(line.contains("(claude)"), "listed as an agent: {line}");
    assert!(said[1].starts_with("Sent to session"), "messaged: {}", said[1]);
    wait(60, "the message answered", || lab.pong(&sh).filter(|(_, w)| w.starts_with("from a peer")));
}

/// A session is found by the name the user gave it (the sidebar's), as by its own: "harbor".
#[test]
fn a_session_answers_to_the_name_the_user_gave_it() {
    let Some(lab) = Lab::if_installed("named") else { return };
    let peer = lab.new_session("claude", &[]);
    let other = lab.new_session("claude", &[]);
    lab.turn(&other, "one");
    assert_eq!(lab.ask(json!({"type": "rename", "id": other, "name": "harbor"}))["type"], "ok");
    let said = lab.mcp(&peer, &[("read_session", json!({"session": "harbor"}))]);
    assert!(!said[0].starts_with("no session"), "{}", said[0]);
}

/// Continue in dino, asked of the Claude typed in a dino shell (the one way to ask dino to make it
/// a session of its own): its conversation is still running afterwards, in dino.
fn continuing_a_typed_claude_in_dino_keeps_its_conversation_running() {
    let Some(lab) = Lab::if_installed("adopt-typed") else { return };
    let sh = lab.shell_with("claude --permission-mode bypassPermissions");
    lab.turn(&sh, "one");
    let s = lab.session(&sh);
    let conversation = s["inside"]["session_id"].as_str().unwrap().to_string();
    let r = lab.ask(json!({"type": "adopt", "session": s["inside"], "cwd": null}));
    assert_eq!(r["type"], "created", "{r}");
    let id = r["id"].as_str().unwrap().to_string();
    wait(30, "it here", || (lab.session(&id)["exited"] == false).then_some(()));
    assert_eq!(lab.idle_on(&id).0, conversation);
    assert_eq!(lab.turn(&id, "after the move"), 2);
    let shell = lab.session(&sh);
    assert_eq!((lab.on(&conversation).len(), &shell["exited"], &shell["inside"]), (1, &json!(false), &Value::Null), "{shell}");
}

/// A conversation dino knows (its session ended) that runs outside dino now is never started a
/// second time by dino: Resume says where it runs, or takes it over, and one Claude writes it.
#[test]
fn a_conversation_running_outside_is_never_started_twice() {
    let Some(lab) = Lab::if_installed("twice") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let conversation = lab.session(&id)["conversation"].as_str().unwrap().to_string();
    lab.send(&id, "/exit");
    wait(30, "it ended", || (lab.session(&id)["exited"] == true).then_some(()));
    lab.outside("out", &["--resume", &conversation]);
    lab.outside_say("out", "outside");
    wait(30, "the outside answer", || lab.outside_screen("out").contains("pong 2: outside").then_some(()));
    let _ = lab.ask(json!({"type": "resume", "id": id}));
    std::thread::sleep(Duration::from_secs(8));
    assert!(lab.on(&conversation).len() <= 1, "Claudes on {conversation}: {:?}", lab.claudes());
}

/// While dino has a conversation (its session ended, or running), a Claude on it in another
/// terminal is shown: in On this Mac, or on dino's own session.
#[test]
fn a_conversation_dino_knows_running_elsewhere_is_shown() {
    let Some(lab) = Lab::if_installed("elsewhere") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let conversation = lab.session(&id)["conversation"].as_str().unwrap().to_string();
    lab.send(&id, "/exit");
    wait(30, "it ended", || (lab.session(&id)["exited"] == true).then_some(()));
    lab.outside("out", &["--resume", &conversation]);
    std::thread::sleep(Duration::from_secs(5));
    let found = lab.ask(json!({"type": "found", "cloud": false, "running_only": true}));
    let listed = found["sessions"].as_array().into_iter().flatten().any(|f| f["session_id"] == conversation.as_str());
    let said = lab.session(&id);
    assert!(listed || said["running_elsewhere"].is_object(), "found: {found}\nsession: {said}");
}

/// Continue in dino on a Claude that's working in a terminal: its session is in dino at once,
/// saying where it runs, and has the conversation as soon as that turn is over; the terminal is
/// left at its shell, told where it went.
#[test]
fn a_busy_claude_outside_opens_in_dino_without_waiting_for_its_turn() {
    let Some(lab) = Lab::if_installed("busy-outside") else { return };
    lab.outside("busy", &[]);
    lab.outside_say("busy", "SLEEP 25");
    let f = wait(60, "it found busy", || {
        let found = lab.ask(json!({"type": "found", "cloud": false, "running_only": true}));
        found["sessions"].as_array().into_iter().flatten().find(|f| f["status"] == "busy").cloned()
    });
    let asked = Instant::now();
    let r = lab.ask(json!({"type": "adopt", "session": f, "cwd": null}));
    assert!(asked.elapsed() < Duration::from_secs(5) && r["type"] == "created", "{r} after {:?}", asked.elapsed());
    let id = r["id"].as_str().unwrap();
    let pid = f["pid"].as_u64().unwrap() as u32;
    std::thread::sleep(Duration::from_secs(6));
    assert!(lab.place(id).contains(&format!("(process {pid})")) && lab.claudes().len() == 1, "its turn goes on there: {}", lab.place(id));
    wait(60, "it here", || (lab.session(id)["exited"] == false).then_some(()));
    let (_, here) = lab.idle_on(id);
    assert!(here != pid && lab.claudes().len() == 1);
    assert_eq!(lab.turn(id, "here"), 2, "after the whole turn there");
}

/// A Claude typed in a shell that exits (/exit, or it crashed) leaves its conversation to come
/// back to, as one dino started does: Resume starts it there again, in the same shell.
fn a_typed_claude_that_exits_can_be_resumed() {
    let Some(lab) = Lab::if_installed("typed-exit") else { return };
    let sh = lab.shell_with("claude");
    lab.turn(&sh, "one");
    let conversation = lab.session(&sh)["inside"]["session_id"].as_str().unwrap().to_string();
    lab.send(&sh, "/exit");
    wait(30, "back at the prompt", || lab.session(&sh)["inside"].is_null().then_some(()));
    assert_eq!(lab.session(&sh)["conversation"], conversation.as_str(), "its conversation, kept");
    // What you have running there, and half typed, isn't touched, nor run.
    let ran = lab.dir.join("RAN");
    lab.send(&sh, "sleep 300 &");
    std::thread::sleep(Duration::from_secs(2));
    lab.keys(&sh, &[&format!("touch {} ", ran.display())]);
    let r = lab.ask(json!({"type": "resume", "id": sh}));
    assert_eq!(r["type"], "ok", "{r}");
    lab.idle_on(&sh);
    assert_eq!(lab.turn(&sh, "back"), 2);
    lab.send(&sh, "/exit");
    wait(30, "back at the prompt", || (lab.session(&sh)["inside"].is_null() && lab.claudes().is_empty()).then_some(()));
    std::thread::sleep(Duration::from_secs(2));
    lab.send(&sh, "jobs | grep -c sleep; kill %1");
    wait(20, "the job there still", || lab.screen(&sh).lines().any(|l| l.trim() == "1").then_some(()));
    assert!(!ran.exists());
}

/// How much of its week an account has used is still known after a reboot, with no call made since.
#[test]
fn an_accounts_use_is_still_known_after_a_reboot() {
    let Some(mut lab) = Lab::if_installed("use-known") else { return };
    let used = |lab: &Lab| lab.ask(json!({"type": "state"}))["quotas"][0]["windows"][0]["utilization"].as_f64().map(|u| (u * 100.0).round());
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "SAY USE");
    assert_eq!(used(&lab), Some(42.0));
    // Kept within seconds of being said.
    std::thread::sleep(Duration::from_secs(7));
    lab.crash(true);
    lab.start();
    assert_eq!(used(&lab), Some(42.0));
}

/// dinod crashing (and launchd starting it again) doesn't end a turn under way: the agent goes
/// on, as it does across `dino restart`.
#[test]
#[ignore = "lifecycle-lab: an agent's terminal ends with the dinod that owns it: a crash kills every agent mid-turn (the turn is lost; the next dinod resumes the conversation)"]
fn a_dinod_crash_doesnt_end_the_turn_under_way() {
    let mut lab = Lab::new("crash-turn");
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let conversation = lab.session(&id)["conversation"].as_str().unwrap().to_string();
    lab.send(&id, "SLEEP 20");
    wait(30, "it working", || (lab.session(&id)["activity"] == "working").then_some(()));
    let before = lab.on(&conversation);
    lab.crash(false);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(lab.on(&conversation), before, "the same Claude, still running");
    lab.start();
    wait(60, "the tool call finishing", || lab.screen(&id).contains("tool done").then_some(()));
}

/// A user's own `claude` (a function adding flags) typed again by dino after a restart runs as
/// the user typed it, through that function: the flags it adds aren't there once more each time.
fn flags_a_wrapper_adds_dont_pile_up_across_restarts() {
    let Some(mut lab) = Lab::if_installed("wrapper") else { return };
    let wrapper = format!("claude() {{ ANTHROPIC_BASE_URL=http://127.0.0.1:{} command claude --allowed-tools Read \"$@\"; }}\n", lab.port);
    lab.startup_file(&wrapper);
    let sh = lab.shell_with("claude");
    lab.turn(&sh, "one");
    for _ in 0..3 {
        lab.stop();
        lab.start();
        wait(60, "it typed again", || lab.session(&sh)["inside"]["pid"].as_u64());
    }
    let pid = lab.session(&sh)["inside"]["pid"].as_u64().unwrap();
    let out = Command::new("/bin/ps").args(["-o", "command=", "-p", &pid.to_string()]).output().unwrap();
    let line = String::from_utf8_lossy(&out.stdout).into_owned();
    // Those it ran with, and the function's own beside them.
    assert!(line.matches("--allowed-tools").count() <= 2, "{line}");
}

/// Keep as Terminal on a shell whose Claude runs keeps that Claude's conversation with the shell,
/// across dinod's restart too: only dino's following stops.
fn keep_as_terminal_doesnt_lose_the_claude_running_there() {
    let Some(mut lab) = Lab::if_installed("keep") else { return };
    let sh = lab.shell_with("claude");
    lab.turn(&sh, "one");
    let conversation = lab.session(&sh)["inside"]["session_id"].as_str().unwrap().to_string();
    assert_eq!(lab.ask(json!({"type": "keep_terminal", "id": sh, "on": true}))["type"], "ok");
    // Some time later, as a user's next restart would be: dinod has looked at the shell again.
    std::thread::sleep(Duration::from_secs(6));
    lab.stop();
    lab.start();
    // A plain shell, which has the conversation still, to go on with when asked.
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(lab.session(&sh)["conversation"], conversation.as_str());
    lab.ask(json!({"type": "keep_terminal", "id": sh, "on": false}));
    assert_eq!(lab.ask(json!({"type": "resume", "id": sh}))["type"], "ok");
    lab.idle_on(&sh);
    assert_eq!(lab.turn(&sh, "back"), 2);
}

/// One conversation runs in one session, however its Claude was started: a conversation dino's
/// session runs, typed again in a shell, is run by both as long as they run, and by one of them once
/// dinod starts them again.
fn one_conversation_runs_in_one_session_however_it_was_started() {
    let Some(mut lab) = Lab::if_installed("one") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let conversation = lab.session(&id)["conversation"].as_str().unwrap().to_string();
    let sh = lab.shell_with(&format!("claude --resume {conversation}"));
    lab.idle_on(&sh);
    lab.stop();
    lab.start();
    std::thread::sleep(Duration::from_secs(15));
    let after = lab.on(&conversation).len();
    assert_eq!(after, 1, "Claudes on {conversation} after dinod's restart");
}

/// A Claude typed in a shell comes back after dinod restarts however long the shell takes to
/// draw its prompt (a heavy .zshrc, or forty shells starting at once after an update).
fn a_typed_claude_comes_back_in_a_slow_shell() {
    let Some(mut lab) = Lab::if_installed("slow") else { return };
    let sh = lab.shell_with("claude");
    lab.turn(&sh, "one");
    let conversation = lab.session(&sh)["inside"]["session_id"].as_str().unwrap().to_string();
    lab.startup_file("sleep 25\n");
    lab.stop();
    lab.start();
    let back = within(70, || (lab.on(&conversation).len() == 1).then_some(()));
    assert!(back.is_some(), "a Claude on {conversation} again; the shell: {}", lab.session(&sh));
}

/// A Claude typed with a config folder of its own (`CLAUDE_CONFIG_DIR=… claude`, as a second
/// account is used) comes back after dinod restarts on its conversation, with what it had said.
fn a_typed_claude_with_its_own_config_folder_comes_back_on_its_conversation() {
    let Some(mut lab) = Lab::if_installed("alt-config") else { return };
    let alt = lab.dir.join("home/alt-claude");
    std::fs::create_dir_all(&alt).unwrap();
    for f in [".claude.json", "settings.json"] {
        std::fs::copy(lab.dir.join("home/.claude").join(f), alt.join(f)).unwrap();
    }
    let sh = lab.shell_with(&format!("CLAUDE_CONFIG_DIR={} claude", alt.display()));
    assert_eq!(lab.turn(&sh, "one"), 1);
    lab.stop();
    lab.start();
    wait(60, "it typed again", || lab.session(&sh)["inside"]["pid"].as_u64());
    assert_eq!(lab.turn(&sh, "after restart"), 2, "the conversation went on");
}

/// A headless run on a conversation (`claude -p --resume`, as a tool reopens one) is its runner
/// like any other: Resume shows it, waits for it, and goes on from what it said.
#[test]
fn a_headless_run_is_waited_for_and_gone_on_from() {
    let Some(lab) = Lab::if_installed("headless") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, mut headless) = lab.waits_for(&id, |c| lab.headless_run(c, 12));
    assert!(lab.place(&id).contains(&format!("without a terminal (process {})", headless.id())), "{}", lab.place(&id));
    while headless.try_wait().unwrap().is_none() {
        let on = lab.on(&conversation);
        assert!(on.len() <= 1, "Claudes on it: {on:?}");
        std::thread::sleep(Duration::from_millis(200));
    }
    wait(20, "it going on here", || (lab.session(&id)["exited"] == false).then_some(()));
    wait(30, "its Claude ready", || lab.claudes().iter().any(|c| c.1 == conversation && c.2 == "idle").then_some(()));
    assert!(lab.session(&id)["running_elsewhere"].is_null());
    assert_eq!(lab.turn(&id, "after it"), 3, "after both turns before");
}

/// So is one started through dino (`dino new claude -- -p --resume …`).
#[test]
fn a_headless_run_dino_starts_is_waited_for_too() {
    let Some(lab) = Lab::if_installed("dino-headless") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, run) = lab.waits_for(&id, |c| lab.new_session("claude", &["-p", "--resume", c, "SLEEP 15"]));
    assert!(lab.place(&id).starts_with(&format!("in dino session {run} ")), "{}", lab.place(&id));
    wait(60, "it back", || (lab.session(&id)["exited"] == false).then_some(()));
    assert_eq!(lab.idle_on(&id).0, conversation);
    assert_eq!(lab.turn(&id, "after the run"), 3);
}

/// dino never ends its own agent because another process is on the conversation: what that one said
/// since would be gone from it. Not mid-turn as a tool's run comes and goes, nor for words of yours
/// sent while a run is on, nor for a Claude you open in a terminal. The row says what else runs it.
#[test]
fn dinos_running_agent_is_never_ended_for_another() {
    let Some(lab) = Lab::if_installed("stays") else { return };
    // Mid-turn as a run starts, which ends after it.
    let a = lab.new_session("claude", &[]);
    lab.turn(&a, "one");
    let (conversation, pid) = lab.idle_on(&a);
    lab.send(&a, "SLEEP 10");
    wait(30, "it working", || (lab.session(&a)["activity"] == "working").then_some(()));
    let mut run = lab.headless_run(&conversation, 20);
    wait(15, "the run shown", || lab.place(&a).contains(&format!("(process {})", run.id())).then_some(()));
    assert_eq!(lab.session(&a)["running_elsewhere"]["then_here"], false);
    let _ = run.wait();
    // A draft, sent while another run is on.
    let b = lab.new_session("claude", &[]);
    lab.turn(&b, "one");
    let (other, second) = lab.idle_on(&b);
    lab.keys(&b, &["my ", "words"]);
    let mut run = lab.headless_run(&other, 15);
    wait(15, "the run shown", || lab.session(&b)["running_elsewhere"].is_object().then_some(()));
    lab.keys(&b, &["\r"]);
    wait(20, "the answer to them", || lab.pong(&b).filter(|(_, w)| w.starts_with("my words")));
    let _ = run.wait();
    // Then in a terminal, talked to there and left.
    lab.outside("out", &["--resume", &other]);
    lab.outside_say("out", "out there");
    std::thread::sleep(Duration::from_secs(8));
    lab.outside_say("out", "/exit");
    std::thread::sleep(Duration::from_secs(8));
    assert!(lab.on(&conversation) == [pid] && lab.on(&other) == [second], "the same agents: {:?}", lab.claudes());
    assert_eq!(lab.turn(&a, "after"), 3, "after its own long turn");
    assert_eq!(lab.turn(&b, "after"), 3, "after the words sent meanwhile");
    assert!(lab.session(&b)["running_elsewhere"].is_null());
}

/// A row whose conversation you have open in a terminal waits for it, across dinod's restart, and
/// goes on with it when yours ends.
#[test]
fn a_row_waits_for_the_claude_you_opened_on_its_conversation() {
    let Some(lab) = Lab::if_installed("yours") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, ()) = lab.waits_for(&id, |c| lab.outside("out", &["--resume", c]));
    let yours = lab.on(&conversation);
    let said = String::from_utf8_lossy(&lab.dino(&["restart"]).stdout).into_owned();
    assert!(said.contains("kept running"), "{said}");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!((lab.on(&conversation), &lab.session(&id)["running_elsewhere"]["then_here"]), (yours, &json!(true)));
    lab.outside_say("out", "/exit");
    wait(40, "it back here", || (lab.session(&id)["exited"] == false).then_some(()));
    assert_eq!(lab.idle_on(&id).0, conversation);
    assert_eq!(lab.turn(&id, "back here"), 2);
}

/// The same for one typed in a dino shell: opened elsewhere while dinod was stopped, it isn't
/// typed again beside that one; the row says where it runs, and it's back there after.
fn a_typed_claude_opened_elsewhere_meanwhile_comes_back_after() {
    let Some(mut lab) = Lab::if_installed("typed-elsewhere") else { return };
    let sh = lab.shell_with("claude");
    lab.turn(&sh, "one");
    let conversation = lab.session(&sh)["inside"]["session_id"].as_str().unwrap().to_string();
    lab.stop();
    lab.outside("out", &["--resume", &conversation]);
    lab.start();
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!(lab.on(&conversation).len(), 1, "{:?}", lab.claudes());
    assert_eq!(lab.session(&sh)["running_elsewhere"]["then_here"], true, "{}", lab.session(&sh));
    assert!(lab.place(&sh).starts_with("in tmux"), "{}", lab.place(&sh));
    // Saved as it was: another restart meanwhile loses nothing.
    lab.stop();
    lab.start();
    std::thread::sleep(Duration::from_secs(4));
    lab.outside_say("out", "/exit");
    wait(40, "it typed again", || lab.session(&sh)["inside"]["pid"].as_u64());
    wait(30, "its Claude ready", || lab.claudes().iter().any(|c| c.1 == conversation && c.2 == "idle").then_some(()));
    assert_eq!(lab.turn(&sh, "back"), 2);
}

/// `dino claude --resume <id>` goes on with that conversation: in its session when dino has one,
/// else in a new one that is that conversation's from its start.
#[test]
fn a_new_session_told_which_conversation_to_go_on_with_does() {
    let Some(lab) = Lab::if_installed("named") else { return };
    lab.outside("out", &[]);
    lab.outside_say("out", "one");
    wait(30, "the outside answer", || lab.outside_screen("out").contains("pong 1: one").then_some(()));
    let conversation = lab.claudes()[0].1.clone();
    let new = json!({"type": "new", "launcher": "claude", "args": ["--resume", conversation], "cwd": lab.proj(), "cols": 100, "rows": 30});
    let refused = lab.ask(new.clone());
    assert!(refused["message"].as_str().unwrap_or_default().contains("runs in tmux"), "running there still: {refused}");
    lab.outside_say("out", "/exit");
    wait(20, "it ended", || lab.claudes().is_empty().then_some(()));

    let id = lab.new_session("claude", &["--resume", &conversation]);
    assert_eq!(lab.turn(&id, "here"), 2);
    assert_eq!(lab.session(&id)["conversation"], conversation.as_str());
    assert_eq!(lab.ask(new)["id"], id.as_str(), "its session, not a second one");
    assert_eq!(lab.on(&conversation).len(), 1);
}

/// A headless run that hangs doesn't lock you out: Resume says where the conversation runs, a
/// message waits for it, and Continue Here Now ends the run and goes on here, mid-turn or not.
#[test]
fn a_hung_headless_run_doesnt_lock_you_out() {
    let Some(lab) = Lab::if_installed("hung") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, mut run) = lab.waits_for(&id, |c| lab.headless_run(c, 900));
    let said = lab.ask(json!({"type": "resume", "id": id}))["message"].as_str().unwrap_or_default().to_string();
    assert!(said.contains(&format!("without a terminal (process {})", run.id())) && said.contains("Continue Here Now"), "{said}");
    let queued = lab.ask(json!({"type": "user_message", "id": id, "text": "are you there", "from": "lab"}));
    assert_eq!(queued["type"], "queued", "{queued}");
    lab.continue_here(&id);
    wait(20, "the run stopped", || run.try_wait().unwrap());
    wait(60, "the message given to it here", || lab.pong(&id).filter(|(_, w)| w.starts_with("are you there")));
    assert_eq!(lab.on(&conversation).len(), 1);
    assert_eq!(lab.sessions().len(), 1);
}

/// dinod restarting while a run dino started has the conversation of a session: the session keeps
/// its name and its place, and goes on once the run has ended.
#[test]
fn a_one_shot_run_never_takes_a_sessions_place() {
    let Some(mut lab) = Lab::if_installed("one-shot") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    lab.ask(json!({"type": "rename", "id": id, "name": "cicd"}));
    let (conversation, _) = lab.waits_for(&id, |c| lab.new_session("claude", &["-p", "--resume", c, "SLEEP 60"]));
    let said = String::from_utf8_lossy(&lab.dino(&["restart"]).stdout).into_owned();
    assert!(said.contains("kept running"), "{said}");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!((lab.session(&id)["label"].as_str(), lab.on(&conversation).len()), (Some("cicd"), 1));
    lab.stop();
    lab.start();
    assert_eq!(lab.idle_on(&id).0, conversation);
    assert_eq!(lab.session(&id)["label"], "cicd");
}

/// Continue Here Now on a conversation you opened in one of dino's shells, with flags of its own:
/// it goes on in its row, and the shell is a shell still.
fn continue_here_now_leaves_the_shell_it_ran_in_alone() {
    let Some(lab) = Lab::if_installed("from-shell") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, sh) = lab.waits_for(&id, |c| lab.shell_with(&format!("claude --dangerously-skip-permissions --resume {c}")));
    lab.continue_here(&id);
    wait(30, "it here", || (lab.session(&id)["exited"] == false).then_some(()));
    assert_eq!(lab.idle_on(&id).0, conversation);
    assert_eq!(lab.turn(&id, "here"), 2);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!((&lab.session(&sh)["exited"], lab.on(&conversation).len()), (&json!(false), 1));
    lab.send(&sh, "echo still-$((6*7))");
    wait(10, "the shell answering", || lab.screen(&sh).contains("still-42").then_some(()));
}

/// A prompt given along with the conversation (`dino claude --resume <id> "…"`) reaches it when
/// its session is waiting for a run to end.
#[test]
fn a_prompt_for_a_waiting_session_is_kept_for_it() {
    let Some(lab) = Lab::if_installed("prompt") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, mut run) = lab.waits_for(&id, |c| lab.headless_run(c, 14));
    let new = lab.ask(json!({"type": "new", "launcher": "claude", "args": ["--resume", conversation, "check the build"], "cwd": lab.proj(), "cols": 100, "rows": 30}));
    assert_eq!(new["id"], id.as_str(), "{new}");
    let _ = run.wait();
    wait(60, "the prompt given to it", || lab.pong(&id).filter(|(_, w)| w.starts_with("check the build")));
}

// ---- agents that die with nobody asking them to ----

/// 2026-12-23, 16:34: a stray pkill sent SIGTERM to nearly every agent on the Mac at once. Each
/// comes back by itself, once, on its own conversation, saying what happened: those dino started
/// and those typed in its shells.
fn agents_killed_all_at_once_come_back_each_on_its_conversation() {
    let Some(lab) = Lab::if_installed("killed") else { return };
    let mut ids: Vec<String> = (0..3).map(|_| lab.new_session("claude", &[])).collect();
    ids.extend((0..2).map(|_| lab.shell_with("claude --permission-mode bypassPermissions")));
    for (n, id) in ids.iter().enumerate() {
        assert_eq!(lab.turn(id, &format!("I am {n}")), 1);
    }
    let before: Vec<(String, u32)> = ids.iter().map(|id| lab.idle_on(id)).collect();
    for (_, pid) in &before {
        lab.signal(*pid, libc::SIGTERM);
    }
    // Never two on one conversation while they come back.
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until {
        for (c, _) in &before {
            assert!(lab.on(c).len() <= 1, "{:?}", lab.claudes());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    for (n, (id, (conversation, pid))) in ids.iter().zip(&before).enumerate() {
        let (now, new) = lab.idle_on(id);
        assert_eq!(&now, conversation);
        assert_ne!(new, *pid);
        let said = wait(5, "its row to say so", || Some(lab.came_back(id)).filter(|s| !s.is_empty()));
        assert!(said.starts_with("was killed by signal 15 at ") && said.ends_with("; resumed"), "session {id}: {said:?}");
        assert_eq!(lab.turn(id, &format!("still {n}")), 2, "on what it had said");
    }
    assert_eq!(lab.claudes().len(), ids.len());
}

/// What the user or dino ends stays ended: /exit, ⌃C twice, a session closed or archived.
fn an_agent_ended_on_purpose_stays_ended() {
    let Some(lab) = Lab::if_installed("on-purpose") else { return };
    let ids: Vec<String> = (0..4).map(|_| lab.new_session("claude", &[])).collect();
    let sh = lab.shell_with("claude");
    // Killed, a run that answers one prompt has none to go on with: it stays, as failed.
    let run = lab.new_session("claude", &["-p", "SLEEP 60"]);
    lab.signal(wait(20, "the run", || lab.claudes().iter().find(|c| c.2 == "busy").map(|c| c.0)), libc::SIGTERM);
    for id in ids.iter().chain([&sh]) {
        lab.turn(id, "one");
    }
    lab.send(&ids[0], "/exit");
    lab.send(&sh, "/exit");
    lab.keys(&ids[1], &["\u{3}", "\u{3}"]);
    lab.ask(json!({"type": "archive", "id": ids[2]}));
    lab.ask(json!({"type": "kill", "id": ids[3]}));
    wait(20, "all ended", || lab.claudes().is_empty().then_some(()));
    std::thread::sleep(Duration::from_secs(8));
    assert!(lab.claudes().is_empty(), "{:?}", lab.claudes());
    assert_eq!((lab.session(&ids[0])["exited"].clone(), lab.session(&ids[1])["exited"].clone()), (json!(true), json!(true)));
    assert!(lab.session(&sh)["inside"].is_null());
    assert_eq!((lab.session(&run)["exited"].clone(), lab.session(&run)["exit_code"].clone()), (json!(true), json!(143)));
}

/// One that keeps being killed is left ended the fourth time within ten minutes, saying so, and
/// Resume still starts it.
#[test]
fn an_agent_that_keeps_dying_is_left_ended() {
    let Some(lab) = Lab::if_installed("cap") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let mut last = 0;
    for n in 1..=4 {
        let (_, pid) = wait(40, "it back", || Some(lab.idle_on(&id)).filter(|(_, pid)| *pid != last));
        last = pid;
        lab.signal(pid, libc::SIGKILL);
        wait(10, &format!("its end, time {n}"), || lab.claudes().iter().all(|c| c.0 != pid).then_some(()));
    }
    std::thread::sleep(Duration::from_secs(8));
    assert!(lab.claudes().is_empty(), "{:?}", lab.claudes());
    assert_eq!(lab.session(&id)["exited"], true);
    assert_eq!(lab.ask(json!({"type": "resume", "id": id}))["type"], "ok");
    lab.idle_on(&id);
    assert_eq!(lab.turn(&id, "back"), 2);
}

/// A terminal attached to an agent that's killed carries on with it: no "Enter resumes" to press.
#[test]
fn an_attached_terminal_carries_on_with_an_agent_that_was_killed() {
    let Some(lab) = Lab::if_installed("attached") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (dino, home) = (env!("CARGO_BIN_EXE_dino"), lab.dir.join("dino"));
    lab.tmux(&["new-session", "-d", "-s", "lab", "-x", "120", "-y", "40", "-n", "at", &format!("env DINO_HOME={} {dino} attach {id}; echo LEFT; sleep 60", home.display())]);
    wait(20, "it attached", || lab.outside_screen("at").contains("pong 1: one").then_some(()));
    let (_, pid) = lab.idle_on(&id);
    lab.signal(pid, libc::SIGTERM);
    wait(40, "it back", || Some(lab.idle_on(&id)).filter(|(_, new)| *new != pid));
    assert!(lab.session(&id)["came_back"].is_string());
    std::thread::sleep(Duration::from_secs(2));
    lab.outside_say("at", "typed there");
    let screen = wait(30, "its answer there", || Some(lab.outside_screen("at")).filter(|s| s.contains("pong 2: typed there")));
    assert!(lab.session(&id)["came_back"].is_null(), "said until the user types there");
    assert!(!screen.contains("Enter resumes") && !screen.contains("LEFT"), "{screen}");
}

/// A Mac shutting down (or logging out) ends the agents and dinod within moments: nothing is
/// started into that, and the next dinod brings every session back, none of them as ended.
fn agents_ended_by_a_shutdown_wait_for_the_next_dinod() {
    let Some(mut lab) = Lab::if_installed("shutdown") else { return };
    let ids = [lab.new_session("claude", &[]), lab.shell_with("claude")];
    for id in &ids {
        lab.turn(id, "one");
    }
    let before: Vec<(String, u32)> = ids.iter().map(|id| lab.idle_on(id)).collect();
    // Saved as they are.
    std::thread::sleep(Duration::from_secs(6));
    for (_, pid) in &before {
        lab.signal(*pid, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_millis(1500));
    assert!(lab.claudes().is_empty(), "none started again yet: {:?}", lab.claudes());
    let mut dinod = lab.dinod.take().unwrap();
    lab.signal(dinod.id(), libc::SIGTERM);
    let _ = dinod.wait();
    assert!(lab.claudes().is_empty(), "{:?}", lab.claudes());
    lab.start();
    for (id, (conversation, _)) in ids.iter().zip(&before) {
        assert_eq!(&lab.idle_on(id).0, conversation);
        assert_eq!(lab.turn(id, "after"), 2);
        assert_eq!(lab.on(conversation).len(), 1);
    }
}

/// The same day, after it: a tool reopened a killed agent's conversation headless before anyone
/// did. dino, about to bring the agent back, finds it running there, waits, and goes on after.
#[test]
fn a_killed_agent_whose_conversation_a_tool_reopened_comes_back_after_it() {
    let Some(lab) = Lab::if_installed("reopened") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, pid) = lab.idle_on(&id);
    lab.signal(pid, libc::SIGTERM);
    wait(10, "its end", || lab.on(&conversation).is_empty().then_some(()));
    let mut c = Command::new(lab.dir.join("bin/claude"));
    lab.env(&mut c);
    c.env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{}", lab.port)).current_dir(lab.proj());
    let mut tool = c.args(["-p", "--resume", &conversation, "SLEEP 15"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    // Both start at about the same moment: whichever was first, one is left within seconds.
    let since = Instant::now();
    while tool.try_wait().unwrap().is_none() {
        let on = lab.on(&conversation);
        assert!(on.len() <= 1 || since.elapsed() < Duration::from_secs(10), "{on:?} after {:?}", since.elapsed());
        std::thread::sleep(Duration::from_millis(250));
    }
    wait(30, "it back", || lab.claudes().iter().any(|c| c.1 == conversation && c.2 == "idle").then_some(()));
    assert_eq!(lab.turn(&id, "after it"), 3);
    assert_eq!(lab.on(&conversation).len(), 1);
}

/// Resume pressed (or a message arriving) just as dino is about to bring a killed agent back
/// starts one, not two.
#[test]
fn resuming_a_killed_agent_as_it_comes_back_starts_one() {
    let Some(lab) = Lab::if_installed("resume-killed") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, pid) = lab.idle_on(&id);
    lab.signal(pid, libc::SIGKILL);
    wait(10, "its end", || lab.on(&conversation).is_empty().then_some(()));
    let socket = lab.socket();
    // Asked throughout the wait and past it, from two clients.
    let asking: Vec<_> = (0..2)
        .map(|_| {
            let (socket, id) = (socket.clone(), id.clone());
            std::thread::spawn(move || {
                for _ in 0..40 {
                    let mut s = UnixStream::connect(&socket).unwrap();
                    ipc::write_json(&mut s, &json!({"type": "resume", "id": id})).unwrap();
                    let _ = ipc::read_frame(&mut s).unwrap();
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        })
        .collect();
    asking.into_iter().for_each(|t| t.join().unwrap());
    lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(lab.on(&conversation).len(), 1, "{:?}", lab.claudes());
    assert_eq!(lab.turn(&id, "back"), 2);
}

/// Messages waiting for an agent that's killed mid-turn are given to it once it's back, in order,
/// and one sent while it's on its way back waits with them.
#[test]
fn messages_for_a_killed_agent_wait_for_it() {
    let Some(lab) = Lab::if_installed("queue") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (_, pid) = lab.idle_on(&id);
    lab.send(&id, "SLEEP 40");
    wait(30, "it working", || (lab.session(&id)["activity"] == "working").then_some(()));
    let say = |text: &str| {
        let r = lab.ask(json!({"type": "user_message", "id": id, "text": text, "from": "lab"}));
        assert_eq!(r["type"], "queued", "{r}");
    };
    say("first");
    lab.signal(pid, libc::SIGKILL);
    wait(10, "it gone", || (!lab.claudes().iter().any(|c| c.0 == pid)).then_some(()));
    say("second");
    wait(60, "both given to it", || lab.pong(&id).filter(|(_, w)| w.starts_with("second")));
    let said = lab.screen(&id);
    assert!(said.find("first").is_some_and(|a| said.rfind("second").is_some_and(|b| a < b)), "{said}");
}

/// Ending a Claude typed in dino's shell for Continue Here Now is dino's doing: the shell doesn't
/// take it for killed and start it again.
fn a_claude_ended_to_go_on_here_doesnt_come_back_in_its_shell() {
    let Some(lab) = Lab::if_installed("ended-here") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, sh) = lab.waits_for(&id, |c| lab.shell_with(&format!("claude --resume {c}")));
    // Up long enough that ending with an error would count as dying, too.
    std::thread::sleep(Duration::from_secs(12));
    lab.continue_here(&id);
    wait(30, "it here", || (lab.session(&id)["exited"] == false).then_some(()));
    let (_, pid) = lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(12));
    assert_eq!(lab.on(&conversation), [pid]);
    assert!(lab.session(&sh)["inside"].is_null() && lab.session(&sh)["came_back"].is_null(), "{}", lab.session(&sh));
    assert!(lab.session(&sh)["conversation"].is_null(), "its row's, not the shell's too: {}", lab.session(&sh));
}

/// A Claude that reports nothing to dino (typed past the shell's own `claude`, so with no hooks)
/// still says when it asks the user something, by its own session file: it needs you, takes no
/// message meanwhile, and is idle again once that's dismissed.
fn a_claude_without_hooks_says_when_it_asks() {
    let Some(lab) = Lab::if_installed("asks") else { return };
    // (`env`: macOS's bash loses a variable set before `command` while anything traps DEBUG.)
    let sh = lab.shell_with(&format!("env ANTHROPIC_BASE_URL=http://127.0.0.1:{} claude", lab.port));
    lab.turn(&sh, "one");
    lab.send(&sh, "ASK");
    wait(20, "it asking", || lab.session(&sh)["activity"].as_str().filter(|a| a.starts_with("needs:")).map(|_| ()));
    let refused = lab.ask(json!({"type": "message", "id": sh, "text": "not now", "by": null}));
    assert!(refused["message"].as_str().unwrap_or_default().contains("waiting on you"), "{refused}");
    lab.keys(&sh, &["\u{1b}"]);
    wait(20, "it dismissed", || lab.session(&sh)["activity"].as_str().is_none_or(|a| !a.starts_with("needs:")).then_some(()));
    assert_eq!(lab.ask(json!({"type": "message", "id": sh, "text": "now", "by": null}))["type"], "ok");
}

/// What's meant for an agent is never typed into its shell once the agent has gone, where it would
/// run as a command: a message queued for one that's quit, one from another agent as it's killed,
/// an automation's prompt.
fn text_for_an_agent_never_runs_in_its_shell() {
    let Some(lab) = Lab::if_installed("guard") else { return };
    let ran = |n: &str| lab.dir.join(format!("RAN-{n}"));
    let touch = |n: &str| format!("touch {}", ran(n).display());
    // Queued mid-turn, then quit by the user.
    let a = lab.shell_with("claude");
    lab.turn(&a, "one");
    let (_, pid) = lab.idle_on(&a);
    lab.send(&a, "SLEEP 30");
    wait(30, "it working", || (lab.session(&a)["activity"] == "working").then_some(()));
    assert_eq!(lab.ask(json!({"type": "user_message", "id": a, "text": touch("queued"), "from": "lab"}))["type"], "queued");
    lab.keys(&a, &["\u{3}", "\u{3}", "\u{3}"]);
    wait(15, "it quit", || (!lab.claudes().iter().any(|c| c.0 == pid)).then_some(()));
    std::thread::sleep(Duration::from_secs(8));
    assert!(!ran("queued").exists(), "{}", lab.screen(&a));
    // From another agent, as it's killed: refused, or its agent got it. (Its shell takes a moment.)
    for ms in [0u64, 60, 250, 450] {
        let b = lab.shell_with("claude");
        lab.turn(&b, "one");
        let (_, pid) = lab.idle_on(&b);
        std::thread::sleep(Duration::from_secs(5));
        lab.signal(pid, libc::SIGKILL);
        std::thread::sleep(Duration::from_millis(ms));
        let r = lab.ask(json!({"type": "message", "id": b, "text": touch("killed"), "by": null}));
        std::thread::sleep(Duration::from_secs(2));
        assert!(!ran("killed").exists(), "{ms} ms after: {r}\n{}", lab.screen(&b));
        assert_eq!(r["type"], "error", "{ms} ms after");
        lab.ask(json!({"type": "kill", "id": b}));
    }
    // An automation that goes on with an agent the user quit since.
    let c = lab.shell_with("claude");
    lab.turn(&c, "one");
    lab.idle_on(&c);
    let task = json!({"id": "", "name": "daily", "prompt": touch("automation"), "launcher": "claude", "cwd": lab.proj(), "enabled": false, "action": {"do": "continue", "session": c}});
    lab.ask(json!({"type": "schedule_put", "task": task}));
    let id = lab.ask(json!({"type": "schedule_list"}))["tasks"][0]["id"].as_str().unwrap().to_string();
    lab.send(&c, "/exit");
    wait(20, "it quit", || lab.session(&c)["inside"].is_null().then_some(()));
    std::thread::sleep(Duration::from_secs(3));
    lab.ask(json!({"type": "schedule_run", "id": id}));
    std::thread::sleep(Duration::from_secs(12));
    assert!(!ran("automation").exists(), "{}", lab.screen(&c));
}

/// A dialog that's open in Claude isn't answered by a message: neither one you opened there
/// (`/model`, whose Enter sets a default), nor the one it starts with about a project's MCP server.
fn a_message_never_answers_an_open_dialog() {
    let Some(lab) = Lab::if_installed("dialogs") else { return };
    // Before any Claude has run with it.
    let fresh = std::fs::read(lab.dir.join("home/.claude/.claude.json")).unwrap();
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    lab.idle_on(&id);
    lab.keys(&id, &["/model"]);
    std::thread::sleep(Duration::from_millis(500));
    lab.keys(&id, &["\r"]);
    std::thread::sleep(Duration::from_secs(7));
    let r = lab.ask(json!({"type": "user_message", "id": id, "text": "how is it going", "from": "lab"}));
    assert_eq!(r["type"], "queued", "{r}\n{}", lab.screen(&id));
    lab.keys(&id, &["\u{1b}"]);
    wait(40, "it given once that's closed", || lab.pong(&id).filter(|(_, w)| w.starts_with("how is it going")));

    // Its transcript, in place of its input.
    lab.idle_on(&id);
    lab.keys(&id, &["\u{f}"]);
    wait(10, "its transcript", || lab.screen(&id).contains("Showing detailed transcript").then_some(()));
    let r = lab.ask(json!({"type": "user_message", "id": id, "text": "and now", "from": "lab"}));
    assert!(r["why"].as_str().is_some_and(|w| w.contains("Ctrl+O")), "{r}");
    std::thread::sleep(Duration::from_secs(3));
    lab.keys(&id, &["\u{f}"]);
    wait(40, "it given once that's closed", || lab.pong(&id).filter(|(_, w)| w.starts_with("and now")));

    // Whether to make auto mode the default, asked once as it starts.
    std::fs::write(lab.dir.join("home/.claude/.claude.json"), fresh).unwrap();
    let settings = r#"{"permissions": {"defaultMode": "default", "allow": ["Bash"]}, "autoUpdates": false}"#;
    std::fs::write(lab.dir.join("home/.claude/settings.json"), settings).unwrap();
    let id = lab.new_session("claude", &["--permission-mode", "default"]);
    wait(40, "its question", || lab.screen(&id).contains("esc to decline").then_some(()));
    let r = lab.ask(json!({"type": "user_message", "id": id, "text": "first words", "from": "lab"}));
    assert_eq!(r["type"], "queued", "{r}");
    std::thread::sleep(Duration::from_secs(3));
    assert!(lab.screen(&id).contains("esc to decline"), "{}", lab.screen(&id));
    lab.keys(&id, &["\u{1b}"]);
    wait(40, "it given once that's answered", || lab.pong(&id).filter(|(_, w)| w.starts_with("first words")));
    lab.ask(json!({"type": "kill", "id": id}));

    std::fs::write(lab.dir.join("work/proj/.mcp.json"), r#"{"mcpServers":{"labx":{"command":"/usr/bin/true","args":[]}}}"#).unwrap();
    let typed = |line: &str| {
        let sh = lab.new_session("shell", &[]);
        wait(30, "the shell's prompt", || lab.session(&sh)["shell_cwd"].as_str().map(|_| ()));
        std::thread::sleep(Duration::from_secs(1));
        lab.send(&sh, &format!("cd {} && {line}", lab.proj()));
        sh
    };
    for id in [lab.new_session("claude", &[]), typed("claude"), typed(&format!("ANTHROPIC_BASE_URL=http://127.0.0.1:{} command claude", lab.port))] {
        wait(40, "its question", || lab.screen(&id).contains("esc to reject").then_some(()));
        std::thread::sleep(Duration::from_secs(4));
        let r = lab.ask(json!({"type": "message", "id": id, "text": "hello", "by": null}));
        assert_eq!(r["type"], "error", "{r}\nfiles: {:?}", lab.claudes());
        assert!(lab.screen(&id).contains("esc to reject"), "{}", lab.screen(&id));
        lab.ask(json!({"type": "kill", "id": id}));
    }
}

/// A shell whose agent was killed, or quit and resumed, is the same
/// shell: its variables, its functions and what it showed are there, for the agent too.
fn a_shell_is_kept_when_its_agent_starts_again() {
    let Some(lab) = Lab::if_installed("same-shell") else { return };
    let sh = lab.new_session("shell", &[]);
    wait(30, "the shell's prompt", || lab.session(&sh)["shell_cwd"].as_str().map(|_| ()));
    std::thread::sleep(Duration::from_secs(1));
    for line in ["export LAB_VAR=kept", "lab_fn() { echo fn-$LAB_VAR; }", "claude"] {
        lab.send(&sh, line);
        std::thread::sleep(Duration::from_millis(600));
    }
    wait(60, "the Claude typed there", || lab.session(&sh)["inside"]["pid"].as_u64());
    lab.turn(&sh, "one");
    let has = |pid: u32| {
        let out = Command::new("/bin/ps").args(["-Eww", "-o", "command=", "-p", &pid.to_string()]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains("LAB_VAR=kept")
    };
    let (conversation, mut pid) = lab.idle_on(&sh);
    let mut again = |how: &str| {
        let new = wait(60, how, || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "idle").map(|c| c.0));
        assert!(has(new), "{how}: without its shell's variables; {}", lab.session(&sh));
        std::thread::sleep(Duration::from_secs(3));
        pid = new;
        new
    };
    lab.signal(lab.idle_on(&sh).1, libc::SIGKILL);
    again("back after it was killed");
    lab.send(&sh, "/exit");
    wait(30, "it quit", || lab.claudes().is_empty().then_some(()));
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(lab.ask(json!({"type": "resume", "id": sh}))["type"], "ok");
    again("resumed");
    assert_eq!(lab.turn(&sh, "still here"), 2);
    lab.send(&sh, "/exit");
    wait(30, "it quit", || lab.claudes().is_empty().then_some(()));
    std::thread::sleep(Duration::from_secs(3));
    lab.send(&sh, "lab_fn");
    wait(10, "its function", || lab.screen(&sh).contains("fn-kept").then_some(()));
}

/// What a typed agent's account came with in its environment isn't kept on disk: not while it runs,
/// nor once it's quit.
fn a_typed_agents_keys_are_never_saved() {
    let Some(lab) = Lab::if_installed("no-keys") else { return };
    let sh = lab.shell_with("ANTHROPIC_CUSTOM_HEADERS='X-Lab: canary-4242' claude");
    lab.turn(&sh, "one");
    let saved = || ["sessions.json", "archived.json"].iter().filter_map(|f| std::fs::read_to_string(lab.dir.join("dino").join(f)).ok()).collect::<String>();
    let (conversation, _) = lab.idle_on(&sh);
    let kept = |when: &str| {
        lab.ask(json!({"type": "rename", "id": sh, "name": when}));
        wait(10, when, || (saved().contains(&conversation) && saved().contains(when)).then_some(()));
        assert!(!saved().contains("canary"), "{when}");
    };
    kept("while it runs");
    lab.send(&sh, "/exit");
    wait(20, "it quit", || lab.session(&sh)["inside"].is_null().then_some(()));
    kept("once it's quit");
}

/// A question Claude asks stands until it's answered, at each look and in its first words: its hook,
/// its screen and its notification, seconds later, don't take turns at it. Nothing is typed there,
/// an automation's prompt neither.
fn a_question_stands_until_its_answered() {
    let Some(lab) = Lab::if_installed("steady") else { return };
    for id in [lab.new_session("claude", &[]), lab.shell_with("claude")] {
        lab.turn(&id, "one");
        lab.idle_on(&id);
        lab.send(&id, "ASK");
        let state = || lab.session(&id)["activity"].as_str().unwrap_or_default().to_string();
        wait(20, "its request's words", || (state() == "needs:Use AskUserQuestion?").then_some(()));
        let task = json!({"id": "", "name": format!("daily {id}"), "prompt": "by itself", "launcher": "claude", "cwd": lab.proj(), "enabled": false, "action": {"do": "continue", "session": id}});
        let put = lab.ask(json!({"type": "schedule_put", "task": task}));
        let tasks = lab.ask(json!({"type": "schedule_list"}));
        let task = tasks["tasks"].as_array().and_then(|t| t.iter().find(|t| t["action"]["session"] == id.as_str())).unwrap_or_else(|| panic!("{put} {tasks}"));
        assert_eq!(lab.ask(json!({"type": "schedule_run", "id": task["id"]}))["type"], "created");
        let since = Instant::now();
        while since.elapsed() < Duration::from_secs(12) {
            assert_eq!(state(), "needs:Use AskUserQuestion?", "{:?} after it asked", since.elapsed());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(lab.screen(&id).contains("Which one?"), "{}", lab.screen(&id));
        lab.keys(&id, &["\r"]);
        wait(5, "it answered", || (!state().starts_with("needs:")).then_some(()));
        wait(60, "the automation's prompt, now", || lab.pong(&id).filter(|(_, w)| w == "by itself"));
        // A menu you open in it is said to be one, not a question; and it's over when you close it.
        lab.idle_on(&id);
        lab.send(&id, "/model");
        wait(20, "its menu", || (state() == "needs:A menu is open in Claude").then_some(()));
        lab.keys(&id, &["\u{1b}"]);
        wait(20, "it closed", || (!state().starts_with("needs:")).then_some(()));
    }
}

/// What an agent does is what its own record says, at once: stopped with Esc (no hook tells of it) in
/// a tool or as its model answers, it's done. A turn over whose subagent or command goes on waits on
/// that, though Claude's record has it busy or at rest.
#[test]
fn an_agent_is_at_work_when_its_own_record_says_so() {
    let Some(lab) = Lab::if_installed("own-record") else { return };
    let bypass = ["--permission-mode", "bypassPermissions"];
    for id in [lab.new_session("claude", &bypass), lab.shell_with("claude --permission-mode bypassPermissions")] {
        lab.turn(&id, "one");
        let state = || lab.session(&id)["activity"].as_str().unwrap_or_default().to_string();
        for doing in ["SLEEP 60", "THINK 60"] {
            lab.long_turn(&id, doing);
            assert_eq!(state(), "working", "{doing}");
            lab.keys(&id, &["\u{1b}"]);
            wait(2, "it stopped", || (state() == "done").then_some(()));
            // Stopped before it said anything, Claude puts the prompt back in its input.
            lab.keys(&id, &["\u{15}"]);
            std::thread::sleep(Duration::from_secs(1));
        }
        for (doing, waits) in [("BACKGROUND AGENT", "waiting:1 agent"), ("BACKGROUND COMMAND", "waiting:1 command")] {
            lab.idle_on(&id);
            lab.send(&id, doing);
            let seen = within(20, || (state() == waits).then_some(()));
            assert!(seen.is_some(), "not {waits}: {:?}\n{}\n{}", lab.claudes(), lab.session(&id), lab.screen(&id));
            wait(40, "it done", || (state() == "done").then_some(()));
            std::thread::sleep(Duration::from_secs(3));
        }
    }
}

/// A shell that takes its time to draw its prompt, as they do on a busy Mac, still has its killed
/// agent back.
fn a_killed_agent_comes_back_in_a_shell_slow_to_its_prompt() {
    let Some(lab) = Lab::if_installed("slow-prompt") else { return };
    lab.startup_file("precmd() { [ -e ~/slow ] && /bin/sleep 9; true }\n");
    let id = lab.shell_with("claude");
    lab.turn(&id, "one");
    let (conversation, pid) = lab.idle_on(&id);
    std::fs::write(lab.dir.join("home/slow"), "").unwrap();
    lab.signal(pid, libc::SIGKILL);
    wait(60, "it back", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "idle"));
    wait(5, "its row to say so", || lab.came_back(&id).ends_with("; resumed").then_some(()));
}

/// dinod handing over while an agent is on its way back to its shell: the next one has it back, and
/// gives it what waits for it. Its shell may not have said yet how it ended, or be at its prompt.
fn an_agent_on_its_way_back_comes_back_under_the_next_dinod() {
    let Some(lab) = Lab::if_installed("handed-back") else { return };
    for after in [0, 1200, 2200] {
        let id = lab.shell_with("claude");
        lab.turn(&id, "one");
        let (conversation, pid) = lab.idle_on(&id);
        lab.signal(pid, libc::SIGKILL);
        let words = format!("after {after}");
        lab.ask(json!({"type": "user_message", "id": id, "text": words, "from": "lab"}));
        std::thread::sleep(Duration::from_millis(after));
        lab.dino(&["restart"]);
        wait(60, "its message", || lab.pong(&id).filter(|(_, w)| *w == words));
        let (now, new) = lab.idle_on(&id);
        assert!(now == conversation && new != pid);
        lab.ask(json!({"type": "kill", "id": id}));
    }
}

/// 2026-12-23, 16:34 again, some of them at work: those are told to go on with it, once each, and
/// do; the idle ones just come back.
fn killed_agents_that_were_at_work_go_on_with_it() {
    let Some(lab) = Lab::if_installed("go-on") else { return };
    let mut ids: Vec<String> = (0..8).map(|_| lab.new_session("claude", &[])).collect();
    ids.extend((0..4).map(|_| lab.shell_with("claude --permission-mode bypassPermissions")));
    ids.iter().for_each(|id| assert_eq!(lab.turn(id, "one"), 1));
    // Three of dino's own, and two typed in shells.
    let busy = [0, 1, 2, 8, 9];
    let before: Vec<(String, u32)> = ids.iter().map(|id| lab.idle_on(id)).collect();
    busy.iter().for_each(|&i| lab.send(&ids[i], "SLEEP 90"));
    wait(30, "they work", || (lab.claudes().iter().filter(|c| c.2 == "busy").count() == busy.len()).then_some(()));
    std::thread::sleep(Duration::from_secs(4));
    before.iter().for_each(|(_, pid)| lab.signal(*pid, libc::SIGKILL));
    for &i in &busy {
        wait(90, "it going on", || lab.pong(&ids[i]).filter(|(_, w)| w.starts_with("From dino: this agent was killed")));
    }
    std::thread::sleep(Duration::from_secs(5));
    for (i, (id, (conversation, pid))) in ids.iter().zip(&before).enumerate() {
        let (now, new) = lab.idle_on(id);
        assert!(&now == conversation && new != *pid);
        let (told, back) = (lab.told(conversation), lab.came_back(id));
        let was_busy = busy.contains(&i);
        assert_eq!(told, usize::from(was_busy), "session {id}: {back}");
        assert!(back.ends_with(if was_busy { "; resumed and told to go on" } else { "; resumed" }), "session {id}: {back}");
    }
    assert_eq!(lab.claudes().len(), ids.len());
    // Each with all it had: "one" and this, and between them, cut off, the turn and what dino said.
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(lab.turn(id, "still"), if busy.contains(&i) { 4 } else { 2 }, "session {id}: {}", lab.screen(id));
    }
}

/// Killed again in the turn it was told to go on with, it isn't told once more: it's back, idle,
/// and its row says so. Its next turn is one like any other.
fn a_turn_cut_off_twice_is_gone_on_with_once() {
    let Some(lab) = Lab::if_installed("cut-twice") else { return };
    for id in [lab.new_session("claude", &[]), lab.shell_with("claude")] {
        lab.turn(&id, "one");
        let (conversation, pid) = lab.long_turn(&id, "LONG SLEEP 90");
        lab.signal(pid, libc::SIGKILL);
        let again = wait(60, "it going on", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "busy"));
        std::thread::sleep(Duration::from_secs(4));
        assert_eq!(lab.told(&conversation), 1);
        lab.signal(again.0, libc::SIGTERM);
        wait(60, "it back", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != again.0 && c.2 == "idle"));
        std::thread::sleep(Duration::from_secs(8));
        assert_eq!(lab.told(&conversation), 1, "{}", lab.screen(&id));
        assert!(lab.came_back(&id).ends_with("; resumed, cut off again in the same turn"), "{}", lab.came_back(&id));
        lab.turn(&id, "another");
        let (_, pid) = lab.long_turn(&id, "SLEEP 90");
        lab.signal(pid, libc::SIGTERM);
        let told = within(60, || (lab.told(&conversation) == 2).then_some(()));
        let log = || std::fs::read_to_string(lab.dir.join("dinod.log")).unwrap_or_default();
        assert!(told.is_some(), "told of that one: {}\n{}\n{}", lab.session(&id), lab.screen(&id), log());
    }
}

/// Never one that asked you something, that you quit, or that dino stopped or restarted itself.
fn only_a_turn_that_was_cut_off_is_gone_on_with() {
    let Some(mut lab) = Lab::if_installed("not-told") else { return };
    let asked = lab.new_session("claude", &[]);
    lab.turn(&asked, "one");
    let (asking, pid) = lab.idle_on(&asked);
    lab.send(&asked, "ASK");
    wait(20, "it asking", || lab.claudes().iter().any(|c| c.0 == pid && c.2 == "waiting").then_some(()));
    std::thread::sleep(Duration::from_secs(4));
    lab.signal(pid, libc::SIGTERM);
    wait(60, "it back", || lab.claudes().into_iter().find(|c| c.1 == asking && c.0 != pid && c.2 == "idle"));
    // Quit in the middle of a turn, one of dino's and one in a shell, then resumed.
    let quit = [lab.new_session("claude", &[]), lab.shell_with("claude")];
    let mut on = vec![asking];
    for id in &quit {
        lab.turn(id, "one");
        let (conversation, pid) = lab.long_turn(id, "SLEEP 90");
        lab.keys(id, &["\u{3}", "\u{3}", "\u{3}"]);
        wait(20, "it quit", || (!lab.claudes().iter().any(|c| c.0 == pid)).then_some(()));
        std::thread::sleep(Duration::from_secs(8));
        assert!(!lab.claudes().iter().any(|c| c.1 == conversation), "it stays quit");
        assert_eq!(lab.ask(json!({"type": "resume", "id": id}))["type"], "ok");
        lab.idle_on(id);
        on.push(conversation);
    }
    // dinod stopped in the middle of a turn, and started again.
    let stopped = lab.new_session("claude", &[]);
    lab.turn(&stopped, "one");
    on.push(lab.long_turn(&stopped, "SLEEP 90").0);
    lab.stop();
    lab.start();
    lab.idle_on(&stopped);
    std::thread::sleep(Duration::from_secs(10));
    for (n, c) in on.iter().enumerate() {
        assert_eq!(lab.told(c), 0, "#{n}: asked, quit, quit in a shell, stopped");
    }
}

/// dinod restarting after it noted that an agent is to be told, and before it was: it's told by the
/// next one, once; whether dinod hands over or stops.
#[test]
fn an_agent_is_told_to_go_on_once_whatever_dinod_does_meanwhile() {
    let Some(mut lab) = Lab::if_installed("told-restart") else { return };
    // Handed over at once, before this dinod has started it again; and once that's under way.
    for (hands_over, at_once) in [(true, true), (true, false), (false, false)] {
        let id = lab.new_session("claude", &[]);
        lab.turn(&id, "one");
        let (conversation, pid) = lab.long_turn(&id, "SLEEP 90");
        lab.signal(pid, libc::SIGKILL);
        let noted = || std::fs::read_to_string(lab.dir.join("dino/queued.json")).is_ok_and(|q| q.contains("From dino: this agent was killed"));
        let until = Instant::now() + Duration::from_secs(20);
        while !at_once && !noted() {
            assert!(Instant::now() < until, "noted");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(lab.told(&conversation), 0, "not told yet");
        if hands_over {
            lab.dino(&["restart"]);
        } else {
            lab.stop();
            lab.start();
        }
        wait(60, "it told", || (lab.told(&conversation) > 0).then_some(()));
        std::thread::sleep(Duration::from_secs(10));
        lab.idle_on(&id);
        assert_eq!(lab.told(&conversation), 1, "dinod {}", if hands_over { "handed over" } else { "stopped" });
    }
}

/// Killed while its model answers, which looks to dino's proxy as the user's Esc does: it goes on;
/// one whose turn you ended with Esc doesn't.
fn a_claude_killed_while_its_model_answers_goes_on() {
    let Some(lab) = Lab::if_installed("mid-answer") else { return };
    for (id, sig) in [(lab.new_session("claude", &[]), libc::SIGTERM), (lab.new_session("claude", &[]), libc::SIGKILL), (lab.shell_with("claude"), libc::SIGTERM)] {
        lab.turn(&id, "one");
        let (conversation, pid) = lab.long_turn(&id, "THINK 60");
        lab.signal(pid, sig);
        wait(60, "it told", || (lab.told(&conversation) == 1).then_some(()));
        wait(60, "it going on", || lab.pong(&id).filter(|(_, w)| w.starts_with("From dino: this agent was killed")));
        // (Its row says so once dinod has seen the turn begin.)
        let said = within(20, || lab.came_back(&id).ends_with("; resumed and told to go on").then_some(()));
        assert!(said.is_some(), "{}", lab.came_back(&id));
    }
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, pid) = lab.long_turn(&id, "THINK 60");
    lab.keys(&id, &["\u{1b}"]);
    wait(20, "it stopped", || lab.claudes().iter().any(|c| c.0 == pid && c.2 == "idle").then_some(()));
    lab.signal(pid, libc::SIGTERM);
    wait(60, "it back", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "idle"));
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!(lab.told(&conversation), 0);
}

/// Killed outright (`kill -9`), Claude leaves the terminal as it had it, where the shell takes no
/// Ctrl-C: it's back all the same, under the next dinod too, and when it's asked for at a prompt with
/// half a line typed, which is never run.
fn a_typed_agent_killed_outright_comes_back_like_any_other() {
    let Some(lab) = Lab::if_installed("outright") else { return };
    for sig in [libc::SIGKILL, libc::SIGTERM] {
        let id = lab.shell_with("claude");
        lab.turn(&id, "one");
        let (conversation, pid) = lab.idle_on(&id);
        std::thread::sleep(Duration::from_secs(3));
        lab.signal(pid, sig);
        std::thread::sleep(Duration::from_millis(300));
        lab.ask(json!({"type": "user_message", "id": id, "text": "from the phone", "from": "lab"}));
        lab.dino(&["restart"]);
        let answered = within(40, || lab.pong(&id).filter(|(_, w)| w.starts_with("from the phone")));
        assert!(answered.is_some(), "signal {sig}, under the next dinod: {}\n{}", lab.session(&id), lab.screen(&id));
        let (_, pid) = lab.idle_on(&id);
        std::thread::sleep(Duration::from_secs(3));
        lab.signal(pid, sig);
        let back = wait(40, "it back", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "idle")).0;
        lab.send(&id, "/exit");
        wait(20, "a plain shell", || (!lab.claudes().iter().any(|c| c.0 == back) && lab.session(&id)["inside"].is_null()).then_some(()));
        std::thread::sleep(Duration::from_secs(2));
        lab.keys(&id, &["touch half-a-line-ran", "\u{1b}[D", "\u{1b}[D", "\u{1b}[D"]);
        assert_eq!(lab.ask(json!({"type": "resume", "id": id}))["type"], "ok");
        let again = within(30, || lab.claudes().into_iter().find(|c| c.1 == conversation && c.2 == "idle"));
        assert!(again.is_some(), "signal {sig}, asked for: {}\n{}", lab.session(&id), lab.screen(&id));
        let ran = std::fs::read_dir(lab.proj()).unwrap().flatten().any(|f| f.file_name().to_string_lossy().starts_with("half-a"));
        assert!(!ran, "{}", lab.screen(&id));
        assert_eq!(lab.on(&conversation).len(), 1);
    }
}

/// Suspended in its shell (Ctrl-Z, or a signal), an agent is still there: no second one is started
/// beside it, and dino says how to go on with it.
fn a_suspended_agent_isnt_started_a_second_time() {
    let Some(lab) = Lab::if_installed("suspended") else { return };
    for how in [Some(libc::SIGSTOP), Some(libc::SIGTTOU), None] {
        let id = lab.shell_with("claude");
        lab.turn(&id, "one");
        let (conversation, pid) = lab.idle_on(&id);
        std::thread::sleep(Duration::from_secs(3));
        match how {
            Some(sig) => lab.signal(pid, sig),
            None => lab.keys(&id, &["\u{1a}"]),
        }
        wait(20, "a plain shell", || lab.session(&id)["inside"].is_null().then_some(()));
        std::thread::sleep(Duration::from_secs(8));
        assert_eq!(lab.on(&conversation), [pid], "{how:?}: {}\n{}", lab.session(&id), lab.screen(&id));
        let row = lab.session(&id)["came_back"].clone();
        assert!(row.as_str().unwrap_or_default().contains("suspended"), "{how:?}: {row}");
        let r = lab.ask(json!({"type": "resume", "id": id}));
        assert!(r["type"] == "error" && r["message"].as_str().unwrap_or_default().contains("fg"), "{how:?}: {r}");
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(lab.on(&conversation), [pid], "{how:?}, resumed: {}", lab.screen(&id));
        lab.ask(json!({"type": "send_keys", "id": id, "text": "fg\r"}));
        wait(20, "it in its shell again", || (!lab.session(&id)["inside"].is_null()).then_some(()));
        assert_eq!(lab.on(&conversation), [pid]);
        // Stopped by a signal it can't catch, it doesn't have its terminal back as it had it.
        if how.is_none() {
            assert_eq!(lab.turn(&id, "two"), 2);
        }
    }
}

/// Text from a client to an agent that reads nothing isn't in its input: no message waits for it.
#[test]
fn text_an_agent_didnt_read_is_no_draft() {
    let Some(lab) = Lab::if_installed("unread") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (_, pid) = lab.idle_on(&id);
    lab.signal(pid, libc::SIGSTOP);
    let r = lab.ask(json!({"type": "send_input", "id": id, "text": "from the app", "submit": true}));
    lab.signal(pid, libc::SIGCONT);
    assert!(r["message"].as_str().unwrap_or_default().contains("nothing was sent"), "{r}");
    assert_ne!(lab.session(&id)["unsent"], true, "{}", lab.screen(&id));
    lab.ask(json!({"type": "user_message", "id": id, "text": "from the phone", "from": "lab"}));
    assert!(within(30, || lab.pong(&id).filter(|(n, w)| *n == 2 && w.starts_with("from the phone"))).is_some(), "{}\n{}", lab.session(&id), lab.screen(&id));
}

/// Two agents suspended in one shell, whichever was in front last: each is there still, and neither
/// is started a second time.
fn of_two_suspended_in_a_shell_neither_is_started_again() {
    let Some(lab) = Lab::if_installed("two-suspended") else { return };
    let id = lab.shell_with("claude");
    lab.turn(&id, "one");
    let (first, pid) = lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(3));
    let suspend = || {
        lab.keys(&id, &["\u{1a}"]);
        wait(20, "a plain shell", || lab.session(&id)["inside"].is_null().then_some(()));
        std::thread::sleep(Duration::from_secs(4));
    };
    suspend();
    lab.keys(&id, &["claude", "\r"]);
    let second = wait(40, "the second", || lab.claudes().into_iter().find(|c| c.0 != pid && c.2 == "idle"));
    lab.turn(&id, "two");
    std::thread::sleep(Duration::from_secs(3));
    suspend();
    lab.keys(&id, &["fg %1", "\r"]);
    wait(20, "the first in front", || (lab.session(&id)["inside"]["pid"] == pid).then_some(()));
    std::thread::sleep(Duration::from_secs(3));
    suspend();
    let r = lab.ask(json!({"type": "resume", "id": id}));
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!((lab.on(&first), lab.on(&second.1)), (vec![pid], vec![second.0]), "{r}\n{}", lab.screen(&id));
}

/// A command that doesn't start its agent again: the row doesn't say it did, and what was queued for
/// the agent is dropped, said in its terminal, rather than left to go to the next one there.
fn a_message_to_an_agent_that_doesnt_come_back_is_dropped_and_said() {
    let Some(lab) = Lab::if_installed("not-started") else { return };
    let id = lab.shell_with("claude");
    lab.turn(&id, "one");
    let (conversation, pid) = lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(3));
    let claude = lab.dir.join("bin/claude");
    std::fs::rename(&claude, lab.dir.join("bin/away")).unwrap();
    lab.signal(pid, libc::SIGKILL);
    std::thread::sleep(Duration::from_millis(300));
    lab.ask(json!({"type": "user_message", "id": id, "text": "from the phone", "from": "lab"}));
    assert_eq!(lab.queued(&id), 1, "it waits for one on its way back");
    let row = wait(30, "what became of it", || Some(lab.came_back(&id)).filter(|r| !r.is_empty()));
    assert!(row.contains("was killed by signal 9") && !row.contains("resumed") && row.contains("Resume Agent"), "{row}");
    wait(10, "it dropped", || (lab.queued(&id) == 0).then_some(()));
    // Another agent that wrote to it reads there that it didn't go, and why.
    let read = lab.mcp("", &[("read_session", json!({"session": id}))]).remove(0).split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(read.contains("not sent: \"from the phone\". Its agent was killed by signal 9"), "{read}");
    std::fs::rename(lab.dir.join("bin/away"), &claude).unwrap();
    assert_eq!(lab.ask(json!({"type": "resume", "id": id}))["type"], "ok");
    wait(40, "it back", || (lab.on(&conversation).len() == 1).then_some(()));
    std::thread::sleep(Duration::from_secs(6));
    assert!(lab.came_back(&id).is_empty(), "{}", lab.came_back(&id));
    assert_eq!(lab.prompts(&conversation), ["one"]);
}

/// A message whose agent is killed as it's given is never given twice, however the agent wrote it
/// down (a tab and an accent change; a `!` command is written once it has run). One that isn't in the
/// conversation after is said to have maybe not arrived, to whoever reads the session.
fn a_message_is_given_once_and_told_of_if_it_may_not_have_arrived() {
    let Some(lab) = Lab::if_installed("given-once") else { return };
    let runs = lab.dir.join("RUNS");
    let ran = |tag: &str| std::fs::read_to_string(&runs).unwrap_or_default().lines().filter(|l| *l == tag).count();
    std::thread::scope(|all| {
        for w in 0..10usize {
            let (lab, runs, ran) = (&lab, &runs, &ran);
            all.spawn(move || {
                let id = if w % 2 == 0 { lab.shell_with("claude") } else { lab.new_session("claude", &[]) };
                lab.turn(&id, "one");
                // Three to a session: dino leaves one that dies a fourth time within ten minutes.
                for k in 0..3 {
                    let (tag, ms) = (format!("T{w}x{k}"), [20, 100, 155, 170, 220, 350, 700, 1000, 1500, 2500][(w + 3 * k) % 10]);
                    let text = [
                        format!("{tag} plain"),
                        format!("{tag}\tafter a tab"),
                        format!("{tag} cafe\u{301}"),
                        format!("!echo {tag} >> {}", runs.display()),
                        format!("{tag} of\nthree\nlines"),
                        format!("/nothing-{tag}"),
                        format!("{tag} {}", "a long one ".repeat(300)),
                    ][(w + k) % 7]
                        .clone();
                    let (conversation, pid) = lab.idle_on(&id);
                    std::thread::sleep(Duration::from_secs(4));
                    std::thread::scope(|s| {
                        s.spawn(|| lab.ask(json!({"type": "user_message", "id": id, "text": text, "from": "lab"})));
                        std::thread::sleep(Duration::from_millis(ms));
                        lab.signal(pid, libc::SIGKILL);
                    });
                    wait(40, "it back", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "idle"));
                    std::thread::sleep(Duration::from_secs(12));
                    let given = lab.prompts(&conversation).iter().filter(|p| p.contains(&tag)).count();
                    let command = text.starts_with('!');
                    let read = lab.mcp("", &[("read_session", json!({"session": id}))]).remove(0);
                    let told = read
                        .split("This may not have")
                        .skip(1)
                        .filter(|l| l.split_once("from its input: ").is_some_and(|(_, t)| t.chars().filter(|c| !c.is_whitespace()).take(200).collect::<String>().contains(&tag)))
                        .count();
                    let what = format!("{text:?} at {ms} ms: given {given}, ran {}, told {told}", ran(&tag));
                    assert!(given <= if command { 2 } else { 1 } && ran(&tag) <= 1 && told <= 1, "{what}");
                    assert!(told == 1 || given > 0 || text.starts_with('/'), "{what}\n{read}");
                }
            });
        }
    });
}

/// A command that ends the very agent it's run in runs once.
fn a_command_that_ends_its_own_agent_runs_once() {
    let Some(lab) = Lab::if_installed("ends-itself") else { return };
    let runs = lab.dir.join("RUNS");
    for (n, id) in [lab.shell_with("claude"), lab.new_session("claude", &[])].into_iter().enumerate() {
        lab.turn(&id, "one");
        let (conversation, pid) = lab.idle_on(&id);
        std::thread::sleep(Duration::from_secs(4));
        lab.ask(json!({"type": "user_message", "id": id, "text": format!("!echo {n} >> {}; kill -9 $PPID", runs.display()), "from": "lab"}));
        wait(40, "it back", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "idle"));
        std::thread::sleep(Duration::from_secs(20));
        assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().filter(|l| *l == n.to_string()).count(), 1);
        assert!(lab.mcp("", &[("read_session", json!({"session": id}))]).remove(0).contains("may not have run to its end"));
    }
}

/// dinod handing over as a message goes in: answered, it's given once; else not at all, to be sent
/// again. Never left in the agent's input without its Return, where the next would wait for one.
fn a_message_on_its_way_in_as_dinod_hands_over_is_given_whole_or_not_at_all() {
    let Some(lab) = Lab::if_installed("mid-send") else { return };
    for id in [lab.shell_with("claude"), lab.new_session("claude", &[])] {
        lab.turn(&id, "one");
        let (conversation, _) = lab.idle_on(&id);
        let given = |words: &str| lab.prompts(&conversation).iter().filter(|p| **p == words).count();
        for ms in [0u64, 40, 80, 120, 160, 200, 260, 340] {
            lab.idle_on(&id);
            std::thread::sleep(Duration::from_secs(4));
            let (words, next) = (format!("given {ms}"), format!("next {ms}"));
            let answer = std::thread::scope(|s| {
                let over = s.spawn(|| lab.dino(&["restart"]));
                std::thread::sleep(Duration::from_millis(ms));
                let mut c = UnixStream::connect(lab.socket()).unwrap();
                ipc::write_json(&mut c, &json!({"type": "user_message", "id": id, "text": words, "from": "lab"})).unwrap();
                let answer = ipc::read_frame(&mut c).ok().and_then(|(_, b)| serde_json::from_slice::<Value>(&b).ok());
                over.join().unwrap();
                answer.filter(|a| a["type"] != "error")
            });
            let once = within(20, || (given(&words) > 0).then_some(())).is_some();
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!((once, given(&words)), (answer.is_some(), usize::from(answer.is_some())), "+{ms} ms, {answer:?}\n{}\n{}", lab.session(&id), lab.screen(&id));
            lab.idle_on(&id);
            let answer = lab.ask(json!({"type": "user_message", "id": id, "text": next, "from": "lab"}));
            assert!(within(20, || (given(&next) == 1).then_some(())).is_some(), "+{ms} ms: {answer}\n{}\n{}", lab.session(&id), lab.screen(&id));
        }
    }
}

/// An agent that dies a fourth time within ten minutes is left, and its row says so.
fn an_agent_that_keeps_dying_is_left_and_its_row_says_so() {
    let Some(lab) = Lab::if_installed("keeps-dying") else { return };
    for id in [lab.shell_with("claude"), lab.new_session("claude", &[])] {
        lab.turn(&id, "one");
        for n in 1..=4 {
            let (conversation, pid) = lab.idle_on(&id);
            std::thread::sleep(Duration::from_secs(4));
            lab.signal(pid, libc::SIGKILL);
            if n < 4 {
                wait(40, "it back", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "idle"));
                continue;
            }
            std::thread::sleep(Duration::from_secs(15));
            assert!(lab.on(&conversation).is_empty(), "started a fourth time");
            let said = lab.came_back(&id) + &lab.screen(&id);
            assert!(said.contains("died 4 times within 10 minutes"), "{said}\n{}", lab.session(&id));
        }
        lab.ask(json!({"type": "kill", "id": id}));
    }
}

/// Told to run a prompt once on a conversation (`-p --resume`), dino gives it to the session that has
/// it open, whatever that is doing, and starts a run of its own only where none does: never two on it.
fn a_run_on_a_conversation_dino_has_open_goes_to_its_session() {
    let Some(lab) = Lab::if_installed("one-run") else { return };
    let run = |c: &str, words: &str| lab.ask(json!({"type": "new", "launcher": "claude", "args": ["-p", "--resume", c, words], "cwd": lab.proj(), "cols": 100, "rows": 30}));
    // `words` said once in `c`, by one Claude at a time.
    let said = |c: &str, words: &str, what: &str| {
        let until = Instant::now() + Duration::from_secs(60);
        while !lab.prompts(c).iter().any(|p| p == words) {
            assert!(lab.on(c).len() <= 1, "{what}: {:?}", lab.claudes());
            assert!(Instant::now() < until, "{what}: not said; {:?}", lab.sessions());
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_secs(3));
        assert!(lab.on(c).len() <= 1, "{what}: {:?}", lab.claudes());
        assert_eq!(lab.prompts(c).iter().filter(|p| *p == words).count(), 1, "{what}");
    };
    for id in [lab.new_session("claude", &[]), lab.shell_with("claude")] {
        lab.turn(&id, "one");
        let (c, _) = lab.idle_on(&id);
        let before = lab.sessions().len();
        assert_eq!(run(&c, "at rest")["id"], id);
        said(&c, "at rest", "at rest");
        // Mid-turn it waits, as any message.
        let (_, pid) = lab.idle_on(&id);
        lab.long_turn(&id, "SLEEP 10");
        assert_eq!(run(&c, "mid-turn")["id"], id);
        assert_eq!(lab.queued(&id), 1);
        said(&c, "mid-turn", "mid-turn");
        // On its way back, as soon as it's killed and a little later.
        std::thread::sleep(Duration::from_secs(4));
        lab.signal(pid, libc::SIGKILL);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(run(&c, "coming back")["id"], id);
        said(&c, "coming back", "coming back");
        assert_eq!(lab.sessions().len(), before, "no session but its own: {:?}", lab.sessions());
        assert_eq!(run(&c, "")["type"], "error");
    }
    // Suspended, it can't be told: said, not started beside it.
    let id = lab.shell_with("claude");
    lab.turn(&id, "one");
    let (c, pid) = lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(3));
    lab.keys(&id, &["\u{1a}"]);
    wait(20, "a plain shell", || lab.session(&id)["inside"].is_null().then_some(()));
    std::thread::sleep(Duration::from_secs(2));
    let r = run(&c, "suspended");
    assert!(r["type"] == "error" && r["message"].as_str().unwrap_or_default().contains(&format!("in dino session {id}")), "{r}");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(lab.on(&c), [pid]);
    // Ended: the run is one of its own, a second one waits for the row it's to go on in, and that
    // goes on after it.
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (c, _) = lab.idle_on(&id);
    lab.keys(&id, &["/exit", "\r"]);
    wait(20, "it ended", || (lab.session(&id)["exited"] == true).then_some(()));
    let own = run(&c, "SLEEP 8");
    assert!(own["id"].is_string() && own["id"] != id, "{own}");
    assert_eq!(run(&c, "a second")["type"], "error", "two runs at once");
    lab.ask(json!({"type": "resume", "id": id}));
    assert_eq!(run(&c, "a third")["id"], id);
    said(&c, "a third", "ended");
    assert_eq!(lab.prompts(&c).iter().filter(|p| *p == "SLEEP 8").count(), 1);
    // None of dino's: a plain run.
    lab.ask(json!({"type": "kill", "id": id}));
    wait(20, "it gone", || lab.on(&c).is_empty().then_some(()));
    let own = run(&c, "on its own");
    assert!(own["id"].is_string() && own["id"] != id, "{own}");
    said(&c, "on its own", "none");
}

/// An agent at rest that's killed soon after an earlier one was cut off isn't told to go on again.
fn an_agent_at_rest_isnt_told_to_go_on_for_an_earlier_cut() {
    let Some(lab) = Lab::if_installed("earlier-cut") else { return };
    for id in [lab.shell_with("claude"), lab.new_session("claude", &[])] {
        lab.turn(&id, "one");
        let (conversation, pid) = lab.long_turn(&id, "THINK 60");
        lab.signal(pid, libc::SIGKILL);
        wait(40, "it told", || (lab.told(&conversation) == 1).then_some(()));
        let again = wait(20, "it at rest", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "idle"));
        std::thread::sleep(Duration::from_millis(1500));
        lab.signal(again.0, libc::SIGKILL);
        wait(40, "it back", || lab.claudes().into_iter().find(|c| c.1 == conversation && ![pid, again.0].contains(&c.0) && c.2 == "idle"));
        std::thread::sleep(Duration::from_secs(6));
        assert_eq!(lab.told(&conversation), 1, "{}", lab.screen(&id));
    }
}

/// A Claude typed with a settings file of its own comes back with it: deny rules in it hold. One
/// given its settings in place, which may hold keys, doesn't, and nothing of them is kept.
fn an_agent_never_comes_back_without_the_users_own_settings() {
    let Some(lab) = Lab::if_installed("own-settings") else { return };
    let rules = r#"{"permissions":{"deny":["Bash"]}}"#;
    let file = lab.dir.join("rules.json");
    std::fs::write(&file, rules).unwrap();
    let id = lab.shell_with(&format!("env ANTHROPIC_BASE_URL=http://127.0.0.1:{} claude --settings {}", lab.port, file.display()));
    lab.turn(&id, "one");
    let (conversation, pid) = lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(6));
    lab.signal(pid, libc::SIGKILL);
    let back = wait(40, "it back", || lab.claudes().into_iter().find(|c| c.1 == conversation && c.0 != pid && c.2 == "idle"));
    let out = Command::new("/bin/ps").args(["-ww", "-o", "command=", "-p", &back.0.to_string()]).output().unwrap();
    let line = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(line.contains(&format!("--settings {}", file.display())) && !line.contains("claude-hooks.json"), "{line}");
    let id = lab.shell_with(&format!("claude --settings '{rules}'"));
    lab.turn(&id, "one");
    let (conversation, pid) = lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(6));
    lab.signal(pid, libc::SIGKILL);
    wait(20, "why it isn't back", || lab.came_back(&id).contains("its settings were on its command line").then_some(()));
    std::thread::sleep(Duration::from_secs(5));
    assert!(lab.on(&conversation).is_empty(), "{}", lab.screen(&id));
    let saved = std::fs::read_to_string(lab.dir.join("dino/sessions.json")).unwrap();
    assert!(!saved.contains("deny"), "{saved}");
}

/// An agent killed between a message's text and its Return, dinod held up just then: the message
/// isn't taken for sent, and goes to the one that comes back; its Return doesn't go to the shell.
fn a_message_whose_agent_dies_before_its_return_isnt_lost() {
    let Some(lab) = Lab::if_installed("before-return") else { return };
    let id = lab.shell_with("claude");
    lab.turn(&id, "one");
    let dinod = lab.dinod.as_ref().unwrap().id();
    // Its Return follows 150 ms after its text: on a busy machine it may have gone in before the kill,
    // and the message is said to have maybe not arrived. Then again.
    let mut after = vec![];
    for n in 0..3 {
        let (conversation, pid) = lab.idle_on(&id);
        std::thread::sleep(Duration::from_secs(4));
        let text = format!("from the phone {n}");
        std::thread::scope(|s| {
            let sent = Instant::now();
            s.spawn(|| lab.ask(json!({"type": "user_message", "id": id, "text": text, "from": "lab"})));
            std::thread::sleep(Duration::from_millis(60));
            lab.signal(dinod, libc::SIGSTOP);
            after.push(sent.elapsed());
            lab.signal(pid, libc::SIGKILL);
            std::thread::sleep(Duration::from_millis(1500));
            lab.signal(dinod, libc::SIGCONT);
        });
        let told = || lab.mcp("", &[("read_session", json!({"session": id}))]).remove(0).split("This may not have").skip(1).any(|t| t.contains(&text));
        let answered = within(40, || if lab.pong(&id).is_some_and(|(_, w)| w.starts_with(&text)) { Some(true) } else { told().then_some(false) });
        match answered {
            Some(true) => return assert_eq!(lab.on(&conversation).len(), 1),
            Some(false) => continue,
            None => panic!("neither given nor told of: {}\n{}", lab.session(&id), lab.screen(&id)),
        }
    }
    panic!("its Return had gone in each time, dinod held up {after:?} after it was sent: nothing was seen of an agent killed before it");
}

/// A message an agent that hangs didn't read is given once it reads again, whatever dinod did
/// meanwhile, and nobody is told otherwise.
#[test]
fn a_message_a_hung_agent_didnt_read_outlives_a_hand_over() {
    let Some(lab) = Lab::if_installed("hung-over") else { return };
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (conversation, pid) = lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(4));
    lab.signal(pid, libc::SIGSTOP);
    let r = lab.ask(json!({"type": "user_message", "id": id, "text": "from the phone", "from": "lab"}));
    assert!(r["type"] == "queued" && r["why"].as_str().unwrap_or_default().contains("isn't reading"), "{r}");
    // Tried again from the queue 30 s later, which takes 5 s to fail.
    std::thread::sleep(Duration::from_secs(40));
    lab.dino(&["restart"]);
    std::thread::sleep(Duration::from_secs(2));
    let waits = lab.queued(&id);
    lab.signal(pid, libc::SIGCONT);
    let given = || lab.prompts(&conversation).iter().filter(|p| *p == "from the phone").count();
    assert!(within(60, || (given() > 0).then_some(())).is_some(), "not given ({waits} waited): {}\n{}", lab.session(&id), lab.screen(&id));
    std::thread::sleep(Duration::from_secs(3));
    let read = lab.mcp("", &[("read_session", json!({"session": id}))]).remove(0);
    assert!(given() == 1 && lab.on(&conversation) == [pid] && !read.contains("may not have") && !read.contains("not sent"), "{read}");
}

/// `dino new` piped prints only the id, of the session it started or the one there already, which it
/// says on stderr; a dinod it has to start first included, whose sessions come back with it. Refused,
/// it exits 1 with why.
#[test]
fn new_says_when_its_prompt_went_to_a_session_already_there() {
    let Some(mut lab) = Lab::if_installed("new-says") else { return };
    let new = |lab: &Lab, args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dino"));
        lab.env(&mut c);
        let out = c.current_dir(lab.proj()).args(["new", "claude"]).args(args).output().unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        eprintln!("{args:?}: {:?} {:?} {:?}", out.status.code(), text(&out.stdout), text(&out.stderr));
        (out.status.code().unwrap(), text(&out.stdout), text(&out.stderr))
    };
    let there = |id: &str| (0, format!("{id}\n"), format!("given to session {id}, which has that conversation open\n"));
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    let (c, _) = lab.idle_on(&id);
    assert_eq!(new(&lab, &["-p", "--resume", &c, "two"]), there(&id));
    let (code, out, err) = new(&lab, &["-p", "--resume", &c]);
    assert!(code == 1 && out.is_empty() && err.contains("no prompt here to give it"), "{err}");
    wait(30, "it given", || lab.prompts(&c).contains(&"two".to_string()).then_some(()));
    // dinod down: it's started, and the session is back on that conversation.
    lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(6));
    lab.stop();
    assert_eq!(new(&lab, &["-p", "--resume", &c, "three"]), there(&id));
    wait(60, "it given", || lab.prompts(&c).contains(&"three".to_string()).then_some(()));
    // Suspended in its shell, and open outside dino.
    let sh = lab.shell_with("claude");
    lab.turn(&sh, "one");
    let (held, _) = lab.idle_on(&sh);
    std::thread::sleep(Duration::from_secs(3));
    lab.keys(&sh, &["\u{1a}"]);
    wait(20, "a plain shell", || lab.session(&sh)["inside"].is_null().then_some(()));
    std::thread::sleep(Duration::from_secs(2));
    let (code, out, err) = new(&lab, &["-p", "--resume", &held, "x"]);
    assert!(code == 1 && out.is_empty() && err.contains(&format!("that conversation runs in dino session {sh}")), "{err}");
    lab.ask(json!({"type": "kill", "id": id}));
    wait(20, "it gone", || lab.on(&c).is_empty().then_some(()));
    lab.outside("out", &["--resume", &c]);
    wait(30, "it outside", || (lab.on(&c).len() == 1).then_some(()));
    std::thread::sleep(Duration::from_secs(2));
    let (code, out, err) = new(&lab, &["-p", "--resume", &c, "x"]);
    assert!(code == 1 && out.is_empty() && err.contains("that conversation runs "), "{err}");
    // One of its own: only the id.
    let (code, out, err) = new(&lab, &["-p", "hello"]);
    assert!(code == 0 && err.is_empty() && lab.session(out.trim())["headless"] == true, "{out} {err}");
}

/// A one-off run cut short, by dinod's crash or `dino stop`, isn't one that finished, for a script
/// that asks `dino ls`; one that did finish stays so.
#[test]
fn a_run_cut_short_isnt_listed_as_finished() {
    let Some(mut lab) = Lab::if_installed("cut-short") else { return };
    let status = |lab: &Lab, id: &str| {
        let all: Vec<Value> = serde_json::from_slice(&lab.dino(&["ls", "--json"]).stdout).unwrap();
        all.into_iter().find(|s| s["id"] == id).map(|s| s["status"].as_str().unwrap().to_string()).unwrap_or_default()
    };
    let done = lab.new_session("claude", &["-p", "hello"]);
    wait(30, "it finished", || (status(&lab, &done) == "ended").then_some(()));
    for crash in [true, false] {
        let cut = lab.new_session("claude", &["-p", "SLEEP 60"]);
        // Long enough that all of them are saved.
        std::thread::sleep(Duration::from_secs(7));
        assert_eq!(status(&lab, &cut), "working");
        if crash {
            lab.crash(false)
        } else {
            lab.stop()
        }
        lab.start();
        wait(20, "it listed", || (!status(&lab, &cut).is_empty()).then_some(()));
        assert_eq!((status(&lab, &cut), status(&lab, &done)), ("exited".into(), "ended".into()), "crash: {crash}");
        lab.dino(&["restart"]);
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!((status(&lab, &cut), status(&lab, &done)), ("exited".into(), "ended".into()), "handed over, crash: {crash}");
    }
}

/// An old, long conversation comes back in full, whatever took its agent down, in its row and in the
/// shell it was typed in: Claude Code would ask first whether to go on from a summary, with that
/// chosen, and wait there with nobody at the Mac.
fn an_old_long_conversation_comes_back_in_full() {
    let Some(mut lab) = Lab::if_installed("in-full") else { return };
    lab.asks_in_full();
    let started = |lab: &Lab, typed: bool| {
        let id = if typed { lab.shell_with("claude") } else { lab.new_session("claude", &[]) };
        lab.turn(&id, "one");
        lab.turn(&id, "two");
        let (c, pid) = lab.idle_on(&id);
        // Long enough that it's saved.
        std::thread::sleep(Duration::from_secs(4));
        (id, c, pid)
    };
    // As a plain `claude --resume` has it.
    let (id, c, _) = started(&lab, false);
    lab.ask(json!({"type": "kill", "id": id}));
    wait(20, "it gone", || lab.on(&c).is_empty().then_some(()));
    lab.long_ago(&c);
    lab.outside("asks", &["--resume", &c]);
    wait(60, "its question", || lab.outside_screen("asks").contains("Resume from summary").then_some(()));
    for way in ["killed", "restarted", "resumed"] {
        for typed in [false, true] {
            let (id, c, pid) = started(&lab, typed);
            match way {
                "restarted" => lab.stop(),
                "resumed" => {
                    lab.send(&id, "/exit");
                    wait(20, "it ended", || lab.on(&c).is_empty().then_some(()));
                    std::thread::sleep(Duration::from_secs(3));
                }
                _ => {}
            }
            lab.long_ago(&c);
            match way {
                "restarted" => lab.start(),
                "resumed" => assert_eq!(lab.ask(json!({"type": "resume", "id": id}))["type"], "ok"),
                _ => {
                    lab.signal(pid, libc::SIGKILL);
                    wait(10, "it gone", || (!lab.claudes().iter().any(|c| c.0 == pid)).then_some(()));
                }
            }
            lab.ask(json!({"type": "user_message", "id": id, "text": "three", "from": "lab"}));
            let answer = within(30, || lab.pong(&id).filter(|(_, w)| w == "three"));
            assert_eq!(answer.map(|a| a.0), Some(3), "{way}, typed: {typed}: {}\n{}", lab.session(&id)["activity"], lab.screen(&id));
            lab.ask(json!({"type": "kill", "id": id}));
        }
    }
}

/// A message goes in once the agent's own turn is over, whatever its subagents and background commands
/// still do: always at their model, or on a long command with a line that never stops moving.
fn a_message_goes_in_while_subagents_work() {
    let Some(lab) = Lab::if_installed("subagents") else { return };
    std::thread::scope(|all| {
        for (n, doing) in [["CALLING AGENT", "CALLING AGENT"], ["LONG COMMAND LINE", "SLEEPING AGENT"]].into_iter().cycle().take(4).enumerate() {
            let lab = &lab;
            all.spawn(move || {
                let mode = "acceptEdits";
                let id = if n < 2 { lab.shell_with(&format!("claude --permission-mode {mode}")) } else { lab.new_session("claude", &["--permission-mode", mode]) };
                lab.turn(&id, "one");
                let (c, _) = lab.idle_on(&id);
                let state = || lab.session(&id)["activity"].as_str().unwrap_or_default().to_string();
                for what in doing {
                    lab.send(&id, what);
                    std::thread::sleep(Duration::from_secs(3));
                }
                wait(20, "it waiting on them", || ["waiting:2 agents", "waiting:1 agent, 1 command"].contains(&state().as_str()).then_some(()));
                for text in ["first", "second"] {
                    let r = lab.ask(json!({"type": "user_message", "id": id, "text": text, "from": "lab"}));
                    let given = within(8, || lab.pong(&id).filter(|(_, w)| w == text));
                    assert!(given.is_some(), "{doing:?}, {text}: {r} {}\n{}", lab.session(&id), lab.screen(&id));
                    // (Its answer is on screen a moment before its turn is over.)
                    assert!(within(5, || state().starts_with("waiting:").then_some(())).is_some(), "they go on: {}", state());
                }
                assert_eq!(lab.prompts(&c).iter().filter(|p| ["first", "second"].contains(&p.as_str())).count(), 2);
            });
        }
    });
}

/// Words left in Claude's input are seen there until they're sent or deleted: a subagent's report
/// starts a turn that doesn't take them, and a message sent then was put behind them ("us/reload").
fn a_draft_is_one_until_its_sent_or_deleted() {
    let Some(lab) = Lab::if_installed("draft") else { return };
    let mode = ["--permission-mode", "acceptEdits"];
    for id in [lab.shell_with(&format!("claude {}", mode.join(" "))), lab.new_session("claude", &mode)] {
        lab.turn(&id, "one");
        let (c, _) = lab.idle_on(&id);
        lab.send(&id, "BACKGROUND AGENT");
        std::thread::sleep(Duration::from_secs(3));
        lab.keys(&id, &["us"]);
        wait(30, "its report answered", || lab.pong(&id).filter(|p| p.0 > 2));
        lab.idle_on(&id);
        lab.dino(&["restart"]);
        std::thread::sleep(Duration::from_secs(5));
        let say = |text: &str| lab.ask(json!({"type": "user_message", "id": id, "text": text, "from": "lab"}));
        let r = say("hello");
        assert!(r["why"].as_str().is_some_and(|w| w.contains("unsent text")), "{r}\n{}", lab.screen(&id));
        std::thread::sleep(Duration::from_secs(4));
        lab.keys(&id, &["\r"]);
        wait(20, "both given", || (lab.prompts(&c).ends_with(&["us".into(), "hello".into()])).then_some(()));
        lab.idle_on(&id);
        // Deleted by hand: nothing's left for a message to wait for.
        lab.keys(&id, &["no", "\u{7f}", "\u{7f}"]);
        std::thread::sleep(Duration::from_secs(2));
        say("again");
        wait(10, "it given", || lab.prompts(&c).last().is_some_and(|p| p == "again").then_some(()));
        lab.ask(json!({"type": "kill", "id": id}));
    }
}

/// A Claude typed in csh, which takes no `NAME=value` before a command, comes back there all the same.
#[test]
fn a_typed_claude_comes_back_in_csh() {
    SHELL.set("/bin/csh");
    let Some(mut lab) = Lab::if_installed("csh") else { return };
    let path = format!("setenv PATH {}:$PATH\nsetenv ANTHROPIC_BASE_URL http://127.0.0.1:{}\n", lab.dir.join("bin").display(), lab.port);
    std::fs::write(lab.dir.join("home/.cshrc"), path).unwrap();
    let id = lab.new_session("shell", &[]);
    std::thread::sleep(Duration::from_secs(5));
    lab.send(&id, "claude");
    lab.turn(&id, "one");
    let (c, _) = lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(5));
    lab.stop();
    lab.start();
    wait(60, "it back", || (lab.on(&c).len() == 1).then_some(()));
    assert_eq!(lab.turn(&id, "back"), 2);
}

/// The lab stops only what's its own: not a process that has the number of one of its Claudes, nor
/// one that names its folder.
#[test]
fn the_lab_stops_nothing_that_isnt_its_own() {
    let Some(lab) = Lab::if_installed("own") else { return };
    lab.new_session("claude", &[]);
    let own = wait(30, "its Claude", || lab.claudes().first().map(|c| c.0));
    std::fs::write(lab.dir.join("log"), "").unwrap();
    let mut others = [Command::new("/bin/sleep").arg("60").spawn().unwrap(), Command::new("/usr/bin/tail").arg("-f").arg(lab.dir.join("log")).spawn().unwrap()];
    for o in &others {
        let file = json!({"pid": o.id(), "sessionId": "gone", "status": "idle", "kind": "interactive"});
        std::fs::write(lab.dir.join(format!("home/.claude/sessions/{}.json", o.id())), file.to_string()).unwrap();
    }
    assert!(lab.ours(own) && lab.claudes().iter().all(|c| c.0 == own), "{:?}", lab.claudes());
    let dir = lab.dir.clone();
    drop(lab);
    assert!(others.iter_mut().all(|o| o.try_wait().unwrap().is_none()), "they run on");
    wait(10, "its own stopped", || (!in_lab(&dir, own)).then_some(()));
    for o in &mut others {
        o.kill().unwrap();
        o.wait().unwrap();
    }
}

/// What Claude suggests in its empty input, in grey, isn't a draft: one typed over it and deleted, or
/// an earlier prompt looked at, held back every message after it. What's typed there is one still.
fn what_claude_suggests_in_its_input_is_no_draft() {
    let Some(lab) = Lab::if_installed("grey") else { return };
    let settings = json!({"permissions": {"allow": ["Bash"]}, "skipDangerousModePermissionPrompt": true, "autoUpdates": false, "promptSuggestionEnabled": true, "env": {"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "", "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION": "1"}});
    std::fs::write(lab.dir.join("home/.claude/settings.json"), settings.to_string()).unwrap();
    for id in [lab.shell_with("claude"), lab.new_session("claude", &[])] {
        for text in ["one", "two", "three"] {
            lab.turn(&id, text);
        }
        let (c, _) = lab.idle_on(&id);
        // Claude doesn't suggest something after every turn: then another is asked for.
        let suggested = || within(20, || lab.screen(&id).lines().any(|l| l.starts_with('❯') && l.contains("run the tests again")).then_some(())).is_some();
        let grey = || {
            for _ in 0..3 {
                if suggested() {
                    return;
                }
                lab.turn(&id, "more");
            }
            panic!("never a suggestion:\n{}", lab.screen(&id));
        };
        for (n, keys) in [&["no", "\u{7f}", "\u{7f}"][..], &["word", "\u{15}"], &["\u{1b}[A", "\u{1b}[B"]].iter().enumerate() {
            grey();
            lab.keys(&id, keys);
            grey();
            if n == 0 {
                lab.dino(&["restart"]);
                std::thread::sleep(Duration::from_secs(4));
            }
            std::thread::sleep(Duration::from_secs(2));
            let text = format!("message {n}");
            let r = lab.ask(json!({"type": "user_message", "id": id, "text": text, "from": "lab"}));
            let given = within(15, || lab.prompts(&c).contains(&text).then_some(()));
            assert!(given.is_some(), "{keys:?}: {r}\n{}", lab.screen(&id));
            wait(20, "it answered", || lab.pong(&id).filter(|(_, w)| *w == text));
        }
        grey();
        lab.keys(&id, &["r"]);
        std::thread::sleep(Duration::from_secs(3));
        let r = lab.ask(json!({"type": "user_message", "id": id, "text": "last", "from": "lab"}));
        assert!(r["why"].as_str().is_some_and(|w| w.contains("unsent text")), "{r}\n{}", lab.screen(&id));
        lab.keys(&id, &["\r"]);
        wait(20, "both given", || lab.prompts(&c).ends_with(&["r".into(), "last".into()]).then_some(()));
        lab.ask(json!({"type": "kill", "id": id}));
    }
}

/// A message is only ever typed where it's a message: while Claude's input is in its `!` mode or vim's
/// visual one, or has a draft back that was put aside (Ctrl-S), it waits, whoever sends it, and they're
/// told why; it goes in, once, as the input is for messages again.
fn a_message_waits_while_the_input_is_for_something_else() {
    let Some(lab) = Lab::if_installed("input-mode") else { return };
    let settings = json!({"permissions": {"allow": ["Bash"]}, "skipDangerousModePermissionPrompt": true, "autoUpdates": false, "editorMode": "vim"});
    std::fs::write(lab.dir.join("home/.claude/settings.json"), settings.to_string()).unwrap();
    for id in [lab.shell_with("claude"), lab.new_session("claude", &[])] {
        lab.turn(&id, "one");
        let (c, _) = lab.idle_on(&id);
        let say = |text: &str| lab.ask(json!({"type": "user_message", "id": id, "text": text, "from": "lab"}));
        let times = |text: &str| lab.prompts(&c).iter().filter(|p| **p == text).count();
        let press = |keys: &[&str]| {
            for k in keys {
                lab.keys(&id, &[k]);
                std::thread::sleep(Duration::from_millis(700));
            }
        };
        for (n, (into, out, why)) in [(&["!", "\r"][..], &["\u{7f}"][..], "its ! mode"), (&["\u{1b}", "v"], &["\u{1b}", "i"], "visual mode")].into_iter().enumerate() {
            press(into);
            std::thread::sleep(Duration::from_millis(1500));
            let ran = lab.dir.join(format!("RAN-{id}-{n}"));
            let text = format!("touch {}", ran.display());
            let r = say(&text);
            assert!(r["why"].as_str().is_some_and(|w| w.contains(why)), "{r}\n{}", lab.screen(&id));
            // Another agent is told, and so is what types without asking first.
            let told = lab.mcp("", &[("send_message", json!({"session": id, "text": text}))]).remove(0);
            assert!(told.contains(why), "{told}");
            let typed = lab.ask(json!({"type": "send_input", "id": id, "text": text, "submit": true}));
            assert!(typed["message"].as_str().is_some_and(|w| w.contains(why)), "{typed}");
            std::thread::sleep(Duration::from_secs(4));
            assert!(!ran.exists() && times(&text) == 0 && lab.queued(&id) == 1, "{}", lab.screen(&id));
            press(out);
            wait(20, "it given", || (times(&text) == 1).then_some(()));
            wait(20, "it answered", || lab.pong(&id).filter(|(_, w)| w.starts_with("touch")));
            lab.idle_on(&id);
            assert!(!ran.exists());
        }
        // Put aside, a draft is back as the next message goes: the one after waits for it.
        press(&["my half", "\u{13}"]);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(say("first")["type"], "ok");
        wait(20, "it given", || (times("first") == 1).then_some(()));
        lab.idle_on(&id);
        std::thread::sleep(Duration::from_secs(2));
        let r = say("second");
        assert!(r["why"].as_str().is_some_and(|w| w.contains("unsent text")), "{r}\n{}", lab.screen(&id));
        press(&["\r"]);
        wait(20, "both given", || lab.prompts(&c).ends_with(&["my half".into(), "second".into()]).then_some(()));
        lab.ask(json!({"type": "kill", "id": id}));
    }
}

/// What an agent has for another is a message there, by each way it has to give one; one that would be
/// a command, by how it begins, isn't taken, and the sender is told what to do. The user's own are as
/// they type them.
fn what_an_agent_sends_another_is_a_message() {
    let Some(lab) = Lab::if_installed("words") else { return };
    let peer = lab.new_session("claude", &[]);
    let shell = lab.new_session("shell", &[]);
    lab.turn(&peer, "one");
    let id = lab.shell_with("claude");
    lab.turn(&id, "one");
    let (c, _) = lab.idle_on(&id);
    let file = |n: usize| lab.dir.join(format!("FILE-{n}"));
    let prompts = || lab.prompts(&c).len();
    let send = |text: &str| lab.mcp(&peer, &[("send_message", json!({"session": id, "text": text}))]).remove(0);
    let cli = |from: &str, text: &str| {
        let mut dino = Command::new(lab.dir.join("bin/dino"));
        lab.env(&mut dino);
        let out = dino.env("DINO_SESSION", from).current_dir(lab.proj()).args(["new", "claude", "--resume", &c, text]).output().unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    std::thread::sleep(Duration::from_secs(2));
    let before = prompts();
    let touch = |n: usize| format!("touch {}", file(n).display());
    for (n, text) in [format!("!{}", touch(0)), format!(" \n\t!{}", touch(1)), format!("\u{200b}!{}", touch(2)), "/clear".into(), "\u{feff} /clear".into()].into_iter().enumerate() {
        for told in [send(&text), cli(&peer, &text)] {
            assert!(told.contains("put a word before it"), "{text:?}: {told}");
        }
        let new = lab.mcp(&peer, &[("create_session", json!({"agent": "claude", "cwd": lab.proj(), "prompt": text}))]).remove(0);
        assert!(new.contains("put a word before it"), "{text:?}: {new}");
        assert!(!file(n).exists());
    }
    lab.dino(&["restart"]);
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!((prompts(), lab.queued(&id), lab.idle_on(&id).0.as_str()), (before, 0, c.as_str()), "none given, then or later");
    // Only how it begins counts.
    let text = format!("look at /tmp first\n!{}\n/clear", touch(3));
    assert!(send(&text).starts_with("Sent"));
    wait(20, "it given", || lab.prompts(&c).last().is_some_and(|p| p.starts_with("look at /tmp")).then_some(()));
    lab.idle_on(&id);
    std::thread::sleep(Duration::from_secs(3));
    assert!(!file(3).exists() && lab.idle_on(&id).0 == c);
    // The user's, from their own shell.
    let said = cli(&shell, &format!("!{}", touch(4)));
    wait(20, "it run", || file(4).exists().then_some(()));
    assert!(!said.contains("put a word"), "{said}");
}

/// A message as phones write them, with direction marks around names and numbers, or with something
/// unseen Claude wants looked at before it sends it, arrives, once and by itself, before the next.
fn a_message_from_a_phone_arrives_by_itself() {
    let Some(lab) = Lab::if_installed("phone") else { return };
    for id in [lab.shell_with("claude"), lab.new_session("claude", &[])] {
        lab.turn(&id, "one");
        let (c, _) = lab.idle_on(&id);
        let long = format!("\u{200b}long {}", "a line of it\n".repeat(30));
        let texts = [
            "\u{200e}forwarded",
            "call \u{2068}Lars\u{2069} on \u{202a}+47 22 22\u{202c} back",
            "\u{feff}from a file",
            "\u{200b}spaced",
            "\u{2060}joined",
            "\u{3164}filled",
            "می\u{200c}خواهم 👨\u{200d}👩\u{200d}👧 ❤\u{fe0f}",
            long.as_str(),
        ];
        for (n, text) in texts.iter().enumerate() {
            let r = lab.ask(json!({"type": "user_message", "id": id, "text": format!("{text} {n}"), "from": "lab"}));
            assert!(r["type"] == "ok" || r["type"] == "queued", "{text:?}: {r}");
            let given = within(20, || (lab.prompts(&c).len() == n + 2).then_some(()));
            assert!(given.is_some(), "{text:?}: {r}\n{}", lab.screen(&id));
            lab.idle_on(&id);
        }
        let all = lab.prompts(&c);
        assert!(all.iter().skip(1).enumerate().all(|(n, p)| p.trim_end().trim_end_matches("</pasted_content>").contains(&n.to_string())), "{all:?}");
        assert!(all[2].contains("call Lars on +47 22 22 back") && all[7].contains("می\u{200c}خواهم 👨\u{200d}👩\u{200d}👧"), "{all:?}");
        lab.ask(json!({"type": "kill", "id": id}));
    }
}

/// Claude slow to take a message's Return (a busy Mac; here it's stopped a while as the words show):
/// it's given the message once, nothing dino presses answers the question it leads to, and where the
/// sender is told before it went, that it may not have arrived.
fn a_slow_claude_is_given_a_message_once() {
    let Some(lab) = Lab::if_installed("slow") else { return };
    // One dino started: a shell takes a stopped one for suspended.
    let id = lab.new_session("claude", &[]);
    lab.turn(&id, "one");
    // Return goes 150 ms after the words are read: seen, and Claude stopped, before it as a rule.
    let mut in_time = [false; 2];
    for (n, stopped) in [2u64, 10, 3, 10, 4, 10].into_iter().enumerate() {
        let (c, pid) = lab.idle_on(&id);
        std::thread::sleep(Duration::from_secs(2));
        let text = format!("ASK {n}");
        let asked = Instant::now();
        let r = std::thread::scope(|s| {
            let r = s.spawn(|| lab.ask(json!({"type": "user_message", "id": id, "text": text, "from": "lab"})));
            let since = Instant::now();
            while !lab.screen(&id).contains(&text) {
                assert!(since.elapsed().as_secs() < 10, "the words");
                std::thread::sleep(Duration::from_millis(2));
            }
            lab.signal(pid, libc::SIGSTOP);
            std::thread::sleep(Duration::from_secs(stopped));
            lab.signal(pid, libc::SIGCONT);
            r.join().unwrap()
        });
        let told = r["message"].as_str().unwrap_or_default().to_string();
        in_time[usize::from(stopped == 10)] |= if stopped == 10 { told.contains("may not") } else { asked.elapsed().as_secs() >= stopped };
        eprintln!("stopped {stopped} s, answered after {:?}: {r}", asked.elapsed());
        assert!(r["type"] == "ok" || told.contains("may not have arrived"), "{r}");
        let asks = || lab.claudes().iter().any(|x| x.0 == pid && x.2 == "waiting");
        wait(20, "its question", || asks().then_some(()));
        std::thread::sleep(Duration::from_secs(6));
        assert!(asks(), "answered by nobody: {r}\n{}", lab.screen(&id));
        assert_eq!(lab.prompts(&c).iter().filter(|p| **p == text).count(), 1, "{r}\n{}", lab.screen(&id));
        lab.keys(&id, &["\u{1b}"]);
        lab.idle_on(&id);
        // What stood there has gone: the next goes in by itself, on its own.
        let next = format!("after {n}");
        std::thread::sleep(Duration::from_secs(2));
        lab.ask(json!({"type": "user_message", "id": id, "text": next, "from": "lab"}));
        wait(20, "the next", || (lab.prompts(&c).last() == Some(&next)).then_some(()));
    }
    assert_eq!(in_time, [true; 2], "stopped before Return, once at least for each");
}
