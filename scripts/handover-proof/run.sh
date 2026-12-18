#!/bin/bash
# run.sh: the hand-over proof, start to finish, on an isolated dinod. What it shows is printed
# (and kept in $OUT/report.txt by the caller); the raw logs stay in $OUT.
#   1  a shell printing a counter          2  real Claude Code mid-turn against a slow stand-in
#   3  a shell with a full-screen program  and a pane attached to 1 as the app's are (`dino attach`)
# dinod (build A) is then replaced in place by build B.
# The two builds, debug ones (a debug dinod takes its Anthropic address from DINO_ANTHROPIC_UPSTREAM):
#   DINO_BUILD=old-A cargo build -p dino && cp target/debug/dino target/handover-proof/bin/dino-A
#   DINO_BUILD=new-B cargo build -p dino && cp target/debug/dino target/handover-proof/bin/dino-B
# Needs Claude Code on the PATH; it runs with a config folder of its own and never reaches Anthropic.
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/env.sh"
C="python3 -I $HERE/client.py"
now() { python3 -I -c "import time; print('%.3f' % time.time())"; }
kids() { ps -Ao pid=,ppid=,lstart=,comm= | awk -v d="$1" '$2==d {print $1, $4, $5, $6, $8}' | sort -n; }
ports() { lsof -nP -iTCP -sTCP:LISTEN -a -p "$1" 2>/dev/null | awk 'NR>1 {print $9}' | sort -u | tr '\n' ' '; }
# The sessions' programs among dinod's children now: those it had before the swap (what dinod runs
# for itself as it starts, a `git` or an agent's `--version`, comes and goes).
same_kids() { kids "$1" | grep -F -x -f "$OUT/kids-before.txt" > "$2"; cmp -s "$OUT/kids-before.txt" "$2"; }
state() { MAX=1000000 $C ask '{"type":"state"}' | python3 -I -c "
import json,sys
for s in json.load(sys.stdin)['sessions']: print('  session', s['id'], s['agent_id'], 'activity', s.get('activity'), 'calls', s.get('requests'), 'in flight', s.get('in_flight'), 'ended', s.get('exited'))"; }

bash "$HERE/up.sh" || exit 1
D=$(cat "$HO/dinod.pid")
W=$HO/work
seq 1 300 | sed 's/^/line /' > "$W/long.txt"
$C ask '{"type":"new","launcher":"shell","args":[],"cwd":"'$W'","cols":100,"rows":30}' > /dev/null
$C ask '{"type":"new","launcher":"claude","args":[],"cwd":"'$W'","cols":100,"rows":30,"prompt":"Count slowly to sixty."}' > /dev/null
$C ask '{"type":"new","launcher":"shell","args":[],"cwd":"'$W'","cols":100,"rows":30}' > /dev/null
$C type 1 'i=0; while true; do i=$((i+1)); echo "tick $i pid $$"; sleep 0.1; done\r' 1 > /dev/null
$C type 3 'less -N long.txt\r' 1 > /dev/null
$C type 3 ' ' 1 > /dev/null
(python3 -I "$HERE/pane.py" "$BIN/dino-A" 1 "$OUT/pane.log" 40 &)
# Mid-turn: the stand-in has sent some of its slow answer.
for i in $(seq 1 100); do $C screen 2 | grep -q "answer[0-9]*-word12 " && break; sleep 0.2; done

echo "== before"
ps -o pid=,lstart=,command= -p $D | cut -c1-120
kids $D | tee "$OUT/kids-before.txt"
echo "listening: $(ports $D)" | tee "$OUT/ports-before.txt"
state
$C raw 3 "$OUT/screen3-before.bin"
echo "claude's answer so far ends: $($C screen 2 | grep -o 'answer[0-9]*-word[0-9]*' | tail -1)"

(python3 -I "$HERE/client.py" probe 14 "$OUT/probe.log" &)
sleep 1
echo "== hand over to build B, asked at $(now)"
$C ask '{"type":"handover","exe":"'$BIN/dino-B'"}'
for i in $(seq 1 400); do r=$($C ask '{"type":"version"}' 2>/dev/null); case "$r" in *new-B*) break;; esac; sleep 0.05; done
echo "dinod answers as build B at $(now): $(echo "$r" | cut -c1-120)"

echo "== after"
ps -o pid=,lstart=,command= -p $D | cut -c1-120
kids $D
echo "listening: $(ports $D)" | tee "$OUT/ports-after.txt"
same_kids $D "$OUT/kids-after.txt" && echo "the sessions' programs: the same processes, still dinod's children (pid and start time)" || echo "THE SESSIONS' PROGRAMS DIFFER"
cmp -s "$OUT/ports-before.txt" "$OUT/ports-after.txt" && echo "its listening ports: the same" || echo "ITS PORTS DIFFER"
$C raw 3 "$OUT/screen3-after.bin"
cmp -s "$OUT/screen3-before.bin" "$OUT/screen3-after.bin" && echo "session 3's screen (full-screen less): byte for byte what it was ($(wc -c < "$OUT/screen3-after.bin" | tr -d ' ') bytes)" || echo "SESSION 3's SCREEN DIFFERS"
state

echo "== the socket, asked every 50 ms (when, seconds to answer, answer)"
python3 -I - "$OUT/probe.log" <<'PY'
import sys
rows = [l.split(None, 2) for l in open(sys.argv[1])]
slow = [r for r in rows if float(r[1]) > 0.2 or "new-B" not in r[2] and "old-A" not in r[2]]
print("  probes:", len(rows), " refused or unanswered:", sum(1 for r in rows if "old-A" not in r[2] and "new-B" not in r[2]))
last_a = max((float(r[0]) + float(r[1]) for r in rows if "old-A" in r[2]), default=0)
first_b = min((float(r[0]) + float(r[1]) for r in rows if "new-B" in r[2]), default=0)
print("  last answer from A at %.3f, first from B at %.3f: %.2f s with no answer" % (last_a, first_b, first_b - last_a))
for r in slow[:4]: print("  slow:", r[0], r[1], r[2].strip())
PY

echo "== Claude's turn"
for i in $(seq 1 240); do [ "$(grep -c 'slow' "$OUT/standin.log")" -ge 1 ] && [ "$(grep -c 'sent whole (60' "$OUT/standin.log")" -ge 1 ] && break; sleep 0.25; done
sleep 1
sed 's/^/  /' "$OUT/standin.log" | cut -c1-120
python3 -I - "$CLAUDE_CONFIG_DIR"/projects/*/*.jsonl <<'PY'
import json, sys
for line in open(sys.argv[1]):
    try: o = json.loads(line)
    except Exception: continue
    t = o.get("type")
    if t not in ("user", "assistant", "api-request", "system"): continue
    m = o.get("message") or {}; c = m.get("content")
    text = c if isinstance(c, str) else " ".join(x.get("text", "") for x in c if isinstance(x, dict)) if isinstance(c, list) else ""
    text = text.strip()
    print("  transcript", o.get("timestamp", "")[11:23], t, o.get("subtype", ""), m.get("id", ""), (text[:44] + " … " + text[-30:]) if len(text) > 90 else text)
PY
echo "  its screen now ends:"; $C screen 2 | grep -v "^\s*$" | tail -5 | cut -c1-110 | sed 's/^/    /'
state

echo "== the counter (session 1)"
$C screen 1 > "$OUT/screen1.txt"
python3 -I - "$OUT/screen1.txt" <<'PY'
import re, sys
t = open(sys.argv[1]).read()
n = [int(x) for x in re.findall(r"tick (\d+) pid", t)]
print("  ticks", n[0], "to", n[-1], ":", len(n), "lines; skipped or repeated:", [(a, b) for a, b in zip(n, n[1:]) if b != a + 1][:5], "; printed by pid", set(re.findall(r"tick \d+ pid (\d+)", t)))
PY
$C type 1 '\x03' 0.5 > /dev/null
echo "  typed after the swap: $($C type 1 'echo "shell $$ under $PPID says hello"\r' 1.5 | grep "says hello" | grep -v echo | tail -1)"
echo "== the full-screen program (session 3)"
$C type 3 'q' 1 > /dev/null
echo "  after q: $($C type 3 'echo "back at the prompt of $$"\r' 1.5 | grep "back at" | grep -v echo | tail -1)"
echo "== the attached pane (dino attach 1)"
grep -c "" "$OUT/pane.log" | sed 's/^/  log lines: /'
python3 -I - "$OUT/pane.log" <<'PY'
import re, sys
rows = [l.rstrip("\n") for l in open(sys.argv[1])]
ticks = [(float(l.split()[0]), int(m)) for l in rows for m in re.findall(r"tick (\d+) pid", l)]
gaps = sorted(((b[0] - a[0], a, b) for a, b in zip(ticks, ticks[1:])), reverse=True)[:1]
for g, a, b in gaps: print("  longest pause in what it drew: %.2f s, between tick %d (at %.3f) and tick %d (at %.3f)" % (g, a[1], a[0], b[1], b[0]))
print("  last tick it drew:", ticks[-1][1] if ticks else None)
for l in rows[-2:]: print("  " + l[:140])
PY

echo "== a second hand-over (B to B), and one to a program that isn't dino"
$C ask '{"type":"handover","exe":"'$BIN/dino-B'"}' > /dev/null; sleep 6
same_kids $D "$OUT/kids-after2.txt" && echo "  after B to B: the same programs" || echo "  AFTER B TO B THE PROGRAMS DIFFER"
$C ask '{"type":"handover","exe":"/usr/bin/true"}' > /dev/null; sleep 1
same_kids $D "$OUT/kids-after3.txt" && echo "  after the refused one: the same programs, dinod answering: $($C ask '{"type":"version"}' | cut -c1-70)"
echo "== dinod's log"
sed 's/^/  /' "$OUT/dinod.log" | cut -c1-210
bash "$HERE/down.sh"
