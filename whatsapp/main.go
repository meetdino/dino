// dino-whatsapp makes dino a WhatsApp contact: linked to a WhatsApp account of its own as a
// linked device (as WhatsApp Web is), it answers messages from the numbers allowed with what
// dino's sessions are doing, passes messages on to them, and says when one finishes or waits.
//
// It asks dino only through `dino mcp`, as an agent would. Its keys and config.json are in
// $DINO_HOME/whatsapp (~/.config/dino/whatsapp), private to the user.
package main

import (
	"fmt"
	"os"
	"slices"
	"strings"
	"syscall"
)

const usage = `dino-whatsapp: talk to dino's sessions from WhatsApp

  dino-whatsapp link               link to dino's own WhatsApp number (scan a QR code)
  dino-whatsapp allow [<number>]   let <number> message dino (with no number: who may)
  dino-whatsapp disallow <number>  stop answering <number>
  dino-whatsapp run                answer messages and send updates, until stopped
  dino-whatsapp unlink             unlink from WhatsApp and delete the keys here

Use a number that's only for dino: this is an unofficial WhatsApp client, which WhatsApp's
terms don't allow, and the number could be banned. See docs/whatsapp.md.`

func main() {
	// Everything written here (the keys, config.json) is for this user alone.
	syscall.Umask(0o077)
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, "dino-whatsapp:", err)
		os.Exit(1)
	}
}

func run(args []string) error {
	if len(args) == 0 || slices.Contains([]string{"-h", "--help", "help"}, args[0]) {
		fmt.Println(usage)
		return nil
	}
	dir, err := storeDir()
	if err != nil {
		return err
	}
	switch args[0] {
	case "link":
		return cmdLink(dir)
	case "run":
		return cmdRun(dir)
	case "unlink":
		return cmdUnlink(dir)
	case "allow", "disallow":
		return cmdAllow(dir, args[0] == "allow", args[1:])
	}
	return fmt.Errorf("no command %q\n\n%s", args[0], usage)
}

func cmdAllow(dir string, allow bool, args []string) error {
	cfg, err := loadConfig(dir)
	if err != nil {
		return err
	}
	if len(args) == 0 {
		if !allow {
			return fmt.Errorf("say which number: dino-whatsapp disallow <number>")
		}
		if len(cfg.Allow) == 0 {
			fmt.Println("No one may message dino yet: dino-whatsapp allow <number>")
		}
		for _, n := range cfg.Allow {
			fmt.Println("+" + n)
		}
		return nil
	}
	n, err := normalizeNumber(strings.Join(args, ""))
	if err != nil {
		return err
	}
	has := slices.Contains(cfg.Allow, n)
	switch {
	case allow && has:
		fmt.Printf("+%s may already message dino.\n", n)
		return nil
	case !allow && !has:
		fmt.Printf("+%s wasn't allowed.\n", n)
		return nil
	case allow:
		cfg.Allow = append(cfg.Allow, n)
	default:
		cfg.Allow = slices.DeleteFunc(cfg.Allow, func(a string) bool { return a == n })
	}
	if err := saveConfig(dir, cfg); err != nil {
		return err
	}
	if allow {
		fmt.Printf("+%s may message dino now.\n", n)
	} else {
		fmt.Printf("dino won't answer +%s any more.\n", n)
	}
	return nil
}
