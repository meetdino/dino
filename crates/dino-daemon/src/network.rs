//! Reason Network, where this Mac has it: the address each session's agent is reached at there,
//! for the app to offer to copy.
//!
//! Reason Network names its sessions itself, and the name changes (once the agent has titled its
//! conversation, or on a rename). Its list doesn't say which conversation a name is; asked as a
//! session (`REASON_NETWORK_AGENT`, `REASON_NETWORK_SESSION`) it marks that one. So each session
//! is asked for on its own, once a minute. Nothing is asked where it isn't installed, or while it
//! isn't running: a question would start it.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::{Daemon, Session};

/// How long an answer stands, an address or none (a session not on the network yet).
const EVERY: Duration = Duration::from_secs(60);
/// The longest one question may take (it takes some 50 ms).
const WAIT: Duration = Duration::from_secs(5);

/// A session's conversation and what Reason Network said of it, and when.
struct Known {
    conversation: String,
    address: Option<String>,
    at: Instant,
}

/// Session id → its address on Reason Network.
#[derive(Default)]
pub(crate) struct Addresses(Mutex<HashMap<String, Known>>);

impl Addresses {
    /// Session `id`'s address, as last told for `conversation` (another conversation's isn't its).
    pub(crate) fn of(&self, id: &str, conversation: &str) -> Option<String> {
        self.0.lock().unwrap().get(id).filter(|k| k.conversation == conversation).and_then(|k| k.address.clone())
    }

    /// Ask `bin` for each of `sessions` (id, agent as Reason Network names it, conversation) whose
    /// answer is older than `EVERY` or another conversation's, and forget the sessions not among
    /// them. Each is asked only while Reason Network is `running`, looked at just before: the
    /// round ends where it isn't (a round can take a while, and it may stop meanwhile).
    fn refresh(&self, bin: &Path, running: impl Fn() -> bool, sessions: &[(String, &'static str, String)]) {
        self.0.lock().unwrap().retain(|id, _| sessions.iter().any(|(s, ..)| s == id));
        for (id, agent, conversation) in sessions {
            let fresh = self.0.lock().unwrap().get(id).is_some_and(|k| &k.conversation == conversation && k.at.elapsed() < EVERY);
            if fresh {
                continue;
            }
            if !running() {
                return;
            }
            // Not answered (it couldn't be run, or took too long): what was known stands.
            let Some(address) = ask(bin, agent, conversation) else { continue };
            self.0.lock().unwrap().insert(id.clone(), Known { conversation: conversation.clone(), address, at: Instant::now() });
        }
    }
}

/// Reason Network's folder, where its installer puts it.
fn folder() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".reason")
}

/// Whether Reason Network is running: its daemon takes a connection at `socket`. Asked first,
/// each time, since its program starts the daemon when it finds none: one its person stopped
/// would be back, and started from here it would run with what `ask` gives the question.
fn running(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// The agent as Reason Network names it, for the ones it can be asked as.
fn agent_name(agent: &str) -> Option<&'static str> {
    match agent.trim_end_matches("-free") {
        "claude" => Some("claude-code"),
        "codex" => Some("codex"),
        _ => None,
    }
}

/// What `s` is asked as: its agent and conversation, while it runs on this Mac.
fn asked_as(s: &Session) -> Option<(&'static str, String)> {
    if s.host.is_some() || s.pane.is_exited() {
        return None;
    }
    let conversation = conversation(s)?;
    Some((agent_name(&s.agent_now())?, conversation))
}

/// Its agent's conversation: its own, or that of the agent typed into its shell.
pub(crate) fn conversation(s: &Session) -> Option<String> {
    let own = s.agent_session.lock().unwrap().clone();
    own.or_else(|| s.typed().map(|f| f.session_id)).filter(|c| !c.trim().is_empty())
}

/// `bin`'s answer for `agent`'s `conversation`: its address (`Some(None)`: it isn't on the
/// network), or `None` when `bin` gave no answer. Run with nothing of dinod's environment, so it
/// takes no other session for the one asking.
fn ask(bin: &Path, agent: &str, conversation: &str) -> Option<Option<String>> {
    let mut cmd = Command::new(bin);
    cmd.args(["who", "--json"]).env_clear().env("PATH", "/usr/bin:/bin").env("REASON_NETWORK_AGENT", agent).env("REASON_NETWORK_SESSION", conversation);
    if let Some(home) = std::env::var_os("HOME") {
        cmd.env("HOME", home);
    }
    let (ok, out) = timed(&mut cmd, WAIT)?;
    ok.then(|| address(&out)).flatten()
}

/// Run `cmd` (stdin empty, stderr dropped) for at most `most`: whether it succeeded and its output,
/// or `None` when it couldn't start or had to be stopped.
fn timed(cmd: &mut Command, most: Duration) -> Option<(bool, String)> {
    let deadline = Instant::now() + most;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    // Read on the side, so a long answer can't fill the pipe while this waits.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut out = vec![];
        let _ = stdout.read_to_end(&mut out);
        let _ = tx.send(out);
    });
    let out = rx.recv_timeout(most).ok();
    loop {
        match child.try_wait() {
            // Done, though something it started may still hold its output (none then).
            Ok(Some(status)) => return Some((status.success(), out.map(|o| String::from_utf8_lossy(&o).into_owned()).unwrap_or_default())),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            // Still running (never reaped, so the pid is still its own): stop it.
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// The address in a `who --json` answer: the one session it marks as the asker's, as
/// `person/name@machine`, which reaches it from any machine on the network. `None` for an answer
/// that isn't one; `Some(None)` for one that marks no session, or more than one.
fn address(answer: &str) -> Option<Option<String>> {
    let v: serde_json::Value = serde_json::from_str(answer).ok()?;
    let mine: Vec<&serde_json::Value> = v["sessions"].as_array()?.iter().filter(|s| s["is_me"] == true).collect();
    let [s] = mine[..] else { return Some(None) };
    let (address, machine) = (s["address"].as_str().unwrap_or_default().trim(), s["machine"].as_str().unwrap_or_default().trim());
    Some(match (address, machine) {
        ("", _) => None,
        (a, m) if m.is_empty() || a.contains('@') => Some(a.to_string()),
        (a, m) => Some(format!("{a}@{m}")),
    })
}

/// Every few seconds: ask for the sessions due (see `Addresses::refresh`), so a new session's
/// address is there soon after it joins.
pub(crate) fn watch(d: &Daemon) {
    let (bin, socket) = (folder().join("bin/reason-network"), folder().join("network/network.sock"));
    loop {
        std::thread::sleep(Duration::from_secs(10));
        // Gone (uninstalled, or stopped): nothing is offered. Stopped mid-round, what was known
        // stands until the next look, here.
        if !bin.is_file() || !running(&socket) {
            d.network.0.lock().unwrap().clear();
            continue;
        }
        let live = d.sessions.lock().unwrap().clone();
        let sessions: Vec<_> = live.iter().filter_map(|s| asked_as(s).map(|(agent, conversation)| (s.id.clone(), agent, conversation))).collect();
        d.network.refresh(&bin, || running(&socket), &sessions);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const ANSWER: &str = r#"{"team":"t","person":"ada","machine":"ada-mac","machines":[],"sessions":[
        {"address":"ada/api-claude","name":"api-claude","person":"ada","machine":"ada-mac","agent":"claude-code","cwd":"/w/api","status":"busy","is_me":false},
        {"address":"ada/api-fix-the-login","name":"api-fix-the-login","person":"ada","machine":"ada-mac","agent":"claude-code","cwd":"/w/api","status":"idle","is_me":true},
        {"address":"bo/web-codex","name":"web-codex","person":"bo","machine":"bo-linux","agent":"codex","cwd":"/w/web","status":"idle","is_me":false}]}"#;

    #[test]
    fn the_address_is_the_marked_sessions_with_its_machine() {
        assert_eq!(address(ANSWER), Some(Some("ada/api-fix-the-login@ada-mac".into())));
        // No session marked (it isn't on the network), or two (never one to guess from): none.
        assert_eq!(address(&ANSWER.replace("\"is_me\":true", "\"is_me\":false")), Some(None));
        assert_eq!(address(&ANSWER.replace("\"is_me\":false", "\"is_me\":true")), Some(None));
        // Not an answer (an error's text, an older build's): nothing learned.
        assert_eq!(address("reason-network: no network joined"), None);
        assert_eq!(address("{}"), None);
        // One that already names its machine is left as it is.
        assert_eq!(address(&ANSWER.replace("ada/api-fix-the-login\"", "ada/api-fix-the-login@ada-mac\"")), Some(Some("ada/api-fix-the-login@ada-mac".into())));
    }

    #[test]
    fn it_runs_only_while_its_daemon_takes_a_connection() {
        // In /tmp, not the tests' own temporary folder: a socket's path is at most 104 bytes.
        let socket = PathBuf::from(format!("/tmp/dino-network-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        assert!(!running(&socket), "never started");
        let daemon = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(running(&socket));
        // Stopped, its socket's file left behind. A process another test forks meanwhile has the
        // listener too, until it runs its program: stopped a moment after, as here.
        // SAFETY: a copy of a descriptor `daemon` owns, closed once, below.
        let copy = unsafe { libc::dup(std::os::fd::AsRawFd::as_raw_fd(&daemon)) };
        drop(daemon);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            // SAFETY: the copy above, closed only here.
            unsafe { libc::close(copy) };
        });
        let stopped = (0..200).any(|_| {
            !running(&socket) || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            }
        });
        assert!(socket.exists() && stopped);
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn only_agents_reason_network_can_be_asked_as() {
        assert_eq!(agent_name("claude"), Some("claude-code"));
        assert_eq!(agent_name("claude-free"), Some("claude-code"));
        assert_eq!(agent_name("codex"), Some("codex"));
        assert_eq!(agent_name("shell"), None);
        assert_eq!(agent_name("pi"), None);
    }

    /// A stand-in for Reason Network's program: it answers as the real one does for the session it
    /// is asked as, marks none for a conversation it doesn't know, fails for `down`, and writes
    /// each question (and whether anything of the caller's environment came along) to `asked`.
    fn stand_in(dir: &Path) -> PathBuf {
        let bin = dir.join("reason-network");
        let script = format!(
            r#"#!/bin/sh
echo "$1 $2 $REASON_NETWORK_AGENT $REASON_NETWORK_SESSION ${{CARGO_MANIFEST_DIR:-clean}}" >> "{asked}"
[ "$REASON_NETWORK_SESSION" = down ] && {{ echo "reason-network: can't reach the daemon" >&2; exit 1; }}
me=false; [ "$REASON_NETWORK_AGENT:$REASON_NETWORK_SESSION" = "claude-code:conv-1" ] && me=true
other=false; [ "$REASON_NETWORK_AGENT:$REASON_NETWORK_SESSION" = "codex:thread-2" ] && other=true
name=api-claude; [ -f "{renamed}" ] && name=api-fix-the-login
echo "{{\"person\":\"ada\",\"machine\":\"ada-mac\",\"sessions\":["
echo " {{\"address\":\"ada/$name\",\"machine\":\"ada-mac\",\"agent\":\"claude-code\",\"is_me\":$me}},"
echo " {{\"address\":\"ada/api-codex\",\"machine\":\"ada-mac\",\"agent\":\"codex\",\"is_me\":$other}}]}}"
"#,
            asked = dir.join("asked").display(),
            renamed = dir.join("renamed").display(),
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[test]
    fn each_session_is_asked_as_itself_and_again_only_when_due() {
        let dir = std::env::temp_dir().join(format!("dino-network-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = stand_in(&dir);
        let asked = || std::fs::read_to_string(dir.join("asked")).unwrap_or_default().lines().map(String::from).collect::<Vec<_>>();
        // "clean": nothing of dinod's own environment went along (cargo's is in this test's). An
        // agent's variables there would make Reason Network take that agent's session for the
        // one asking.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());

        let known = Addresses::default();
        let sessions = vec![
            ("1".to_string(), "claude-code", "conv-1".to_string()),
            ("2".to_string(), "codex", "thread-2".to_string()),
            ("3".to_string(), "claude-code", "conv-unknown".to_string()),
            ("4".to_string(), "claude-code", "down".to_string()),
        ];
        known.refresh(&bin, || true, &sessions);
        assert_eq!(known.of("1", "conv-1").as_deref(), Some("ada/api-claude@ada-mac"));
        assert_eq!(known.of("2", "thread-2").as_deref(), Some("ada/api-codex@ada-mac"));
        assert_eq!(known.of("3", "conv-unknown"), None, "not on the network");
        assert_eq!(known.of("4", "down"), None);
        assert_eq!(asked(), ["who --json claude-code conv-1 clean", "who --json codex thread-2 clean", "who --json claude-code conv-unknown clean", "who --json claude-code down clean"]);
        // Another conversation in the same session (after /clear) isn't given the old one's.
        assert_eq!(known.of("1", "conv-9"), None);

        // Again at once: only the one that got no answer is asked again.
        known.refresh(&bin, || true, &sessions);
        assert_eq!(asked().len(), 5);
        assert_eq!(asked()[4], "who --json claude-code down clean");

        // Due again (a minute on), and renamed meanwhile: the new address. A session gone is forgotten.
        std::fs::write(dir.join("renamed"), "").unwrap();
        known.0.lock().unwrap().values_mut().for_each(|k| k.at -= EVERY);
        known.refresh(&bin, || true, &sessions[..1]);
        assert_eq!(known.of("1", "conv-1").as_deref(), Some("ada/api-fix-the-login@ada-mac"));
        assert_eq!(known.of("2", "thread-2"), None);

        // Reason Network failing later: the address known stands.
        known.0.lock().unwrap().values_mut().for_each(|k| k.at -= EVERY);
        std::fs::write(&bin, "#!/bin/sh\nexit 1\n").unwrap();
        known.refresh(&bin, || true, &sessions[..1]);
        assert_eq!(known.of("1", "conv-1").as_deref(), Some("ada/api-fix-the-login@ada-mac"));

        // Reason Network stopped: nothing is asked (the program would start it). Stopped during a
        // round, after its first answer: the rest of the round isn't asked either.
        std::fs::remove_file(dir.join("asked")).unwrap();
        stand_in(&dir);
        let stopped = Addresses::default();
        stopped.refresh(&bin, || false, &sessions);
        assert!(asked().is_empty() && stopped.of("1", "conv-1").is_none());
        let looks = std::cell::Cell::new(0);
        stopped.refresh(
            &bin,
            || {
                looks.set(looks.get() + 1);
                looks.get() == 1
            },
            &sessions,
        );
        assert_eq!(asked().len(), 1, "{:?}", asked());
        assert!(stopped.of("1", "conv-1").is_some() && stopped.of("2", "thread-2").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_command_that_hangs_is_stopped() {
        let t = Instant::now();
        assert_eq!(timed(Command::new("/bin/sleep").arg("10"), Duration::from_millis(200)), None);
        assert!(t.elapsed() < Duration::from_secs(2));
        assert_eq!(timed(Command::new("/bin/echo").arg("hi"), Duration::from_secs(5)), Some((true, "hi\n".into())));
        assert_eq!(timed(&mut Command::new("/usr/bin/false"), Duration::from_secs(5)), Some((false, String::new())));
        // More than a pipe holds: read while it runs, not after.
        let big = timed(Command::new("/bin/sh").args(["-c", "yes | head -c 300000"]), Duration::from_secs(5)).unwrap();
        assert_eq!(big.1.len(), 300000);
        assert_eq!(timed(&mut Command::new("/nonexistent/reason"), Duration::from_secs(1)), None);
        // Done, with something it left behind still holding its output: not a command that hangs.
        let t = Instant::now();
        assert_eq!(timed(Command::new("/bin/sh").args(["-c", "sleep 3 & echo started"]), Duration::from_millis(300)), Some((true, String::new())));
        assert!(t.elapsed() < Duration::from_secs(1));
    }
}
