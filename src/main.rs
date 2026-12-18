//! bifrost: one MCP server for remote Claude access.
//!
//!   bifrost serve            HTTP MCP at /mcp behind GitHub OAuth, published with Tailscale Funnel
//!   bifrost stdio            the same tools over stdio (local clients, no auth)
//!   bifrost desktop on|off|status   the headless agent desktop
//!   bifrost init             write a starter config file
//!   bifrost tools            list the tools

mod catalog;
mod config;
mod eda;
mod gui;
mod history;
mod kicad;
mod oauth;
mod server;
mod tools;
mod vinput;
mod viewer;

use anyhow::{Context, Result};
use axum::{middleware, routing::get, routing::post, Router};
use clap::{Parser, Subcommand};
use config::{default_config_path, Config};
use parking_lot::RwLock;
use rmcp::{
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ServiceExt,
};
use server::Bifrost;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tools::desktop::DesktopState;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "bifrost", version, about = "All-in-one remote access MCP server for Claude")]
struct Cli {
    /// Config file (default ~/.config/bifrost/config.toml, or $BIFROST_CONFIG).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve MCP over HTTP with OAuth, and open the Tailscale Funnel.
    Serve {
        /// Override server.bind, e.g. 127.0.0.1:8000.
        #[arg(long)]
        bind: Option<String>,
        /// Do not touch Tailscale Funnel.
        #[arg(long)]
        no_funnel: bool,
        /// Serve without OAuth. Only allowed when nothing is published (implies --no-funnel).
        #[arg(long)]
        insecure_no_auth: bool,
        /// Start the agent desktop too (cloud cowork).
        #[arg(long)]
        desktop: bool,
    },
    /// Serve MCP over stdio (for a local client; no auth, no funnel).
    Stdio,
    /// Open the Bifrost control panel (a window on your desktop).
    Gui,
    /// Control the headless agent desktop.
    Desktop {
        /// on | off | status | view (watch and control it live in your browser)
        #[arg(value_parser = ["on", "off", "status", "view"])]
        action: String,
        /// view: local port (default: any free port).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// view: frames per second (1-30; default desktop.viewer_fps).
        #[arg(long)]
        fps: Option<u32>,
        /// view: JPEG quality (10-100).
        #[arg(long, default_value_t = 70)]
        quality: u8,
        /// view: scale the picture (e.g. 0.5 for half size).
        #[arg(long, default_value_t = 1.0)]
        scale: f32,
        /// view: print the address instead of opening a browser.
        #[arg(long)]
        no_open: bool,
        /// view: watch only; mouse and keyboard in the page don't reach the desktop.
        #[arg(long, conflicts_with = "interactive")]
        view_only: bool,
        /// view: let your mouse and keyboard control the desktop (default: desktop.viewer_interactive).
        #[arg(long)]
        interactive: bool,
    },
    /// Write a starter config file.
    Init {
        #[arg(long)]
        github_user: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// List the tools this server provides.
    Tools,
    /// (internal) virtual keyboard/pointer for the agent desktop.
    #[command(hide = true)]
    Vinput {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,rmcp=warn")))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let cli = Cli::parse();
    let cfg_path = cli.config.clone().unwrap_or_else(default_config_path);
    let cfg = Config::load(&cfg_path)?;

    match cli.cmd {
        Cmd::Init { github_user, force } => {
            if cfg_path.exists() && !force {
                anyhow::bail!("{} exists (use --force to overwrite)", cfg_path.display());
            }
            let mut c = Config::default();
            if let Some(u) = github_user {
                c.auth.allowed_github_users = vec![u];
            }
            c.save(&cfg_path)?;
            println!("Wrote {}", cfg_path.display());
            println!("Next: put your GitHub OAuth app's client id/secret in ~/.config/bifrost/mcp-secrets.env (see mcp-secrets.env in the repo) or the config, then: bifrost serve");
            Ok(())
        }
        Cmd::Vinput { args } => vinput::run(&args),
        // The window needs this (main) thread; keep the runtime usable around it.
        Cmd::Gui => tokio::task::block_in_place(|| gui::run(cfg_path)),
        Cmd::Tools => {
            let b = Bifrost::new(Arc::new(RwLock::new(cfg)), cfg_path, None);
            for t in b.tool_names() {
                println!("{t}");
            }
            Ok(())
        }
        Cmd::Desktop { action, port, fps, quality, scale, no_open, view_only, interactive } => {
            if action == "view" {
                return viewer::run(viewer::ViewOpts {
                    port,
                    fps: fps.unwrap_or(cfg.desktop.viewer_fps),
                    quality,
                    scale,
                    open: !no_open,
                    interactive: interactive || (!view_only && cfg.desktop.viewer_interactive),
                }).await;
            }
            let mut d = DesktopState::load();
            match action.as_str() {
                "on" => println!("{}", d.start(&cfg.desktop).await.map_err(anyhow::Error::msg)?),
                "off" => println!("{}", d.stop()),
                _ => {
                    if d.running() {
                        println!(
                            "running (PID {})\nWAYLAND_DISPLAY={}\nSWAYSOCK={}",
                            d.pid.unwrap_or(0),
                            d.wayland_display.unwrap_or_default(),
                            d.swaysock.unwrap_or_default()
                        );
                    } else {
                        println!("not running");
                    }
                }
            }
            Ok(())
        }
        Cmd::Stdio => {
            let b = Bifrost::new(Arc::new(RwLock::new(cfg)), cfg_path, None);
            let procs = b.procs.clone();
            let service = b.serve(rmcp::transport::stdio()).await.context("starting stdio server")?;
            service.waiting().await?;
            procs.terminate_all();
            Ok(())
        }
        Cmd::Serve { bind, no_funnel, insecure_no_auth, desktop } => {
            serve(cfg, cfg_path, bind, no_funnel || insecure_no_auth, insecure_no_auth, desktop).await
        }
    }
}

async fn serve(
    mut cfg: Config,
    cfg_path: PathBuf,
    bind: Option<String>,
    no_funnel: bool,
    no_auth: bool,
    desktop: bool,
) -> Result<()> {
    if let Some(b) = bind {
        cfg.server.bind = b;
    }
    let addr: std::net::SocketAddr = cfg.server.bind.parse().context("server.bind must be host:port")?;
    if no_auth && !addr.ip().is_loopback() {
        anyhow::bail!("--insecure-no-auth needs a loopback bind address");
    }
    let funnel = cfg.tunnel.funnel_on_start && !no_funnel;
    let bin = cfg.tunnel.tailscale_bin.clone();

    // Public URL: config, else this node's Tailscale name.
    let public_url = if !cfg.server.public_url.is_empty() {
        cfg.server.public_url.trim_end_matches('/').to_string()
    } else {
        match tools::tunnel::public_base(&bin, cfg.tunnel.https_port).await {
            Ok(u) => u,
            Err(e) if no_auth => {
                tracing::warn!("{e}");
                format!("http://{addr}")
            }
            Err(e) => anyhow::bail!("cannot work out the public URL ({e}); set server.public_url"),
        }
    };
    let public_host = url::Url::parse(&public_url)?.host_str().unwrap_or("").to_string();

    let oauth = if no_auth {
        tracing::warn!("OAuth is OFF: anyone who can reach {addr} controls this computer");
        None
    } else {
        Some(oauth::OAuth::new(cfg.auth.clone(), public_url.clone())?)
    };

    let start_desktop = desktop || cfg.desktop.autostart;
    let desktop_cfg = cfg.desktop.clone();
    let shared_cfg = Arc::new(RwLock::new(cfg));
    let base = Bifrost::new(shared_cfg.clone(), cfg_path, Some(addr.port()));
    if start_desktop && desktop_cfg.enabled {
        let mut d = base.desktop.lock().await;
        *d = DesktopState::load();
        match d.start(&desktop_cfg).await {
            Ok(m) => tracing::info!("{m}"),
            Err(e) => tracing::warn!("agent desktop: {e}"),
        }
    }

    let ct = CancellationToken::new();
    let mut http_cfg = StreamableHttpServerConfig::default();
    http_cfg.cancellation_token = ct.child_token();
    http_cfg.allowed_hosts = vec![
        public_host.clone(),
        "localhost".into(),
        "127.0.0.1".into(),
        format!("127.0.0.1:{}", addr.port()),
        format!("localhost:{}", addr.port()),
    ];
    let factory_base = base.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(factory_base.session()),
        Arc::new(LocalSessionManager::default()),
        http_cfg,
    );

    let mut app = Router::new().route("/healthz", get(|| async { "ok" }));
    let mcp_router = Router::new().nest_service("/mcp", mcp);
    if let Some(o) = &oauth {
        let mcp_router = mcp_router.layer(middleware::from_fn_with_state(o.clone(), oauth::require_bearer));
        let callback = o.cfg.github_callback_path.clone();
        let auth_routes = Router::new()
            .route("/.well-known/oauth-protected-resource", get(oauth::protected_resource))
            .route("/.well-known/oauth-protected-resource/mcp", get(oauth::protected_resource))
            .route("/.well-known/oauth-authorization-server", get(oauth::authorization_server))
            .route("/.well-known/openid-configuration", get(oauth::authorization_server))
            .route("/register", post(oauth::register))
            .route("/authorize", get(oauth::authorize))
            .route(&callback, get(oauth::github_callback))
            .route("/token", post(oauth::token))
            .with_state(o.clone());
        app = app.merge(auth_routes).merge(mcp_router);
    } else {
        app = app.merge(mcp_router);
    }

    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("binding {addr}"))?;
    if funnel {
        match tools::tunnel::start_funnel(&bin, shared_cfg.read().tunnel.https_port, addr.port()).await {
            Ok(_) => tracing::info!("Tailscale Funnel: {public_url} -> http://{addr}"),
            Err(e) => {
                tracing::error!("{e}");
                anyhow::bail!("could not open the Funnel (use --no-funnel to serve without it)");
            }
        }
    }
    eprintln!("Bifrost {} serving MCP at {public_url}/mcp (local http://{addr}/mcp)", env!("CARGO_PKG_VERSION"));
    if oauth.is_some() {
        eprintln!(
            "GitHub OAuth app callback URL must be: {public_url}{}",
            shared_cfg.read().auth.github_callback_path
        );
    }
    eprintln!("Add it in Claude: Settings > Connectors > Add custom connector > {public_url}/mcp");

    let shutdown_ct = ct.clone();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = async { if let Some(t) = term.as_mut() { t.recv().await; } else { std::future::pending::<()>().await } } => {},
        }
        shutdown_ct.cancel();
    });
    let res = server.await;
    eprintln!("Shutting down");
    base.procs.terminate_all();
    if funnel {
        let _ = tools::tunnel::stop_funnel(&bin, shared_cfg.read().tunnel.https_port).await;
        eprintln!("Funnel closed");
    }
    res.map_err(Into::into)
}
