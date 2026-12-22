# dino on WhatsApp

`dino-whatsapp` makes dino a WhatsApp contact. Message it from your own WhatsApp to see what your
sessions are doing, read an agent's latest answer, or send it a message; it messages you when a
session finishes or waits on you. Useful where only messaging apps get through, such as a plane's
free Wi‑Fi.

It links to a WhatsApp account of its own as a linked device, the way WhatsApp Web does, and runs
on the Mac that runs dino. Nothing else is involved: no server of dino's, no WhatsApp Business
account.

## Before you start: the risks

- **This is an unofficial WhatsApp client** ([whatsmeow](https://github.com/tulir/whatsmeow)).
  WhatsApp's terms don't allow unofficial clients, and WhatsApp can ban a number that uses one.
- **Use a number that's only for dino**, never your own. A prepaid SIM or a second number on a spare
  phone works. If it's banned, you lose that number, not yours.
- **The phone with that number must come online every 14 days or so**, or WhatsApp unlinks dino. Keep
  it charged and on Wi‑Fi somewhere, or turn it on now and then.
- **Whoever can write from an allowed number can steer your agents.** Allow only numbers you control.

## Set it up

1. Register WhatsApp on the spare phone, with the number for dino.
2. Build it (Go 1.26 or later): `cd whatsapp && go build -o ~/.local/bin/dino-whatsapp .`
3. Link it: `dino-whatsapp link`, then on the spare phone, WhatsApp → Settings → Linked devices →
   Link a device, and scan the code in your terminal.
4. Say who may message it, with the country code: `dino-whatsapp allow +47 912 34 567`.
5. Start it: `dino-whatsapp run`. It runs until you stop it (Ctrl-C), and needs dino running.

Then message the dino number from your own WhatsApp: send `?`.

## What to send

| Send | You get |
| --- | --- |
| `?` (or `ls`, `status`) | Your sessions, one a line: the ones waiting on you first, then working, then idle |
| `fix-login` | That session's latest answer |
| `fix-login: also update the tests` | The message typed into that session, as if you had |
| `new claude ~/src/app: fix the tests` | A new session, Claude Code in that folder, with that first message |
| `mute` / `unmute` | Stop or start the messages when a session finishes or waits on you |
| `help` | This list |

Names needn't be exact: `fix` is enough when only one session's name starts with it, and case
doesn't matter. When a name fits more than one session, dino lists them.

A session takes a message only while it's idle, and dino says so when it isn't. Shells, and agents
in bypass mode, can't be messaged this way: dino lets one agent message another only when that
one still asks before acting, and dino-whatsapp messages them as an agent would. A message that
reaches dino more than 10 minutes after you sent it (the Mac was off, or offline) isn't acted on;
dino says so, and you can send it again.

## What it keeps, and where

In `~/.config/dino/whatsapp/` (or `$DINO_HOME/whatsapp/`), readable only by you:

- `device.db`: the linked device's keys. Anyone with this file can read and send that number's
  messages.
- `config.json`: the numbers allowed (`dino-whatsapp allow`, `disallow`), and whether it's muted.

Messages from anyone else, and from groups, are ignored: no answer, and no read receipt (WhatsApp
still shows them delivered). With no number allowed, it answers no one.

`dino-whatsapp unlink` unlinks it from WhatsApp and deletes the keys. You can also remove it on the
spare phone, under Linked devices.

## License

dino-whatsapp uses [libsignal](https://github.com/tulir/libsignal) for WhatsApp's encryption, which
is under the GPL-3.0, so the dino-whatsapp program as a whole is under the GPL-3.0 (its own code,
in `whatsapp/`, is MIT like the rest of dino). dino itself doesn't link it: it's a separate program
that talks to dino through `dino mcp`. See THIRD_PARTY_NOTICES.md.
