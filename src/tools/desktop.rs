//! SynapseOS: a headless sway desktop for Claude, invisible to the user
//! (no physical input devices, no output on the real screen). Rust port of
//! the viewport-on / run / lclick / key-stroke / eye-shine fish functions.

use crate::config::{expand, DesktopConfig};
use crate::server::{err, ok_json, ok_text, Bifrost, ToolResult};
use base64::Engine;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct DesktopState {
    pub pid: Option<u32>,
    pub wayland_display: Option<String>,
    pub swaysock: Option<String>,
}

const DEFAULT_SWAY_CONF: &str = "# Bifrost agent desktop (headless sway). Physical input never reaches it.\n\
xwayland enable\n\
default_border pixel 2\n\
workspace_layout tabbed\n\
output HEADLESS-1 resolution {RES} scale 1\n\
bar {\n    position top\n    tray_output none\n    status_command while date +\"%Y-%m-%d %H:%M\"; do sleep 30; done\n}\n";

fn runtime_dir() -> PathBuf {
    std::env::var("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir())
}

fn state_file() -> PathBuf {
    runtime_dir().join("bifrost-desktop.json")
}

fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

fn has(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

impl DesktopState {
    pub fn load() -> Self {
        let s: DesktopState = std::fs::read_to_string(state_file())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        if s.pid.is_some_and(alive) { s } else { DesktopState::default() }
    }

    fn save(&self) {
        let _ = std::fs::write(state_file(), serde_json::to_string(self).unwrap_or_default());
    }

    pub fn running(&self) -> bool {
        self.pid.is_some_and(alive)
    }

    fn env_cmd(&self, program: &str) -> Result<Command, String> {
        let (Some(wd), Some(sock)) = (&self.wayland_display, &self.swaysock) else {
            return Err("The agent desktop is not running: call desktop_start first.".into());
        };
        if !self.running() {
            return Err("The agent desktop has stopped: call desktop_start.".into());
        }
        let mut c = Command::new(program);
        c.env("WAYLAND_DISPLAY", wd).env("SWAYSOCK", sock).env_remove("DISPLAY");
        Ok(c)
    }

    async fn exec(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let out = self
            .env_cmd(program)?
            .args(args)
            .output()
            .await
            .map_err(|e| format!("cannot run {program}: {e}"))?;
        if !out.status.success() {
            return Err(format!("{program} {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    /// Run a command line inside the desktop, detached.
    pub fn launch(&self, command: &str) -> Result<u32, String> {
        let mut c = self.env_cmd("sh")?;
        c.arg("-c").arg(command).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        c.process_group(0);
        let child = c.spawn().map_err(|e| e.to_string())?;
        Ok(child.id().unwrap_or(0))
    }

    pub async fn start(&mut self, cfg: &DesktopConfig) -> Result<String, String> {
        if self.running() {
            return Ok(format!("Agent desktop already running (PID {})", self.pid.unwrap_or(0)));
        }
        if !has("sway") {
            return Err("sway is not installed".into());
        }
        let conf = expand(&cfg.sway_config);
        if !conf.exists() {
            if let Some(d) = conf.parent() {
                std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
            }
            std::fs::write(&conf, DEFAULT_SWAY_CONF.replace("{RES}", &cfg.resolution)).map_err(|e| e.to_string())?;
        }
        let rt = runtime_dir();
        let before: Vec<String> = wayland_sockets(&rt);
        let child = Command::new("sway")
            .arg("-c")
            .arg(&conf)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|e| format!("failed to start sway: {e}"))?;
        let pid = child.id().ok_or("sway exited immediately")?;
        // Detach: the desktop outlives this request (and the server, until desktop_stop).
        std::mem::forget(child);
        let sock = rt.join(format!("sway-ipc.{}.{}.sock", unsafe { libc::getuid() }, pid));
        let mut display = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if !alive(pid) {
                return Err(format!("sway exited during start-up; check {}", conf.display()));
            }
            if display.is_none() {
                display = wayland_sockets(&rt).into_iter().find(|s| !before.contains(s));
            }
            if display.is_some() && sock.exists() {
                break;
            }
        }
        let display = display.ok_or("sway started but no new wayland socket appeared")?;
        self.pid = Some(pid);
        self.wayland_display = Some(display.clone());
        self.swaysock = Some(sock.to_string_lossy().into());
        self.save();
        // The sway config is written once; the configured resolution always wins.
        let res_note = match self.set_resolution(&cfg.resolution).await {
            Ok(()) => String::new(),
            Err(e) => format!("\nResolution {} not applied: {e}", cfg.resolution),
        };
        let ws = expand(&cfg.workspace);
        let _ = std::fs::create_dir_all(&ws);
        // A pointer that stays attached, so clicks reach apps (see `vinput hold`).
        if let Ok(exe) = std::env::current_exe() {
            let _ = self.launch(&format!("RUST_LOG=error {} vinput hold", shell_quote(&exe.to_string_lossy())));
        }
        let mut started = vec![];
        if cfg.start_apps {
            started = self.start_apps(&ws);
        }
        Ok(format!(
            "Agent desktop started (PID {pid})\nWAYLAND_DISPLAY={display}\nSWAYSOCK={}\nShared workspace: {}\nApps: {}{res_note}",
            sock.display(),
            ws.display(),
            if started.is_empty() { "none".into() } else { started.join(", ") }
        ))
    }

    /// Change the size of the running desktop (e.g. "1280x720").
    pub async fn set_resolution(&self, res: &str) -> Result<(), String> {
        let (w, h) = crate::config::parse_resolution(res).ok_or_else(|| format!("{res:?} is not a resolution like 1920x1080"))?;
        let sock = self.swaysock.clone().unwrap_or_default();
        let out = self.exec("swaymsg", &["-s", &sock, &format!("output HEADLESS-1 resolution {w}x{h}")]).await?;
        if out.contains("\"success\": false") {
            return Err(format!("sway: {}", out.trim()));
        }
        Ok(())
    }

    fn start_apps(&self, ws: &std::path::Path) -> Vec<String> {
        let mut started = vec![];
        let wsq = shell_quote(&ws.to_string_lossy());
        if has("firefox") {
            let prof = std::env::temp_dir().join("agent-firefox");
            let _ = std::fs::create_dir_all(&prof);
            let _ = std::fs::write(
                prof.join("user.js"),
                format!(
                    "user_pref(\"browser.download.folderList\", 2);\nuser_pref(\"browser.download.dir\", \"{}\");\n\
                     user_pref(\"browser.sessionstore.resume_from_crash\", false);\n",
                    ws.display()
                ),
            );
            if self
                .launch(&format!("firefox --no-remote --profile {}", shell_quote(&prof.to_string_lossy())))
                .is_ok()
            {
                started.push("firefox".into());
            }
        }
        for term in ["foot", "alacritty", "kitty", "wezterm"] {
            if has(term) {
                let cmd = match term {
                    "wezterm" => format!("wezterm start --cwd {wsq}"),
                    _ => format!("{term} --working-directory={wsq}"),
                };
                if self.launch(&cmd).is_ok() {
                    started.push(term.into());
                }
                break;
            }
        }
        for fm in ["thunar", "pcmanfm", "nautilus", "dolphin"] {
            if has(fm) {
                if self.launch(&format!("{fm} {wsq}")).is_ok() {
                    started.push(fm.into());
                }
                break;
            }
        }
        started
    }

    pub fn stop(&mut self) -> String {
        let msg = match self.pid {
            Some(pid) if alive(pid) => {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGTERM);
                    libc::kill(pid as i32, libc::SIGTERM);
                }
                format!("Stopped agent desktop (PID {pid})")
            }
            _ => "Agent desktop was not running".into(),
        };
        // Apps launched into it lose their compositor and exit; the isolated
        // Firefox profile may linger, so end it explicitly.
        let _ = std::process::Command::new("pkill").args(["-f", "agent-firefox"]).status();
        *self = DesktopState::default();
        let _ = std::fs::remove_file(state_file());
        msg
    }

    /// Virtual keyboard / scroll through `bifrost vinput` running against the agent display.
    async fn vinput(&self, args: &[&str]) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let out = self
            .env_cmd(&exe.to_string_lossy())?
            .arg("vinput")
            .args(args)
            .env("RUST_LOG", "error")
            .output()
            .await
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!("virtual input failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(())
    }

    /// Run a sway seat command (`seat - cursor ...`): absolute pointer moves and
    /// button press/release, which work without any physical input device.
    async fn seat(&self, cmd: &str) -> Result<(), String> {
        let sock = self.swaysock.clone().unwrap_or_default();
        let out = self.exec("swaymsg", &["-s", &sock, &format!("seat - cursor {cmd}")]).await?;
        if out.contains("\"success\": false") || out.contains("Error") {
            return Err(format!("sway: {}", out.trim()));
        }
        Ok(())
    }

    async fn pointer_to(&self, x: i32, y: i32) -> Result<(), String> {
        self.seat(&format!("set {x} {y}")).await
    }

    async fn button(&self, button: &str, action: &str) -> Result<(), String> {
        let code = match button {
            "right" => "button3",
            "middle" => "button2",
            _ => "button1",
        };
        self.seat(&format!("{action} {code}")).await
    }

    async fn tree(&self) -> Result<serde_json::Value, String> {
        let sock = self.swaysock.clone().unwrap_or_default();
        let out = self.exec("swaymsg", &["-s", &sock, "-t", "get_tree", "-r"]).await?;
        serde_json::from_str(&out).map_err(|e| e.to_string())
    }
}

fn wayland_sockets(rt: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(rt)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.starts_with("wayland-") && !n.ends_with(".lock"))
                .collect()
        })
        .unwrap_or_default()
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Every window: (con id, app id or class, title, focused).
fn windows(v: &serde_json::Value, out: &mut Vec<(i64, String, String, bool)>) {
    let is_window = v["type"] == "con" || v["type"] == "floating_con";
    if is_window && v["name"].is_string() && (v["pid"].is_number() || v["app_id"].is_string()) {
        let app = v["app_id"]
            .as_str()
            .or(v["window_properties"]["class"].as_str())
            .unwrap_or("")
            .to_string();
        out.push((
            v["id"].as_i64().unwrap_or(0),
            app,
            v["name"].as_str().unwrap_or("").to_string(),
            v["focused"].as_bool().unwrap_or(false),
        ));
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(arr) = v[key].as_array() {
            for n in arr {
                windows(n, out);
            }
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StartArgs {
    /// Open Firefox, a terminal and a file manager in the shared workspace (default from config).
    pub start_apps: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LaunchArgs {
    /// Command line to run inside the agent desktop, e.g. "firefox https://kicad.org" or "kicad".
    pub command: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScreenshotArgs {
    /// Scale factor for the image, e.g. 0.5 for half size (default 1).
    pub scale: Option<f32>,
    /// Also save the PNG here.
    pub save_to: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PointArgs {
    pub x: i32,
    pub y: i32,
    /// left (default), right or middle.
    pub button: Option<String>,
    #[serde(default)]
    pub double: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MoveArgs {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScrollArgs {
    pub x: i32,
    pub y: i32,
    /// Positive scrolls down, negative up (in scroll steps of ~15 px).
    pub dy: i32,
    #[serde(default)]
    pub dx: i32,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DragArgs {
    pub from_x: i32,
    pub from_y: i32,
    pub to_x: i32,
    pub to_y: i32,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TypeArgs {
    pub text: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct KeyArgs {
    /// Key or chord: "Return", "Escape", "Tab", "ctrl+l", "ctrl+shift+t", "alt+F4", "Down".
    pub keys: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WindowQuery {
    /// Part of a window's app id or title. For desktop_close, omit to close the focused window.
    pub query: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ShareArgs {
    /// Folder or file to make visible in the agent workspace (symlinked, nothing is copied).
    pub path: String,
    /// Name inside the workspace (default: the folder's own name).
    pub alias: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UnshareArgs {
    /// Name inside the workspace; omit to list what is shared.
    pub name: Option<String>,
}

impl Bifrost {
    fn desktop_cfg(&self) -> Result<DesktopConfig, String> {
        let d = self.cfg.read().desktop.clone();
        if !d.enabled {
            return Err("The agent desktop is disabled (desktop.enabled = false in the config).".into());
        }
        Ok(d)
    }
}

fn button_code(b: Option<&str>) -> &'static str {
    match b.unwrap_or("left") {
        "right" => "right",
        "middle" => "middle",
        _ => "left",
    }
}

#[tool_router(router = desktop_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Start the invisible agent desktop (headless sway): a screen only Claude sees and drives, \
for cloud cowork. Optionally opens Firefox, a terminal and a file manager in the shared workspace.")]
    async fn desktop_start(&self, Parameters(a): Parameters<StartArgs>) -> ToolResult {
        let mut cfg = self.desktop_cfg()?;
        if let Some(s) = a.start_apps {
            cfg.start_apps = s;
        }
        let mut d = self.desktop.lock().await;
        if !d.running() {
            *d = DesktopState::load();
        }
        ok_text(d.start(&cfg).await?)
    }

    #[tool(description = "Stop the agent desktop and everything running in it.")]
    async fn desktop_stop(&self) -> ToolResult {
        let mut d = self.desktop.lock().await;
        if !d.running() {
            *d = DesktopState::load();
        }
        ok_text(d.stop())
    }

    #[tool(description = "Is the agent desktop running; its display, socket, resolution and windows.")]
    async fn desktop_status(&self) -> ToolResult {
        let mut d = self.desktop.lock().await;
        if !d.running() {
            *d = DesktopState::load();
        }
        if !d.running() {
            return ok_text("Agent desktop is not running (desktop_start to start it).");
        }
        let mut wins = vec![];
        if let Ok(t) = d.tree().await {
            windows(&t, &mut wins);
        }
        let cfg = self.cfg.read().desktop.clone();
        ok_json(&serde_json::json!({
            "running": true, "pid": d.pid, "wayland_display": d.wayland_display, "swaysock": d.swaysock,
            "resolution": cfg.resolution, "workspace": expand(&cfg.workspace),
            "windows": wins.iter().map(|w| serde_json::json!({"id": w.0, "app": w.1, "title": w.2, "focused": w.3})).collect::<Vec<_>>(),
        }))
    }

    #[tool(description = "Run a program inside the agent desktop (detached), e.g. \"kicad\", \"pcbnew board.kicad_pcb\", \
\"firefox https://example.com\".")]
    async fn desktop_launch(&self, Parameters(a): Parameters<LaunchArgs>) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        let pid = d.launch(&a.command)?;
        ok_text(format!("Launched {} (PID {pid}). Take a desktop_screenshot to see it.", a.command))
    }

    #[tool(description = "Screenshot of the agent desktop (PNG). Coordinates in the image are the ones \
desktop_click etc. take (at scale 1).")]
    async fn desktop_screenshot(&self, Parameters(a): Parameters<ScreenshotArgs>) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        let mut cmd = d.env_cmd("grim")?;
        cmd.args(["-o", "HEADLESS-1", "-t", "png"]);
        if let Some(s) = a.scale.filter(|s| *s > 0.0 && *s != 1.0) {
            cmd.args(["-s", &s.to_string()]);
        }
        cmd.arg("-");
        let out = cmd.output().await.map_err(|e| format!("grim: {e}"))?;
        if !out.status.success() || out.stdout.is_empty() {
            return err(format!("grim failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        if let Some(p) = &a.save_to {
            let p = self.resolve_path(p)?;
            tokio::fs::write(&p, &out.stdout).await.map_err(|e| e.to_string())?;
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&out.stdout);
        Ok(CallToolResult::success(vec![ContentBlock::image(b64, "image/png")]))
    }

    #[tool(description = "Click at (x, y) on the agent desktop. button: left|right|middle; double for a double click.")]
    async fn desktop_click(&self, Parameters(a): Parameters<PointArgs>) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        d.pointer_to(a.x, a.y).await?;
        let b = button_code(a.button.as_deref());
        for _ in 0..if a.double { 2 } else { 1 } {
            d.button(b, "press").await?;
            tokio::time::sleep(Duration::from_millis(30)).await;
            d.button(b, "release").await?;
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        ok_text(format!("{} {b} click at ({}, {})", if a.double { "Double" } else { "Single" }, a.x, a.y))
    }

    #[tool(description = "Move the pointer to (x, y) on the agent desktop (hover).")]
    async fn desktop_move(&self, Parameters(a): Parameters<MoveArgs>) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        d.pointer_to(a.x, a.y).await?;
        ok_text(format!("Pointer at ({}, {})", a.x, a.y))
    }

    #[tool(description = "Scroll at (x, y): dy > 0 down, dy < 0 up; dx sideways.")]
    async fn desktop_scroll(&self, Parameters(a): Parameters<ScrollArgs>) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        d.pointer_to(a.x, a.y).await?;
        d.vinput(&["scroll", &a.dy.to_string(), &a.dx.to_string()]).await?;
        ok_text(format!("Scrolled ({}, {}) at ({}, {})", a.dx, a.dy, a.x, a.y))
    }

    #[tool(description = "Drag with the left button from one point to another.")]
    async fn desktop_drag(&self, Parameters(a): Parameters<DragArgs>) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        d.pointer_to(a.from_x, a.from_y).await?;
        d.button("left", "press").await?;
        // move in steps so apps see a drag, not a jump
        let mut moved = Ok(());
        for i in 1..=10 {
            let x = a.from_x + (a.to_x - a.from_x) * i / 10;
            let y = a.from_y + (a.to_y - a.from_y) * i / 10;
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Err(e) = d.pointer_to(x, y).await {
                moved = Err(e);
                break;
            }
        }
        d.button("left", "release").await?;
        moved?;
        ok_text(format!("Dragged ({}, {}) -> ({}, {})", a.from_x, a.from_y, a.to_x, a.to_y))
    }

    #[tool(description = "Type text into the focused window of the agent desktop.")]
    async fn desktop_type(&self, Parameters(a): Parameters<TypeArgs>) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        d.vinput(&["type", &a.text]).await?;
        ok_text(format!("Typed {} characters", a.text.chars().count()))
    }

    #[tool(description = "Press a key or chord in the agent desktop: Return, Tab, Escape, BackSpace, ctrl+l, \
ctrl+shift+t, alt+F4, Up/Down/Left/Right, F5 ...")]
    async fn desktop_key(&self, Parameters(a): Parameters<KeyArgs>) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        d.vinput(&["key", &a.keys]).await?;
        ok_text(format!("Pressed {}", a.keys))
    }

    #[tool(description = "List the windows open in the agent desktop.")]
    async fn desktop_windows(&self) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        let mut wins = vec![];
        windows(&d.tree().await?, &mut wins);
        let lines: Vec<String> =
            wins.iter().map(|w| format!("{}{} | {} | {}", if w.3 { "* " } else { "  " }, w.0, w.1, w.2)).collect();
        ok_text(if lines.is_empty() { "No windows open".into() } else { lines.join("\n") })
    }

    #[tool(description = "Focus the first window whose app id or title contains query.")]
    async fn desktop_focus(&self, Parameters(a): Parameters<WindowQuery>) -> ToolResult {
        self.desktop_cfg()?;
        let q = a.query.ok_or("query is required")?.to_lowercase();
        let d = self.desktop.lock().await;
        let mut wins = vec![];
        windows(&d.tree().await?, &mut wins);
        let w = wins
            .iter()
            .find(|w| w.1.to_lowercase().contains(&q) || w.2.to_lowercase().contains(&q))
            .ok_or_else(|| format!("No open window matching {q:?}"))?;
        let sock = d.swaysock.clone().unwrap_or_default();
        d.exec("swaymsg", &["-s", &sock, &format!("[con_id={}] focus", w.0)]).await?;
        ok_text(format!("Focused {} | {}", w.1, w.2))
    }

    #[tool(description = "Close windows whose app id or title contains query (or the focused window).")]
    async fn desktop_close(&self, Parameters(a): Parameters<WindowQuery>) -> ToolResult {
        self.desktop_cfg()?;
        let d = self.desktop.lock().await;
        let sock = d.swaysock.clone().unwrap_or_default();
        let Some(q) = a.query.map(|q| q.to_lowercase()) else {
            d.exec("swaymsg", &["-s", &sock, "kill"]).await?;
            return ok_text("Closed the focused window");
        };
        let mut wins = vec![];
        windows(&d.tree().await?, &mut wins);
        let hits: Vec<_> =
            wins.iter().filter(|w| w.1.to_lowercase().contains(&q) || w.2.to_lowercase().contains(&q)).collect();
        if hits.is_empty() {
            return err(format!("No open window matching {q:?}"));
        }
        for w in &hits {
            d.exec("swaymsg", &["-s", &sock, &format!("[con_id={}] kill", w.0)]).await?;
        }
        ok_text(format!("Closed {} window(s)", hits.len()))
    }

    #[tool(description = "Share a folder with the agent desktop by symlinking it into the agent workspace.")]
    async fn desktop_share(&self, Parameters(a): Parameters<ShareArgs>) -> ToolResult {
        let cfg = self.desktop_cfg()?;
        let target = std::fs::canonicalize(self.resolve_path(&a.path)?).map_err(|e| format!("{}: {e}", a.path))?;
        let ws = expand(&cfg.workspace);
        std::fs::create_dir_all(&ws).map_err(|e| e.to_string())?;
        let name = a
            .alias
            .unwrap_or_else(|| target.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or("root".into()));
        if name.contains('/') || name == ".." {
            return err("alias must be a plain name");
        }
        let link = ws.join(&name);
        if link.symlink_metadata().is_ok() {
            if link.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                std::fs::remove_file(&link).map_err(|e| e.to_string())?;
            } else {
                return err(format!("{} exists and is not a share link", link.display()));
            }
        }
        std::os::unix::fs::symlink(&target, &link).map_err(|e| e.to_string())?;
        ok_text(format!("Shared {} -> {}", target.display(), link.display()))
    }

    #[tool(description = "Remove a share link from the agent workspace (the original files are untouched); \
with no name, list what is shared.")]
    async fn desktop_unshare(&self, Parameters(a): Parameters<UnshareArgs>) -> ToolResult {
        let cfg = self.desktop_cfg()?;
        let ws = expand(&cfg.workspace);
        let Some(name) = a.name else {
            let mut rows = vec![];
            for e in std::fs::read_dir(&ws).map_err(|e| e.to_string())?.flatten() {
                let p = e.path();
                match std::fs::read_link(&p) {
                    Ok(t) => rows.push(format!("{} -> {}", e.file_name().to_string_lossy(), t.display())),
                    Err(_) => rows.push(format!("{} (file in workspace)", e.file_name().to_string_lossy())),
                }
            }
            return ok_text(format!("Workspace {}:\n{}", ws.display(), rows.join("\n")));
        };
        let link = ws.join(&name);
        match link.symlink_metadata() {
            Ok(m) if m.file_type().is_symlink() => {
                std::fs::remove_file(&link).map_err(|e| e.to_string())?;
                ok_text(format!("Unshared {name} (original files untouched)"))
            }
            _ => err(format!("{name} is not a share link in {}", ws.display())),
        }
    }
}
