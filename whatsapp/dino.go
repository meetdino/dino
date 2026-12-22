package main

import (
	"bufio"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

// Session is one line of list_sessions.
type Session struct {
	ID, Name, Agent string
	// "waiting", "working", "idle", "busy" or "exited".
	State string
	// What it waits on, for "waiting" ("Bash").
	Detail string
	Folder string
}

// Dino is what the bot asks dino, through `dino mcp`.
type Dino interface {
	Sessions() ([]Session, error)
	// Read gives read_session's text: a header line, the conversation when dino can read it, and
	// the screen.
	Read(id string) (string, error)
	// Send gives what dino said when it took the message.
	Send(id, text string) (string, error)
	Create(agent, folder, prompt string) (string, error)
}

// MCP speaks JSON-RPC to a `dino mcp` it starts, and starts it again if it goes away.
type MCP struct {
	Bin string
	Env []string
	// How long one call may take before the server is taken for stuck and started again.
	Timeout time.Duration

	mu    sync.Mutex
	cmd   *exec.Cmd
	in    io.WriteCloser
	lines chan string
	done  chan struct{}
	next  int
}

// dinoBin is the dino to ask: $DINO_BIN, the one beside this program (in the app, both are in
// Contents/Helpers), or the one on PATH.
func dinoBin() string {
	if b := os.Getenv("DINO_BIN"); b != "" {
		return b
	}
	if exe, err := os.Executable(); err == nil {
		if exe, err = filepath.EvalSymlinks(exe); err == nil {
			b := filepath.Join(filepath.Dir(exe), "dino")
			if fi, err := os.Stat(b); err == nil && !fi.IsDir() {
				return b
			}
		}
	}
	if b, err := exec.LookPath("dino"); err == nil {
		return b
	}
	return "dino"
}

// mcpEnv is this program's environment without DINO_SESSION: run from a dino session's
// terminal, the server would otherwise take the bot for that session's agent.
func mcpEnv() []string {
	var env []string
	for _, kv := range os.Environ() {
		if !strings.HasPrefix(kv, "DINO_SESSION=") {
			env = append(env, kv)
		}
	}
	return env
}

func (m *MCP) start() error {
	cmd := exec.Command(m.Bin, "mcp")
	cmd.Env = m.Env
	cmd.Stderr = os.Stderr
	in, err := cmd.StdinPipe()
	if err != nil {
		return err
	}
	out, err := cmd.StdoutPipe()
	if err != nil {
		return err
	}
	if err := cmd.Start(); err != nil {
		return fmt.Errorf("couldn't start %s mcp: %w", m.Bin, err)
	}
	lines, done := make(chan string, 16), make(chan struct{})
	go func() {
		defer func() { _ = cmd.Wait() }()
		sc := bufio.NewScanner(out)
		sc.Buffer(make([]byte, 0, 64<<10), 16<<20)
		for sc.Scan() {
			select {
			case lines <- sc.Text():
			case <-done:
				return
			}
		}
		close(lines)
	}()
	m.cmd, m.in, m.lines, m.done = cmd, in, lines, done
	if _, err := m.rpc("initialize", map[string]any{
		"protocolVersion": "2025-06-18",
		"capabilities":    map[string]any{},
		"clientInfo":      map[string]any{"name": "dino-whatsapp", "version": "1"},
	}); err != nil {
		m.stop()
		return err
	}
	return m.write(map[string]any{"jsonrpc": "2.0", "method": "notifications/initialized"})
}

func (m *MCP) stop() {
	if m.cmd == nil {
		return
	}
	_ = m.in.Close()
	close(m.done)
	if m.cmd.Process != nil {
		_ = m.cmd.Process.Kill()
	}
	m.cmd, m.in, m.lines, m.done = nil, nil, nil, nil
}

// Close stops the server.
func (m *MCP) Close() {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.stop()
}

func (m *MCP) write(msg any) error {
	b, err := json.Marshal(msg)
	if err != nil {
		return err
	}
	_, err = m.in.Write(append(b, '\n'))
	return err
}

var errServerGone = errors.New("dino mcp went away")

func (m *MCP) rpc(method string, params any) (json.RawMessage, error) {
	m.next++
	id := m.next
	if err := m.write(map[string]any{"jsonrpc": "2.0", "id": id, "method": method, "params": params}); err != nil {
		return nil, errServerGone
	}
	timeout := m.Timeout
	if timeout == 0 {
		timeout = time.Minute
	}
	deadline := time.After(timeout)
	for {
		select {
		case line, ok := <-m.lines:
			if !ok {
				return nil, errServerGone
			}
			var reply struct {
				ID     *int            `json:"id"`
				Result json.RawMessage `json:"result"`
				Error  *struct {
					Message string `json:"message"`
				} `json:"error"`
			}
			if json.Unmarshal([]byte(line), &reply) != nil || reply.ID == nil || *reply.ID != id {
				continue
			}
			if reply.Error != nil {
				return nil, errors.New(reply.Error.Message)
			}
			return reply.Result, nil
		case <-deadline:
			m.stop()
			return nil, fmt.Errorf("dino didn't answer in %s", timeout)
		}
	}
}

// Call runs one of dino's tools and gives the text it answered. A tool's own error (no such
// session, dino isn't running…) comes back as the error, in dino's words.
func (m *MCP) Call(tool string, args map[string]any) (string, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	var result json.RawMessage
	var err error
	for try := 0; try < 2; try++ {
		if m.cmd == nil {
			if err = m.start(); err != nil {
				return "", err
			}
		}
		result, err = m.rpc("tools/call", map[string]any{"name": tool, "arguments": args})
		if err != errServerGone {
			break
		}
		m.stop()
	}
	if err != nil {
		return "", err
	}
	var r struct {
		Content []struct {
			Text string `json:"text"`
		} `json:"content"`
		IsError bool `json:"isError"`
	}
	if err := json.Unmarshal(result, &r); err != nil {
		return "", err
	}
	var texts []string
	for _, c := range r.Content {
		texts = append(texts, c.Text)
	}
	text := strings.Join(texts, "\n")
	if r.IsError {
		return "", errors.New(text)
	}
	return text, nil
}

// mcpDino is Dino through a `dino mcp`.
type mcpDino struct{ m *MCP }

func (d mcpDino) Sessions() ([]Session, error) {
	text, err := d.m.Call("list_sessions", map[string]any{})
	if err != nil {
		return nil, err
	}
	return parseSessions(text), nil
}

func (d mcpDino) Read(id string) (string, error) {
	return d.m.Call("read_session", map[string]any{"session": id, "lines": 40})
}

func (d mcpDino) Send(id, text string) (string, error) {
	return d.m.Call("send_message", map[string]any{"session": id, "text": text})
}

func (d mcpDino) Create(agent, folder, prompt string) (string, error) {
	return d.m.Call("create_session", map[string]any{"agent": agent, "cwd": folder, "prompt": prompt})
}

// parseSessions reads list_sessions' lines, "id 3 · fix-login (claude) · waiting on the user
// (Bash) · /Users/me/app · branch main · …" (crates/dino/src/mcp.rs, describe and status).
func parseSessions(text string) []Session {
	var out []Session
	for _, line := range strings.Split(text, "\n") {
		parts := strings.Split(strings.TrimSuffix(strings.TrimSpace(line), "  ← you"), " · ")
		if len(parts) < 4 || !strings.HasPrefix(parts[0], "id ") {
			continue
		}
		s := Session{ID: strings.TrimPrefix(parts[0], "id "), Name: parts[1]}
		if i := strings.LastIndex(parts[1], " ("); i > 0 && strings.HasSuffix(parts[1], ")") {
			s.Name, s.Agent = parts[1][:i], parts[1][i+2:len(parts[1])-1]
		}
		switch status := parts[2]; {
		case strings.HasPrefix(status, "waiting on the user"):
			s.State = "waiting"
			s.Detail = strings.TrimSuffix(strings.TrimPrefix(strings.TrimPrefix(status, "waiting on the user"), " ("), ")")
		case status == "working" || status == "idle" || status == "exited" || status == "busy":
			s.State = status
		default:
			s.State = "busy"
		}
		s.Folder = parts[3]
		out = append(out, s)
	}
	return out
}
