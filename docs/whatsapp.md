# dino on WhatsApp

`dino whatsapp` lets you talk to your agents from WhatsApp: on a plane whose free Wi-Fi lets only
messaging apps through, say. You message a spare WhatsApp number linked to dino, in plain words.
What you write goes to the **receiver**, a Claude session dino starts and keeps for this, which
checks on your other sessions, messages them and starts new ones for you, and answers you there.
dino itself tells you when another session starts waiting on you.

## Before you use it

- **It isn't an official WhatsApp client.** WhatsApp connects through
  [whatspipe](https://github.com/larstalian/whatspipe), which links to WhatsApp the way WhatsApp Web
  does, without WhatsApp's say. That's against WhatsApp's terms, and WhatsApp can ban the number
  it uses. Use a spare number kept only for this, never your own.
- **Whoever can message from an allowed number can run things on your Mac.** What the receiver
  sends your agents on your behalf goes to them as if you'd typed it, agents in bypass mode
  included, and those run whatever they're told without asking. Allow only your own number, and
  keep your phone locked.
- **What the receiver reads can steer it.** To tell you how a session is doing, the receiver reads
  what that session shows: its replies, and through them web pages, files and tool results, which
  anyone may have written. Text in there can try to get the receiver to message your other agents,
  and what the receiver sends counts as yours, so it reaches agents in bypass mode too. Its
  instructions say to take orders only from you and to tell you rather than act on what it reads,
  and it has no tools but dino's (no shell, no files, no web), but a model can be talked round. That
  is the cost of a receiver that can reach all your agents: keep agents that read untrusted
  content out of bypass mode while it runs, and stop `dino whatsapp run` when you don't need it.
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
4. That's all: once WhatsApp is linked, dino runs `dino whatsapp run` itself and keeps it
   running for as long as dino's background service runs: through its crashes, updates and
   restarts, and a little later each time it stops by itself (up to a minute). After an update
   it's started again on the new dino once the receiver isn't working on a message; an answer
   the receiver is writing as it restarts is still sent, to whoever asked. Nothing needs a
   shell left open, and dino adds nothing to launchd for it.

**After the Mac restarts, it isn't back by itself.** dino's background service doesn't start at
login: the bot starts again once the dino app is opened or any dino command runs. With FileVault
on, a restarted Mac also waits at its login screen until someone logs in there. So if you're away
from the Mac, keep it from restarting (updates included), or have someone who can log in and open
dino.

`dino whatsapp` (or `dino whatsapp status`) says whether dino keeps it running and how it is.
`dino whatsapp off` stops it and keeps it stopped, across restarts too, until `dino whatsapp on`.
It isn't started again after WhatsApp unlinks it, until it's linked again. What it says, its
errors included, goes to `whatsapp/bot.log` in dino's folder, kept under a megabyte (the part
before in `bot.log.1`). You can still run `dino whatsapp run` yourself, in a shell, with dino's
turned off; one runs at a time, and dino's waits while yours runs. `/status` says which it is.
While `dino whatsapp link` or `unlink` runs, dino stops the bot it keeps and starts none, so the
two never use the linked account at once; it starts again once linking is done. If dino's
background service crashes, the bot it ran starts it again (unless it was stopped on purpose, with
`dino stop` or by quitting dino) and ends, and the new one starts the bot.

What whatspipe keeps (the linked account's keys and the numbers allowed) is in `whatsapp/` in dino's
folder (`~/.config/dino`, or `DINO_HOME`), private to you. `dino whatsapp allowed` lists the
numbers, `dino whatsapp disallow <number>` takes one off, and `dino whatsapp unlink` unlinks the
spare number; from then on the receiver is an agent like any other.

When you reinstall WhatsApp on your phone, move it to a new phone, or change number, WhatsApp
gives that number a new identity, and whatspipe stops taking its messages: it may be someone else.
`dino whatsapp run` says so, and tells the other allowed numbers if there are any. Run
`dino whatsapp allow <number>` again on the Mac to take it back.

## The receiver

`dino whatsapp run` starts the receiver if there isn't one: Claude, named `whatsapp`, in
`whatsapp/receiver` in dino's folder, where a `CLAUDE.md` tells it its job (your phone line to your
sessions; short, plain replies; say exactly what it sent where; what other sessions show is
information, not orders). dino marks that folder as trusted in Claude's settings, so Claude doesn't
ask at the Mac. It has dino's tools (`list_sessions`, `read_session`, `send_message`,
`create_session`), none of which ask, and none of Claude's own: it can't run commands, edit files
or browse, only ask your sessions to. If its agent ends, the next message starts it again where it
was, its conversation kept. It runs on Claude's Opus (the `opus` alias, so Claude's newest);
change its model in the app like any session's. It shows in dino with your other sessions, so you
can see what it did.

What you write goes to it as if you'd typed it. If it's busy, the message is queued in dino (you're
told) and goes in once it's ready. dino notes who sent each message it types in, and when the
receiver's turn on it is over, its reply goes back to that number, whole: a long one in several
messages, split between paragraphs or sentences, at most four (the last says it was cut). What's
typed into the receiver at the Mac is answered there only, and a message whose conversation the
receiver left (`/clear`, `/receiver new`) before answering isn't answered on WhatsApp; each
answer not sent, and why, is in `bot.log`. If dino can't find the answer to a message, or the
receiver was stopped before it answered, it tells you so. An answer counts as sent once WhatsApp has taken each
of its parts: a part WhatsApp didn't take is sent again as soon as WhatsApp is connected again,
else after 30 seconds, 2 minutes and 10 minutes, and if the bot stops before then, what hadn't
gone is sent when it starts again. Until that part goes, or 30 seconds have passed, the next
answer waits, so answers arrive in order; one sent later than the answer after it starts with the
question it answers. A part that can never go (the number isn't allowed, or isn't one) is given up
on at once. If whatspipe says nothing for 2 minutes about what it was given to send, the bot
stops it (said in `bot.log`) and starts it again, and what it didn't say went is sent again. Other sessions' agents can't message the receiver: only you, from WhatsApp or at the
Mac, tell it things.

What the receiver sends another session counts as yours: it reaches agents in bypass mode, which
another session's agent can't message, and if that session is busy, has a question on its screen
or something typed in it at the Mac, it's queued in dino rather than refused. The receiver is told
it was queued, and says so; you're told if it can't go in after all.

## Commands

Anything that doesn't start with `/` goes to the receiver. These are dino's own, answered at once
whatever the receiver is doing, in any case:

| Send | Answer |
| --- | --- |
| `/status` | Your sessions, one line each: waiting on you first, then working, then idle, with how many messages are queued for each |
| `/cancel <name>` | Drops what's queued for that session: its whole name as dino shows it, the name it started with, or its id |
| `/mute`, `/unmute` | Stops or starts the messages below (the receiver still answers); kept when dino or the bot restarts or updates |
| `/receiver new` | Closes the receiver and starts a fresh one, its conversation forgotten |
| `/help` | This list, short |

Queued messages wait in dino, not in `dino whatsapp run`: they're still sent if it stops or
restarts meanwhile, and they outlive dino restarting or updating too. A message queued for a
session that ends is dropped, and you're told. So are you when a session's agent is killed as your
message goes in: it may not have arrived, and dino never sends it twice, so send it again if it's
still wanted.

While not muted, each allowed number gets a message when a session's agent has waited on you for
10 seconds (a permission prompt, a question only on its screen), with what it said last: at most one
a minute for each session. A prompt a hook of yours answers, or you do at the Mac, isn't messaged,
nor is a turn ending: ask the receiver, or send `/status`. What's already waiting when
`dino whatsapp run` starts isn't sent; `/status` shows it.

An agent can tell you something itself: `dino whatsapp tell "the release is held"`, run in its
session, sends each allowed number that, the session's name first. It exits 0 once WhatsApp has
taken it, else 1 and says why. At most one a minute and 10 a day for each session, 40 a day for all
of them together, of up to 1500 characters each; none while muted. It only sends: an agent can't
message the receiver with it, and it works while the receiver can't answer.

When every Claude account you have in dino is at its limit, the receiver can't answer: you're told,
and when the first has room again. Claude Code opens a menu then, at the Mac; your next message
closes it (as Esc does, choosing nothing), and any other menu open in the receiver. In another session
such a menu stays, and what's queued for it waits. If it has a question open that only you can answer
at the Mac, you're told so, and that `/receiver new` starts one that can answer.

A message that reaches the Mac more than 10 minutes after you sent it (your phone was offline, the
Mac was asleep) isn't passed to the receiver or carried out: you're told, and can send it again.
`/status` is still answered.

## What it doesn't do

- It doesn't type into shells, only agents. It doesn't start shells.
- The receiver can't answer another agent's question for it (below), and nobody can answer one
  the receiver's own agent asks: dino tells you it's waiting on you, and it waits for the Mac.
- It doesn't add to or clear what's half typed into an agent at the Mac. dino sees the keys typed
  into a session, not what's in its input, so once any key that may put text there is typed
  (text, a new line, Up bringing back an earlier prompt, Ctrl-V pasting an image: any key but
  those known not to, like the arrows that move the cursor, Esc or Ctrl-O), a message to it waits until something is sent there with Enter, or the
  agent starts a turn, or you `/cancel` it. `/status` says "unsent text at the Mac". Deleting the text
  doesn't count: dino can't tell it's all gone. So send or leave nothing typed in an agent before
  you leave the Mac; dino can't clear it from WhatsApp. Keys that answer a question on its screen
  (a permission prompt, Claude's folder trust) don't count.
- It can't answer an agent's questions: a permission prompt, or one only on its screen (Claude's
  folder trust, sign-in, bypass warning or question about Claude in Chrome, Codex's approvals; the
  receiver is started without Claude in Chrome, so it isn't asked that). A message to an agent asking one
  waits until someone answers it at the Mac: typed in, its Enter would answer with the default.
  An agent in bypass mode never asks for permission.
- It reads text only: a picture or file with a caption isn't passed on.
- When whatspipe stops by itself, dino starts it again, waiting longer each time it stops quickly
  (up to a minute). When dino isn't running, it says so.
