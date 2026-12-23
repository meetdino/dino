# dino on WhatsApp

`dino whatsapp` lets you check on your agents and message them from WhatsApp: on a plane whose
free Wi-Fi lets only messaging apps through, say. You message a spare WhatsApp number linked to
dino; dino answers from your sessions, passes your messages to agents, and tells you when one is
done or needs you.

## Before you use it

- **It isn't an official WhatsApp client.** WhatsApp connects through
  [wapipe](https://github.com/larstalian/wapipe), which links to WhatsApp the way WhatsApp Web
  does, without WhatsApp's say. That's against WhatsApp's terms, and WhatsApp can ban the number
  it uses. Use a spare number kept only for this, never your own.
- **Whoever can message from an allowed number can run things on your Mac.** Messages from an
  allowed number go to your agents as if you'd typed them, agents in bypass mode included, and
  those run whatever they're told without asking. Allow only your own number, and keep your phone
  locked.
- **The spare number's phone has to come online now and then.** WhatsApp unlinks a linked device
  when its phone hasn't been online for about 14 days. If it does, `dino whatsapp run` stops and
  says so; `dino whatsapp link` links it again.
- wapipe is a separate program, under the GPL. dino runs it and talks to it in JSON lines over its
  input and output; nothing of it is in dino.

## Set it up

1. Install wapipe, with Go: `go install github.com/larstalian/wapipe@latest`. dino finds it on
   your `PATH`, or where `go install` puts it (`~/go/bin`), or wherever `DINO_WAPIPE` says.
2. On the Mac, `dino whatsapp link`, and on the spare number's phone, open WhatsApp → Settings →
   Linked devices → Link a device, and scan the code it shows.
3. `dino whatsapp allow +4712345678`, with your own number, in international form.
4. `dino whatsapp run`, and leave it running (Ctrl-C stops it). It doesn't start dino: dino has
   to be running too, as it is while the app is open or a dino command has started it.

What wapipe keeps (the linked account's keys and the numbers allowed) is in `whatsapp/` in dino's
folder (`~/.config/dino`, or `DINO_HOME`), private to you. `dino whatsapp allowed` lists the
numbers, `dino whatsapp disallow <number>` takes one off, and `dino whatsapp unlink` unlinks the
spare number.

## What you can send

From your own number, to the spare one. Commands are in any case.

| Send | Answer |
| --- | --- |
| `?`, `ls` or `status` | Your sessions, one line each: waiting on you first, then working, then idle |
| `<name>` | That session's latest reply, the last 1500 characters of it, from its conversation, or the bottom of its screen when dino can't read one |
| `<name>: <text>` | Sends it the text, as if you'd typed it. If it's working or waiting on you, the text waits until it's done and then goes, and you're told; more than one wait in order |
| `new <agent> <folder>: <prompt>` | Starts that agent (`claude`, `codex`, …) in the folder (`~/code/app`, or relative to your home) with the prompt |
| `mute` / `unmute` | Stops or starts the messages below |
| `help` | This list, short |

A name is a session's name as dino shows it, the name it started with, or its id, or the first
letters of one of them. If more than one session fits, you're asked which.

While not muted, each allowed number gets a message when a session's agent finishes a turn or
starts waiting on you, with what it said last: at most one a minute for each session, the next
one sent when the minute is up. What's already done or waiting when `dino whatsapp run` starts
isn't sent; `?` shows it.

A message that reaches the Mac more than 10 minutes after you sent it (your phone was offline, the
Mac was asleep) isn't carried out if it would send something or start an agent: you're told, and
can send it again. `?` and `<name>` are still answered.

## What it doesn't do

- It doesn't type into shells, only agents. It doesn't start shells.
- It can't answer an agent's permission prompt. A message to an agent waiting on one waits until
  someone answers it at the Mac. An agent in bypass mode never asks.
- It reads text only: a picture or file with a caption isn't passed on.
- When wapipe stops by itself, dino starts it again, waiting longer each time it stops quickly
  (up to a minute). When dino isn't running, it says so.
