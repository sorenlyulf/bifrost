#!/usr/bin/env bash
# Install Bifrost and everything it needs, on Arch (and derivatives), Debian/Ubuntu,
# Fedora or openSUSE. Run it from a checkout of the repository:
#
#     ./contrib/install.sh [options]
#
# It never overwrites an existing config or secrets file, and only adds a line to a
# shell rc file when asked (--shell-rc). Run it again any time: every step skips what
# is already done.
#
# Options:
#   --github-user LOGIN   GitHub login allowed to sign in (asked for if missing)
#   --no-desktop          skip the invisible agent desktop (sway, grim, alacritty, firefox)
#   --no-kicad            skip KiCad
#   --no-office           skip poppler and LibreOffice (PDF tools)
#   --no-github           skip the GitHub CLI
#   --with-krt            also clone KiCadRoutingTools to ~/KiCadRoutingTools (krt_* tools)
#   --shell-rc            add the helpers (start-mcp, stop-mcp, ...) to your shell's rc file
#   --skip-packages       install no system packages, only build and set up Bifrost
#   --prefix DIR          where the binary goes (default ~/.local/bin)
#   -y, --yes             don't ask before installing packages
#   -n, --dry-run         print what would happen, change nothing
#   -h, --help

set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PREFIX="$HOME/.local/bin"
CONF_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/bifrost"
GITHUB_USER=""
WANT_DESKTOP=1 WANT_KICAD=1 WANT_OFFICE=1 WANT_GH=1 WANT_KRT=0
SHELL_RC=0 SKIP_PKGS=0 YES=0 DRY=0
MIN_RUST="1.91"
KRT_URL="https://github.com/drandyhaas/KiCadRoutingTools.git"

while [ $# -gt 0 ]; do
    case "$1" in
        --github-user) GITHUB_USER="${2:?--github-user needs a login}"; shift ;;
        --no-desktop) WANT_DESKTOP=0 ;;
        --no-kicad) WANT_KICAD=0 ;;
        --no-office) WANT_OFFICE=0 ;;
        --no-github) WANT_GH=0 ;;
        --with-krt) WANT_KRT=1 ;;
        --shell-rc) SHELL_RC=1 ;;
        --skip-packages) SKIP_PKGS=1 ;;
        --prefix) PREFIX="${2:?--prefix needs a directory}"; shift ;;
        -y | --yes) YES=1 ;;
        -n | --dry-run) DRY=1 ;;
        -h | --help) sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
    shift
done

bold() { printf '\033[1m%s\033[0m\n' "$*"; }
step() { printf '\n\033[1;34m==>\033[0m \033[1m%s\033[0m\n' "$*"; }
info() { printf '    %s\n' "$*"; }
warn() { printf '\033[1;33m  ! %s\033[0m\n' "$*" >&2; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }
run() {
    if [ "$DRY" = 1 ]; then printf '    [dry-run] %s\n' "$*"; else "$@"; fi
}
ask() { # ask "question" -> 0 for yes
    [ "$YES" = 1 ] && return 0
    [ -t 0 ] || return 1
    local a; read -r -p "    $1 [Y/n] " a; [ -z "$a" ] || [ "${a,,}" = y ] || [ "${a,,}" = yes ]
}
SUDO=""
if [ "$(id -u)" -ne 0 ]; then SUDO="sudo"; fi

[ -f "$REPO/Cargo.toml" ] && grep -q '^name = "bifrost"' "$REPO/Cargo.toml" ||
    die "run this from the Bifrost repository (contrib/install.sh)"

# ---------------------------------------------------------------- packages
step "System packages"
. "${BIFROST_OS_RELEASE:-/etc/os-release}" 2>/dev/null || true
ID_ALL=" ${ID:-} ${ID_LIKE:-} "
PM=""
case "$ID_ALL" in
    *" arch "* | *" cachyos "* | *" manjaro "* | *" endeavouros "*) PM=pacman ;;
    *" debian "* | *" ubuntu "*) PM=apt ;;
    *" fedora "* | *" rhel "*) PM=dnf ;;
    *" suse "* | *" opensuse "*) PM=zypper ;;
esac
[ -z "$PM" ] && have pacman && PM=pacman
[ -z "$PM" ] && have apt-get && PM=apt
[ -z "$PM" ] && have dnf && PM=dnf
[ -z "$PM" ] && have zypper && PM=zypper

# name per package manager: arch|debian|fedora|suse ("-" = not in that distro's repos)
declare -a WANT=()
want() { WANT+=("$1|$2|$3|$4|$5"); } # command-to-check | arch | debian | fedora | suse
want cc gcc build-essential gcc gcc
want git git git git git
want curl curl curl curl curl
want tailscale tailscale - - tailscale
if [ "$WANT_KICAD" = 1 ]; then
    want kicad-cli kicad kicad kicad kicad
    want "@kicad-library" kicad-library kicad-libraries kicad-packages3d kicad
fi
if [ "$WANT_DESKTOP" = 1 ]; then
    want sway sway sway sway sway
    want grim grim grim grim grim
    want alacritty alacritty alacritty alacritty alacritty
    want firefox firefox firefox firefox MozillaFirefox
fi
if [ "$WANT_OFFICE" = 1 ]; then
    want pdftotext poppler poppler-utils poppler-utils poppler-tools
    want soffice libreoffice-fresh libreoffice-writer libreoffice-writer libreoffice-writer
fi
[ "$WANT_GH" = 1 ] && want gh github-cli gh gh gh
[ "$WANT_KRT" = 1 ] && want python3 python python3 python3 python3

col() { case "$PM" in pacman) echo 2 ;; apt) echo 3 ;; dnf) echo 4 ;; zypper) echo 5 ;; *) echo 0 ;; esac; }
missing=() unavailable=()
for w in "${WANT[@]}"; do
    IFS='|' read -r check _ _ _ _ <<<"$w"
    [ -z "$PM" ] && { have "${check#@}" || unavailable+=("${check#@}"); continue; }
    if [ "${check#@}" != "$check" ]; then
        # a library, not a command: ask the package manager
        pkg=$(echo "$w" | cut -d'|' -f"$(col)")
        case "$PM" in
            pacman) pacman -Q "$pkg" >/dev/null 2>&1 && continue ;;
            apt) dpkg -s "$pkg" >/dev/null 2>&1 && continue ;;
            dnf | zypper) rpm -q "$pkg" >/dev/null 2>&1 && continue ;;
        esac
    elif have "$check"; then
        continue
    fi
    pkg=$(echo "$w" | cut -d'|' -f"$(col)")
    if [ "$pkg" = "-" ]; then unavailable+=("$check"); else missing+=("$pkg"); fi
done

if [ "$SKIP_PKGS" = 1 ]; then
    info "skipped (--skip-packages)"
elif [ ${#missing[@]} -eq 0 ]; then
    info "everything needed is installed"
else
    info "to install with $PM: ${missing[*]}"
    if ask "Install them now (uses $SUDO)?"; then
        case "$PM" in
            pacman) run $SUDO pacman -S --needed --noconfirm "${missing[@]}" ;;
            apt) run $SUDO apt-get update && run $SUDO apt-get install -y "${missing[@]}" ;;
            dnf) run $SUDO dnf install -y "${missing[@]}" ;;
            zypper) run $SUDO zypper --non-interactive install "${missing[@]}" ;;
        esac
    else
        warn "skipped; Bifrost tools that need them will report what's missing"
    fi
fi
for u in "${unavailable[@]}"; do
    case "$u" in
        tailscale) warn "Tailscale isn't in your distro's repositories: install it from https://tailscale.com/download/linux" ;;
        *) warn "install '$u' yourself (no package known for $PM)" ;;
    esac
done
if [ "$WANT_KICAD" = 1 ] && have kicad-cli; then
    kv=$(kicad-cli version 2>/dev/null | head -1 | grep -oE '^[0-9]+' || echo 0)
    [ "${kv:-0}" -lt 8 ] && warn "kicad-cli is version ${kv}: Bifrost needs KiCad 8 or newer"
fi

# ---------------------------------------------------------------- Rust
step "Rust toolchain (>= $MIN_RUST)"
ver_ge() { [ "$(printf '%s\n%s\n' "$2" "$1" | sort -V | head -1)" = "$2" ]; }
[ -d "$HOME/.cargo/bin" ] && export PATH="$HOME/.cargo/bin:$PATH"
rv=$(rustc --version 2>/dev/null | awk '{print $2}' || true)
if [ -n "$rv" ] && ver_ge "$rv" "$MIN_RUST" && have cargo; then
    info "rustc $rv"
elif have rustup; then
    info "updating the stable toolchain with rustup"
    run rustup toolchain install stable --profile minimal
    run rustup default stable
else
    [ -n "$rv" ] && warn "rustc $rv is too old"
    if [ "$PM" = pacman ] && ask "Install rustup from the Arch repositories?"; then
        run $SUDO pacman -S --needed --noconfirm rustup
        run rustup default stable
    elif ask "Install Rust with rustup (downloads https://sh.rustup.rs)?"; then
        if [ "$DRY" = 1 ]; then info "[dry-run] curl https://sh.rustup.rs | sh -s -- -y --profile minimal"
        else curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal; fi
        export PATH="$HOME/.cargo/bin:$PATH"
    else
        die "Rust $MIN_RUST or newer is needed to build Bifrost: https://rustup.rs"
    fi
fi

# ---------------------------------------------------------------- build
step "Build Bifrost"
run cargo build --release --locked --manifest-path "$REPO/Cargo.toml"
run install -Dm755 "$REPO/target/release/bifrost" "$PREFIX/bifrost"
info "installed $PREFIX/bifrost"
case ":$PATH:" in *":$PREFIX:"*) ;; *) warn "$PREFIX is not on your PATH: add it in your shell's rc file" ;; esac
BIN="$PREFIX/bifrost"
# App-menu entry for the control panel (bifrost gui).
APPS="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
if [ "$DRY" = 1 ]; then
    info "would add the Bifrost app to $APPS"
else
    mkdir -p "$APPS"
    sed "s|^Exec=bifrost |Exec=$BIN |" "$REPO/contrib/bifrost.desktop" > "$APPS/bifrost.desktop"
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$APPS" 2>/dev/null || true
    ICONS="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor"
    for s in 32 48 64 128 256 512; do
        install -Dm644 "$REPO/contrib/icons/bifrost-$s.png" "$ICONS/${s}x$s/apps/bifrost.png"
    done
    command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$ICONS" 2>/dev/null || true
    info "added Bifrost to your app menu (or run: bifrost gui)"
fi

# ---------------------------------------------------------------- config + secrets
step "Config and secrets"
if [ -f "$CONF_DIR/config.toml" ]; then
    info "keeping $CONF_DIR/config.toml"
else
    if [ -z "$GITHUB_USER" ] && [ -t 0 ] && [ "$YES" = 0 ]; then
        GITHUB_USER_DEFAULT=$(gh api user --jq .login 2>/dev/null || true)
        read -r -p "    GitHub login allowed to sign in${GITHUB_USER_DEFAULT:+ [$GITHUB_USER_DEFAULT]}: " GITHUB_USER
        GITHUB_USER="${GITHUB_USER:-$GITHUB_USER_DEFAULT}"
    fi
    if [ -n "$GITHUB_USER" ]; then
        run "$BIN" init --github-user "$GITHUB_USER"
    else
        run "$BIN" init
        warn "no GitHub login given: add it to auth.allowed_github_users in $CONF_DIR/config.toml"
    fi
fi
if [ -f "$CONF_DIR/mcp-secrets.env" ]; then
    info "keeping $CONF_DIR/mcp-secrets.env"
else
    run install -Dm600 "$REPO/mcp-secrets.env" "$CONF_DIR/mcp-secrets.env"
    info "created $CONF_DIR/mcp-secrets.env (mode 600): put your GitHub OAuth app's id and secret in it"
    [ -f "$HOME/.config/fish/mcp-secrets.fish" ] &&
        info "(your old ~/.config/fish/mcp-secrets.fish has them: copy the values over as export NAME=\"value\" lines)"
fi

# ---------------------------------------------------------------- shell helpers
step "Shell helpers"
add_rc() { # file line
    local f="$1" line="$2"
    if [ -f "$f" ] && grep -qF "$line" "$f"; then info "already in $f"; return; fi
    if [ "$DRY" = 1 ]; then info "[dry-run] append to $f: $line"; return; fi
    mkdir -p "$(dirname "$f")"
    printf '\n# Bifrost helpers (start-mcp, stop-mcp, mcp-status, viewport-*)\n%s\n' "$line" >>"$f"
    info "added to $f"
}
if [ "$SHELL_RC" = 1 ]; then
    case "$(basename "${SHELL:-bash}")" in
        fish) add_rc "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish" "source $REPO/contrib/bifrost.fish" ;;
        zsh) add_rc "$HOME/.zshrc" "source $REPO/contrib/bifrost.bash" ;;
        *) add_rc "$HOME/.bashrc" "source $REPO/contrib/bifrost.bash" ;;
    esac
    if [ -f "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish" ] &&
        grep -q "^function start-mcp" "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"; then
        warn "config.fish already defines its own start-mcp: remove that function so Bifrost's is used"
    fi
else
    info "fish:      source $REPO/contrib/bifrost.fish"
    info "bash/zsh:  source $REPO/contrib/bifrost.bash"
    info "(or rerun with --shell-rc to add the line for your shell)"
fi

# ---------------------------------------------------------------- Tailscale
step "Tailscale"
if ! have tailscale; then
    warn "tailscale is not installed; Funnel won't work until it is"
else
    if have systemctl && ! systemctl is-active --quiet tailscaled 2>/dev/null; then
        if ask "Enable and start the tailscaled service?"; then run $SUDO systemctl enable --now tailscaled; fi
    fi
    if tailscale status >/dev/null 2>&1; then
        info "logged in"
    else
        warn "not logged in: run  sudo tailscale up  (then enable HTTPS and Funnel for your tailnet in the admin console)"
    fi
    op=$(tailscale debug prefs 2>/dev/null | grep -o '"OperatorUser": *"[^"]*"' | sed 's/.*"\([^"]*\)"$/\1/' || true)
    if [ "$op" = "$USER" ]; then
        info "operator is $USER (Funnel works without sudo)"
    elif ask "Make $USER the Tailscale operator so Funnel works without sudo?"; then
        run $SUDO tailscale set --operator="$USER"
    fi
fi

# ---------------------------------------------------------------- GitHub CLI
if [ "$WANT_GH" = 1 ]; then
    step "GitHub CLI"
    if ! have gh; then warn "gh not installed: the GitHub tools won't work"
    elif gh auth status >/dev/null 2>&1; then info "logged in as $(gh api user --jq .login 2>/dev/null)"
    else warn "not logged in: run  gh auth login  for the GitHub tools"; fi
fi

# ---------------------------------------------------------------- KiCadRoutingTools
if [ "$WANT_KRT" = 1 ]; then
    step "KiCadRoutingTools"
    if [ -d "$HOME/KiCadRoutingTools/.git" ]; then
        info "found ~/KiCadRoutingTools"
    else
        run git clone --depth 1 "$KRT_URL" "$HOME/KiCadRoutingTools"
    fi
fi

# ---------------------------------------------------------------- check
step "Check"
chk() { if have "$1"; then printf '    \033[32mok\033[0m    %-10s %s\n' "$1" "$2"; else printf '    \033[33mmissing\033[0m %-8s %s\n' "$1" "$2"; fi; }
chk bifrost "the server ($(command -v bifrost 2>/dev/null || echo "$BIN"))"
chk tailscale "Funnel"
[ "$WANT_KICAD" = 1 ] && chk kicad-cli "KiCad design and board tools"
[ "$WANT_DESKTOP" = 1 ] && { chk sway "agent desktop"; chk grim "desktop screenshots"; }
[ "$WANT_OFFICE" = 1 ] && { chk pdftotext "reading PDFs"; chk soffice "creating PDFs"; }
[ "$WANT_GH" = 1 ] && chk gh "GitHub tools"
if [ "$DRY" = 0 ] && [ -x "$BIN" ]; then
    info "$("$BIN" tools 2>/dev/null | wc -l) tools available"
fi

bold ""
bold "Next:"
info "1. Create a GitHub OAuth app (GitHub > Settings > Developer settings > OAuth Apps) with the callback URL"
info "   https://<machine>.<tailnet>.ts.net/oauth/github/callback, and put its id and secret in"
info "   $CONF_DIR/mcp-secrets.env"
info "2. Open Bifrost from your app menu (or: bifrost gui), fill in Access & secrets and switch the server on."
info "   From a terminal instead: start-mcp   (or: source $CONF_DIR/mcp-secrets.env; bifrost serve)"
info "3. In Claude, add a custom connector with the URL bifrost serve prints (https://.../mcp)."
info "   For Claude on this machine only: bifrost stdio  (no Funnel, no sign-in)."
