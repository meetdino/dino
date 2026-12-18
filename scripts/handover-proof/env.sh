# Sourced: where the proof runs, and an isolated Claude Code (own config folder, a stand-in API).
# $HANDOVER_SCRATCH: a folder of the proof's own (made by up.sh, removed by down.sh); short, as
# dinod's socket goes in it. The two builds are in target/handover-proof/bin (see run.sh).
ENV_HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
export HO=${HANDOVER_SCRATCH:-/tmp/dino-handover-proof}
export BIN=$ENV_HERE/../../target/handover-proof/bin
export OUT=$ENV_HERE/../../target/handover-proof/out
export STANDIN_PORT=18790
export DINO_HOME=$HO/home
export DINO_CLAUDE_ACCOUNT_STORE=file
export DINO_ANTHROPIC_UPSTREAM=http://127.0.0.1:$STANDIN_PORT
export CLAUDE_CONFIG_DIR=$HO/claude
export ANTHROPIC_AUTH_TOKEN=standin-token
export DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
unset ANTHROPIC_API_KEY CLAUDE_CODE_OAUTH_TOKEN ANTHROPIC_BASE_URL
