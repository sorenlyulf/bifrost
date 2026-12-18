<p align="center"><img src="contrib/icons/bifrost-256.png" alt="Bifröst icon" width="160"></p>

# Bifröst

### An MCP written in Rust that gives Claude Duet remote access to your machine and access to a powerful set of tools

This MCP was designed to work with Claude Duet. Claude Duet does not have an always-on background daemon that can wake up and control your physical machine on its own. Instead, its cloud infrastructure is separated from your local hardware for security, isolation, and technical reasons. Because of this, Claude Duet requires some kind of bridge and will default to using a Claude Code session, which will use both usage credits and Duet usage. This MCP circumvents this issue, using only Duet's usage and providing Duet a secure bridge to your computer, mainly for pcb work, but has many other tools. This should work with other LLMs, but I have not tested it with anything else and may need some changes to work properly.


![The Bifrost control panel (bifrost gui)](docs/control-panel.png)

### Features

- **MCP server** over streamable HTTP (`/mcp`) or stdio.
- **Tailscale Funnel**: publishes the server at `https: <machine>.<tailnet>.ts.net/mcp` and closes it on exit.
- **GitHub OAuth gate**: a full OAuth 2.1 authorization server (discovery, dynamic client registration, PKCE, refresh tokens) that signs Claude in with your GitHub OAuth app, preventing unauthorized access to your computer from the open web.
- **Desktop tools**: create, move read, and edit files (text, images, PDF, Excel, Word, URLs) and directories, and run REPL sessions.
- **History**: search, config, tool-call history and usage stats.
- **Web**: fetch any page as markdown/text (PDFs and images too) and search the web (Brave or Tavily with an API key, DuckDuckGo without one).
- **GitHub** through your logged-in `gh` CLI: search, read files, issues, pull requests (files, reviews, checks, diff), commits, a raw REST/GraphQL call, and write actions (issue, comment, PR, merge).
- **KiCad design tools**: create a project, edit the schematic by net name (parts by library id, LCSC number or a spec like
  `10k 0402`), sync it to the board, place, route, pour, run KiCad's ERC/DRC with a fix per finding, and write a JLCPCB or generic fab pack. Run an in‑process autorouter, create DRC/ERC/exports/renders for existing boards via `kicad-cli`, and use the full [KiCadRoutingTools](https://github.com/drandyhaas/KiCadRoutingTools) Python pipeline as background sessions. LCSC parts are searched on jlcsearch and their symbols/footprints converted from EasyEDA into the project.
- **Two-tool front end**: built-in search transforms that automatically wrap all the tools into search_tools and call_tool, so instead of returning hundreds of tool definitions on tools/list, the MCP server exposes only two lightweight tools, preventing confusion and context rot.
- **Invisible agent desktop**: a headless sway session Claude can see and drive (screenshots, click, type, keys, drag, scroll, windows), with a shared workspace folder.
- **Control panel app** (`bifrost gui`): switches for the server and the agent desktop, a live viewer you can watch or drive, and every setting and secret in one window.

## Install

```bash
git clone https://github.com/sorenlyulf/bifrost.git ~/bifrost
```

```bash
~/bifrost/contrib/install.sh --shell-rc
```

The installer works on Arch (and Arched based distros such as CachyOS and Manjaro), Debian/Ubuntu, Fedora and openSUSE. It:

1. installs the required system packages: Tailscale, KiCad and its libraries, sway, grim, alacritty,
   firefox, poppler, LibreOffice Writer, the GitHub CLI and a C compiler;
2. installs Rust through rustup if `rustc` is missing or older than 1.91;
3. builds Bifrost and installs it to `~/.local/bin/bifrost`;
4. writes `~/.config/bifrost/config.toml` (`bifrost init`) and a mode-600 `~/.config/bifrost/mcp-secrets.env` to fill in;
5. adds the helpers to your shell's rc file (fish, bash or zsh);
6. starts `tailscaled`, makes you the tailscale operator so funnel works without sudo, and tells you if tailscale or
   `gh` still needs a login;
7. checks each tool group and prints the next steps.

Run it again at any time; it skips whatever is already done. Options: `--no-desktop`, `--no-kicad`, `--no-office`,
`--no-github` leave those groups out; `--with-krt` also clones KiCadRoutingTools for the `krt_*` tools;
`--skip-packages` only builds and sets up Bifrost; `--dry-run` shows what it would do; `-y` doesn't ask. Tailscale isn't
in Debian's or Fedora's repositories: the installer points you to tailscale.com/download for it.

Manual build: `cargo build --release` and copy `target/release/bifrost` onto your PATH.

Required runtime tools if you install by hand: KiCad's stock symbol and footprint libraries (on Arch: `kicad-library`; parts placed by `lcsc` number come
from LCSC and work without them), `tailscale` (Funnel), `kicad-cli` (KiCad 8–10), and for the desktop `sway`, `grim`, `swaymsg`
(`alacritty`/`firefox` are started if present; virtual keyboard and pointer input is built in), `poppler` and
LibreOffice for PDFs, and the GitHub CLI `gh` (logged in) for the GitHub tools.

## Setup

The installer does steps 2–5 for you; step 1 (the GitHub OAuth app) must be set up by you.

1. **GitHub OAuth app** (GitHub → Settings → Developer settings → OAuth Apps). Its *Authorization callback URL*
   must be the one `bifrost serve` prints, by default `https://<machine>.<tailnet>.ts.net/oauth/github/callback`.
   If your existing app points at another path, either change it there or set `auth.github_callback_path`.
2. **Secrets**: copy `mcp-secrets.env` from this repo to `~/.config/bifrost/mcp-secrets.env`, fill in the app's id and
   secret, and `chmod 600` it:
   ```bash
   export BIFROST_GITHUB_CLIENT_ID="<client id>"
   export BIFROST_GITHUB_CLIENT_SECRET="<client secret>"
   ```
   Every shell runs these lines as they are (fish has `export` too), so `source` it from fish, bash or zsh, or `.` it
   from sh; nothing parses it. Keep one `export NAME="value"` per line with double quotes, and no `$` or backticks in
   values.
3. **Config**: `bifrost init --github-user <your GitHub login>` writes `~/.config/bifrost/config.toml`.
   See `contrib/config.example.toml` for every setting.
4. **Tailscale operator** (once, so Funnel works without sudo):
   ```bash
   sudo tailscale set --operator=$USER
   ```
5. **Shell helpers**: source one in your shell's rc file.
   ```fish
   source ~/bifrost/contrib/bifrost.fish      # fish
   ```
   ```bash
   source ~/bifrost/contrib/bifrost.bash      # bash or zsh
   ```
   Both source the same `~/.config/bifrost/mcp-secrets.env` (`BIFROST_SECRETS` points elsewhere). Without the
   helpers: `source ~/.config/bifrost/mcp-secrets.env; bifrost serve` in any shell.

| Command | Does |
|---|---|
| `start-mcp [--desktop]` | serve + Funnel + GitHub sign-in, in the foreground; Ctrl‑C stops it and closes the Funnel |
| `stop-mcp` | stop a running server |
| `mcp-status` | server, Funnel and desktop state |
| `viewport-on` / `viewport-off` / `viewport-status` | the invisible agent desktop |
| `viewport-view [--fps N] [--scale 0.5] [--view-only]` | watch and control the agent desktop live in your browser (Ctrl‑C stops) |

Then in Claude: **Settings → Connectors → Add custom connector →** `https://<machine>.<tailnet>.ts.net/mcp`.

## Control panel

Open **Bifrost** from your app menu, or run `bifrost gui`. Settings save a moment after you change them.

- **MCP server**: a switch to start and stop it (in the background, with your secrets file; its log is under
  *Server log*), the connector URL with a Copy button, *List every tool* (`server.tool_mode = all`, off = the two-tool
  front end), *Start the agent desktop with the server*, and under *Network* the local address, Funnel on start,
  the public HTTPS port and the OAuth callback path. When you change something a running server only reads at start,
  a **Restart server** button appears.
- **Agent desktop**: a switch to start and stop it, its **resolution** (applied live while it runs), whether it opens
  Firefox, a terminal and a file manager, and the shared folder. The **viewer** switch opens it in your browser;
  choose **Interactive** (your mouse and keyboard drive it) or **View only**, and the frame rate.
- **Access & secrets**: the Tailscale address (empty = ask Tailscale), the GitHub client ID and secret, the allowed
  GitHub users, the web search provider and the Brave / Tavily API keys. Secret fields are hidden like passwords;
  **Show** reveals one while you edit it. Secrets are written only to `~/.config/bifrost/mcp-secrets.env` (mode 600),
  never to `config.toml`. If you still have `~/.config/fish/mcp-secrets.fish`, **Import it** copies its values over.
- **Files & commands**: the folders the file tools may use, blocked commands and the shell for commands.
- **This machine**: Tailscale's state, which helper programs are installed, and buttons to open the config folder,
  copy the mcpServers entry for a local Claude (`bifrost stdio`) and copy the GitHub OAuth callback URL.

Closing the window leaves the server and the desktop running; it closes only a viewer it opened.

## CLI

```
bifrost serve [--bind 127.0.0.1:8000] [--no-funnel] [--desktop] [--insecure-no-auth]
bifrost stdio                      # local MCP over stdin/stdout (Claude Desktop / Claude Code)
bifrost gui                        # the control panel
bifrost desktop on|off|status
bifrost desktop view [--fps N] [--scale 1.0] [--quality 70] [--port N] [--no-open] [--view-only | --interactive]
bifrost init [--github-user LOGIN] [--force]
bifrost tools                      # list the tools
```

`--insecure-no-auth` only works on a loopback address and never opens a Funnel.

`bifrost desktop view` lets you watch and use the invisible desktop. It streams the desktop (grim, MJPEG) to a page on
`127.0.0.1` behind a random token and opens it in your browser. Your mouse (clicks, drags, right click, wheel) and keyboard
(typing, Enter/Tab/arrows/F-keys, Ctrl/Alt/Super shortcuts, pasting text) go to the agent desktop while **control** is
ticked in the page's top bar; untick it, or start with `--view-only`, to only watch. Shortcuts your browser keeps for itself
(such as Ctrl+W or Ctrl+T) can't be passed through. Input is only accepted from the viewer page itself. The page shows when
the desktop stops and picks it up again when it restarts; Ctrl‑C ends the viewer and releases any held mouse button. Run it
on the machine itself (over SSH, use `--no-open` with port forwarding).

## Tools

By default Claude sees two tools:

- `search_tools(query, limit?)` – a few words about the task (`"route the board"`, `"run a shell command"`) return the best
  matches with their input schemas; an empty query lists every tool with a one-line summary.
- `call_tool(name, arguments)` – runs one of them.

Real tool names still work when a client calls them directly. Behind the front end:

| Group | Tools |
|---|---|
| Files | read_file, read_multiple_files, write_file, edit_block, write_pdf, create_directory, list_directory, move_file, get_file_info |
| History | get_recent_tool_calls, get_usage_stats (kept in `~/.local/state/bifrost/tool-history.jsonl`, last 1000 calls, secrets redacted) |
| Web | web_fetch, web_search |
| GitHub | github_whoami, github_search, github_file, github_issues, github_issue, github_pulls, github_pull, github_commits, github_write, github_api |
| Processes | start_process, read_process_output, interact_with_process, force_terminate, list_sessions, list_processes, kill_process |
| Search | start_search, get_more_search_results, stop_search, list_searches |
| Config | get_config, set_config_value (auth and server settings cannot be changed by Claude) |
| Tunnel | tailscale_status, funnel_start, funnel_stop, funnel_status |
| KiCad design | project_create, project_open, project_summary, checkpoint, library_search, sch_read, sch_apply, pcb_sync, pcb_place, pcb_edit, pcb_route, pcb_pour, verify, board_build, fab_export, parts_search, parts_get, parts_import |
| KiCad boards | kicad_board_info, kicad_autoroute, kicad_drc, kicad_erc, kicad_export, kicad_render, kicad_cli, krt_autoroute, krt_run |
| Desktop | desktop_start/stop/status, desktop_launch, desktop_screenshot, desktop_click/move/drag/scroll, desktop_type/key, desktop_windows/focus/close, desktop_share/unshare |

### File formats

| Format | read_file | write_file | edit_block |
|---|---|---|---|
| Text | lines, `offset` / `length`, negative offset = tail | rewrite or append | exact replacement |
| Images | returned as images | – | – |
| PDF | text per page (`offset`/`length` = pages); pages without text come back as images | use `write_pdf` | use `write_pdf` with page operations |
| Excel (.xlsx .xlsm; .xls .ods read-only) | JSON rows, `sheet`, `range` like `Sheet1!A1:D50` | JSON 2D array or `{"Sheet": [[…]]}`; strings starting with `=` are formulas | `range` + `content` (2D array) |
| Word (.docx) | `offset` 0: outline (headings, paragraphs, tables); `offset` ≥ 1: the XML, one element per line | from markdown | find/replace in that XML (checked to stay valid) |
| URL (`is_url` or an http(s) path) | page as markdown, PDF as text, image as image | – | – |

PDFs use poppler (`pdftotext`, `pdfinfo`, `pdfseparate`, `pdfunite`, `pdftoppm`) and LibreOffice to render markdown.

### Designing a board

```
project_create(name="ledboard")
sch_apply(ops=[
  {"op":"place","lcsc":"C6186","id":"ldo"},                 # AMS1117-3.3, imported from EasyEDA
  {"op":"place","spec":"100nF 0402","id":"c"},              # stock Device:C + a Basic LCSC part
  {"op":"place","lib_id":"Connector_Generic:Conn_01x02","id":"j",
   "footprint":"Connector_PinHeader_2.54mm:PinHeader_1x02_P2.54mm_Vertical"},
  {"op":"connect","pins":["j.1","ldo.VIN","c.1"],"net":"+5V"},   # power names become power symbols
  {"op":"connect","pins":["j.2","ldo.GND","c.2"],"net":"GND"},
  {"op":"pwr_flag","net":"+5V"}, {"op":"pwr_flag","net":"GND"}])
board_build()          # sync, outline sized from the parts, placement, routing, GND pour, ERC + DRC
fab_export()           # gerbers zip + BOM + CPL in <project>/bifrost-out/fab
```

`sch_apply` is atomic and checks every connection against KiCad's own netlist. Every `sch_apply` and `board_build`
first saves a checkpoint in `<project>/.bifrost/checkpoints` (`checkpoint(action="restore")` undoes). Imported LCSC parts
go to `<project>/libs/lcsc.kicad_sym` and `lcsc.pretty`, registered in the project's library tables. Their pins are all
passive except a regulator's output, so ERC stays quiet; check pinouts against the datasheet before ordering.
JLCPCB placement files use KiCad's rotations: check part orientation in JLCPCB's preview.

`web.brave_api_key` / `web.tavily_api_key` (or `BRAVE_API_KEY` / `TAVILY_API_KEY` in the environment) choose a search
provider; neither can be set or read back by Claude. GitHub tools need `gh auth login` once on the machine.

`commander.allowed_directories` limits file tools (empty = everything your user can reach), and
`commander.blocked_commands` refuses those commands anywhere in a pipeline.

## Layout

- `src/` – the server (`main.rs`, `server.rs`, `oauth.rs`, `config.rs`, `catalog.rs`, `history.rs`, `vinput.rs`, `tools/`
  (files, office formats, processes, search, web, GitHub, tunnel, desktop, KiCad), `kicad/`, `eda/`)
- `crates/grid_router/` – KiCadRoutingTools routing kernel, used as a Rust library; still builds the Python
  extension with `cargo build -p grid_router --features python-ext`
- `contrib/` – installer (`install.sh`), fish and bash helpers, example config
- `mcp-secrets.env` – placeholder secrets file for any shell (the real one lives in `~/.config/bifrost/`)


## Credit
[KiCadRoutingTools](https://github.com/drandyhaas/KiCadRoutingTools) - I added the KiCadRoutingTools python pipeline for the background autorouter sessions.

[Myself](https://github.com/sorenlyulf)

Claude Duet - Duet tested the application through numerous iterations. I have not tested this application with any other Agent, although it should just work as a custom connector for any other agent.
