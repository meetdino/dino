package main

import (
	"context"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"
	"unicode"
	"unicode/utf8"
)

// Incoming is a message as the bot needs it, whatever carried it.
type Incoming struct {
	// The sender's phone number, digits only; empty when it isn't known.
	From string
	// Where an answer goes, as the transport understands it.
	Chat   string
	Text   string
	Group  bool
	FromMe bool
	// When it was sent; zero when unknown.
	Sent time.Time
}

// Transport sends a message: to a chat an Incoming named, or to a phone number.
type Transport interface {
	Send(to, text string) error
}

const (
	// How much of a session's latest answer a message carries.
	maxReply = 1500
	// A message that sends or starts something, older than this when it arrives, isn't acted on:
	// it was written for a moment that has passed.
	stale = 10 * time.Minute
	// dinod calls a session idle once 2.5 s pass with no output (crates/dino/src/mcp.rs, status):
	// just after a message is typed into it, "idle" can still be from before.
	settle = 3 * time.Second
	// At most one update per session this often; one held back goes once the time is up.
	minGap = time.Minute
)

// Bot answers the allowed numbers' messages and tells them when a session finishes or waits.
type Bot struct {
	Dino Dino
	Out  Transport
	// Where config.json is.
	Dir string
	Now func() time.Time

	mu      sync.Mutex
	chats   map[string]string // number → the chat it last wrote from
	watched map[string]*watch // session id → what's known of it
}

// watch is what the bot knows of a session between polls.
type watch struct {
	// Seen working, or sent a message, since its last update: it's owed one when it stops.
	armed bool
	// When a message armed it; zero when it was seen working.
	since    time.Time
	lastPush time.Time
}

func (b *Bot) now() time.Time {
	if b.Now != nil {
		return b.Now()
	}
	return time.Now()
}

// Handle answers one message. It answers nothing, and says it didn't (false: no read receipt
// either), to anyone not on the allowlist, to a group, and to what this account sent itself.
func (b *Bot) Handle(in Incoming) (string, bool) {
	if in.Group || in.FromMe || in.From == "" || strings.TrimSpace(in.Text) == "" {
		return "", false
	}
	cfg, err := loadConfig(b.Dir)
	if err != nil {
		log.Printf("not answering: %v", err)
		return "", false
	}
	if !cfg.allows(in.From) {
		return "", false
	}
	b.mu.Lock()
	if b.chats == nil {
		b.chats = map[string]string{}
	}
	if in.Chat != "" {
		b.chats[in.From] = in.Chat
	}
	b.mu.Unlock()
	return b.command(strings.TrimSpace(in.Text), in, cfg), true
}

const helpText = `What dino understands:
? — your sessions, the ones waiting on you first
<name> — its latest answer
<name>: <text> — send it a message
new <agent> <folder>: <text> — start one, e.g. new claude ~/src/app: fix the tests
mute, unmute — the messages when a session finishes or waits on you
The start of a name is enough when only one session's name starts so.`

func (b *Bot) command(text string, in Incoming, cfg Config) string {
	lower := strings.ToLower(text)
	switch strings.TrimRight(lower, ".!") {
	case "?", "ls", "list", "status":
		return b.list()
	case "help", "h", "commands", "hi", "hello":
		return helpText
	case "mute":
		return b.setMuted(true)
	case "unmute":
		return b.setMuted(false)
	}
	if strings.HasPrefix(lower, "new ") {
		if late := b.late(in); late != "" {
			return late
		}
		return b.create(strings.TrimSpace(text[4:]))
	}
	sessions, err := b.Dino.Sessions()
	if err != nil {
		return err.Error()
	}
	if name, msg, ok := splitColon(text); ok && name != "" {
		s, why := pick(sessions, name)
		if why != "" {
			return why
		}
		if msg == "" {
			return b.read(s)
		}
		if late := b.late(in); late != "" {
			return late
		}
		return b.send(s, msg, cfg)
	}
	if hits := match(sessions, text); len(hits) > 0 {
		s, why := choose(text, hits)
		if why != "" {
			return why
		}
		return b.read(s)
	}
	out := fmt.Sprintf("No session %q. Send ? for your sessions, help for the rest.", text)
	if first, rest, ok := strings.Cut(text, " "); ok && strings.TrimSpace(rest) != "" {
		if hits := match(sessions, first); len(hits) == 1 {
			out = fmt.Sprintf("To message %s, put a colon after its name: %s: %s", hits[0].Name, hits[0].Name, strings.TrimSpace(rest))
		}
	}
	return out
}

// late says why a message that would act isn't acted on, when it arrived long after it was sent.
func (b *Bot) late(in Incoming) string {
	if in.Sent.IsZero() {
		return ""
	}
	if ago := b.now().Sub(in.Sent); ago > stale {
		return fmt.Sprintf("That reached me %s after you sent it, so I didn't act on it. Send it again if you still want it.", roughly(ago))
	}
	return ""
}

// roughly is "25 min", "3 h" or "2 days".
func roughly(d time.Duration) string {
	switch {
	case d < time.Hour:
		return fmt.Sprintf("%d min", int(d.Minutes()))
	case d < 48*time.Hour:
		return fmt.Sprintf("%d h", int(d.Hours()))
	}
	return fmt.Sprintf("%d days", int(d.Hours()/24))
}

func (b *Bot) setMuted(muted bool) string {
	cfg, err := loadConfig(b.Dir)
	if err != nil {
		return err.Error()
	}
	cfg.Muted = muted
	if err := saveConfig(b.Dir, cfg); err != nil {
		return err.Error()
	}
	if muted {
		return "Muted: no updates until you send unmute. Questions still get answers."
	}
	return "Unmuted: I'll message you when a session finishes or waits on you."
}

// splitColon splits "name: text" at its first colon (a full-width one too).
func splitColon(text string) (name, msg string, ok bool) {
	i := strings.IndexAny(text, ":：")
	if i < 0 {
		return "", "", false
	}
	_, size := utf8.DecodeRuneInString(text[i:])
	return strings.TrimSpace(text[:i]), strings.TrimSpace(text[i+size:]), true
}

// fold is a name for loose matching: lowercase letters and digits only, so "Fix login" finds
// fix-login.
func fold(s string) string {
	var b strings.Builder
	for _, r := range strings.ToLower(s) {
		if unicode.IsLetter(r) || unicode.IsDigit(r) {
			b.WriteRune(r)
		}
	}
	return b.String()
}

// match finds the sessions `key` names: by id or exact name, then ignoring case, then ignoring
// punctuation, then by the start of the name. The first of those that finds any wins.
func match(all []Session, key string) []Session {
	key = strings.TrimSpace(key)
	k := fold(key)
	levels := []func(Session) bool{
		func(s Session) bool { return s.ID == key || s.Name == key },
		func(s Session) bool { return strings.EqualFold(s.Name, key) },
		func(s Session) bool { return k != "" && fold(s.Name) == k },
		func(s Session) bool { return k != "" && strings.HasPrefix(fold(s.Name), k) },
	}
	for _, level := range levels {
		var hits []Session
		for _, s := range all {
			if level(s) {
				hits = append(hits, s)
			}
		}
		if len(hits) > 0 {
			return hits
		}
	}
	return nil
}

// pick is the one session `key` names, or why there isn't one.
func pick(all []Session, key string) (Session, string) {
	return choose(key, match(all, key))
}

func choose(key string, hits []Session) (Session, string) {
	switch len(hits) {
	case 0:
		return Session{}, fmt.Sprintf("No session %q. Send ? for your sessions.", key)
	case 1:
		return hits[0], ""
	}
	var names []string
	for _, s := range hits {
		n := s.Name
		for _, o := range hits {
			if o.ID != s.ID && strings.EqualFold(o.Name, s.Name) {
				n += " (id " + s.ID + ")"
				break
			}
		}
		names = append(names, n)
	}
	return Session{}, fmt.Sprintf("%q could be %s. Say more of the name.", key, strings.Join(names, ", "))
}

// order puts what needs the user first, then what's working, then what's done.
func order(state string) int {
	switch state {
	case "waiting":
		return 0
	case "working", "busy":
		return 1
	case "idle":
		return 2
	}
	return 3
}

func statusWords(s Session) string {
	switch s.State {
	case "waiting":
		if s.Detail != "" {
			return "waiting on you (" + s.Detail + ")"
		}
		return "waiting on you"
	case "":
		return "?"
	}
	return s.State
}

func shortFolder(dir string) string {
	if home, err := os.UserHomeDir(); err == nil && filepath.Clean(dir) == filepath.Clean(home) {
		return "~"
	}
	if dir == "" {
		return ""
	}
	return filepath.Base(dir)
}

func line(s Session) string {
	parts := []string{s.Name}
	if s.Agent != "" {
		parts = append(parts, s.Agent)
	}
	parts = append(parts, statusWords(s))
	if f := shortFolder(s.Folder); f != "" {
		parts = append(parts, f)
	}
	return strings.Join(parts, " · ")
}

func (b *Bot) list() string {
	sessions, err := b.Dino.Sessions()
	if err != nil {
		return err.Error()
	}
	if len(sessions) == 0 {
		return "No sessions."
	}
	sort.SliceStable(sessions, func(i, j int) bool { return order(sessions[i].State) < order(sessions[j].State) })
	var lines []string
	for _, s := range sessions {
		lines = append(lines, line(s))
	}
	return strings.Join(lines, "\n")
}

func (b *Bot) read(s Session) string {
	text, err := b.Dino.Read(s.ID)
	if err != nil {
		return err.Error()
	}
	if r := latestReply(text); r != "" {
		return line(s) + "\n\n" + r
	}
	return line(s)
}

func (b *Bot) send(s Session, msg string, cfg Config) string {
	if _, err := b.Dino.Send(s.ID, msg); err != nil {
		return "Not sent: " + err.Error()
	}
	b.arm(s.ID)
	if cfg.Muted {
		return fmt.Sprintf("Sent to %s. Send %s to see its answer.", s.Name, s.Name)
	}
	return fmt.Sprintf("Sent to %s. I'll message you when it's done.", s.Name)
}

// create starts a session from "<agent> <folder>: <prompt>".
func (b *Bot) create(spec string) string {
	const usage = "Say it as: new <agent> <folder>: <what to do>, e.g. new claude ~/src/app: fix the tests"
	head, prompt, ok := splitColon(spec)
	if !ok || prompt == "" {
		return usage
	}
	agent, folder, _ := strings.Cut(head, " ")
	agent, folder = strings.ToLower(strings.TrimSpace(agent)), strings.TrimSpace(folder)
	if agent == "" || folder == "" {
		return usage
	}
	if home, err := os.UserHomeDir(); err == nil {
		if folder == "~" {
			folder = home
		} else if strings.HasPrefix(folder, "~/") {
			folder = filepath.Join(home, folder[2:])
		} else if !filepath.IsAbs(folder) {
			folder = filepath.Join(home, folder)
		}
	}
	said, err := b.Dino.Create(agent, folder, prompt)
	if err != nil {
		return "Not started: " + err.Error()
	}
	if started := parseSessions(strings.TrimPrefix(said, "Started ")); len(started) == 1 {
		b.arm(started[0].ID)
		return fmt.Sprintf("Started %s. I'll message you when it's done.", line(started[0]))
	}
	return said
}

// arm owes session `id` an update when it next stops, as when it's seen working.
func (b *Bot) arm(id string) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.watched == nil {
		b.watched = map[string]*watch{}
	}
	w := b.watched[id]
	if w == nil {
		w = &watch{}
		b.watched[id] = w
	}
	w.armed, w.since = true, b.now()
}

// Poll looks at the sessions once and sends the updates owed: a session seen working (or sent a
// message) that is now idle or waiting on the user. What sessions are doing when the bot starts
// owes nothing.
func (b *Bot) Poll() {
	sessions, err := b.Dino.Sessions()
	if err != nil {
		return
	}
	cfg, err := loadConfig(b.Dir)
	if err != nil {
		return
	}
	now := b.now()
	var due []Session
	b.mu.Lock()
	if b.watched == nil {
		b.watched = map[string]*watch{}
	}
	seen := map[string]bool{}
	for _, s := range sessions {
		seen[s.ID] = true
		w := b.watched[s.ID]
		if w == nil {
			w = &watch{}
			b.watched[s.ID] = w
		}
		switch s.State {
		case "working":
			w.armed, w.since = true, time.Time{}
		case "idle", "waiting":
			if !w.armed || (!w.since.IsZero() && now.Sub(w.since) < settle) {
				continue
			}
			if cfg.Muted {
				w.armed = false
				continue
			}
			// Held back, it stays owed, and goes once the time is up if the session is still stopped.
			if !w.lastPush.IsZero() && now.Sub(w.lastPush) < minGap {
				continue
			}
			w.armed, w.lastPush = false, now
			due = append(due, s)
		case "exited":
			w.armed = false
		}
	}
	for id := range b.watched {
		if !seen[id] {
			delete(b.watched, id)
		}
	}
	targets := map[string]string{}
	for _, n := range cfg.Allow {
		targets[n] = n
		if c := b.chats[n]; c != "" {
			targets[n] = c
		}
	}
	b.mu.Unlock()
	for _, s := range due {
		text := b.notice(s)
		for _, to := range targets {
			if err := b.Out.Send(to, text); err != nil {
				log.Printf("couldn't send the update about %s: %v", s.Name, err)
			}
		}
	}
}

func (b *Bot) notice(s Session) string {
	head := s.Name + " is done"
	if s.State == "waiting" {
		head = s.Name + " is " + statusWords(s)
	}
	var rest []string
	if s.Agent != "" {
		rest = append(rest, s.Agent)
	}
	if f := shortFolder(s.Folder); f != "" {
		rest = append(rest, f)
	}
	if len(rest) > 0 {
		head += " · " + strings.Join(rest, " · ")
	}
	text, err := b.Dino.Read(s.ID)
	if err != nil {
		return head
	}
	if r := latestReply(text); r != "" {
		return head + "\n\n" + r
	}
	return head
}

// Watch polls until ctx ends.
func (b *Bot) Watch(ctx context.Context, every time.Duration) {
	t := time.NewTicker(every)
	defer t.Stop()
	for {
		b.Poll()
		select {
		case <-ctx.Done():
			return
		case <-t.C:
		}
	}
}

const (
	conversationMark = "## Conversation (latest last)\n"
	screenMark       = "\n## Screen now\n"
)

// latestReply is the agent's answer since the user's last message, from read_session's text
// (crates/dino-daemon/src/peers.rs, read): its conversation when dino can read it, otherwise the
// bottom of its screen. At most maxReply characters, the end kept.
func latestReply(text string) string {
	var screen string
	if i := strings.LastIndex(text, screenMark); i >= 0 {
		screen, text = text[i+len(screenMark):], text[:i]
	}
	if i := strings.Index(text, conversationMark); i >= 0 {
		if r := lastTurn(text[i+len(conversationMark):]); r != "" {
			return trimTail(r, maxReply)
		}
	}
	return trimTail(screenTail(screen), maxReply)
}

// The labels conversation entries start with: Claude's (transcript.rs), OpenCode's roles.
var userLabels = []string{"User: ", "user: "}
var agentLabels = []string{"Claude: ", "assistant: "}

func label(l string, labels []string) (string, bool) {
	for _, p := range labels {
		if strings.HasPrefix(l, p) {
			return l[len(p):], true
		}
	}
	return "", false
}

// lastTurn is the agent's entries after the user's last one, tool calls left out when there's
// text besides them.
func lastTurn(conv string) string {
	type entry struct {
		user  bool
		lines []string
	}
	var entries []entry
	for _, l := range strings.Split(conv, "\n") {
		if body, ok := label(l, userLabels); ok {
			entries = append(entries, entry{true, []string{body}})
		} else if body, ok := label(l, agentLabels); ok {
			entries = append(entries, entry{false, []string{body}})
		} else if len(entries) > 0 {
			e := &entries[len(entries)-1]
			e.lines = append(e.lines, l)
		}
	}
	var turn []string
	var tools []string
	for i := len(entries) - 1; i >= 0 && !entries[i].user; i-- {
		body := strings.TrimSpace(strings.Join(entries[i].lines, "\n"))
		if body == "" {
			continue
		}
		if isToolCall(body) {
			tools = append([]string{body}, tools...)
		} else {
			turn = append([]string{body}, turn...)
		}
	}
	if len(turn) == 0 {
		turn = tools
	}
	return strings.Join(turn, "\n\n")
}

// isToolCall is an entry that's only "[Bash git status]".
func isToolCall(body string) bool {
	return !strings.Contains(body, "\n") && strings.HasPrefix(body, "[") && strings.HasSuffix(body, "]")
}

// screenTail is the screen's last lines with text, without the blank ones below them.
func screenTail(screen string) string {
	lines := strings.Split(screen, "\n")
	for i := range lines {
		lines[i] = strings.TrimRightFunc(lines[i], unicode.IsSpace)
	}
	for len(lines) > 0 && lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	if len(lines) > 25 {
		lines = lines[len(lines)-25:]
	}
	for len(lines) > 0 && lines[0] == "" {
		lines = lines[1:]
	}
	return strings.Join(lines, "\n")
}

// trimTail keeps the last n characters of s, from the start of a line when one starts near the
// cut.
func trimTail(s string, n int) string {
	s = strings.TrimSpace(s)
	r := []rune(s)
	if len(r) <= n {
		return s
	}
	cut := string(r[len(r)-n:])
	if i := strings.IndexByte(cut, '\n'); i >= 0 && i < 200 {
		cut = cut[i+1:]
	}
	return "…" + strings.TrimLeft(cut, " ")
}
