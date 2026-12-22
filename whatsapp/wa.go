package main

import (
	"context"
	"errors"
	"fmt"
	"log"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"github.com/mdp/qrterminal/v3"
	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waCompanionReg"
	"go.mau.fi/whatsmeow/proto/waE2E"
	"go.mau.fi/whatsmeow/store"
	"go.mau.fi/whatsmeow/store/sqlstore"
	"go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
	waLog "go.mau.fi/whatsmeow/util/log"
	"google.golang.org/protobuf/proto"

	_ "github.com/mattn/go-sqlite3"
)

// openDevice opens the link's keys in the store folder: the one linked device, or a new one to
// link.
func openDevice(ctx context.Context, dir string) (*sqlstore.Container, *store.Device, error) {
	// Shown on the phone, in Linked devices.
	store.SetOSInfo("dino", [3]uint32{1, 0, 0})
	store.DeviceProps.PlatformType = waCompanionReg.DeviceProps_DESKTOP.Enum()
	db := filepath.Join(dir, "device.db")
	container, err := sqlstore.New(ctx, "sqlite3", "file:"+db+"?_foreign_keys=on", waLog.Noop)
	if err != nil {
		return nil, nil, err
	}
	device, err := container.GetFirstDevice(ctx)
	if err != nil {
		_ = container.Close()
		return nil, nil, err
	}
	return container, device, nil
}

func clientLog() waLog.Logger {
	return waLog.Stdout("whatsapp", "WARN", false)
}

func linked(d *store.Device) string {
	if d.ID == nil {
		return ""
	}
	return "+" + d.ID.User
}

func cmdLink(dir string) error {
	ctx := context.Background()
	container, device, err := openDevice(ctx, dir)
	if err != nil {
		return err
	}
	defer container.Close()
	if n := linked(device); n != "" {
		return fmt.Errorf("already linked to %s; run dino-whatsapp unlink first to link another number", n)
	}
	client := whatsmeow.NewClient(device, clientLog())
	connected := make(chan struct{}, 1)
	client.AddEventHandler(func(e any) {
		if _, ok := e.(*events.Connected); ok {
			select {
			case connected <- struct{}{}:
			default:
			}
		}
	})
	qr, err := client.GetQRChannel(ctx)
	if err != nil {
		return err
	}
	if err := client.Connect(); err != nil {
		return err
	}
	defer client.Disconnect()
	fmt.Println("On the phone with dino's WhatsApp number: WhatsApp → Settings → Linked devices → Link a device, and scan this:")
	for item := range qr {
		switch item.Event {
		case whatsmeow.QRChannelEventCode:
			fmt.Println()
			qrterminal.GenerateHalfBlock(item.Code, qrterminal.L, os.Stdout)
			fmt.Println("(A new code comes every 20 seconds or so until one is scanned.)")
		case whatsmeow.QRChannelSuccess.Event:
			// The phone counts the link once this device has connected with its new keys.
			select {
			case <-connected:
			case <-time.After(30 * time.Second):
			}
			fmt.Printf("\nLinked to %s.\n", linked(client.Store))
			cfg, _ := loadConfig(dir)
			if len(cfg.Allow) == 0 {
				fmt.Println("Next, say which number may message it: dino-whatsapp allow <your own number>")
			}
			fmt.Println("Then start it: dino-whatsapp run")
			return nil
		case whatsmeow.QRChannelTimeout.Event:
			return errors.New("no code was scanned in time; run dino-whatsapp link again")
		case whatsmeow.QRChannelClientOutdated.Event:
			return errors.New("WhatsApp says this client is too old: update dino-whatsapp (go.mau.fi/whatsmeow)")
		case whatsmeow.QRChannelEventPasskeyRequest:
			// Answering needs a WebAuthn authenticator (the passkey), which a terminal hasn't got.
			return errors.New("WhatsApp asks for this number's passkey to link it, which dino-whatsapp can't give: remove the passkey on the phone (WhatsApp → Settings → Account → Passkeys) and link again")
		case whatsmeow.QRChannelScannedWithoutMultidevice.Event:
			return errors.New("the phone that scanned the code can't link devices: update WhatsApp on it and link again")
		case whatsmeow.QRChannelEventError:
			return fmt.Errorf("linking failed: %v", item.Error)
		default:
			return fmt.Errorf("linking failed: %s", item.Event)
		}
	}
	return errors.New("linking ended without an answer from WhatsApp")
}

func cmdUnlink(dir string) error {
	ctx := context.Background()
	container, device, err := openDevice(ctx, dir)
	if err != nil {
		return err
	}
	defer container.Close()
	n := linked(device)
	if n == "" {
		fmt.Println("Not linked.")
		return nil
	}
	client := whatsmeow.NewClient(device, clientLog())
	client.EnableAutoReconnect = false
	err = client.Connect()
	if err == nil && client.WaitForConnection(20*time.Second) {
		err = client.Logout(ctx)
	} else if err == nil {
		err = errors.New("couldn't reach WhatsApp")
	}
	client.Disconnect()
	if err != nil {
		// The keys go anyway; the phone keeps listing the device until it's removed there.
		if derr := device.Delete(ctx); derr != nil {
			return fmt.Errorf("%v, and couldn't delete the keys here: %v", err, derr)
		}
		fmt.Printf("Deleted the keys for %s here, but %v: remove dino on the phone too (WhatsApp → Settings → Linked devices).\n", n, err)
		return nil
	}
	fmt.Printf("Unlinked %s.\n", n)
	return nil
}

// waTransport sends through a linked client.
type waTransport struct{ client *whatsmeow.Client }

func (t waTransport) Send(to, text string) error {
	var jid types.JID
	if strings.Contains(to, "@") {
		var err error
		if jid, err = types.ParseJID(to); err != nil {
			return err
		}
	} else {
		jid = types.NewJID(to, types.DefaultUserServer)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	_, err := t.client.SendMessage(ctx, jid, &waE2E.Message{Conversation: proto.String(text)})
	return err
}

// incoming is a WhatsApp message as the bot reads it. Its sender's phone number is the address
// itself, or, for one addressed by WhatsApp's private ids (LIDs), the number WhatsApp gave with
// it or has told this device before.
func incoming(ctx context.Context, client *whatsmeow.Client, m *events.Message) (Incoming, bool) {
	if m.IsEdit || m.Message == nil {
		return Incoming{}, false
	}
	text := m.Message.GetConversation()
	if text == "" {
		text = m.Message.GetExtendedTextMessage().GetText()
	}
	if text == "" {
		return Incoming{}, false
	}
	info := m.Info
	in := Incoming{
		Chat:   info.Chat.ToNonAD().String(),
		Text:   text,
		Group:  info.IsGroup || info.Chat.Server != types.DefaultUserServer && info.Chat.Server != types.HiddenUserServer,
		FromMe: info.IsFromMe,
		Sent:   info.Timestamp,
	}
	sender := info.Sender.ToNonAD()
	switch sender.Server {
	case types.DefaultUserServer:
		in.From = sender.User
	case types.HiddenUserServer:
		if alt := info.SenderAlt.ToNonAD(); alt.Server == types.DefaultUserServer {
			in.From = alt.User
		} else if pn, err := client.Store.LIDs.GetPNForLID(ctx, sender); err == nil && pn.Server == types.DefaultUserServer {
			in.From = pn.User
		}
	}
	return in, true
}

func cmdRun(dir string) error {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	container, device, err := openDevice(ctx, dir)
	if err != nil {
		return err
	}
	defer container.Close()
	if linked(device) == "" {
		return errors.New("not linked yet: run dino-whatsapp link first")
	}
	cfg, err := loadConfig(dir)
	if err != nil {
		return err
	}
	if len(cfg.Allow) == 0 {
		log.Printf("no one is allowed to message dino yet, so it answers no one: dino-whatsapp allow <number>")
	}
	m := &MCP{Bin: dinoBin(), Env: mcpEnv()}
	defer m.Close()
	client := whatsmeow.NewClient(device, clientLog())
	bot := &Bot{Dino: mcpDino{m}, Out: waTransport{client}, Dir: dir}
	fatal := make(chan error, 1)
	quit := func(err error) {
		select {
		case fatal <- err:
		default:
		}
	}
	client.AddEventHandler(func(e any) {
		switch v := e.(type) {
		case *events.Message:
			in, ok := incoming(ctx, client, v)
			if !ok {
				return
			}
			reply, answer := bot.Handle(in)
			if !answer {
				return
			}
			_ = client.MarkRead(ctx, []types.MessageID{v.Info.ID}, time.Now(), v.Info.Chat, v.Info.Sender)
			if err := bot.Out.Send(in.Chat, reply); err != nil {
				log.Printf("couldn't answer: %v", err)
			}
		case *events.Connected:
			log.Printf("connected to WhatsApp as %s, through %s", linked(client.Store), m.Bin)
		case *events.Disconnected:
			log.Printf("disconnected from WhatsApp; reconnecting")
		case *events.LoggedOut:
			quit(fmt.Errorf("WhatsApp unlinked this device (%s): run dino-whatsapp link again", v.Reason))
		case *events.StreamReplaced:
			quit(errors.New("another dino-whatsapp connected with this link; only one can run"))
		case *events.TemporaryBan:
			quit(errors.New(v.String()))
		case *events.ClientOutdated:
			quit(errors.New("WhatsApp says this client is too old: update dino-whatsapp (go.mau.fi/whatsmeow)"))
		}
	})
	if err := client.Connect(); err != nil {
		return err
	}
	defer client.Disconnect()
	go bot.Watch(ctx, 3*time.Second)
	select {
	case <-ctx.Done():
		return nil
	case err := <-fatal:
		return err
	}
}
