//! Configuration: `~/.config/bifrost/config.toml` (override with `--config` or `BIFROST_CONFIG`).
//!
//! Secrets (the GitHub OAuth client secret) may come from the environment instead
//! of the file: `BIFROST_GITHUB_CLIENT_ID`, `BIFROST_GITHUB_CLIENT_SECRET`.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub tunnel: TunnelConfig,
    pub commander: CommanderConfig,
    pub kicad: KicadConfig,
    pub desktop: DesktopConfig,
    pub web: WebConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    /// auto (Brave if a key is set, else Tavily if a key is set, else DuckDuckGo) | brave | tavily | duckduckgo
    pub search_provider: String,
    /// Brave Search API key (or env BRAVE_API_KEY).
    pub brave_api_key: String,
    /// Tavily API key (or env TAVILY_API_KEY).
    pub tavily_api_key: String,
    /// Largest page web_fetch / read_file(is_url) downloads, in bytes.
    pub max_download_bytes: usize,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self { search_provider: "auto".into(), brave_api_key: String::new(), tavily_api_key: String::new(), max_download_bytes: 20_000_000 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Local address the HTTP server binds to. Keep it on loopback: Funnel
    /// forwards to it, and nothing else should reach it unauthenticated.
    pub bind: String,
    /// Public base URL (e.g. https://host.tailnet.ts.net). Empty = ask Tailscale.
    pub public_url: String,
    /// "search" (default): tools/list shows only search_tools and call_tool.
    /// "all": every tool is listed.
    pub tool_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    pub github_client_id: String,
    pub github_client_secret: String,
    /// GitHub logins allowed to sign in. Must not be empty when auth is on.
    pub allowed_github_users: Vec<String>,
    /// Path GitHub redirects back to. It must be the Authorization callback URL of
    /// your GitHub OAuth app (or a sub-path of it): https://<host><this path>.
    pub github_callback_path: String,
    /// Hosts a dynamically registered client may use as its redirect URI.
    pub allowed_redirect_hosts: Vec<String>,
    pub access_token_ttl_secs: u64,
    pub refresh_token_ttl_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TunnelConfig {
    /// Start `tailscale funnel` automatically when `bifrost serve` starts.
    pub funnel_on_start: bool,
    /// Public HTTPS port Funnel listens on (443, 8443 or 10000).
    pub https_port: u16,
    /// Path to the tailscale CLI.
    pub tailscale_bin: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CommanderConfig {
    /// Directories file tools may touch. Empty = the whole filesystem.
    pub allowed_directories: Vec<String>,
    /// Command names start_process refuses (first word of each pipeline stage).
    pub blocked_commands: Vec<String>,
    /// Shell for start_process.
    pub default_shell: String,
    pub file_read_line_limit: usize,
    pub file_write_line_limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KicadConfig {
    pub kicad_cli: String,
    /// Checkout of KiCadRoutingTools (py_router/autoroute.py etc.).
    pub krt_home: String,
    pub python: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopConfig {
    /// Allow the headless agent desktop (SynapseOS) tools.
    pub enabled: bool,
    /// Start the desktop when `bifrost serve` starts (for cloud cowork sessions).
    pub autostart: bool,
    /// Sway config for the agent desktop; written with defaults when missing.
    pub sway_config: String,
    /// Folder shared between you and Claude (share/unshare symlink into it).
    pub workspace: String,
    pub resolution: String,
    /// Launch firefox/terminal/file manager into the desktop on start.
    pub start_apps: bool,
    /// `bifrost desktop view`: your mouse and keyboard control the desktop (false = watch only).
    pub viewer_interactive: bool,
    /// `bifrost desktop view`: frames per second (1-30).
    pub viewer_fps: u32,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { bind: "127.0.0.1:8000".into(), public_url: String::new(), tool_mode: "search".into() }
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            github_client_id: String::new(),
            github_client_secret: String::new(),
            allowed_github_users: vec![],
            github_callback_path: "/oauth/github/callback".into(),
            allowed_redirect_hosts: vec![
                "claude.ai".into(),
                "claude.com".into(),
                "localhost".into(),
                "127.0.0.1".into(),
            ],
            access_token_ttl_secs: 3600,
            refresh_token_ttl_secs: 30 * 24 * 3600,
        }
    }
}

impl Default for TunnelConfig {
    fn default() -> Self {
        Self { funnel_on_start: true, https_port: 443, tailscale_bin: "tailscale".into() }
    }
}

impl Default for CommanderConfig {
    fn default() -> Self {
        Self {
            allowed_directories: vec![],
            blocked_commands: ["mkfs", "format", "fdisk", "shutdown", "reboot", "halt", "poweroff", "init"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            default_shell: std::env::var("SHELL").ok().filter(|s| !s.ends_with("fish")).unwrap_or_else(|| "bash".into()),
            file_read_line_limit: 1000,
            file_write_line_limit: 50,
        }
    }
}

impl Default for KicadConfig {
    fn default() -> Self {
        Self {
            kicad_cli: "kicad-cli".into(),
            krt_home: home().join("KiCadRoutingTools").to_string_lossy().into(),
            python: "python3".into(),
        }
    }
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            autostart: false,
            sway_config: home().join(".config/sway/agent.conf").to_string_lossy().into(),
            workspace: home().join("agent-workspace").to_string_lossy().into(),
            resolution: "1920x1080".into(),
            start_apps: true,
            viewer_interactive: true,
            viewer_fps: 8,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: Default::default(),
            auth: Default::default(),
            tunnel: Default::default(),
            commander: Default::default(),
            kicad: Default::default(),
            desktop: Default::default(),
            web: Default::default(),
        }
    }
}

pub fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("BIFROST_CONFIG") {
        return PathBuf::from(p);
    }
    dirs::config_dir().unwrap_or_else(|| home().join(".config")).join("bifrost/config.toml")
}

pub fn state_dir() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(|| home().join(".local/state"))
        .join("bifrost")
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let mut cfg: Config = if path.exists() {
            let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
        } else {
            Config::default()
        };
        if let Ok(v) = std::env::var("BIFROST_GITHUB_CLIENT_ID") {
            cfg.auth.github_client_id = v;
        }
        if let Ok(v) = std::env::var("BIFROST_GITHUB_CLIENT_SECRET") {
            cfg.auth.github_client_secret = v;
        }
        if let Ok(v) = std::env::var("BIFROST_ALLOWED_GITHUB_USERS") {
            cfg.auth.allowed_github_users =
                v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        }
        if let Ok(v) = std::env::var("BRAVE_API_KEY") {
            cfg.web.brave_api_key = v;
        }
        if let Ok(v) = std::env::var("TAVILY_API_KEY") {
            cfg.web.tavily_api_key = v;
        }
        if let Ok(v) = std::env::var("BIFROST_PUBLIC_URL") {
            cfg.server.public_url = v;
        }
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut copy = self.clone();
        // Never write a secret that came from the environment back to disk.
        if std::env::var("BIFROST_GITHUB_CLIENT_SECRET").is_ok() {
            copy.auth.github_client_secret = String::new();
        }
        if std::env::var("BRAVE_API_KEY").is_ok() {
            copy.web.brave_api_key = String::new();
        }
        if std::env::var("TAVILY_API_KEY").is_ok() {
            copy.web.tavily_api_key = String::new();
        }
        let text = toml::to_string_pretty(&copy)?;
        std::fs::write(path, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

/// "1920x1080" -> (1920, 1080), within what a headless output can show.
pub fn parse_resolution(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.trim().split_once(['x', 'X', '×'])?;
    let (w, h): (u32, u32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    ((320..=7680).contains(&w) && (240..=4320).contains(&h)).then_some((w, h))
}

/// The secrets file: `export NAME="value"` lines (override with BIFROST_SECRETS).
pub fn secrets_path() -> PathBuf {
    if let Ok(p) = std::env::var("BIFROST_SECRETS") {
        return PathBuf::from(p);
    }
    dirs::config_dir().unwrap_or_else(|| home().join(".config")).join("bifrost/mcp-secrets.env")
}

/// Expand a leading `~`.
pub fn expand(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        home().join(rest)
    } else if p == "~" {
        home()
    } else {
        PathBuf::from(p)
    }
}
