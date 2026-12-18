# Bifrost helpers for fish.
# Add to ~/.config/fish/config.fish:
#     source ~/bifrost/contrib/bifrost.fish
#
# Secrets: ~/.config/bifrost/mcp-secrets.env (override with BIFROST_SECRETS), the same
# file the bash helpers use: `export NAME="value"` lines, which fish runs as-is.
# See mcp-secrets.env in the repo. The old ~/.config/fish/mcp-secrets.fish is used
# if the new file doesn't exist yet. DC_CLIENT_ID / DC_CLIENT_SECRET work too.
#
#   start-mcp [--desktop] [bifrost serve options]   serve + Funnel + GitHub OAuth (Ctrl-C stops)
#   stop-mcp                                        stop a running server and close the Funnel
#   mcp-status                                      server, Funnel and desktop state
#   viewport-on / viewport-off / viewport-status    the invisible agent desktop
#   viewport-view [--fps N] [--view-only]          watch and control it in your browser

if not set -q BIFROST_SECRETS
    set -g BIFROST_SECRETS ~/.config/bifrost/mcp-secrets.env
    if not test -e $BIFROST_SECRETS; and test -e ~/.config/fish/mcp-secrets.fish
        set -g BIFROST_SECRETS ~/.config/fish/mcp-secrets.fish
    end
end
set -q BIFROST_BIN; or set -g BIFROST_BIN bifrost

function __bifrost_load_secrets
    if not test -r $BIFROST_SECRETS
        echo "bifrost: can't read $BIFROST_SECRETS" >&2
        return 1
    end
    source $BIFROST_SECRETS
    or return 1
    if not set -q BIFROST_GITHUB_CLIENT_ID; and set -q DC_CLIENT_ID
        set -gx BIFROST_GITHUB_CLIENT_ID $DC_CLIENT_ID
    end
    if not set -q BIFROST_GITHUB_CLIENT_SECRET; and set -q DC_CLIENT_SECRET
        set -gx BIFROST_GITHUB_CLIENT_SECRET $DC_CLIENT_SECRET
    end
    set -q BIFROST_GITHUB_CLIENT_ID; and set -q BIFROST_GITHUB_CLIENT_SECRET
    or begin
        echo "bifrost: $BIFROST_SECRETS must set BIFROST_GITHUB_CLIENT_ID and BIFROST_GITHUB_CLIENT_SECRET" >&2
        return 1
    end
    set -gx BIFROST_GITHUB_CLIENT_ID $BIFROST_GITHUB_CLIENT_ID
    set -gx BIFROST_GITHUB_CLIENT_SECRET $BIFROST_GITHUB_CLIENT_SECRET
end

function start-mcp --description 'Serve Bifrost over Tailscale Funnel with GitHub OAuth'
    __bifrost_load_secrets; or return 1
    # Runs in the foreground; Ctrl-C shuts it down and closes the Funnel.
    $BIFROST_BIN serve $argv
    set -l rc $status
    set -e BIFROST_GITHUB_CLIENT_SECRET
    return $rc
end

function stop-mcp --description 'Stop Bifrost and close its Funnel'
    if pkill -INT -f "$BIFROST_BIN serve" 2>/dev/null
        echo "Stopping Bifrost (it closes its Funnel on the way out)."
    else
        echo "Bifrost is not running; closing the Funnel on :443 anyway."
        tailscale funnel --https=443 off 2>/dev/null
    end
end

function mcp-status --description 'Bifrost, Funnel and agent desktop state'
    if pgrep -f "$BIFROST_BIN serve" >/dev/null
        echo "Bifrost: running (PID "(pgrep -f "$BIFROST_BIN serve" | string join ', ')")"
    else
        echo "Bifrost: stopped"
    end
    tailscale funnel status 2>/dev/null
    echo -n "Agent desktop: "
    $BIFROST_BIN desktop status
end

function viewport-on --description 'Start the invisible agent desktop'
    $BIFROST_BIN desktop on
end

function viewport-off --description 'Stop the invisible agent desktop'
    $BIFROST_BIN desktop off
end

function viewport-status --description 'Agent desktop state'
    $BIFROST_BIN desktop status
end

function viewport-view --description 'Watch and control the agent desktop in your browser'
    $BIFROST_BIN desktop view $argv
end
