#!/bin/bash
# down.sh: stop the isolated dinod (and with it its sessions' programs) and the stand-in; remove the scratch folder.
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/env.sh"
D=$(cat "$HO/dinod.pid" 2>/dev/null)
[ -S "$DINO_HOME/dinod.sock" ] && "$BIN/dino-A" stop > /dev/null 2>&1
for i in $(seq 1 50); do [ -n "$D" ] && kill -0 "$D" 2>/dev/null || break; sleep 0.1; done
[ -n "$D" ] && kill "$D" 2>/dev/null
[ -f "$HO/standin.pid" ] && kill "$(cat "$HO/standin.pid")" 2>/dev/null
sleep 0.5
# Whatever still names the proof's folder (an agent's helper that outlived it) is the proof's own.
pgrep -f "$HO/" | while read p; do kill "$p" 2>/dev/null; done
sleep 0.5
echo "left running: $(pgrep -fl "$HO/" | grep -v pgrep | cut -c1-100)"
rm -rf "$HO"
