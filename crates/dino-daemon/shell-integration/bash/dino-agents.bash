# An agent typed into a dino shell (`claude …`) reports to dino from its first moment, as a session
# dino starts does: its turns, its questions, its tasks, its context window (through the user's own
# statusline, when they have one in the shell's folder). dinod writes the settings that say where
# (hooks to this session, that statusline) into $DINO_CLAUDE_SETTINGS; they're read at each run, so
# "Keep as terminal" and Settings → Agents take effect without a new shell. No hooks for a run with its own
# --settings, or a one-off (-p, --version, subcommands); left alone altogether: a claude function of
# the user's own, and tmux panes (tmux owns what runs there).
#
# While it reports (the settings file is there), its model calls go through dino's proxy too, for
# its usage and limits: $DINO_CLAUDE_BASE_URL becomes its ANTHROPIC_BASE_URL, for that agent alone.
# Off, or "Keep as terminal", it's a plain claude: no hooks and no proxy. The shell itself never
# has the URL, so other programs using the Anthropic SDK go straight to the API. An
# ANTHROPIC_BASE_URL of the user's own wins.
# Written for bash 3.2 (macOS's /bin/bash) too.

if [[ -z ${TMUX-} ]] && ! declare -F claude >/dev/null; then
    _dino_agent_run() {
        local a
        for a in "$@"; do
            case $a in
                -p|--print|-v|--version|-h|--help|--settings|--settings=*) return 1 ;;
            esac
        done
        case ${1-} in
            config|mcp|migrate-installer|setup-token|doctor|update|install|plugin|plugins) return 1 ;;
        esac
        return 0
    }

    claude() {
        if [[ -n ${DINO_CLAUDE_SETTINGS-} && -r $DINO_CLAUDE_SETTINGS ]]; then
            _dino_agent_run "$@" && set -- --settings "$DINO_CLAUDE_SETTINGS" "$@"
            if [[ -z ${ANTHROPIC_BASE_URL-} && -n ${DINO_CLAUDE_BASE_URL-} ]]; then
                ANTHROPIC_BASE_URL=$DINO_CLAUDE_BASE_URL command claude "$@"
                return
            fi
        fi
        command claude "$@"
    }
fi

# Codex typed here, signed in with ChatGPT, goes through dino's proxy as a Codex dino starts does,
# for its usage, its limits and the switch to another of your ChatGPT accounts at one: dinod writes
# the arguments it starts Codex with, one a line, into $DINO_CODEX_ARGS, and the proxy's key beside
# them (codex-key), which goes to that run alone in its environment (DINO_PROXY_KEY), never on its
# command line, as for a Codex dino starts. No file: shell agents off, "Keep as terminal", routing
# off, an API-key login, or a provider of the user's own in Codex's config. Left alone: a run that
# isn't a conversation (login, mcp, app-server, --version…), one naming a provider or profile of
# its own, an OPENAI_BASE_URL of the user's, a codex function of their own, and tmux panes.
if [[ -z ${TMUX-} ]] && ! declare -F codex >/dev/null; then
    _dino_codex_run() {
        [[ -z ${OPENAI_BASE_URL-} ]] || return 1
        local a prev=
        for a in "$@"; do
            case $a in
                -h|--help|-V|--version|--oss|-p|--profile|--profile=*|--config=model_provider*|--config=openai_base_url*|--config=chatgpt_base_url*) return 1 ;;
                model_provider*|openai_base_url*|chatgpt_base_url*)
                    if [[ $prev == -c || $prev == --config ]]; then return 1; fi ;;
            esac
            prev=$a
        done
        case ${1-} in
            login|logout|mcp|mcp-server|plugin|app-server|app|completion|update|doctor|sandbox|debug|features|apply|cloud|agents|queue|archive|delete|unarchive|migrate-rollouts|migrate-nfs-db|exec-server|remote-control|help) return 1 ;;
        esac
        return 0
    }

    # Decided again as it's typed: the login and Codex's config may have changed in this shell
    # since dinod wrote the file (`codex login --api-key`, a model_provider of the user's own).
    _dino_codex_chatgpt() {
        local home=${CODEX_HOME:-$HOME/.codex}
        command grep -Eq '"auth_mode"[[:space:]]*:[[:space:]]*"chatgpt"' "$home/auth.json" 2>/dev/null || return 1
        [[ -r $home/config.toml ]] || return 0
        ! command sed -n '/^[[:space:]]*\[/q;p' "$home/config.toml" | command grep -Eq '^[[:space:]]*["'"'"']?(model_provider|openai_base_url|chatgpt_base_url)["'"'"']?[[:space:]]*='
    }

    codex() {
        if [[ -n ${DINO_CODEX_ARGS-} && -r $DINO_CODEX_ARGS && -r ${DINO_CODEX_ARGS%/*}/codex-key ]] && _dino_codex_run "$@" && _dino_codex_chatgpt; then
            local line
            local -a args
            args=()
            while IFS= read -r line || [[ -n $line ]]; do args+=("$line"); done < "$DINO_CODEX_ARGS"
            # The key in its environment, read with xtrace off (set -x would print it).
            (
                set +x
                DINO_PROXY_KEY=$(< "${DINO_CODEX_ARGS%/*}/codex-key")
                export DINO_PROXY_KEY
                exec codex "${args[@]}" "$@"
            )
            return
        fi
        command codex "$@"
    }
fi
