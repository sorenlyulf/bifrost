//! `bifrost gui`: a small control panel for Bifrost.
//!
//! It drives the same things as the shell helpers: it starts `bifrost serve` in
//! the background with the secrets file, starts/stops the agent desktop and its
//! viewer, and edits `config.toml` and `mcp-secrets.env`. Settings are saved a
//! moment after you change them. Secrets go only to the secrets file (mode 600).

use crate::config::{expand, parse_resolution, secrets_path, state_dir, Config};
use crate::tools::desktop::DesktopState;
use anyhow::anyhow;
use eframe::egui::{self, Color32, RichText};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RESOLUTIONS: &[&str] = &["1280x720", "1366x768", "1600x900", "1920x1080", "2560x1440", "3840x2160"];
const SECRET_VARS: [&str; 4] = ["BIFROST_GITHUB_CLIENT_ID", "BIFROST_GITHUB_CLIENT_SECRET", "BRAVE_API_KEY", "TAVILY_API_KEY"];

pub fn run(cfg_path: PathBuf) -> anyhow::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Bifrost")
        .with_app_id("bifrost")
        .with_inner_size([760.0, 900.0])
        .with_min_inner_size([560.0, 480.0]);
    // Window icon for desktops that take it from the window (X11); Wayland desktops use the
    // installed bifrost.png icon through the app id.
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../contrib/icons/bifrost-128.png")) {
        viewport = viewport.with_icon(icon);
    }
    let opts = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native("Bifrost", opts, Box::new(move |cc| Ok(Box::new(App::new(cc, cfg_path)))))
        .map_err(|e| anyhow!("cannot open the Bifrost window: {e}"))
}

// ------------------------------------------------------------ secrets file

/// `export NAME="value"` / `NAME=value` lines -> pairs (comments skipped).
pub fn read_env_file(path: &Path) -> Vec<(String, String)> {
    let Ok(text) = std::fs::read_to_string(path) else { return vec![] };
    text.lines().filter_map(parse_env_line).collect()
}

fn parse_env_line(line: &str) -> Option<(String, String)> {
    let l = line.trim();
    if l.starts_with('#') {
        return None;
    }
    let l = l.strip_prefix("export ").unwrap_or(l).trim();
    let (k, v) = l.split_once('=')?;
    let k = k.trim();
    if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let v = v.trim();
    let v = v
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
        .unwrap_or(v);
    Some((k.to_string(), v.to_string()))
}

/// The old fish secrets file: `set -gx NAME value` lines.
fn read_fish_secrets(path: &Path) -> Vec<(String, String)> {
    let Ok(text) = std::fs::read_to_string(path) else { return vec![] };
    text.lines()
        .filter_map(|l| {
            let mut w = l.trim().split_whitespace();
            if w.next()? != "set" {
                return None;
            }
            let mut name = None;
            for x in w.by_ref() {
                if !x.starts_with('-') {
                    name = Some(x);
                    break;
                }
            }
            let rest: Vec<&str> = w.collect();
            let v = rest.join(" ");
            let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
            Some((name?.to_string(), v))
        })
        .collect()
}

/// A value has to survive being sourced by sh, bash, zsh and fish unchanged.
fn check_secret(name: &str, v: &str) -> Result<(), String> {
    if let Some(c) = v.chars().find(|c| matches!(c, '"' | '\\' | '$' | '`' | '\n' | '\r')) {
        return Err(format!("{name} can't contain {c:?}"));
    }
    Ok(())
}

/// Set (or, for "", remove) variables in the secrets file, keeping everything else.
fn write_env_vars(path: &Path, vars: &[(&str, &str)]) -> Result<(), String> {
    for (k, v) in vars {
        check_secret(k, v)?;
    }
    let old = std::fs::read_to_string(path).unwrap_or_else(|_| {
        "# Bifrost secrets: `export NAME=\"value\"` lines that sh, bash, zsh and fish can all source.\n\
         # Written by `bifrost gui`; keep it private (mode 600).\n"
            .to_string()
    });
    let mut lines: Vec<String> = old.lines().map(String::from).collect();
    for (k, v) in vars {
        let active = |l: &String| parse_env_line(l).is_some_and(|(n, _)| n == *k);
        let placeholder = |l: &String| {
            let t = l.trim_start();
            t.starts_with('#') && parse_env_line(t.trim_start_matches('#').trim()).is_some_and(|(n, _)| n == *k)
        };
        let new = format!("export {k}=\"{v}\"");
        if let Some(i) = lines.iter().position(active) {
            lines.retain({
                let mut seen = false;
                move |l| {
                    if parse_env_line(l).is_some_and(|(n, _)| n == *k) {
                        let keep = !seen;
                        seen = true;
                        keep
                    } else {
                        true
                    }
                }
            });
            if v.is_empty() {
                lines.remove(i);
            } else {
                lines[i] = new;
            }
        } else if !v.is_empty() {
            match lines.iter().position(placeholder) {
                Some(i) => lines[i] = new,
                None => lines.push(new),
            }
        }
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("env.tmp");
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all((lines.join("\n") + "\n").as_bytes()).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

#[derive(Clone, Default, PartialEq)]
struct Secrets {
    client_id: String,
    client_secret: String,
    brave: String,
    tavily: String,
}

impl Secrets {
    fn from_pairs(p: &[(String, String)]) -> Self {
        let get = |names: &[&str]| {
            names.iter().find_map(|n| p.iter().rev().find(|(k, _)| k == n).map(|(_, v)| v.clone())).unwrap_or_default()
        };
        Secrets {
            client_id: get(&["BIFROST_GITHUB_CLIENT_ID", "DC_CLIENT_ID"]),
            client_secret: get(&["BIFROST_GITHUB_CLIENT_SECRET", "DC_CLIENT_SECRET"]),
            brave: get(&["BRAVE_API_KEY"]),
            tavily: get(&["TAVILY_API_KEY"]),
        }
    }
    fn values(&self) -> [&str; 4] {
        [&self.client_id, &self.client_secret, &self.brave, &self.tavily]
    }
}

// ------------------------------------------------------------ processes

fn proc_args(pid: u32) -> Vec<String> {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|c| c.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect())
        .unwrap_or_default()
}

/// Bifrost processes whose arguments include all of `words` (e.g. ["serve"]).
fn bifrost_pids(words: &[&str]) -> Vec<u32> {
    let me = std::process::id();
    let Ok(rd) = std::fs::read_dir("/proc") else { return vec![] };
    let mut v: Vec<u32> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|p| *p != me)
        .filter(|p| {
            let a = proc_args(*p);
            a.first().is_some_and(|a0| Path::new(a0).file_name().is_some_and(|n| n == "bifrost"))
                && words.iter().all(|w| a.iter().skip(1).any(|x| x == w))
        })
        .collect();
    v.sort();
    v
}

fn signal(pid: u32, sig: i32) {
    unsafe {
        libc::kill(pid as i32, sig);
    }
}

fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

fn which(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

fn open_path(p: &str) {
    let _ = Command::new("xdg-open").arg(p).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

fn tail(path: &Path, n: usize) -> String {
    let Ok(t) = std::fs::read_to_string(path) else { return String::new() };
    let lines: Vec<&str> = t.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn serve_log() -> PathBuf {
    state_dir().join("serve.log")
}

/// Start `bifrost serve` detached, with the secrets as its environment.
fn start_server(exe: &Path, cfg_path: &Path, secrets: &Secrets) -> Result<String, String> {
    if secrets.client_id.is_empty() || secrets.client_secret.is_empty() {
        return Err("Add the GitHub client ID and client secret first (Access & secrets).".into());
    }
    if !bifrost_pids(&["serve"]).is_empty() {
        return Ok("Bifrost is already running.".into());
    }
    let log = serve_log();
    let _ = std::fs::create_dir_all(log.parent().unwrap());
    if log.exists() {
        let _ = std::fs::rename(&log, log.with_extension("log.1"));
    }
    let f = std::fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    let f2 = f.try_clone().map_err(|e| e.to_string())?;
    use std::os::unix::process::CommandExt;
    let mut c = Command::new(exe);
    c.arg("serve")
        .env("BIFROST_CONFIG", cfg_path)
        .stdin(Stdio::null())
        .stdout(f)
        .stderr(f2)
        .process_group(0);
    for (k, v) in SECRET_VARS.iter().zip(secrets.values()) {
        if v.is_empty() {
            c.env_remove(k);
        } else {
            c.env(k, v);
        }
    }
    let mut child = c.spawn().map_err(|e| format!("cannot start bifrost serve: {e}"))?;
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(150));
        if let Ok(Some(st)) = child.try_wait() {
            let t = tail(&log, 6);
            return Err(format!("bifrost serve stopped ({st}):\n{t}"));
        }
    }
    // Reap it whenever it exits, so it never lingers as a zombie of this window.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok("Bifrost started.".into())
}

/// Ctrl-C every `bifrost serve` (each closes its Funnel), then insist.
fn stop_server() -> Result<String, String> {
    let pids = bifrost_pids(&["serve"]);
    if pids.is_empty() {
        return Ok("Bifrost was not running.".into());
    }
    for p in &pids {
        signal(*p, libc::SIGINT);
    }
    for _ in 0..50 {
        if pids.iter().all(|p| !alive(*p)) {
            return Ok("Bifrost stopped.".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for p in &pids {
        signal(*p, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_millis(500));
    Ok("Bifrost stopped (it took a nudge).".into())
}

fn run_bifrost(exe: &Path, cfg_path: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(exe)
        .args(args)
        .env("BIFROST_CONFIG", cfg_path)
        .env("RUST_LOG", "warn")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { text } else { err })
    }
}

// ------------------------------------------------------------ status

#[derive(Default, Clone)]
struct Status {
    server: Vec<u32>,
    desktop: Option<DesktopState>,
    desktop_size: Option<String>,
    viewers: Vec<u32>,
    funnel: String,
    funnel_on: bool,
    ts_name: String,
    ts_state: String,
    tools: Vec<(&'static str, bool)>,
    log: String,
    polled: bool,
}

fn poll_status(ts_bin: &str, slow: bool, prev: &Status) -> Status {
    let mut s = Status { polled: true, ..Default::default() };
    s.server = bifrost_pids(&["serve"]);
    s.viewers = bifrost_pids(&["desktop", "view"]);
    let d = DesktopState::load();
    if d.running() {
        if let Some(sock) = &d.swaysock {
            if let Ok(o) = Command::new("swaymsg").args(["-s", sock, "-t", "get_outputs", "-r"]).output() {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout) {
                    if let Some(o) = v.as_array().and_then(|a| a.first()) {
                        s.desktop_size = Some(format!("{}x{}", o["rect"]["width"], o["rect"]["height"]));
                    }
                }
            }
        }
        s.desktop = Some(d);
    }
    s.log = tail(&serve_log(), 80);
    if slow {
        if let Ok(o) = Command::new(ts_bin).args(["funnel", "status"]).output() {
            let t = String::from_utf8_lossy(&o.stdout).to_string();
            s.funnel_on = t.contains("Funnel on");
            s.funnel = t.trim().to_string();
        }
        if let Ok(o) = Command::new(ts_bin).args(["status", "--json"]).output() {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout) {
                s.ts_name = v["Self"]["DNSName"].as_str().unwrap_or("").trim_end_matches('.').to_string();
                s.ts_state = v["BackendState"].as_str().unwrap_or("").to_string();
            }
        }
        s.tools = ["tailscale", "sway", "grim", "swaymsg", "kicad-cli", "soffice", "pdftotext", "gh", "firefox"]
            .into_iter()
            .map(|b| (b, which(b)))
            .collect();
    } else {
        s.funnel = prev.funnel.clone();
        s.funnel_on = prev.funnel_on;
        s.ts_name = prev.ts_name.clone();
        s.ts_state = prev.ts_state.clone();
        s.tools = prev.tools.clone();
    }
    s
}

// ------------------------------------------------------------ app

struct Note {
    text: String,
    err: bool,
    at: Instant,
}

struct App {
    exe: PathBuf,
    cfg_path: PathBuf,
    secrets_path: PathBuf,
    cfg: Config,
    secrets: Secrets,
    cfg_dirty: Option<Instant>,
    secrets_dirty: Option<Instant>,
    secrets_err: Option<String>,
    show: [bool; 5],
    status: Arc<Mutex<Status>>,
    ts_bin: Arc<Mutex<String>>,
    busy: Arc<Mutex<Vec<&'static str>>>,
    notes: Arc<Mutex<Vec<Note>>>,
    viewer: Option<Child>,
    viewer_url: Arc<Mutex<Option<String>>>,
    /// The settings the running server was started with (to say when it needs a restart).
    server_snapshot: Option<String>,
    res_choice: String,
    users_text: String,
    dirs_text: String,
    blocked_text: String,
    fish_import: Option<PathBuf>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, cfg_path: PathBuf) -> Self {
        let mut style = (*cc.egui_ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(8.0, 7.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        cc.egui_ctx.set_style(style);

        let cfg = Config::load(&cfg_path).unwrap_or_default();
        let secrets_path = secrets_path();
        let secrets = Secrets::from_pairs(&read_env_file(&secrets_path));
        let old_fish = crate::config::home().join(".config/fish/mcp-secrets.fish");
        let fish_import = (!secrets_path.exists() && old_fish.exists()).then_some(old_fish);
        let status = Arc::new(Mutex::new(Status::default()));
        let ts_bin = Arc::new(Mutex::new(cfg.tunnel.tailscale_bin.clone()));
        {
            let (status, ts_bin, ctx) = (status.clone(), ts_bin.clone(), cc.egui_ctx.clone());
            std::thread::spawn(move || {
                let mut n = 0u32;
                loop {
                    let bin = ts_bin.lock().unwrap().clone();
                    let prev = status.lock().unwrap().clone();
                    let s = poll_status(&bin, n % 4 == 0, &prev);
                    *status.lock().unwrap() = s;
                    ctx.request_repaint();
                    n += 1;
                    std::thread::sleep(Duration::from_millis(1500));
                }
            });
        }
        let res_choice = if RESOLUTIONS.contains(&cfg.desktop.resolution.as_str()) { cfg.desktop.resolution.clone() } else { "custom".into() };
        App {
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("bifrost")),
            users_text: cfg.auth.allowed_github_users.join(", "),
            dirs_text: cfg.commander.allowed_directories.join("\n"),
            blocked_text: cfg.commander.blocked_commands.join(", "),
            cfg_path,
            secrets_path,
            cfg,
            secrets,
            cfg_dirty: None,
            secrets_dirty: None,
            secrets_err: None,
            show: [false; 5],
            status,
            ts_bin,
            busy: Default::default(),
            notes: Default::default(),
            viewer: None,
            viewer_url: Default::default(),
            server_snapshot: None,
            res_choice,
            fish_import,
        }
    }

    fn note(&self, text: impl Into<String>, err: bool) {
        self.notes.lock().unwrap().push(Note { text: text.into(), err, at: Instant::now() });
    }

    fn is_busy(&self, what: &str) -> bool {
        self.busy.lock().unwrap().contains(&what)
    }

    /// Run `f` off the UI thread; its message shows at the bottom.
    fn job(&self, ctx: &egui::Context, what: &'static str, f: impl FnOnce() -> Result<String, String> + Send + 'static) {
        if self.is_busy(what) {
            return;
        }
        self.busy.lock().unwrap().push(what);
        let (busy, notes, ctx) = (self.busy.clone(), self.notes.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = f();
            busy.lock().unwrap().retain(|w| *w != what);
            let (text, err) = match r {
                Ok(t) => (t, false),
                Err(e) => (e, true),
            };
            if !text.is_empty() {
                notes.lock().unwrap().push(Note { text, err, at: Instant::now() });
            }
            ctx.request_repaint();
        });
    }

    /// Everything a running server reads at start (not desktop/viewer settings).
    fn server_settings(&self) -> String {
        let c = &self.cfg;
        format!(
            "{}{}{}{}{}{}{:?}",
            toml::to_string(&c.server).unwrap_or_default(),
            toml::to_string(&c.auth).unwrap_or_default(),
            toml::to_string(&c.tunnel).unwrap_or_default(),
            toml::to_string(&c.commander).unwrap_or_default(),
            toml::to_string(&c.kicad).unwrap_or_default(),
            toml::to_string(&c.web).unwrap_or_default(),
            self.secrets.values()
        )
    }

    fn save_now(&mut self) {
        if self.cfg_dirty.take().is_some() {
            match self.cfg.save(&self.cfg_path) {
                Ok(()) => *self.ts_bin.lock().unwrap() = self.cfg.tunnel.tailscale_bin.clone(),
                Err(e) => self.note(format!("Couldn't save {}: {e}", self.cfg_path.display()), true),
            }
        }
        if self.secrets_dirty.is_some() {
            let s = &self.secrets;
            let vars: Vec<(&str, &str)> = SECRET_VARS.iter().copied().zip(s.values()).collect();
            match write_env_vars(&self.secrets_path, &vars) {
                Ok(()) => {
                    self.secrets_err = None;
                    self.secrets_dirty = None;
                }
                Err(e) => {
                    self.secrets_err = Some(e);
                    self.secrets_dirty = None; // wait for the next edit
                }
            }
        }
    }

    fn connector_url(&self, st: &Status) -> Option<String> {
        let base = if !self.cfg.server.public_url.trim().is_empty() {
            self.cfg.server.public_url.trim().trim_end_matches('/').to_string()
        } else if !st.ts_name.is_empty() {
            match self.cfg.tunnel.https_port {
                443 => format!("https://{}", st.ts_name),
                p => format!("https://{}:{p}", st.ts_name),
            }
        } else {
            return None;
        };
        Some(format!("{base}/mcp"))
    }

    fn start_viewer(&mut self) {
        let mut c = Command::new(&self.exe);
        c.args(["desktop", "view", "--fps", &self.cfg.desktop.viewer_fps.to_string()])
            .arg(if self.cfg.desktop.viewer_interactive { "--interactive" } else { "--view-only" })
            .env("BIFROST_CONFIG", &self.cfg_path)
            .env("RUST_LOG", "warn")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match c.spawn() {
            Ok(mut child) => {
                *self.viewer_url.lock().unwrap() = None;
                if let Some(out) = child.stdout.take() {
                    let url = self.viewer_url.clone();
                    std::thread::spawn(move || {
                        use std::io::BufRead;
                        for l in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                            if let Some(u) = l.split_whitespace().find(|w| w.starts_with("http://")) {
                                *url.lock().unwrap() = Some(u.to_string());
                            }
                        }
                    });
                }
                if let Some(err) = child.stderr.take() {
                    let notes = self.notes.clone();
                    std::thread::spawn(move || {
                        use std::io::Read;
                        let mut s = String::new();
                        let _ = std::io::BufReader::new(err).read_to_string(&mut s);
                        let s = s.trim().trim_start_matches("Error: ").to_string();
                        if !s.is_empty() {
                            notes.lock().unwrap().push(Note { text: format!("Viewer: {s}"), err: true, at: Instant::now() });
                        }
                    });
                }
                self.viewer = Some(child);
            }
            Err(e) => self.note(format!("Couldn't start the viewer: {e}"), true),
        }
    }

    fn stop_viewer(&mut self) {
        if let Some(mut c) = self.viewer.take() {
            signal(c.id(), libc::SIGINT);
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(2) {
                if let Ok(Some(_)) = c.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        // Viewers started from a terminal too.
        for p in bifrost_pids(&["desktop", "view"]) {
            signal(p, libc::SIGINT);
        }
        *self.viewer_url.lock().unwrap() = None;
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.save_now();
        // The viewer belongs to this window; the server and desktop keep running.
        if let Some(mut c) = self.viewer.take() {
            signal(c.id(), libc::SIGINT);
            std::thread::sleep(Duration::from_millis(300));
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

// ------------------------------------------------------------ widgets

fn toggle(ui: &mut egui::Ui, on: bool) -> egui::Response {
    let size = ui.spacing().interact_size.y * egui::vec2(2.0, 1.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), on, ""));
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(resp.id, on);
        let v = ui.style().interact_selectable(&resp, on);
        let rect = rect.expand(v.expansion);
        let r = 0.5 * rect.height();
        let fill = if on { ui.visuals().selection.bg_fill } else { v.bg_fill };
        ui.painter().rect(rect, r, fill, v.bg_stroke, egui::StrokeKind::Inside);
        let x = egui::lerp((rect.left() + r)..=(rect.right() - r), t);
        ui.painter().circle(egui::pos2(x, rect.center().y), 0.78 * r, Color32::WHITE, v.fg_stroke);
    }
    resp
}

/// A big on/off switch for an action; returns true when clicked.
fn action_switch(ui: &mut egui::Ui, on: bool, busy: bool, label: &str) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.add_enabled_ui(!busy, |ui| {
            if toggle(ui, on).on_hover_text(if on { "Click to stop" } else { "Click to start" }).clicked() {
                clicked = true;
            }
        });
        ui.label(RichText::new(label).strong());
        if busy {
            ui.spinner();
        }
    });
    clicked
}

fn setting_switch(ui: &mut egui::Ui, value: &mut bool, label: &str, help: &str) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        if toggle(ui, *value).clicked() {
            *value = !*value;
            changed = true;
        }
        ui.label(label).on_hover_text(help);
    });
    changed
}

fn secret_field(ui: &mut egui::Ui, value: &mut String, shown: &mut bool, hint: &str) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        let r = ui.add(egui::TextEdit::singleline(value).password(!*shown).hint_text(hint).desired_width(330.0));
        changed = r.changed();
        let eye = ui
            .add(egui::Button::new(if *shown { "Hide" } else { "Show" }).min_size(egui::vec2(54.0, 0.0)))
            .on_hover_text(if *shown { "Hide the value" } else { "Show the value" });
        if eye.clicked() {
            *shown = !*shown;
        }
    });
    changed
}

fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style()).inner_margin(12.0).corner_radius(8.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).heading());
        ui.add_space(2.0);
        add(ui);
    });
    ui.add_space(8.0);
}

fn dot(ui: &mut egui::Ui, on: bool, text: &str) {
    let c = if on { Color32::from_rgb(60, 180, 90) } else { Color32::from_rgb(140, 140, 140) };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, c);
    ui.label(text);
}

// ------------------------------------------------------------ the window

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(750));
        // Save a moment after the last change.
        let due = |d: Option<Instant>| d.is_some_and(|t| t.elapsed() > Duration::from_millis(700));
        if due(self.cfg_dirty) || due(self.secrets_dirty) {
            self.save_now();
        }
        if let Some(c) = self.viewer.as_mut() {
            if let Ok(Some(_)) = c.try_wait() {
                self.viewer = None;
                *self.viewer_url.lock().unwrap() = None;
            }
        }
        let st = self.status.lock().unwrap().clone();
        let server_on = !st.server.is_empty();
        if server_on && self.server_snapshot.is_none() {
            self.server_snapshot = Some(self.server_settings());
        } else if !server_on && st.polled && !self.is_busy("server") {
            self.server_snapshot = None;
        }
        let needs_restart = server_on && self.server_snapshot.as_ref().is_some_and(|s| *s != self.server_settings());
        let mut cfg_changed = false;
        let mut secrets_changed = false;

        egui::TopBottomPanel::bottom("notes").show(ctx, |ui| {
            let mut notes = self.notes.lock().unwrap();
            notes.retain(|n| n.at.elapsed() < Duration::from_secs(if n.err { 30 } else { 8 }));
            ui.horizontal_wrapped(|ui| match notes.last() {
                Some(n) => {
                    let c = if n.err { Color32::from_rgb(220, 80, 70) } else { ui.visuals().text_color() };
                    ui.label(RichText::new(&n.text).color(c));
                    if ui.small_button("Dismiss").clicked() {
                        notes.clear();
                    }
                }
                None => {
                    let saved = self.cfg_dirty.is_none() && self.secrets_dirty.is_none();
                    ui.weak(if saved { "Settings are saved automatically." } else { "Saving…" });
                }
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Bifrost").size(26.0).strong());
                    ui.add_space(12.0);
                    dot(ui, server_on, if server_on { "server running" } else { "server stopped" });
                    dot(ui, st.desktop.is_some(), if st.desktop.is_some() { "desktop on" } else { "desktop off" });
                    dot(ui, st.funnel_on, if st.funnel_on { "Funnel on" } else { "Funnel off" });
                });
                ui.add_space(6.0);

                if needs_restart {
                    egui::Frame::new().fill(ui.visuals().warn_fg_color.gamma_multiply(0.15)).inner_margin(8.0).corner_radius(6.0).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Settings changed. Restart the server to use them.").color(ui.visuals().warn_fg_color));
                            if ui.add_enabled(!self.is_busy("server"), egui::Button::new("Restart server")).clicked() {
                                self.save_now();
                                let (exe, cfgp, sec) = (self.exe.clone(), self.cfg_path.clone(), self.secrets.clone());
                                self.server_snapshot = Some(self.server_settings());
                                self.job(ctx, "server", move || {
                                    stop_server()?;
                                    start_server(&exe, &cfgp, &sec).map(|_| "Bifrost restarted.".into())
                                });
                            }
                        });
                    });
                    ui.add_space(8.0);
                }

                // ---------------- server
                section(ui, "MCP server", |ui| {
                    let busy = self.is_busy("server");
                    let label = if server_on {
                        format!("Running (PID {})", st.server.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", "))
                    } else {
                        "Stopped".into()
                    };
                    if action_switch(ui, server_on, busy, &label) {
                        self.save_now();
                        if server_on {
                            self.job(ctx, "server", stop_server);
                        } else {
                            let (exe, cfgp, sec) = (self.exe.clone(), self.cfg_path.clone(), self.secrets.clone());
                            self.server_snapshot = Some(self.server_settings());
                            self.job(ctx, "server", move || start_server(&exe, &cfgp, &sec));
                        }
                    }
                    match self.connector_url(&st) {
                        Some(url) => {
                            ui.horizontal(|ui| {
                                ui.label("Connector URL:");
                                ui.monospace(&url);
                                if ui.small_button("Copy").on_hover_text("Paste it in Claude: Settings → Connectors → Add custom connector").clicked() {
                                    ui.ctx().copy_text(url.clone());
                                    self.note("Connector URL copied.", false);
                                }
                            });
                        }
                        None => {
                            ui.weak("Connector URL: unknown until Tailscale is up (or set the Tailscale address below).");
                        }
                    }
                    let mut all = self.cfg.server.tool_mode == "all";
                    if setting_switch(
                        ui,
                        &mut all,
                        "List every tool (tool_mode = all)",
                        "Off (default): Claude sees two tools, search_tools and call_tool, and finds the rest by searching. On: every tool is listed.",
                    ) {
                        self.cfg.server.tool_mode = if all { "all" } else { "search" }.into();
                        cfg_changed = true;
                    }
                    let mut desk = self.cfg.desktop.autostart;
                    if setting_switch(ui, &mut desk, "Start the agent desktop with the server", "For cloud cowork sessions: the invisible desktop is ready when Claude connects.") {
                        self.cfg.desktop.autostart = desk;
                        cfg_changed = true;
                    }
                    egui::CollapsingHeader::new("Network").id_salt("net").show(ui, |ui| {
                        egui::Grid::new("netgrid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                            ui.label("Local address").on_hover_text("Where Bifrost listens. Keep it on 127.0.0.1: Funnel forwards to it.");
                            cfg_changed |= ui.add(egui::TextEdit::singleline(&mut self.cfg.server.bind).desired_width(180.0)).changed();
                            ui.end_row();
                            ui.label("Funnel");
                            ui.horizontal(|ui| {
                                let mut f = self.cfg.tunnel.funnel_on_start;
                                if setting_switch(ui, &mut f, "Open the Tailscale Funnel when the server starts", "Off: Bifrost is reachable only on this machine / your tailnet.") {
                                    self.cfg.tunnel.funnel_on_start = f;
                                    cfg_changed = true;
                                }
                            });
                            ui.end_row();
                            ui.label("Public HTTPS port");
                            egui::ComboBox::from_id_salt("port").selected_text(self.cfg.tunnel.https_port.to_string()).show_ui(ui, |ui| {
                                for p in [443u16, 8443, 10000] {
                                    cfg_changed |= ui.selectable_value(&mut self.cfg.tunnel.https_port, p, p.to_string()).changed();
                                }
                            });
                            ui.end_row();
                            ui.label("OAuth callback path").on_hover_text("Must match your GitHub OAuth app's callback URL.");
                            cfg_changed |= ui.add(egui::TextEdit::singleline(&mut self.cfg.auth.github_callback_path).desired_width(260.0)).changed();
                            ui.end_row();
                        });
                        if !st.funnel.is_empty() {
                            ui.collapsing("Tailscale Funnel status", |ui| {
                                ui.monospace(&st.funnel);
                            });
                        }
                    });
                    egui::CollapsingHeader::new("Server log").id_salt("log").show(ui, |ui| {
                        egui::ScrollArea::vertical().max_height(220.0).stick_to_bottom(true).show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(if st.log.is_empty() { "(no log yet)" } else { &st.log }).monospace().size(11.0)).wrap());
                        });
                        if ui.small_button("Open log file").clicked() {
                            open_path(&serve_log().to_string_lossy());
                        }
                    });
                });

                // ---------------- desktop
                section(ui, "Agent desktop (viewport)", |ui| {
                    let on = st.desktop.is_some();
                    let busy = self.is_busy("desktop");
                    let label = match (&st.desktop, &st.desktop_size) {
                        (Some(d), Some(sz)) => format!("Running (PID {}, {sz})", d.pid.unwrap_or(0)),
                        (Some(d), None) => format!("Running (PID {})", d.pid.unwrap_or(0)),
                        _ => "Stopped".into(),
                    };
                    if action_switch(ui, on, busy, &label) {
                        self.save_now();
                        let (exe, cfgp) = (self.exe.clone(), self.cfg_path.clone());
                        let act = if on { "off" } else { "on" };
                        if on {
                            self.stop_viewer();
                        }
                        self.job(ctx, "desktop", move || run_bifrost(&exe, &cfgp, &["desktop", act]).map(|t| t.lines().next().unwrap_or("").to_string()));
                    }
                    ui.horizontal(|ui| {
                        ui.label("Resolution");
                        let before = self.res_choice.clone();
                        egui::ComboBox::from_id_salt("res").selected_text(if self.res_choice == "custom" { "Custom" } else { self.res_choice.as_str() }).show_ui(ui, |ui| {
                            for r in RESOLUTIONS {
                                ui.selectable_value(&mut self.res_choice, r.to_string(), *r);
                            }
                            ui.selectable_value(&mut self.res_choice, "custom".to_string(), "Custom");
                        });
                        let mut apply = false;
                        if self.res_choice != before && self.res_choice != "custom" {
                            self.cfg.desktop.resolution = self.res_choice.clone();
                            apply = true;
                        }
                        if self.res_choice == "custom" {
                            let r = ui.add(egui::TextEdit::singleline(&mut self.cfg.desktop.resolution).desired_width(110.0).hint_text("1440x900"));
                            let valid = parse_resolution(&self.cfg.desktop.resolution).is_some();
                            if !valid {
                                ui.colored_label(Color32::from_rgb(220, 80, 70), "use WIDTHxHEIGHT");
                            } else if ui.button("Apply").clicked() || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                                apply = true;
                            }
                        }
                        if apply {
                            cfg_changed = true;
                            if let Some(d) = st.desktop.clone() {
                                let res = self.cfg.desktop.resolution.clone();
                                self.job(ctx, "resolution", move || {
                                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
                                    rt.block_on(d.set_resolution(&res)).map(|_| format!("Desktop resized to {res}."))
                                });
                            }
                        }
                    });
                    let mut apps = self.cfg.desktop.start_apps;
                    if setting_switch(ui, &mut apps, "Open Firefox, a terminal and a file manager when it starts", "Apps open inside the invisible desktop, not on your screen.") {
                        self.cfg.desktop.start_apps = apps;
                        cfg_changed = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label("Shared folder").on_hover_text("A folder you and Claude both use; desktop_share links folders into it.");
                        cfg_changed |= ui.add(egui::TextEdit::singleline(&mut self.cfg.desktop.workspace).desired_width(300.0)).changed();
                        if ui.small_button("Open").clicked() {
                            let p = expand(&self.cfg.desktop.workspace);
                            let _ = std::fs::create_dir_all(&p);
                            open_path(&p.to_string_lossy());
                        }
                    });

                    ui.separator();
                    let viewing = self.viewer.is_some() || !st.viewers.is_empty();
                    let vlabel = if viewing { "Viewer open in your browser" } else { "Viewer closed" };
                    ui.add_enabled_ui(on || viewing, |ui| {
                        if action_switch(ui, viewing, false, vlabel) {
                            self.save_now();
                            if viewing {
                                self.stop_viewer();
                            } else {
                                self.start_viewer();
                            }
                        }
                    });
                    if !on && !viewing {
                        ui.weak("Start the desktop to view it.");
                    }
                    if let Some(url) = self.viewer_url.lock().unwrap().clone() {
                        ui.horizontal(|ui| {
                            ui.hyperlink_to("Open the viewer page again", &url);
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.label("Your mouse and keyboard:");
                        let before = self.cfg.desktop.viewer_interactive;
                        ui.radio_value(&mut self.cfg.desktop.viewer_interactive, true, "Interactive").on_hover_text("Clicks and typing in the viewer page go to the agent desktop.");
                        ui.radio_value(&mut self.cfg.desktop.viewer_interactive, false, "View only");
                        if before != self.cfg.desktop.viewer_interactive {
                            cfg_changed = true;
                            if self.viewer.is_some() {
                                self.save_now();
                                self.stop_viewer();
                                self.start_viewer();
                                self.note("Viewer reopened with the new mode.", false);
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Frames per second");
                        cfg_changed |= ui.add(egui::Slider::new(&mut self.cfg.desktop.viewer_fps, 1..=30)).on_hover_text("Used the next time the viewer opens.").changed();
                    });
                });

                // ---------------- access
                section(ui, "Access & secrets", |ui| {
                    if let Some(p) = self.fish_import.clone() {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(format!("Found your old secrets file ({}).", p.display()));
                            if ui.button("Import it").clicked() {
                                let s = Secrets::from_pairs(&read_fish_secrets(&p));
                                let mut n = 0;
                                for (dst, src) in [
                                    (&mut self.secrets.client_id, s.client_id),
                                    (&mut self.secrets.client_secret, s.client_secret),
                                    (&mut self.secrets.brave, s.brave),
                                    (&mut self.secrets.tavily, s.tavily),
                                ] {
                                    if !src.is_empty() {
                                        *dst = src;
                                        n += 1;
                                    }
                                }
                                secrets_changed = n > 0;
                                self.fish_import = None;
                                self.note(format!("Imported {n} value(s) into {}.", self.secrets_path.display()), false);
                            }
                        });
                    }
                    egui::Grid::new("secrets").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                        ui.label("Tailscale address").on_hover_text("Your public https://<machine>.<tailnet>.ts.net address. Leave empty to ask Tailscale.");
                        let hint = if st.ts_name.is_empty() { "https://machine.tailnet.ts.net".to_string() } else { format!("auto: https://{}", st.ts_name) };
                        cfg_changed |= secret_field(ui, &mut self.cfg.server.public_url, &mut self.show[0], &hint);
                        ui.end_row();
                        ui.label("GitHub client ID").on_hover_text("From your GitHub OAuth app (Settings → Developer settings → OAuth Apps).");
                        secrets_changed |= secret_field(ui, &mut self.secrets.client_id, &mut self.show[1], "Ov23li…");
                        ui.end_row();
                        ui.label("GitHub client secret");
                        secrets_changed |= secret_field(ui, &mut self.secrets.client_secret, &mut self.show[2], "client secret");
                        ui.end_row();
                        ui.label("Allowed GitHub users").on_hover_text("Only these GitHub logins can sign in. Separate with commas.");
                        if ui.add(egui::TextEdit::singleline(&mut self.users_text).desired_width(330.0).hint_text("your-github-login")).changed() {
                            self.cfg.auth.allowed_github_users =
                                self.users_text.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
                            cfg_changed = true;
                        }
                        ui.end_row();
                        ui.label("Web search");
                        egui::ComboBox::from_id_salt("provider").selected_text(self.cfg.web.search_provider.clone()).show_ui(ui, |ui| {
                            for (v, l) in [("auto", "auto (a key if set, else DuckDuckGo)"), ("brave", "Brave"), ("tavily", "Tavily"), ("duckduckgo", "DuckDuckGo (no key)")] {
                                cfg_changed |= ui.selectable_value(&mut self.cfg.web.search_provider, v.to_string(), l).changed();
                            }
                        });
                        ui.end_row();
                        ui.label("Brave Search API key");
                        secrets_changed |= secret_field(ui, &mut self.secrets.brave, &mut self.show[3], "optional");
                        ui.end_row();
                        ui.label("Tavily API key");
                        secrets_changed |= secret_field(ui, &mut self.secrets.tavily, &mut self.show[4], "optional");
                        ui.end_row();
                    });
                    if self.cfg.auth.allowed_github_users.is_empty() {
                        ui.colored_label(ui.visuals().warn_fg_color, "Add your GitHub login under Allowed GitHub users, or nobody can sign in.");
                    }
                    if let Some(e) = &self.secrets_err {
                        ui.colored_label(Color32::from_rgb(220, 80, 70), format!("Not saved: {e}"));
                    }
                    ui.weak(format!("Secrets are kept in {} (only you can read it).", self.secrets_path.display()));
                });

                // ---------------- files & commands
                section(ui, "Files & commands", |ui| {
                    ui.label("Folders Claude's file tools may use (one per line; empty = everywhere):");
                    if ui.add(egui::TextEdit::multiline(&mut self.dirs_text).desired_rows(3).desired_width(f32::INFINITY).hint_text("~/projects")).changed() {
                        self.cfg.commander.allowed_directories = self.dirs_text.lines().map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
                        cfg_changed = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label("Blocked commands").on_hover_text("start_process refuses these programs. Separate with commas.");
                        if ui.add(egui::TextEdit::singleline(&mut self.blocked_text).desired_width(380.0)).changed() {
                            self.cfg.commander.blocked_commands = self.blocked_text.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
                            cfg_changed = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Shell for commands");
                        cfg_changed |= ui.add(egui::TextEdit::singleline(&mut self.cfg.commander.default_shell).desired_width(120.0)).changed();
                    });
                });

                // ---------------- this machine
                section(ui, "This machine", |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if !st.ts_state.is_empty() {
                            dot(ui, st.ts_state == "Running", &format!("Tailscale: {}", st.ts_state));
                        }
                        for (b, ok) in &st.tools {
                            dot(ui, *ok, b);
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Open config folder").clicked() {
                            if let Some(d) = self.cfg_path.parent() {
                                open_path(&d.to_string_lossy());
                            }
                        }
                        if ui.button("Copy local Claude config").on_hover_text("For Claude Desktop / Claude Code on this machine: runs Bifrost over stdio, no sign-in needed.").clicked() {
                            let snippet = serde_json::json!({"mcpServers": {"bifrost": {"command": self.exe.to_string_lossy(), "args": ["stdio"]}}});
                            ui.ctx().copy_text(serde_json::to_string_pretty(&snippet).unwrap_or_default());
                            self.note("Copied the mcpServers entry for a local Claude.", false);
                        }
                        if ui.button("Copy GitHub callback URL").on_hover_text("Paste it as the Authorization callback URL of your GitHub OAuth app.").clicked() {
                            if let Some(u) = self.connector_url(&st) {
                                let cb = u.trim_end_matches("/mcp").to_string() + &self.cfg.auth.github_callback_path;
                                ui.ctx().copy_text(cb);
                                self.note("Callback URL copied.", false);
                            } else {
                                self.note("The Tailscale address isn't known yet.", true);
                            }
                        }
                    });
                    ui.weak(format!("Config: {}", self.cfg_path.display()));
                });
            });
        });

        if cfg_changed {
            self.cfg_dirty = Some(Instant::now());
        }
        if secrets_changed {
            self.secrets_dirty = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_file_round_trip() {
        let dir = std::env::temp_dir().join(format!("bifrost-gui-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("s.env");
        std::fs::write(&p, "# header\nexport BIFROST_GITHUB_CLIENT_ID=\"old\"\nexport OTHER=\"keep me\"\n# export BRAVE_API_KEY=\"\"\n").unwrap();
        write_env_vars(&p, &[("BIFROST_GITHUB_CLIENT_ID", "new id"), ("BRAVE_API_KEY", "k1"), ("TAVILY_API_KEY", "")]).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text, "# header\nexport BIFROST_GITHUB_CLIENT_ID=\"new id\"\nexport OTHER=\"keep me\"\nexport BRAVE_API_KEY=\"k1\"\n");
        write_env_vars(&p, &[("BRAVE_API_KEY", "")]).unwrap();
        assert!(!std::fs::read_to_string(&p).unwrap().contains("BRAVE"));
        assert!(write_env_vars(&p, &[("BRAVE_API_KEY", "a\"b")]).is_err());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        let s = Secrets::from_pairs(&read_env_file(&p));
        assert_eq!(s.client_id, "new id");
        std::fs::write(dir.join("f.fish"), "set -gx DC_CLIENT_ID abc\nset -x DC_CLIENT_SECRET \"s e c\"\n").unwrap();
        let f = Secrets::from_pairs(&read_fish_secrets(&dir.join("f.fish")));
        assert_eq!((f.client_id.as_str(), f.client_secret.as_str()), ("abc", "s e c"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolutions() {
        assert_eq!(parse_resolution("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_resolution(" 1280 X 720 "), Some((1280, 720)));
        assert_eq!(parse_resolution("10x10"), None);
        assert_eq!(parse_resolution("abc"), None);
    }
}
