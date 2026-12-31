//! `dino whatsapp run` against a real dinod of its own and a stand-in for whatspipe: what's sent from
//! "WhatsApp" goes to the receiver, a stand-in Claude dinod starts for it, which sends it on to an
//! agent in bypass mode with dino's MCP tool (another agent can't); its answer comes back, and
//! another session's turn ending isn't told (only its starting to wait on you would be). What the receiver sends to a session with something half
//! typed into it waits in dinod, and can be dropped; the receiver is started again when it ends.

include!("../../../scripts/test_home.rs");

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
/// answers each prompt after a few seconds of working. Told `send <session>: <text>`, it does
/// that with the `send_message` tool of the dino MCP server in its `--mcp-config`, and answers with
/// what the tool said. Its process id, arguments and settings are logged.
const FAKE_CLAUDE: &str = r#"#!/usr/bin/perl
use strict;
use IPC::Open2;
use JSON::PP;
if (@ARGV && $ARGV[0] =~ /^--(version|help)$/) { print "2.1.300 (Claude Code)\n"; exit 0; }
my ($url, $sid, $mcp, $settings) = ("", "none", "", "");
for (my $i = 0; $i < @ARGV; $i++) {
    $mcp = $ARGV[$i + 1] if $ARGV[$i] eq "--mcp-config";
    if ($ARGV[$i] eq "--settings") {
        $settings = $ARGV[$i + 1];
        if ($settings !~ /^\{/ && open(my $f, "<", $settings)) { local $/; $settings = <$f>; close $f; }
        $url = $1 if $settings =~ /"url":"([^"]+)"/;
    }
    $sid = $ARGV[$i + 1] if $ARGV[$i] eq "--session-id" || $ARGV[$i] eq "--resume";
}
open(my $log, ">>", "$ENV{HOME}/claude-args.log"); print $log "$$ ", join(" ", map { $_ eq "" ? "''" : $_ } @ARGV), " settings: $settings\n"; close $log;
my $dir = "$ENV{HOME}/.claude/projects/-fake";
system("mkdir", "-p", $dir);
sub hook { system("curl", "-s", "-o", "/dev/null", "-m", "5", "-H", "Content-Type: application/json", "-d", "{\"hook_event_name\":\"$_[0]\",\"session_id\":\"$sid\"}", $url) if $url; }
# One call of a dino MCP tool, as Claude makes it: its text, or its error.
sub tool {
    my ($name, $args) = @_;
    my $c = decode_json($mcp)->{mcpServers}{dino} or return "no dino MCP server";
    local %ENV = (%ENV, %{$c->{env}});
    my $pid = open2(my $out, my $in, $c->{command}, @{$c->{args}});
    print $in encode_json({ jsonrpc => "2.0", id => 1, method => "initialize", params => { protocolVersion => "2025-06-18", capabilities => {}, clientInfo => { name => "fake", version => "1" } } }), "\n";
    <$out>;
    print $in encode_json({ jsonrpc => "2.0", method => "notifications/initialized" }), "\n";
    print $in encode_json({ jsonrpc => "2.0", id => 2, method => "tools/call", params => { name => $name, arguments => $args } }), "\n";
    my $r = decode_json(scalar <$out>);
    close $in;
    waitpid($pid, 0);
    return $r->{result}{content}[0]{text} // $r->{error}{message} // "no answer";
}
sub entry {
    my ($type, $text) = @_;
    $text =~ s/(["\\])/\\$1/g;
    $text =~ s/\n/\\n/g;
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
    # A menu, its usage limit's or another, or a question, up until Esc, its session file saying so.
    if ($prompt =~ /^(LIMIT|MENU|ASK)$/) {
        my $for = $prompt eq "ASK" ? "permission prompt" : "dialog open";
        my $about = $prompt eq "LIMIT" ? "What do you want to do?\r\n\r\n  1. Stop and wait for limit to reset" : "Select model\r\n\r\n  1. Opus";
        system("mkdir", "-p", "$ENV{HOME}/.claude/sessions");
        my $file = "$ENV{HOME}/.claude/sessions/$$.json";
        open(my $f, ">", $file); print $f "{\"pid\":$$,\"sessionId\":\"$sid\",\"status\":\"waiting\",\"waitingFor\":\"$for\"}"; close $f;
        print "\xe2\x96\x94" x 20, "\r\n  $about\r\n\r\n  enter to confirm \xc2\xb7 esc to cancel\r\n";
        hook("Stop");
        while (sysread(STDIN, my $k, 1)) { last if $k eq "\e"; open(my $f, ">>", "$ENV{HOME}/menu-keys.log"); print $f $k; close $f; }
        print "\e[2J\e[H> ";
        unlink $file;
        next;
    }
    # Its spinner, as Claude's redraws while it works.
    for (1 .. 20) { print "\rthinking $_"; select(undef, undef, undef, 0.2); }
    print "\r\n";
    my $answer = $prompt =~ /^send (\S+): (.*)$/ ? "Did: " . tool("send_message", { session => $1, text => $2 }) : "You said: $prompt";
    entry("assistant", $answer);
    print "$answer\r\n> ";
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
# Linking takes a while (the code scanned), then the device store is written; unlinking deletes it.
if ($cmd eq "link") { select(undef, undef, undef, 3); open(my $f, ">>", "$ARGV[1]/device.db"); print $f "linked\n"; close $f; exit 0; }
if ($cmd eq "unlink") { unlink "$ARGV[1]/device.db"; exit 0; }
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
        // Each test its own, the tests in this file running side by side.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = base.join(format!("dino-wa-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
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
            run_in: None,
            route: None,
            reveal: false,
            stay: true,
            chosen: false,
        };
        let Response::Created { id, .. } = self.ask(&req) else { panic!("not started") };
        assert!(matches!(self.ask(&Request::Rename { id: id.clone(), name: name.into() }), Response::Ok));
        id
    }

    /// `dino whatsapp run`, its output in bot.log.
    fn start_bot(&mut self) {
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.root.join("bot.log")).unwrap();
        self.bot = Some(self.command(&["whatsapp", "run"]).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap());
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

/// The phone's side of one whatspipe run: what's sent to WhatsApp, and messages from it. Each send
/// is said to have gone (`sent`, with its `ref`), as whatspipe says, unless `held`: then once it's
/// let go.
struct Phone {
    to_whatspipe: UnixStream,
    sent: mpsc::Receiver<serde_json::Value>,
    n: u32,
    held: std::sync::Arc<std::sync::Mutex<Option<Vec<String>>>>,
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
        let mut writer = stream.try_clone().unwrap();
        let held = std::sync::Arc::new(std::sync::Mutex::new(None::<Vec<String>>));
        let holding = held.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines().map_while(Result::ok) {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                if let Some(r) = v["ref"].as_str().filter(|_| v["type"] == "send") {
                    match &mut *holding.lock().unwrap() {
                        Some(held) => held.push(r.to_string()),
                        None => {
                            let _ = writeln!(writer, "{}", serde_json::json!({ "type": "sent", "ref": r, "id": "x" }));
                        }
                    }
                }
                if tx.send(v).is_err() {
                    return;
                }
            }
        });
        let mut phone = Phone { to_whatspipe: stream, sent, n: 0, held };
        phone.line(serde_json::json!({ "type": "ready", "me": "+4799999999" }));
        phone
    }

    /// What's sent from now on isn't said to have gone, until `let_go`.
    fn hold(&self) {
        *self.held.lock().unwrap() = Some(vec![]);
    }

    fn let_go(&mut self) {
        let held = self.held.lock().unwrap().take().unwrap_or_default();
        for r in held {
            self.line(serde_json::json!({ "type": "sent", "ref": r, "id": "x" }));
        }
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
fn whatsapp_talks_to_the_receiver_which_talks_to_the_rest() {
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
    let other = dir.claude("other", None);
    dir.wait_idle(&quick);
    dir.wait_idle(&other);
    assert_eq!(dir.session(&quick).controls.mode.as_deref(), Some("bypass"));

    let listener = UnixListener::bind(dir.root.join("wa.sock")).unwrap();
    let nobody = dir.dino(&["whatsapp", "tell", "hi"]);
    assert!(nobody.status.code() == Some(1) && String::from_utf8_lossy(&nobody.stderr).contains("isn't running"), "{nobody:?}");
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

    // The bot started the receiver: Claude named whatsapp, in a folder of its own that tells it
    // its job and that Claude trusts, with dino's tools and none of its own.
    let receiver = dir.sessions().into_iter().find(|s| s.receiver).expect("a receiver");
    let r = receiver.id.clone();
    assert_eq!((receiver.agent_id.as_str(), receiver.label.as_deref()), ("claude", Some("whatsapp")));
    assert_eq!(receiver.cwd, format!("{wa_dir}/receiver"));
    assert!(std::fs::read_to_string(dir.root.join("dino/whatsapp/receiver/CLAUDE.md")).unwrap().contains("send_message"));
    let claude_json = std::fs::read_to_string(dir.root.join("home/.claude.json")).unwrap();
    assert!(claude_json.contains(&format!("{wa_dir}/receiver")), "{claude_json}");
    let args = std::fs::read_to_string(dir.root.join("home/claude-args.log")).unwrap();
    let mine = args.lines().find(|l| l.contains(&format!("\"DINO_SESSION\":\"{r}\""))).expect("the receiver's arguments");
    assert!(mine.contains(" --strict-mcp-config --tools '' --no-chrome ") && mine.contains("\"mcp__dino\""), "{mine}");
    dir.wait_idle(&r);

    // An agent tells the user something: to every number, its session's name first, and it hears
    // once WhatsApp has taken it; not again within a minute.
    phone.hold();
    let tell = dir.command(&["whatsapp", "tell", "the release", "is held"]).env("DINO_SESSION", &other).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    assert_eq!(phone.next_to(OTHER, Duration::from_secs(10), |_| true), "other: the release is held");
    std::thread::sleep(Duration::from_millis(300));
    let mut tell = tell;
    assert!(tell.try_wait().unwrap().is_none(), "it waits until WhatsApp has taken it");
    phone.let_go();
    let tell = tell.wait_with_output().unwrap();
    assert!(tell.status.success(), "{}", String::from_utf8_lossy(&tell.stderr));
    let again = dir.command(&["whatsapp", "tell", "and more"]).env("DINO_SESSION", &other).output().unwrap();
    assert!(again.status.code() == Some(1) && String::from_utf8_lossy(&again.stderr).contains("one a minute"), "{again:?}");

    // At its usage limit the receiver's Claude opens a menu by itself: the next message closes it
    // (Esc, and no other key) rather than wait behind it for someone at the Mac. So with any other
    // menu there. Another session's stays, the message kept behind it: at the limit it'd be refused.
    for menu in ["LIMIT", "MENU"] {
        phone.send_at(menu, Duration::ZERO);
        self::until("its menu", 20, || dir.session(&r).activity.as_deref() == Some("needs:A menu is open in Claude"));
        phone.send_at(&format!("after {menu}"), Duration::ZERO);
        assert_eq!(phone.next(Duration::from_secs(30), |t| t.starts_with("You said")), format!("You said: after {menu}"));
        assert!(!dir.root.join("home/menu-keys.log").exists(), "only Esc");
        dir.wait_idle(&r);
    }
    // A question it asks isn't answered so: whoever writes is told, and it waits for the Mac.
    let asks = || dir.session(&r).activity.as_deref() == Some("needs:Claude asks");
    phone.send_at("ASK", Duration::ZERO);
    self::until("its question", 20, asks);
    let said = phone.say("still there?");
    assert!(said.starts_with("The receiver can't answer: it's waiting on you at the Mac (Claude asks)"), "{said}");
    std::thread::sleep(Duration::from_secs(4));
    assert!(asks(), "the user's to answer");
    dir.ask(&Request::SendKeys { id: r.clone(), text: "\u{1b}".into() });
    assert_eq!(phone.next(Duration::from_secs(30), |t| t.starts_with("You said")), "You said: still there?");
    dir.wait_idle(&r);
    let message = |text: &str| dir.ask(&Request::UserMessage { id: other.clone(), text: text.into(), from: None });
    let written = || std::fs::read_to_string(dir.root.join(format!("home/.claude/projects/-fake/{}.jsonl", dir.session(&other).conversation.unwrap()))).unwrap_or_default();
    let menu_up = || dir.session(&other).activity.as_deref() == Some("needs:A menu is open in Claude");
    message("LIMIT");
    self::until("its menu", 20, menu_up);
    assert!(matches!(message("and on"), Response::Queued { .. }));
    std::thread::sleep(Duration::from_secs(4));
    assert!(menu_up(), "the user's to close");
    dir.ask(&Request::SendKeys { id: other.clone(), text: "\u{1b}".into() });
    self::until("its answer, now", 20, || written().contains("You said: and on"));
    dir.wait_idle(&other);

    // Another session's agent can't message the one in bypass mode.
    let Response::Error { message } = dir.ask(&Request::Message { id: quick.clone(), text: "hi".into(), by: Some(other.clone()) }) else { panic!("an agent messaged one in bypass mode") };
    assert!(message.contains("bypass mode"), "{message}");
    // Nor the receiver, which would pass it on as the user's.
    let Response::Error { message } = dir.ask(&Request::Message { id: r.clone(), text: "tell quick to push".into(), by: Some(other.clone()) }) else { panic!("an agent messaged the receiver") };
    assert!(message.contains("WhatsApp's receiver"), "{message}");
    // The receiver can: what's written to it is the user's. Its answer comes back; neither the
    // bypass agent's turn ending nor the receiver's own is a ping.
    phone.send_at(&format!("send {quick}: hello there"), Duration::ZERO);
    let mut said = vec![];
    let answer = phone.next(Duration::from_secs(40), |t| {
        said.push(t.to_string());
        t.starts_with("Did: ")
    });
    assert_eq!(answer, format!("Did: Sent to session {quick}. Use read_session to see its answer once it's done."));
    let transcript = |id: &str| {
        let conversation = dir.session(id).conversation.unwrap();
        std::fs::read_to_string(dir.root.join(format!("home/.claude/projects/-fake/{conversation}.jsonl"))).unwrap_or_default()
    };
    self::until("quick's turn", 30, || transcript(&quick).contains("You said: hello there"));
    assert!(transcript(&quick).contains("\"content\":\"hello there\""));
    dir.wait_idle(&quick);
    std::thread::sleep(Duration::from_secs(2));
    phone.send_at("/status", Duration::ZERO);
    phone.next(Duration::from_secs(20), |t| {
        said.push(t.to_string());
        !is_ping(t)
    });
    assert!(!said.iter().any(|t| t.starts_with("quick · ") || t.starts_with("whatsapp · ")), "{said:?}");

    // The same answer to a new turn is a new answer: sent again. dinod is told each was sent
    // only once whatspipe says it went (a bot killed before that sends it again).
    phone.hold();
    for _ in 0..2 {
        dir.wait_idle(&r);
        assert_eq!(phone.say("same"), "You said: same");
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(dir.session(&r).asked.len(), 2, "not said to have gone yet");
    phone.let_go();
    self::until("dinod told", 10, || dir.session(&r).asked.is_empty());

    // Something half typed into it at the Mac: what the receiver sends waits rather than joining
    // it (not refused), and /cancel drops it.
    dir.wait_idle(&quick);
    dir.wait_idle(&r);
    assert!(matches!(dir.ask(&Request::SendInput { id: quick.clone(), text: "half typed".into(), submit: false }), Response::Ok));
    assert_eq!(
        phone.say(&format!("send {quick}: two")),
        format!("Did: Queued for session {quick}, not sent yet: there's unsent text in quick's input at the Mac; it goes once something is sent there (Enter). dino types it in once it's ready.")
    );
    let list = phone.say("/status");
    assert!(list.lines().any(|l| l.starts_with("quick · ") && l.ends_with(" · work · 1 queued · unsent text at the Mac")), "{list}");
    assert!(list.lines().any(|l| l.starts_with("whatsapp · ")), "{list}");
    assert_eq!(phone.say("/cancel quick"), "Dropped the message waiting for quick.");
    assert!(dir.session(&quick).queued.is_empty());
    assert_eq!(phone.say("/cancel qui"), "No session \"qui\". Sessions: quick, other, whatsapp.");
    assert!(phone.say("/help").contains("/receiver new"));
    std::thread::sleep(Duration::from_secs(2));
    assert!(!transcript(&quick).contains("two"), "never reached it");
    // One left waiting is typed in by dinod once what was half typed is sent.
    assert!(phone.say(&format!("send {quick}: three")).starts_with(&format!("Did: Queued for session {quick}")));
    assert!(matches!(dir.ask(&Request::SendInput { id: quick.clone(), text: String::new(), submit: true }), Response::Ok));
    self::until("the waiting message typed in", 30, || transcript(&quick).contains("\"content\":\"three\""));
    assert!(dir.session(&quick).queued.is_empty());

    // Sent long before it came: not carried out.
    phone.send_at("send other: late", Duration::from_secs(11 * 60));
    assert!(phone.next(Duration::from_secs(20), |_| true).contains("wasn't carried out"));

    // The receiver's agent killed: started again in place, by dino or the next message, whichever
    // is first, its conversation kept.
    let conversation = dir.session(&r).conversation;
    let args = std::fs::read_to_string(dir.root.join("home/claude-args.log")).unwrap();
    let pid = args.lines().rfind(|l| l.contains(&format!("\"DINO_SESSION\":\"{r}\""))).and_then(|l| l.split_once(' ')).unwrap().0.to_string();
    assert!(Command::new("kill").arg(&pid).status().unwrap().success());
    let there = |pid: &str| Command::new("kill").args(["-0", pid]).stderr(std::process::Stdio::null()).status().unwrap().success();
    self::until("the receiver's agent to end", 20, || !there(&pid));
    let back = phone.say("still there?");
    assert!(back == "You said: still there?" || back.starts_with("Queued: "), "{back}");
    if back.starts_with("Queued: ") {
        assert_eq!(phone.next(Duration::from_secs(40), |t| !is_ping(t)), "You said: still there?");
    }
    let now = dir.session(&r);
    assert!(!now.exited && now.receiver && now.conversation == conversation, "{now:?}");

    // /receiver new: another, the old one gone.
    assert!(phone.say("/receiver new").starts_with("Started a new receiver"));
    let sessions = dir.sessions();
    let fresh = sessions.iter().find(|s| s.receiver).unwrap().id.clone();
    assert!(fresh != r && !sessions.iter().any(|s| s.id == r), "{sessions:?}");
    // The old one, were it still about, would be an agent like any other.
    let Response::Error { message } = dir.ask(&Request::Message { id: quick.clone(), text: "hi".into(), by: Some(r.clone()) }) else { panic!("the old receiver messaged one in bypass mode") };
    assert!(message.contains("bypass mode"), "{message}");

    // A number whose WhatsApp identity changed: the others are told; and what this doesn't know
    // of whatspipe saying is passed over.
    phone.line(serde_json::json!({ "type": "something_new", "x": 1 }));
    phone.line(serde_json::json!({ "type": "identity_changed", "from": ME }));
    let told = phone.next_to(OTHER, Duration::from_secs(10), |_| true);
    assert!(told.contains(&format!("dino whatsapp allow {ME}")), "{told}");

    // whatspipe ending by itself is started again.
    drop(phone);
    let mut phone = Phone::accept(&listener);
    assert!(phone.say("/status").contains("quick · "));

    // Unlinked from the phone: it stops, saying how to link again, and the receiver is an agent
    // like any other from then on.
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
    assert!(!dir.sessions().iter().any(|s| s.receiver));
    assert!(!dir.root.join("dino/whatsapp/receiver.id").exists());
    let Response::Error { message } = dir.ask(&Request::Message { id: quick.clone(), text: "hi".into(), by: Some(fresh.clone()) }) else { panic!("an unlinked receiver messaged one in bypass mode") };
    assert!(message.contains("bypass mode"), "{message}");
    let out = std::fs::read_to_string(dir.root.join("bot.log")).unwrap();
    assert!(out.contains("Linked as +4799999999") && out.contains("dino whatsapp link"), "{out}");
    assert!(out.contains(&format!("{ME}'s WhatsApp identity changed")), "{out}");
    let runs = std::fs::read_to_string(dir.root.join("whatspipe.log")).unwrap();
    assert!(runs.lines().filter(|l| *l == format!("--dir {wa_dir} run")).count() >= 2, "{runs}");

    // `dino whatsapp unlink` does the same; and with dinod stopped, the bot says so.
    assert!(matches!(dir.ask(&Request::Receiver { new: false }), Response::Created { .. }));
    assert!(dir.sessions().iter().any(|s| s.receiver));
    assert!(dir.dino(&["whatsapp", "unlink"]).status.success());
    assert!(!dir.sessions().iter().any(|s| s.receiver));
    dir.start_bot();
    let mut phone = Phone::accept(&listener);
    assert!(dir.dino(&["stop"]).status.success());
    let until = Instant::now() + Duration::from_secs(10);
    while !phone.say("/status").ends_with("\n\ndino isn't running.") {
        assert!(Instant::now() < until, "dinod stopped, still answered");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(phone.say("hello?"), "Not sent. dino isn't running.");
}

/// Process `pid` is there (a zombie isn't: dinod waits for its children).
fn alive(pid: u32) -> bool {
    // SAFETY: a signal 0 only asks.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// The processes in the process group `pid` leads.
fn in_group(pid: u32) -> Vec<u32> {
    let out = Command::new("pgrep").args(["-g", &pid.to_string()]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// Until `f`, within `secs`.
fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < t, "{what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// No whatspipe run connects within `secs`: no bot was started.
fn none_connects(listener: &UnixListener, secs: u64) {
    listener.set_nonblocking(true).unwrap();
    let t = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < t {
        assert!(listener.accept().is_err(), "a bot was started");
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Phone {
    /// `/status`'s answer: who keeps the bot running is said first.
    fn kept(&mut self) -> String {
        self.send_at("/status", Duration::ZERO);
        self.next(Duration::from_secs(20), |t| t.contains("keeps this running") || t.contains("runs by hand"))
    }
}

impl Dir {
    fn status(&self) -> String {
        let out = self.dino(&["whatsapp"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// The bot dinod runs, by its status.
    fn bot_pid(&self) -> u32 {
        let s = self.status();
        let pid = s.strip_prefix("On: running (process ").and_then(|r| r.split_once(',')).unwrap_or_else(|| panic!("not running: {s}")).0;
        pid.parse().unwrap()
    }

    /// How many times dinod has started the bot, by its log.
    fn starts(&self) -> usize {
        std::fs::read_to_string(self.root.join("dino/whatsapp/bot.log")).unwrap_or_default().matches("dinod starting dino whatsapp run").count()
    }
}

#[test]
fn dino_keeps_the_bot_running_while_whatsapp_is_linked() {
    let dir = Dir::new();
    let wa = dir.root.join("dino/whatsapp");
    std::fs::create_dir_all(&wa).unwrap();
    let listener = UnixListener::bind(dir.root.join("wa.sock")).unwrap();
    assert!(dir.dino(&["ping"]).status.success());
    // Not linked: nothing runs.
    assert!(dir.status().starts_with("WhatsApp isn't linked"), "{}", dir.status());
    none_connects(&listener, 3);

    // Linked: dinod starts it, its whatspipe connects, and it says who keeps it running.
    std::fs::write(wa.join("device.db"), "").unwrap();
    let mut phone = Phone::accept(&listener);
    let first = dir.bot_pid();
    assert!(phone.kept().starts_with("dino keeps this running; `dino whatsapp off` on the Mac stops it.\n\nwhatsapp · "));

    // Killed: what it ran is stopped too, and it's started again.
    let group = in_group(first);
    assert!(group.len() >= 2, "the bot and its whatspipe: {group:?}");
    // SAFETY: a signal to the bot this test's dinod runs.
    unsafe { libc::kill(first as libc::pid_t, libc::SIGKILL) };
    until("its whatspipe stopped", 10, || group.iter().all(|p| !alive(*p)));
    drop(phone);
    let mut phone = Phone::accept(&listener);
    let second = dir.bot_pid();
    assert!(second != first && !alive(first));
    assert!(phone.kept().contains("dino keeps this running"));
    assert_eq!(dir.starts(), 2);

    // dinod becoming another dino in place: the same bot goes on, none started beside it.
    let out = dir.dino(&["restart"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    until("dinod back", 20, || dir.dino(&["ping"]).status.success());
    assert_eq!(dir.bot_pid(), second);
    none_connects(&listener, 4);
    assert_eq!(dir.starts(), 2);
    assert!(phone.kept().contains("dino keeps this running"));
    // And the new dinod waits for it as its own: killed, started again.
    // SAFETY: as above.
    unsafe { libc::kill(second as libc::pid_t, libc::SIGKILL) };
    drop(phone);
    let phone = Phone::accept(&listener);
    let third = dir.bot_pid();
    assert!(third != second);

    // Off: stopped, and stays so, a restart too.
    let off = dir.dino(&["whatsapp", "off"]);
    assert_eq!(String::from_utf8_lossy(&off.stdout).trim(), "Off: dino doesn't run it. `dino whatsapp on` keeps it running.");
    until("the bot stopped", 5, || !alive(third));
    drop(phone);
    let out = dir.dino(&["restart"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    until("dinod back", 20, || dir.dino(&["ping"]).status.success());
    none_connects(&listener, 3);
    assert_eq!(dir.starts(), 3);
    // On: running again.
    let on = dir.dino(&["whatsapp", "on"]);
    assert!(String::from_utf8_lossy(&on.stdout).starts_with("On: running"), "{}", String::from_utf8_lossy(&on.stdout));
    let phone = Phone::accept(&listener);
    let running = dir.bot_pid();

    // `dino whatsapp link`: the bot is stopped while it runs, and none started until the link is
    // complete; `unlink` the same, and none after it.
    let mut link = dir.command(&["whatsapp", "link"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    until("the bot stopped for link", 5, || !alive(running));
    drop(phone);
    none_connects(&listener, 2);
    assert!(link.wait().unwrap().success());
    let phone = Phone::accept(&listener);
    let linked = dir.bot_pid();
    assert!(dir.dino(&["whatsapp", "unlink"]).status.success());
    assert!(!alive(linked));
    drop(phone);
    none_connects(&listener, 3);
    assert!(dir.status().starts_with("WhatsApp isn't linked"), "{}", dir.status());
    assert!(dir.dino(&["whatsapp", "link"]).status.success());
    let mut phone = Phone::accept(&listener);
    let fourth = dir.bot_pid();

    // WhatsApp unlinking it: not started again until it's linked again.
    phone.line(serde_json::json!({ "type": "unlinked" }));
    drop(phone);
    until("the bot ended", 10, || !alive(fourth));
    none_connects(&listener, 3);
    assert!(dir.status().contains("WhatsApp unlinked it"), "{}", dir.status());
    std::thread::sleep(Duration::from_millis(1100));
    std::fs::write(wa.join("device.db"), "linked again").unwrap();
    let phone = Phone::accept(&listener);
    let fifth = dir.bot_pid();

    // dinod crashing: its bot starts dinod again and ends, and the new dinod's is the only one.
    let dinod = std::process::Command::new("ps").args(["-o", "ppid=", "-p", &fifth.to_string()]).output().unwrap();
    let dinod: i32 = String::from_utf8_lossy(&dinod.stdout).trim().parse().unwrap();
    // SAFETY: the test's own dinod.
    unsafe { libc::kill(dinod, libc::SIGKILL) };
    until("the bot ended with dinod", 20, || !alive(fifth));
    drop(phone);
    until("dinod started again by the bot", 20, || UnixStream::connect(dir.socket()).is_ok());
    let _phone = Phone::accept(&listener);
    let sixth = dir.bot_pid();
    none_connects(&listener, 3);

    // dinod stopped on purpose stops it, and stays stopped.
    assert!(dir.dino(&["stop"]).status.success());
    until("the bot stopped with dinod", 5, || !alive(sixth));
    none_connects(&listener, 3);
    assert!(UnixStream::connect(dir.socket()).is_err(), "dinod started again after dino stop");
    let log = std::fs::read_to_string(wa.join("bot.log")).unwrap();
    assert!(log.contains("WhatsApp unlinked dino") && log.contains("the dinod that ran it is gone"), "{log}");
}
