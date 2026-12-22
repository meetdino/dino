package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// fakeClaude stands in for Claude Code as dinod runs it: it reports its turns to the hook URL in
// the --settings dinod gives it and keeps its conversation where Claude keeps a transcript
// (~/.claude/projects/<folder>/<session id>.jsonl), and answers each prompt after a few seconds of
// spinning.
// --settings is JSON or a file of it.
const fakeClaude = `#!/usr/bin/perl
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
sub hook { system("/usr/bin/curl", "-s", "-o", "/dev/null", "-m", "5", "-H", "Content-Type: application/json", "-d", "{\"hook_event_name\":\"$_[0]\",\"session_id\":\"$sid\"}", $url) if $url; }
sub entry {
    my ($type, $text) = @_;
    $text =~ s/(["\\])/\\$1/g;
    open(my $f, ">>", "$dir/$sid.jsonl");
    print $f "{\"type\":\"$type\",\"message\":{\"role\":\"$type\",\"content\":\"$text\"}}\n";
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
    hook("UserPromptSubmit");
    entry("user", $prompt);
    # Its spinner, as Claude's redraws while it works: dinod takes a quiet Claude with no model
    # call out for one whose turn was interrupted.
    print "\r\n";
    for (1 .. 20) { print "\rthinking $_"; select(undef, undef, undef, 0.2); }
    print "\r\n";
    entry("assistant", "You said: $prompt");
    print "You said: $prompt\r\n> ";
    hook("Stop");
}
`

// TestWithDinod drives the bot through a fake WhatsApp, a real `dino mcp` and a real dinod of its
// own, in a folder of its own: DINO_E2E_BIN names the dino to run (cargo build -p dino), and
// DINO_E2E_DIR where to make the folder (default: the temp folder; keep it short, dinod's socket
// path must fit in 104 bytes).
func TestWithDinod(t *testing.T) {
	bin := os.Getenv("DINO_E2E_BIN")
	if bin == "" {
		t.Skip("DINO_E2E_BIN isn't set: no dino to run")
	}
	root, err := os.MkdirTemp(os.Getenv("DINO_E2E_DIR"), "dwa")
	if err != nil {
		t.Fatal(err)
	}
	root, _ = filepath.EvalSymlinks(root)
	home, dinoHome := filepath.Join(root, "home"), filepath.Join(root, "dino")
	for _, d := range []string{filepath.Join(home, "Library"), dinoHome} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			t.Fatal(err)
		}
	}
	// As crates/dino/tests/restart.rs: nothing started here registers with launchd or sets up
	// the Mac's agents.
	if err := os.WriteFile(filepath.Join(home, "Library", "LaunchAgents"), nil, 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dinoHome, "settings.toml"), []byte("[machine]\ncomputer_use = false\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, "bin"), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "bin", "claude"), []byte(fakeClaude), 0o700); err != nil {
		t.Fatal(err)
	}
	env := []string{"HOME=" + home, "ZDOTDIR=" + home, "HISTFILE=/dev/null", "DINO_HOME=" + dinoHome, "PATH=" + filepath.Join(root, "bin") + ":/usr/bin:/bin", "SHELL=/bin/sh", "TERM=xterm-256color"}
	dino := func(args ...string) string {
		t.Helper()
		cmd := exec.Command(bin, args...)
		cmd.Env, cmd.Dir = env, home
		out, err := cmd.Output()
		if err != nil {
			t.Fatalf("dino %v: %v %s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	stopped := false
	t.Cleanup(func() {
		if !stopped {
			cmd := exec.Command(bin, "stop")
			cmd.Env, cmd.Dir = env, home
			_ = cmd.Run()
		}
		_ = os.RemoveAll(root)
	})

	id := dino("new", "shell")
	m := &MCP{Bin: bin, Env: env, Timeout: 30 * time.Second}
	defer m.Close()
	d := mcpDino{m}
	b, chat, _ := newBot(t, d)
	b.Now = nil
	say := func(text string) string {
		t.Helper()
		reply, ok := chat.Deliver(from(text))
		if !ok {
			t.Fatalf("%q wasn't answered", text)
		}
		return reply
	}

	// The shell, once it's settled after printing its prompt.
	var shell Session
	until := time.Now().Add(20 * time.Second)
	for {
		sessions, err := d.Sessions()
		if err != nil {
			t.Fatal(err)
		}
		for _, s := range sessions {
			if s.ID == id {
				shell = s
			}
		}
		if shell.State == "idle" {
			break
		}
		if time.Now().After(until) {
			t.Fatalf("session %s never idle: %+v in %+v", id, shell, sessions)
		}
		time.Sleep(200 * time.Millisecond)
	}
	if shell.Agent != "shell" || shell.Name == "" || shell.Folder == "" {
		t.Fatalf("list_sessions read as %+v", shell)
	}
	b.Poll()

	if got, want := say("?"), line(shell); got != want {
		t.Errorf("? = %q, want %q", got, want)
	}
	if got := say(strings.ToUpper(shell.Name)); !strings.HasPrefix(got, line(shell)) {
		t.Errorf("read = %q", got)
	}
	// dino's own refusals come back in its words.
	if got := say(shell.Name + ": echo hi"); !strings.HasPrefix(got, "Not sent: ") || !strings.Contains(got, "is a shell") {
		t.Errorf("send to a shell = %q", got)
	}
	if got := say("new shell " + root + ": ls"); !strings.HasPrefix(got, "Not started: ") || !strings.Contains(got, "can't start a shell") {
		t.Errorf("new shell = %q", got)
	}
	if got := say("zzz-none"); !strings.Contains(got, "No session") {
		t.Errorf("unknown = %q", got)
	}
	if _, ok := chat.Deliver(Incoming{From: "4700000000", Chat: "4700000000@s.whatsapp.net", Text: "?"}); ok {
		t.Error("answered a number that isn't allowed")
	}
	b.Poll()
	for _, s := range chat.sent {
		if !strings.HasPrefix(s, me+"@s.whatsapp.net|") {
			t.Errorf("sent where it shouldn't: %q", s)
		}
	}

	// An agent: messaged, it works, and when it's done the update carries its answer, read from
	// its conversation.
	agentID := dino("new", "claude")
	var agent Session
	until = time.Now().Add(20 * time.Second)
	for agent.State != "idle" {
		if time.Now().After(until) {
			t.Fatalf("the agent never idle: %+v", agent)
		}
		time.Sleep(200 * time.Millisecond)
		sessions, _ := d.Sessions()
		for _, s := range sessions {
			if s.ID == agentID {
				agent = s
			}
		}
	}
	b.Poll()
	if got := say("?"); !strings.Contains(got, line(agent)) {
		t.Errorf("? = %q, want %q in it", got, line(agent))
	}
	if got, want := say(agent.Name+": hello there"), "Sent to "+agent.Name+". I'll message you when it's done."; got != want {
		t.Fatalf("send = %q, want %q", got, want)
	}
	pushed := len(chat.sent)
	sawWorking := false
	until = time.Now().Add(30 * time.Second)
	for len(chat.sent) == pushed {
		if time.Now().After(until) {
			t.Fatalf("no update (saw it working: %v)", sawWorking)
		}
		time.Sleep(500 * time.Millisecond)
		b.Poll()
		sessions, _ := d.Sessions()
		for _, s := range sessions {
			sawWorking = sawWorking || s.ID == agentID && s.State == "working"
		}
	}
	if got, want := chat.sent[pushed], me+"@s.whatsapp.net|"+agent.Name+" is done · claude · home\n\nYou said: hello there"; got != want || len(chat.sent) != pushed+1 {
		t.Errorf("update = %q, want %q (all: %q)", chat.sent[pushed:], want, got)
	}
	if !sawWorking {
		t.Error("never saw it working")
	}
	if got := say(agent.Name); !strings.HasSuffix(got, "\n\nYou said: hello there") {
		t.Errorf("read = %q", got)
	}

	// A `dino mcp` that went away is started again.
	m.mu.Lock()
	_ = m.cmd.Process.Kill()
	m.mu.Unlock()
	time.Sleep(100 * time.Millisecond)
	if got := say("?"); !strings.Contains(got, line(shell)) {
		t.Errorf("after the server died: %q", got)
	}

	// With dinod stopped, it says so (`dino stop` can return while dinod is still on its way out).
	dino("stop")
	stopped = true
	until = time.Now().Add(10 * time.Second)
	for got := say("?"); !strings.Contains(got, "isn't running"); got = say("?") {
		if time.Now().After(until) {
			t.Fatalf("dinod stopped: %q", got)
		}
		time.Sleep(200 * time.Millisecond)
	}
}
