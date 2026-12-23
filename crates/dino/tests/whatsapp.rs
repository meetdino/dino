//! `dino whatsapp run` against a real dinod of its own and a stand-in for whatspipe: what's sent
//! from "WhatsApp" is answered from dinod's sessions, an agent in bypass mode takes the user's
//! message, a busy one or one with something half typed into it gets it later from dinod (the bot
//! restarted meanwhile too), and a turn's end is told.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dino_core::controls::Controls;
use dino_core::ipc::{self, Request, Response, SessionInfo};

/// Claude Code as dinod runs it, near enough: it reports its turns to the hook in the
/// `--settings` dinod gives it, keeps its conversation where Claude keeps a transcript, and
/// answers each prompt after a few seconds of working.
const FAKE_CLAUDE: &str = r#"#!/usr/bin/perl
use strict;
if (@ARGV && $ARGV[0] =~ /^--(version|help)$/) { print "2.1.300 (Claude Code)\n"; exit 0; }
my ($url, $sid) = ("", "none");
for (my $i = 0; $i < @ARGV; $i++) {
    if ($ARGV[$i] eq "--settings") {
        my $settings = $ARGV[$i + 1];
        if ($settings !~ /^\{/ && open(my $f, "<", $settings)) { local $/; $settings = <$f>; close $f; }
        $url = $1 if $settings =~ /"url":"([^"]+)"/;
    }
    $sid = $ARGV[$i + 1] if $ARGV[$i] eq "--session-id" || $ARGV[$i] eq "--resume";
}
my $dir = "$ENV{HOME}/.claude/projects/-fake";
system("mkdir", "-p", $dir);
sub hook { system("curl", "-s", "-o", "/dev/null", "-m", "5", "-H", "Content-Type: application/json", "-d", "{\"hook_event_name\":\"$_[0]\",\"session_id\":\"$sid\"}", $url) if $url; }
sub entry {
    my ($type, $text) = @_;
    $text =~ s/(["\\])/\\$1/g;
    open(my $f, ">>", "$dir/$sid.jsonl");
    # As Claude writes them: the user's words as a string, its own as blocks.
    my $content = $type eq "user" ? "\"$text\"" : "[{\"type\":\"text\",\"text\":\"$text\"}]";
    print $f "{\"type\":\"$type\",\"message\":{\"role\":\"$type\",\"content\":$content}}\n";
    close $f;
}
system("stty raw -echo");
$| = 1;
hook("SessionStart");
print "> ";
my $buf = "";
while (sysread(STDIN, my $c, 1)) {
    if ($c ne "\r" && $c ne "\n") { $buf .= $c; next; }
    $buf =~ s/\e\[[0-9;]*[~A-Za-z]//g;
    next if $buf eq "";
    my $prompt = $buf;
    $buf = "";
    # Its screen redrawn as it takes the prompt, as Claude's is, before its hook.
    print "\r\n";
    hook("UserPromptSubmit");
    entry("user", $prompt);
    # Its spinner, as Claude's redraws while it works.
    for (1 .. 20) { print "\rthinking $_"; select(undef, undef, undef, 0.2); }
    print "\r\n";
    entry("assistant", "You said: $prompt");
    print "You said: $prompt\r\n> ";
    hook("Stop");
}
"#;

/// whatspipe as `dino whatsapp` runs it: `allowed` lists two numbers, and `run` relays its stdin and
/// stdout to the test's socket, ending when the test hangs up. Each run's arguments are logged.
const FAKE_WHATSPIPE: &str = r#"#!/usr/bin/perl
use strict;
use IO::Socket::UNIX;
open(my $log, ">>", $ENV{FAKE_WHATSPIPE_LOG}); print $log "@ARGV\n"; close $log;
my $cmd = $ARGV[2] // "";
if ($cmd eq "allowed") { print "+4711111111\n+4722222222\n"; exit 0; }
exit 0 unless $cmd eq "run";
my $s = IO::Socket::UNIX->new(Type => SOCK_STREAM(), Peer => $ENV{FAKE_WHATSPIPE_SOCK}) or die "connect: $!";
$| = 1;
my $pid = fork();
if ($pid == 0) { while (my $l = <STDIN>) { print $s $l; } shutdown($s, 1); exit 0; }
while (my $l = <$s>) { print $l; }
kill 'TERM', $pid;
exit 0;
"#;

const ME: &str = "+4711111111";
/// The other number allowed.
const OTHER: &str = "+4722222222";

/// A folder of its own, and whatever was started in it stopped.
struct Dir {
    root: PathBuf,
    bot: Option<Child>,
}

impl Dir {
    fn new() -> Self {
        let base = std::env::var_os("DINO_E2E_DIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
        let root = base.join(format!("dino-wa-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["home/Library", "dino", "bin", "work"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let root = root.canonicalize().unwrap();
        // Nothing started here registers with launchd, or sets up the Mac's agents.
        std::fs::write(root.join("home/Library/LaunchAgents"), "").unwrap();
        std::fs::write(root.join("dino/settings.toml"), "[machine]\ncomputer_use = false\n").unwrap();
        // Claude trusts the folder its sessions start in, as it would once asked.
        let work = root.join("work").display().to_string();
        std::fs::write(root.join("home/.claude.json"), serde_json::json!({ "projects": { work: { "hasTrustDialogAccepted": true } } }).to_string()).unwrap();
        for (name, body) in [("claude", FAKE_CLAUDE), ("whatspipe", FAKE_WHATSPIPE)] {
            use std::os::unix::fs::PermissionsExt;
            let p = root.join("bin").join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Dir { root, bot: None }
    }

    fn socket(&self) -> PathBuf {
        self.root.join("dino").join(ipc::SOCKET_NAME)
    }

    fn work(&self) -> String {
        self.root.join("work").display().to_string()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_dino"));
        cmd.args(args)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("ZDOTDIR", self.root.join("home"))
            .env("HISTFILE", "/dev/null")
            .env("DINO_HOME", self.root.join("dino"))
            .env("PATH", format!("{}:/usr/bin:/bin", self.root.join("bin").display()))
            .env("SHELL", "/bin/sh")
            .env("TERM", "xterm-256color")
            .env("DINO_WHATSPIPE", self.root.join("bin/whatspipe"))
            .env("FAKE_WHATSPIPE_SOCK", self.root.join("wa.sock"))
            .env("FAKE_WHATSPIPE_LOG", self.root.join("whatspipe.log"))
            .current_dir(self.root.join("home"))
            .stdin(Stdio::null());
        cmd
    }

    fn dino(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ask(&self, r: &Request) -> Response {
        let mut s = UnixStream::connect(self.socket()).unwrap();
        ipc::write_json(&mut s, r).unwrap();
        let (_, body) = ipc::read_frame(&mut s).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        let Response::State { sessions, .. } = self.ask(&Request::State) else { panic!("no state") };
        sessions
    }

    fn session(&self, id: &str) -> SessionInfo {
        self.sessions().into_iter().find(|s| s.id == id).unwrap()
    }

    /// A fake Claude in the work folder, named `name`.
    fn claude(&self, name: &str, mode: Option<&str>) -> String {
        let req = Request::New {
            launcher: "claude".into(),
            args: vec![],
            cwd: Some(self.work()),
            cols: 100,
            rows: 30,
            worktree: false,
            controls: Controls { mode: mode.map(Into::into), ..Controls::default() },
            host: None,
            prompt: None,
            by: None,
            route: None,
            reveal: false,
            tmux: None,
            stay: true,
        };
        let Response::Created { id } = self.ask(&req) else { panic!("not started") };
        assert!(matches!(self.ask(&Request::Rename { id: id.clone(), name: name.into() }), Response::Ok));
        id
    }

    /// `dino whatsapp run`, its output in bot.log.
    fn start_bot(&mut self) {
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.root.join("bot.log")).unwrap();
        self.bot = Some(self.command(&["whatsapp", "run"]).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap());
    }

    fn stop_bot(&mut self) {
        let mut bot = self.bot.take().unwrap();
        bot.kill().unwrap();
        bot.wait().unwrap();
    }

    /// Until session `id` has started and takes a message, as dinod has it.
    fn wait_idle(&self, id: &str) {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let s = self.session(id);
            // Drawn its prompt, and quiet since.
            let quiet = s.output_ms_ago.is_some_and(|ms| ms > 2500);
            if !s.exited && s.in_flight == 0 && s.activity.as_deref() != Some("working") && !s.activity.as_deref().is_some_and(|a| a.starts_with("needs:")) && quiet {
                return;
            }
            assert!(Instant::now() < until, "{id} never idle: {s:?}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        if let Some(mut bot) = self.bot.take() {
            let _ = bot.kill();
            let _ = bot.wait();
        }
        let sock = self.socket();
        if let Ok(mut s) = UnixStream::connect(&sock) {
            let _ = ipc::write_json(&mut s, &Request::Shutdown);
            let _ = ipc::read_frame(&mut s);
            for _ in 0..100 {
                if UnixStream::connect(&sock).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The phone's side of one whatspipe run: what's sent to WhatsApp, and messages from it.
struct Phone {
    to_whatspipe: UnixStream,
    sent: mpsc::Receiver<serde_json::Value>,
    n: u32,
}

impl Phone {
    fn accept(listener: &UnixListener) -> Phone {
        listener.set_nonblocking(true).unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        let stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => panic!("whatspipe never ran: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        let (tx, sent) = mpsc::channel();
        let reader = stream.try_clone().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines().map_while(Result::ok) {
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    return;
                }
            }
        });
        let mut phone = Phone { to_whatspipe: stream, sent, n: 0 };
        phone.line(serde_json::json!({ "type": "ready", "me": "+4799999999" }));
        phone
    }

    fn line(&mut self, v: serde_json::Value) {
        writeln!(self.to_whatspipe, "{v}").unwrap();
    }

    /// Send `text` from the allowed number, sent `ago` before now.
    fn send_at(&mut self, text: &str, ago: Duration) {
        self.n += 1;
        let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap() - ago;
        self.line(serde_json::json!({ "type": "message", "id": format!("m{}", self.n), "from": ME, "text": text, "time": rfc3339(at.as_secs()) }));
    }

    /// The next text sent to `to` that `want` takes, within `wait`; the ones before it are
    /// passed over. Every send is to an allowed number.
    fn next_to(&self, to: &str, wait: Duration, mut want: impl FnMut(&str) -> bool) -> String {
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let v = self.sent.recv_timeout(left).unwrap_or_else(|_| panic!("nothing sent to {to} that was wanted within {wait:?}"));
            if v["type"] != "send" {
                continue;
            }
            assert!(v["to"] == ME || v["to"] == OTHER, "{v}");
            let text = v["text"].as_str().unwrap().to_string();
            if v["to"] == to && want(&text) {
                return text;
            }
            eprintln!("(passed over: {v})");
        }
    }

    fn next(&self, wait: Duration, want: impl FnMut(&str) -> bool) -> String {
        self.next_to(ME, wait, want)
    }

    /// The answer to `text`, passing over pings (a session's line, then what it said).
    fn say(&mut self, text: &str) -> String {
        self.send_at(text, Duration::ZERO);
        self.next(Duration::from_secs(20), |t| !is_ping(t))
    }

    /// What session `name` said last, asked for.
    fn read(&mut self, name: &str) -> String {
        self.send_at(name, Duration::ZERO);
        self.next(Duration::from_secs(20), |t| t.starts_with(&format!("{name} · ")))
    }
}

fn is_ping(text: &str) -> bool {
    text.split_once("\n\n").is_some_and(|(head, _)| head.contains(" · "))
}

/// Hung up: that whatspipe run's output ends (its reader holds a copy of the socket open).
impl Drop for Phone {
    fn drop(&mut self) {
        let _ = self.to_whatspipe.shutdown(std::net::Shutdown::Both);
    }
}

/// `secs` since the epoch as RFC 3339, in UTC.
fn rfc3339(secs: u64) -> String {
    let (days, rest) = ((secs / 86400) as i64, secs % 86400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

#[test]
fn rfc3339_is_utc() {
    assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
    assert_eq!(rfc3339(1_791_115_200), "2026-10-04T12:00:00Z");
}

#[test]
fn whatsapp_answers_from_dinods_sessions() {
    let mut dir = Dir::new();
    // whatspipe's own commands, on dino's folder for it.
    let allowed = dir.dino(&["whatsapp", "allowed"]);
    assert!(allowed.status.success(), "{}", String::from_utf8_lossy(&allowed.stderr));
    assert_eq!(String::from_utf8_lossy(&allowed.stdout), format!("{ME}\n{OTHER}\n"));
    let wa_dir = dir.root.join("dino/whatsapp").display().to_string();
    assert_eq!(std::fs::read_to_string(dir.root.join("whatspipe.log")).unwrap(), format!("--dir {wa_dir} allowed\n"));
    // Without whatspipe: how to get it.
    let missing = dir.command(&["whatsapp", "run"]).env_remove("DINO_WHATSPIPE").env("PATH", "/usr/bin:/bin").output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("go install github.com/larstalian/whatspipe@latest"), "{}", String::from_utf8_lossy(&missing.stderr));

    assert!(dir.dino(&["ping"]).status.success());
    let quick = dir.claude("quick", Some("bypass"));
    let slow = dir.claude("slow", None);
    dir.wait_idle(&quick);
    dir.wait_idle(&slow);
    assert_eq!(dir.session(&quick).controls.mode.as_deref(), Some("bypass"));

    let listener = UnixListener::bind(dir.root.join("wa.sock")).unwrap();
    dir.start_bot();
    let mut phone = Phone::accept(&listener);

    // One at a time: a second refuses, rather than the two taking WhatsApp from each other.
    let mut second = dir.command(&["whatsapp", "run"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while second.try_wait().unwrap().is_none() {
        if Instant::now() > until {
            let _ = second.kill();
            panic!("a second dino whatsapp run kept running");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let second = second.wait_with_output().unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("dino whatsapp run is running already"), "{}", String::from_utf8_lossy(&second.stderr));

    let list = phone.say("?");
    assert!(list.contains("quick · ") && list.contains("slow · "), "{list}");
    assert!(phone.read("quick").starts_with("quick · "));
    phone.send_at("Q", Duration::ZERO);
    assert!(phone.next(Duration::from_secs(20), |_| true).starts_with("quick · "), "its first letters read it");
    assert_eq!(phone.say("zzz"), "No session \"zzz\". Send ? for the list.");
    // Its first letters don't send to it.
    assert_eq!(phone.say("qui: hello"), "No session \"qui\", so nothing was sent. Sessions: quick, slow.");

    // Another session's agent can't message the one in bypass mode; the user can, and hears
    // when it's done, with what it said.
    let Response::Error { message } = dir.ask(&Request::Message { id: quick.clone(), text: "hi".into(), by: None }) else { panic!("an agent messaged one in bypass mode") };
    assert!(message.contains("bypass mode"), "{message}");
    assert_eq!(phone.say("quick: hello there"), "Sent to quick. I'll message you when it's done.");
    let done = phone.next(Duration::from_secs(30), |t| t.starts_with("quick · "));
    assert_eq!(done, "quick · done · work\n\nYou said: hello there");

    // A busy one: the second message waits in dinod for the turn to end.
    assert_eq!(phone.say("slow: one"), "Sent to slow. I'll message you when it's done.");
    let queued = phone.say("SLOW: two");
    assert!(queued.starts_with("Queued: ") && queued.ends_with("I'll send it once slow is ready, and tell you."), "{queued}");
    let list = phone.say("?");
    assert!(list.lines().any(|l| l.starts_with("slow · ") && l.ends_with(" · work · 1 queued")), "{list}");
    // The bot gone and back meanwhile: it's still sent, and whoever sent it is told.
    dir.stop_bot();
    drop(phone);
    dir.start_bot();
    let mut phone = Phone::accept(&listener);
    let mut said = vec![];
    let sent_now = phone.next(Duration::from_secs(30), |t| {
        said.push(t.to_string());
        t.starts_with("Sent to slow now")
    });
    assert_eq!(sent_now, "Sent to slow now (waited under a minute): \"two\"");
    assert!(said.iter().any(|t| t == "slow · done · work · 1 queued\n\nYou said: one"), "the first turn's end was told: {said:?}");
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        if phone.read("slow").ends_with("You said: two") {
            break;
        }
        assert!(Instant::now() < until, "the second turn never ended");
        std::thread::sleep(Duration::from_millis(500));
    }

    // Muted: the end of that second turn, held back by the minute since the first, isn't told.
    assert!(phone.say("mute").starts_with("Muted"));

    // Sent long before it came: not carried out, but a read still answered.
    phone.send_at("slow: three", Duration::from_secs(11 * 60));
    assert!(phone.next(Duration::from_secs(20), |_| true).contains("wasn't carried out"));
    phone.send_at("slow", Duration::from_secs(11 * 60));
    assert!(phone.next(Duration::from_secs(20), |_| true).starts_with("slow · "));

    // Something half typed into it at the Mac: what's sent waits rather than joining it, and
    // can be dropped.
    dir.wait_idle(&slow);
    assert!(matches!(dir.ask(&Request::SendInput { id: slow.clone(), text: "half typed".into(), submit: false }), Response::Ok));
    assert_eq!(phone.say("slow: four"), "Queued: there's unsent text in slow's input at the Mac; it goes once something is sent there (Enter). I'll send it once slow is ready, and tell you.");
    assert_eq!(phone.say("slow: five"), "Queued: a message before it waits too. I'll send it once slow is ready, and tell you.");
    let list = phone.say("?");
    assert!(list.lines().any(|l| l.starts_with("slow · ") && l.ends_with(" · work · 2 queued · unsent text at the Mac")), "{list}");
    assert_eq!(phone.say("cancel slow"), "Dropped the 2 messages waiting for slow.");
    assert!(dir.session(&slow).queued.is_empty());
    std::thread::sleep(Duration::from_secs(2));
    let transcript = |id: &str| {
        let conversation = dir.session(id).conversation.unwrap();
        std::fs::read_to_string(dir.root.join(format!("home/.claude/projects/-fake/{conversation}.jsonl"))).unwrap_or_default()
    };
    let prompts = transcript(&slow).lines().filter(|l| l.contains("\"type\":\"user\"")).count();
    assert_eq!(prompts, 2, "three, four and five never reached it");

    // A new one; muted, nothing is promised.
    let started = phone.say(&format!("new claude {}: build it", dir.work()));
    assert!(started.starts_with("Started claude") && started.ends_with('.') && !started.contains("message you"), "{started}");
    assert_eq!(dir.sessions().len(), 3);

    // A number whose WhatsApp identity changed: the others are told; and what this doesn't know
    // of whatspipe saying is passed over.
    phone.line(serde_json::json!({ "type": "something_new", "x": 1 }));
    phone.line(serde_json::json!({ "type": "identity_changed", "from": ME }));
    let told = phone.next_to(OTHER, Duration::from_secs(10), |_| true);
    assert!(told.contains(&format!("dino whatsapp allow {ME}")), "{told}");

    // whatspipe ending by itself is started again.
    drop(phone);
    let mut phone = Phone::accept(&listener);
    assert!(phone.say("?").contains("quick · "));

    // With dinod stopped, it says so.
    assert!(dir.dino(&["stop"]).status.success());
    let until = Instant::now() + Duration::from_secs(10);
    while phone.say("?") != "dino isn't running." {
        assert!(Instant::now() < until, "dinod stopped, still answered");
        std::thread::sleep(Duration::from_millis(200));
    }

    // Unlinked from the phone: it stops, saying how to link again.
    phone.line(serde_json::json!({ "type": "unlinked" }));
    drop(phone);
    let mut bot = dir.bot.take().unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = bot.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < until, "still running after it was unlinked");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(!status.success());
    let out = std::fs::read_to_string(dir.root.join("bot.log")).unwrap();
    assert!(out.contains("Linked as +4799999999") && out.contains("dino whatsapp link"), "{out}");
    assert!(out.contains(&format!("{ME}'s WhatsApp identity changed")), "{out}");
    let runs = std::fs::read_to_string(dir.root.join("whatspipe.log")).unwrap();
    assert!(runs.lines().filter(|l| *l == format!("--dir {wa_dir} run")).count() >= 3, "{runs}");
}
