# Bifrost helpers for bash (and zsh).
# Add to ~/.bashrc (or ~/.zshrc):
#     source ~/bifrost/contrib/bifrost.bash
#
# Secrets: ~/.config/bifrost/mcp-secrets.env (override with BIFROST_SECRETS), the same
# file the fish helpers use: `export NAME="value"` lines, sourced as-is. See
# mcp-secrets.env in the repo. DC_CLIENT_ID / DC_CLIENT_SECRET work too.
#
#   start-mcp [--desktop] [bifrost serve options]   serve + Funnel + GitHub OAuth (Ctrl-C stops)
#   stop-mcp                                        stop a running server and close the Funnel
#   mcp-status                                      server, Funnel and desktop state
#   viewport-on / viewport-off / viewport-status    the invisible agent desktop
#   viewport-view [--fps N] [--view-only]          watch and control it in your browser

: "${BIFROST_SECRETS:=$HOME/.config/bifrost/mcp-secrets.env}"
: "${BIFROST_BIN:=bifrost}"

__bifrost_load_secrets() {
    if [ ! -r "$BIFROST_SECRETS" ]; then
        echo "bifrost: can't read $BIFROST_SECRETS" >&2
        case "$BIFROST_SECRETS" in
            "$HOME/.config/bifrost/mcp-secrets.env")
                [ -e "$HOME/.config/fish/mcp-secrets.fish" ] &&
                    echo "bifrost: move your fish secrets to that file as export NAME=\"value\" lines (see mcp-secrets.env)" >&2 ;;
        esac
        return 1
    fi
    # shellcheck disable=SC1090
    . "$BIFROST_SECRETS" || return 1
    export BIFROST_GITHUB_CLIENT_ID="${BIFROST_GITHUB_CLIENT_ID:-${DC_CLIENT_ID:-}}"
    export BIFROST_GITHUB_CLIENT_SECRET="${BIFROST_GITHUB_CLIENT_SECRET:-${DC_CLIENT_SECRET:-}}"
    if [ -z "$BIFROST_GITHUB_CLIENT_ID" ] || [ -z "$BIFROST_GITHUB_CLIENT_SECRET" ]; then
        echo "bifrost: $BIFROST_SECRETS must set BIFROST_GITHUB_CLIENT_ID and BIFROST_GITHUB_CLIENT_SECRET" >&2
        return 1
    fi
}

start-mcp() {
    __bifrost_load_secrets || return 1
    # Runs in the foreground; Ctrl-C shuts it down and closes the Funnel.
    "$BIFROST_BIN" serve "$@"
    local rc=$?
    unset BIFROST_GITHUB_CLIENT_SECRET
    return $rc
}

stop-mcp() {
    if pkill -INT -f "$BIFROST_BIN serve" 2>/dev/null; then
        echo "Stopping Bifrost (it closes its Funnel on the way out)."
    else
        echo "Bifrost is not running; closing the Funnel on :443 anyway."
        tailscale funnel --https=443 off 2>/dev/null
    fi
}

mcp-status() {
    local pids
    pids=$(pgrep -f "$BIFROST_BIN serve" | paste -sd, -)
    if [ -n "$pids" ]; then echo "Bifrost: running (PID $pids)"; else echo "Bifrost: stopped"; fi
    tailscale funnel status 2>/dev/null
    printf 'Agent desktop: '
    "$BIFROST_BIN" desktop status
}

viewport-on() { "$BIFROST_BIN" desktop on; }
viewport-off() { "$BIFROST_BIN" desktop off; }
viewport-status() { "$BIFROST_BIN" desktop status; }
viewport-view() { "$BIFROST_BIN" desktop view "$@"; }
