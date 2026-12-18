#!/bin/bash
# up.sh: an isolated dinod (build A) with a stand-in for Anthropic's API and an isolated Claude Code.
# Everything it starts is under $HO (the session's scratch folder) and stops with down.sh.
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/env.sh"
mkdir -p "$HO" "$DINO_HOME" "$CLAUDE_CONFIG_DIR" "$HO/work" "$OUT"
chmod 700 "$DINO_HOME"
(cd "$HO/work" && git init -q . 2>/dev/null)
python3 -I - "$HO/work" "$CLAUDE_CONFIG_DIR/.claude.json" <<'PY'
import json, sys
json.dump({"hasCompletedOnboarding": True, "theme": "dark", "bypassPermissionsModeAccepted": True, "projects": {sys.argv[1]: {"hasTrustDialogAccepted": True, "hasCompletedProjectOnboarding": True}}}, open(sys.argv[2], "w"))
PY
(nohup python3 -I "$HERE/standin.py" $STANDIN_PORT "$OUT/standin.log" ${WORDS:-60} ${GAP:-0.5} > /dev/null 2>&1 & echo $! > "$HO/standin.pid")
# Computer use off: on (the default) dinod adds its server to every agent's own config on this Mac.
printf '[machine]\ncomputer_use = false\n' > "$DINO_HOME/settings.toml"
cd "$HO/work" && nohup "$BIN/dino-A" daemon > "$OUT/dinod.log" 2>&1 &
for i in $(seq 1 100); do grep -q "listening on" "$OUT/dinod.log" 2>/dev/null && break; sleep 0.1; done
grep "listening on" "$OUT/dinod.log"
grep -o "(pid [0-9]*" "$OUT/dinod.log" | head -1 | tr -dc 0-9 > "$HO/dinod.pid"
