# dino on WhatsApp

`dino whatsapp` lets you check on your agents and message them from WhatsApp: on a plane whose
free Wi-Fi lets only messaging apps through, say. You message a spare WhatsApp number linked to
dino; dino answers from your sessions, passes your messages to agents, and tells you when one is
done or needs you.

## Before you use it

- **It isn't an official WhatsApp client.** WhatsApp connects through
  [whatspipe](https://github.com/larstalian/whatspipe), which links to WhatsApp the way WhatsApp Web
  does, without WhatsApp's say. That's against WhatsApp's terms, and WhatsApp can ban the number
  it uses. Use a spare number kept only for this, never your own.
- **Whoever can message from an allowed number can run things on your Mac.** Messages from an
  allowed number go to your agents as if you'd typed them, agents in bypass mode included, and
  those run whatever they're told without asking. Allow only your own number, and keep your phone
  locked.
- **The spare number's phone has to come online now and then.** WhatsApp unlinks a linked device
  when its phone hasn't been online for about 14 days. If it does, `dino whatsapp run` stops and
  says so; `dino whatsapp link` links it again.
- whatspipe is a separate program, under the GPL. dino runs it and talks to it in JSON lines over its
  input and output; nothing of it is in dino.

## Set it up

1. Install whatspipe, with Go: `go install github.com/larstalian/whatspipe@latest`. dino finds it on
   your `PATH`, or where `go install` puts it (`~/go/bin`), or wherever `DINO_WHATSPIPE` says.
2. On the Mac, `dino whatsapp link`, and on the spare number's phone, open WhatsApp → Settings →
   Linked devices → Link a device, and scan the code it shows.
3. `dino whatsapp allow +4712345678`, with your own number, in international form.
4. `dino whatsapp run`, and leave it running (Ctrl-C stops it). It doesn't start dino: dino has
   to be running too, as it is while the app is open or a dino command has started it. One runs at
   a time: a second says the first is running and stops.

What whatspipe keeps (the linked account's keys and the numbers allowed) is in `whatsapp/` in dino's
folder (`~/.config/dino`, or `DINO_HOME`), private to you. `dino whatsapp allowed` lists the
numbers, `dino whatsapp disallow <number>` takes one off, and `dino whatsapp unlink` unlinks the
spare number.

When you reinstall WhatsApp on your phone, move it to a new phone, or change number, WhatsApp
gives that number a new identity, and whatspipe stops taking its messages: it may be someone else.
`dino whatsapp run` says so, and tells the other allowed numbers if there are any. Run
`dino whatsapp allow <number>` again on the Mac to take it back.

## What you can send

From your own number, to the spare one. Commands are in any case.

| Send | Answer |
| --- | --- |
| `?`, `ls` or `status` | Your sessions, one line each: waiting on you first, then working, then idle |
| `<name>` | That session's latest reply, the last 1500 characters of it, from its conversation, or the bottom of its screen when dino can't read one |
| `<name>: <text>` | Sends it the text, as if you'd typed it. If it's working, waiting on you, or has something typed into it at the Mac that wasn't sent, the text is queued in dino and goes in once it's ready; you're told when it does, with how long it waited. Several go in order, each once the agent has started on the one before |
| `cancel <name>` | Drops what's queued for it |
| `new <agent> <folder>: <prompt>` | Starts that agent (`claude`, `codex`, …) in the folder (`~/code/app`, or relative to your home) with the prompt |
| `mute` / `unmute` | Stops or starts the messages below |
| `help` | This list, short |

A name is a session's name as dino shows it, the name it started with, or its id, in any case. To
read a session, its first letters do too; to send to one or cancel, only its whole name or id, so a
message never goes to another whose name starts the same (`claude` gone, `claude-2` isn't it). If
more than one session fits, you're asked which. `?` shows how many messages are queued for each.

Queued messages wait in dino, not in `dino whatsapp run`: they're still sent if it stops or
restarts meanwhile, and you're told when they go in once it's running again; they outlive dino
restarting or updating too. A message queued for a session that ends is dropped, and you're
told.

While not muted, each allowed number gets a message when a session's agent finishes a turn its
hooks told dino of, or starts waiting on you, with what it said last: at most one a minute for each
session, the next one sent when the minute is up. An agent drawing its screen as it starts isn't a
turn. What's already done or waiting when `dino whatsapp run` starts isn't sent; `?` shows it.

A message that reaches the Mac more than 10 minutes after you sent it (your phone was offline, the
Mac was asleep) isn't carried out if it would send something or start an agent: you're told, and
can send it again. `?` and `<name>` are still answered.

## What it doesn't do

- It doesn't type into shells, only agents. It doesn't start shells.
- It doesn't add to or clear what's half typed into an agent at the Mac. dino sees the keys typed
  into a session, not what's in its input, so once any key that may put text there is typed
  (text, a new line, Up bringing back an earlier prompt, Ctrl-V pasting an image: any key but
  those known not to, like the arrows that move the cursor, Esc or Ctrl-O), a message to it waits until something is sent there with Enter, or the
  agent starts a turn, or you `cancel` it. `?` says "unsent text at the Mac". Deleting the text
  doesn't count: dino can't tell it's all gone. So send or leave nothing typed in an agent before
  you leave the Mac; dino can't clear it from WhatsApp. Keys that answer a question on its screen
  (a permission prompt, Claude's folder trust) don't count.
- It can't answer an agent's questions: a permission prompt, or one only on its screen (Claude's
  folder trust, sign-in or bypass warning, Codex's approvals). A message to an agent asking one
  waits until someone answers it at the Mac: typed in, its Enter would answer with the default.
  An agent in bypass mode never asks for permission.
- It reads text only: a picture or file with a caption isn't passed on.
- When whatspipe stops by itself, dino starts it again, waiting longer each time it stops quickly
  (up to a minute). When dino isn't running, it says so.
