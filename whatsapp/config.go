package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
)

// Config is what config.json in the store folder says: who may message dino, and whether it
// sends updates by itself.
type Config struct {
	// Phone numbers, digits only with the country code ("4791234567"). No one else is answered.
	Allow []string `json:"allow"`
	// No pushes when a session finishes or waits; answers still come.
	Muted bool `json:"muted"`
}

// dinoHome is the folder dino keeps its settings and sessions in, as dino-core's config_dir
// finds it: $DINO_HOME, or ~/.config/dino ($XDG_CONFIG_HOME/dino on Linux when it's absolute).
func dinoHome() (string, error) {
	if d := os.Getenv("DINO_HOME"); d != "" {
		return d, nil
	}
	if runtime.GOOS != "darwin" {
		if x := os.Getenv("XDG_CONFIG_HOME"); filepath.IsAbs(x) {
			return filepath.Join(x, "dino"), nil
		}
	}
	home, err := os.UserHomeDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(home, ".config", "dino"), nil
}

// storeDir is where the WhatsApp link's keys and config.json live, made private to this user.
// The keys are the linked account's: anyone who reads them can read and send its messages.
func storeDir() (string, error) {
	home, err := dinoHome()
	if err != nil {
		return "", err
	}
	dir := filepath.Join(home, "whatsapp")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return "", err
	}
	// MkdirAll leaves an existing folder as it is.
	if err := os.Chmod(dir, 0o700); err != nil {
		return "", err
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return "", err
	}
	for _, e := range entries {
		if e.Type().IsRegular() {
			if err := os.Chmod(filepath.Join(dir, e.Name()), 0o600); err != nil {
				return "", err
			}
		}
	}
	return dir, nil
}

func loadConfig(dir string) (Config, error) {
	var c Config
	b, err := os.ReadFile(filepath.Join(dir, "config.json"))
	if errors.Is(err, os.ErrNotExist) {
		return c, nil
	}
	if err != nil {
		return c, err
	}
	if err := json.Unmarshal(b, &c); err != nil {
		return c, fmt.Errorf("%s: %w", filepath.Join(dir, "config.json"), err)
	}
	return c, nil
}

func saveConfig(dir string, c Config) error {
	if c.Allow == nil {
		c.Allow = []string{}
	}
	b, err := json.MarshalIndent(c, "", "  ")
	if err != nil {
		return err
	}
	tmp := filepath.Join(dir, ".config.json.tmp")
	if err := os.WriteFile(tmp, append(b, '\n'), 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, filepath.Join(dir, "config.json"))
}

// normalizeNumber turns "+47 912 34 567", "0047-91234567" or "4791234567" into "4791234567",
// the form WhatsApp's addresses use.
func normalizeNumber(s string) (string, error) {
	var b strings.Builder
	for _, r := range strings.TrimSpace(s) {
		switch {
		case r >= '0' && r <= '9':
			b.WriteRune(r)
		case r == ' ' || r == '-' || r == '(' || r == ')' || r == '.' || r == '+':
		default:
			return "", fmt.Errorf("%q isn't a phone number", s)
		}
	}
	n := strings.TrimPrefix(b.String(), "00")
	if len(n) < 7 || len(n) > 15 {
		return "", fmt.Errorf("%q isn't a phone number with its country code (like +47 912 34 567)", s)
	}
	return n, nil
}

func (c Config) allows(number string) bool {
	return number != "" && slices.Contains(c.Allow, number)
}
