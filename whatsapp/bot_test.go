package main

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

type fakeDino struct {
	sessions []Session
	reads    map[string]string
	sent     []string
	sendErr  error
	created  []string
}

func (f *fakeDino) Sessions() ([]Session, error) { return append([]Session(nil), f.sessions...), nil }
func (f *fakeDino) Read(id string) (string, error) {
	return f.reads[id], nil
}
func (f *fakeDino) Send(id, text string) (string, error) {
	if f.sendErr != nil {
		return "", f.sendErr
	}
	f.sent = append(f.sent, id+"|"+text)
	return "Sent to session " + id + ".", nil
}
func (f *fakeDino) Create(agent, folder, prompt string) (string, error) {
	f.created = append(f.created, agent+"|"+folder+"|"+prompt)
	return "Started id 9 · new-one (" + agent + ") · busy · " + folder, nil
}

// fakeChat is a WhatsApp that delivers to the bot and keeps what it sends.
type fakeChat struct {
	bot  *Bot
	sent []string // "to|text"
}

func (c *fakeChat) Send(to, text string) error {
	c.sent = append(c.sent, to+"|"+text)
	return nil
}

// Deliver is a message arriving, answered as cmdRun answers one.
func (c *fakeChat) Deliver(in Incoming) (string, bool) {
	reply, ok := c.bot.Handle(in)
	if ok {
		_ = c.Send(in.Chat, reply)
	}
	return reply, ok
}

const me = "4791234567"

func newBot(t *testing.T, d Dino) (*Bot, *fakeChat, *time.Time) {
	t.Helper()
	dir := t.TempDir()
	if err := saveConfig(dir, Config{Allow: []string{me}}); err != nil {
		t.Fatal(err)
	}
	now := time.Date(2026, 12, 22, 12, 0, 0, 0, time.UTC)
	chat := &fakeChat{}
	b := &Bot{Dino: d, Out: chat, Dir: dir, Now: func() time.Time { return now }}
	chat.bot = b
	return b, chat, &now
}

func from(text string) Incoming {
	return Incoming{From: me, Chat: me + "@s.whatsapp.net", Text: text}
}

func TestNumbers(t *testing.T) {
	for in, want := range map[string]string{"+47 912 34 567": me, "0047-91234567": me, "4791234567": me, "+1 (415) 555-0100": "14155550100"} {
		if got, err := normalizeNumber(in); err != nil || got != want {
			t.Errorf("normalizeNumber(%q) = %q, %v; want %q", in, got, err, want)
		}
	}
	for _, in := range []string{"", "12345", "+47 abc", "1234567890123456"} {
		if _, err := normalizeNumber(in); err == nil {
			t.Errorf("normalizeNumber(%q) took it", in)
		}
	}
}

func TestOnlyTheAllowedAreAnswered(t *testing.T) {
	d := &fakeDino{sessions: []Session{{ID: "1", Name: "fix-login", Agent: "claude", State: "idle"}}}
	b, chat, _ := newBot(t, d)
	for _, in := range []Incoming{
		{From: "4700000000", Chat: "4700000000@s.whatsapp.net", Text: "?"},
		{From: me, Chat: "123@g.us", Text: "?", Group: true},
		{From: me, Chat: me + "@s.whatsapp.net", Text: "?", FromMe: true},
		{From: "", Chat: "99@lid", Text: "?"},
		{From: me, Chat: me + "@s.whatsapp.net", Text: "  "},
	} {
		if reply, ok := chat.Deliver(in); ok || reply != "" {
			t.Errorf("answered %+v with %q", in, reply)
		}
	}
	if len(chat.sent) != 0 || len(d.sent) != 0 {
		t.Fatalf("sent %v, %v", chat.sent, d.sent)
	}
	if _, ok := chat.Deliver(from("?")); !ok {
		t.Fatal("didn't answer the allowed number")
	}
	// An empty allowlist answers no one; so does one that can't be read.
	if err := saveConfig(b.Dir, Config{}); err != nil {
		t.Fatal(err)
	}
	if _, ok := chat.Deliver(from("?")); ok {
		t.Fatal("answered with no one allowed")
	}
	if err := os.WriteFile(filepath.Join(b.Dir, "config.json"), []byte("{"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, ok := chat.Deliver(from("?")); ok {
		t.Fatal("answered with a broken config")
	}
}

func TestParseSessions(t *testing.T) {
	got := parseSessions(strings.Join([]string{
		"id 1 · fix-login (claude) · waiting on the user (Bash) · /Users/me/src/app · branch main · PR #3 open",
		"id 2 · notes (shell) · idle · /Users/me",
		"id 3 · odd (name) (codex) · working · /tmp/x  ← you",
		"No sessions.",
	}, "\n"))
	want := []Session{
		{ID: "1", Name: "fix-login", Agent: "claude", State: "waiting", Detail: "Bash", Folder: "/Users/me/src/app"},
		{ID: "2", Name: "notes", Agent: "shell", State: "idle", Folder: "/Users/me"},
		{ID: "3", Name: "odd (name)", Agent: "codex", State: "working", Folder: "/tmp/x"},
	}
	if len(got) != len(want) {
		t.Fatalf("got %+v", got)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Errorf("line %d: got %+v, want %+v", i, got[i], want[i])
		}
	}
}

func TestMatch(t *testing.T) {
	all := []Session{{ID: "1", Name: "fix-login"}, {ID: "2", Name: "fix-ui"}, {ID: "3", Name: "notes"}, {ID: "4", Name: "Notes2"}, {ID: "5", Name: "dup"}, {ID: "6", Name: "dup"}}
	for key, want := range map[string]string{
		"fix-login": "1", "FIX-LOGIN": "1", "Fix login": "1", "fix-l": "1", "fixl": "1",
		"notes": "3", "NOTES": "3", "notes2": "4", "not": "", "fix": "", "2": "2", "zzz": "", "dup": "",
	} {
		s, why := pick(all, key)
		if s.ID != want {
			t.Errorf("pick(%q) = %q (%s), want %q", key, s.ID, why, want)
		}
	}
	if _, why := pick(all, "fix"); !strings.Contains(why, "fix-login, fix-ui") {
		t.Errorf("ambiguous: %s", why)
	}
	if _, why := pick(all, "dup"); !strings.Contains(why, "dup (id 5), dup (id 6)") {
		t.Errorf("same names: %s", why)
	}
}

func TestCommands(t *testing.T) {
	home, _ := os.UserHomeDir()
	d := &fakeDino{
		sessions: []Session{
			{ID: "1", Name: "docs", Agent: "codex", State: "idle", Folder: "/r/docs"},
			{ID: "2", Name: "fix-login", Agent: "claude", State: "working", Folder: "/r/app"},
			{ID: "3", Name: "deploy", Agent: "claude", State: "waiting", Detail: "Bash", Folder: "/r/infra"},
			{ID: "4", Name: "old", Agent: "claude", State: "exited", Folder: "/r/old"},
		},
		reads: map[string]string{"1": "docs (codex), idle in /r/docs\n\n## Screen now\n> all done\n\n"},
	}
	b, chat, now := newBot(t, d)
	say := func(text string) string {
		t.Helper()
		reply, ok := chat.Deliver(from(text))
		if !ok {
			t.Fatalf("%q wasn't answered", text)
		}
		return reply
	}
	if got, want := say("?"), "deploy · claude · waiting on you (Bash) · infra\nfix-login · claude · working · app\ndocs · codex · idle · docs\nold · claude · exited · old"; got != want {
		t.Errorf("? =\n%s\nwant\n%s", got, want)
	}
	if say("LS") != say("?") || say("Status") != say("?") {
		t.Error("ls and status aren't ?")
	}
	if got := say("Docs"); got != "docs · codex · idle · docs\n\n> all done" {
		t.Errorf("read: %q", got)
	}
	if got := say("docs:"); got != say("docs") {
		t.Errorf("name and a colon: %q", got)
	}
	if got := say("doc: write the README"); got != "Sent to docs. I'll message you when it's done." {
		t.Errorf("send: %q", got)
	}
	if d.sent[0] != "1|write the README" {
		t.Errorf("sent %v", d.sent)
	}
	if got := say("docs：again"); !strings.HasPrefix(got, "Sent to docs") || d.sent[1] != "1|again" {
		t.Errorf("full-width colon: %q %v", got, d.sent)
	}
	d.sendErr = errors.New("fix-login is working; message it once it's idle")
	if got := say("fix: stop"); got != "Not sent: fix-login is working; message it once it's idle" {
		t.Errorf("refused: %q", got)
	}
	d.sendErr = nil
	if got := say("nope"); !strings.Contains(got, `No session "nope"`) {
		t.Errorf("unknown: %q", got)
	}
	if got := say("docs write it"); !strings.Contains(got, "docs: write it") {
		t.Errorf("no colon: %q", got)
	}
	if got := say("new claude ~/src/app: fix the tests"); !strings.HasPrefix(got, "Started new-one · claude") {
		t.Errorf("new: %q", got)
	}
	if d.created[0] != "claude|"+filepath.Join(home, "src/app")+"|fix the tests" {
		t.Errorf("created %v", d.created)
	}
	if got := say("new claude"); !strings.HasPrefix(got, "Say it as") {
		t.Errorf("new, no folder: %q", got)
	}
	if !strings.Contains(say("help"), "<name>: <text>") {
		t.Error("help")
	}
	if got := say("Mute"); !strings.HasPrefix(got, "Muted") {
		t.Errorf("mute: %q", got)
	}
	if cfg, _ := loadConfig(b.Dir); !cfg.Muted || cfg.Allow[0] != me {
		t.Errorf("mute kept %+v", cfg)
	}
	if got := say("docs: more"); got != "Sent to docs. Send docs to see its answer." {
		t.Errorf("send, muted: %q", got)
	}
	say("unmute")
	if cfg, _ := loadConfig(b.Dir); cfg.Muted {
		t.Error("still muted")
	}
	// What arrives long after it was sent is read, not acted on.
	n := len(d.sent)
	late := from("docs: deploy now")
	late.Sent = now.Add(-2 * time.Hour)
	if reply, _ := chat.Deliver(late); !strings.Contains(reply, "2 h after you sent it") || len(d.sent) != n {
		t.Errorf("late: %q, %v", reply, d.sent)
	}
	late.Text = "docs"
	if reply, _ := chat.Deliver(late); !strings.HasPrefix(reply, "docs · codex") {
		t.Errorf("late read: %q", reply)
	}
	late.Text, late.Sent = "docs: now", now.Add(-time.Minute)
	if reply, _ := chat.Deliver(late); !strings.HasPrefix(reply, "Sent") {
		t.Errorf("a minute late: %q", reply)
	}
}

func TestLatestReply(t *testing.T) {
	read := "fix (claude), idle in /r\nLast messaged by x's agent\n\n## Conversation (latest last)\n" +
		"User: first\nClaude: old answer\nUser: fix it\nplease\nClaude: [Bash go test]\nClaude: Fixed.\n\nAll tests pass.\nClaude: [Read main.go]\n\n## Screen now\n> prompt"
	if got := latestReply(read); got != "Fixed.\n\nAll tests pass." {
		t.Errorf("got %q", got)
	}
	toolsOnly := "x\n\n## Conversation (latest last)\nUser: go\nClaude: [Bash ls]\n\n## Screen now\n$"
	if got := latestReply(toolsOnly); got != "[Bash ls]" {
		t.Errorf("tools only: %q", got)
	}
	// Nothing after the user's message yet, or no conversation: the screen's bottom.
	waiting := "x\n\n## Conversation (latest last)\nUser: go\n\n## Screen now\nthinking…\n\n   \n"
	if got := latestReply(waiting); got != "thinking…" {
		t.Errorf("unanswered: %q", got)
	}
	opencode := "x\n\n## Conversation (latest last)\nuser: hi\nassistant: hello there\n\n## Screen now\n"
	if got := latestReply(opencode); got != "hello there" {
		t.Errorf("opencode: %q", got)
	}
	long := strings.Repeat("word ", 100) + "\n" + strings.Repeat("é", maxReply-10)
	got := latestReply("x\n\n## Screen now\n" + long)
	if !strings.HasPrefix(got, "…é") || len([]rune(got)) > maxReply+1 {
		t.Errorf("trimmed to %d: %.20q", len([]rune(got)), got)
	}
}

func TestUpdates(t *testing.T) {
	d := &fakeDino{
		sessions: []Session{
			{ID: "1", Name: "a", Agent: "claude", State: "idle"},
			{ID: "2", Name: "b", Agent: "claude", State: "working"},
			{ID: "3", Name: "c", Agent: "claude", State: "waiting", Detail: "Bash"},
		},
		reads: map[string]string{"2": "b\n\n## Conversation (latest last)\nUser: go\nClaude: done it", "3": "c"},
	}
	b, chat, now := newBot(t, d)
	set := func(id, state string) {
		for i := range d.sessions {
			if d.sessions[i].ID == id {
				d.sessions[i].State = state
			}
		}
	}
	tick := func(after time.Duration) []string {
		*now = now.Add(after)
		n := len(chat.sent)
		b.Poll()
		return chat.sent[n:]
	}
	// What they're doing when it starts owes nothing; what's working is watched.
	if got := tick(0); len(got) != 0 {
		t.Fatalf("startup: %v", got)
	}
	set("2", "idle")
	if got := tick(3 * time.Second); len(got) != 1 || got[0] != me+"|b is done · claude\n\ndone it" {
		t.Fatalf("working → idle: %v", got)
	}
	if got := tick(3 * time.Second); len(got) != 0 {
		t.Fatalf("still idle: %v", got)
	}
	// Once it has written, updates go to the chat it wrote from.
	chat.Deliver(from("?"))
	set("3", "working")
	tick(3 * time.Second)
	set("3", "waiting")
	if got := tick(3 * time.Second); len(got) != 1 || !strings.HasPrefix(got[0], me+"@s.whatsapp.net|c is waiting on you (Bash) · claude") {
		t.Fatalf("working → waiting: %v", got)
	}
	// Flapping: one update a minute, the one held back sent when the minute is up.
	set("3", "working")
	tick(3 * time.Second)
	set("3", "idle")
	if got := tick(3 * time.Second); len(got) != 0 {
		t.Fatalf("too soon: %v", got)
	}
	set("3", "working")
	tick(3 * time.Second)
	set("3", "idle")
	tick(3 * time.Second)
	if got := tick(time.Minute); len(got) != 1 || !strings.Contains(got[0], "c is done") {
		t.Fatalf("held back: %v", got)
	}
	if got := tick(time.Minute); len(got) != 0 {
		t.Fatalf("sent twice: %v", got)
	}
	// A message sent arms it, once dinod's idle can be from after it.
	if reply, _ := chat.Deliver(from("a: hi")); !strings.HasPrefix(reply, "Sent to a") {
		t.Fatal(reply)
	}
	if got := tick(time.Second); len(got) != 0 {
		t.Fatalf("idle just after the message: %v", got)
	}
	if got := tick(3 * time.Second); len(got) != 1 || !strings.Contains(got[0], "a is done") {
		t.Fatalf("after the message: %v", got)
	}
	// Muted: nothing, and nothing saved up for after.
	chat.Deliver(from("mute"))
	set("2", "working")
	tick(3 * time.Second)
	set("2", "idle")
	if got := tick(3 * time.Second); len(got) != 0 {
		t.Fatalf("muted: %v", got)
	}
	chat.Deliver(from("unmute"))
	if got := tick(3 * time.Second); len(got) != 0 {
		t.Fatalf("after unmute: %v", got)
	}
	// Exiting isn't stopping to wait; a session that's gone is forgotten.
	set("2", "working")
	tick(3 * time.Second)
	set("2", "exited")
	if got := tick(3 * time.Second); len(got) != 0 {
		t.Fatalf("exited: %v", got)
	}
	d.sessions = d.sessions[:1]
	tick(3 * time.Second)
	if len(b.watched) != 1 {
		t.Fatalf("watching %d", len(b.watched))
	}
}

func TestConfigIsPrivate(t *testing.T) {
	home := t.TempDir()
	t.Setenv("DINO_HOME", home)
	if err := os.MkdirAll(filepath.Join(home, "whatsapp"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, "whatsapp", "device.db"), nil, 0o644); err != nil {
		t.Fatal(err)
	}
	dir, err := storeDir()
	if err != nil {
		t.Fatal(err)
	}
	if err := saveConfig(dir, Config{Allow: []string{me}}); err != nil {
		t.Fatal(err)
	}
	for name, want := range map[string]os.FileMode{"": 0o700, "device.db": 0o600, "config.json": 0o600} {
		fi, err := os.Stat(filepath.Join(dir, name))
		if err != nil || fi.Mode().Perm() != want {
			t.Errorf("%s: %v %v, want %v", name, fi.Mode().Perm(), err, want)
		}
	}
}
