//! Tailscale Funnel: publish the local MCP server at https://<node>.<tailnet>.ts.net.

use crate::server::{err, ok_text, Bifrost, ToolResult};
use rmcp::{handler::server::wrapper::Parameters, schemars, tool, tool_router};
use serde::Deserialize;
use tokio::process::Command;

pub async fn ts(bin: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("cannot run {bin}: {e} (is Tailscale installed?)"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() {
        let mut msg = format!("{bin} {} failed: {}{}", args.join(" "), stderr.trim(), stdout.trim());
        if stderr.contains("Access denied") || stderr.contains("permission") {
            msg.push_str("\nFix once with: sudo tailscale set --operator=$USER");
        }
        if stderr.contains("Funnel not available") || stderr.contains("funnel") && stderr.contains("not enabled") {
            msg.push_str("\nEnable Funnel for this node in the tailnet policy (nodeAttrs \"funnel\").");
        }
        return Err(msg);
    }
    Ok(if stdout.trim().is_empty() { stderr } else { stdout })
}

/// This node's MagicDNS name without the trailing dot, e.g. machine.tailnet-1234.ts.net.
pub async fn dns_name(bin: &str) -> Result<String, String> {
    let json = ts(bin, &["status", "--json"]).await?;
    let v: serde_json::Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    let state = v["BackendState"].as_str().unwrap_or("");
    if state != "Running" {
        return Err(format!("Tailscale is not running (state {state}). Run: tailscale up"));
    }
    v["Self"]["DNSName"]
        .as_str()
        .map(|s| s.trim_end_matches('.').to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Tailscale has no MagicDNS name for this node (enable MagicDNS + HTTPS)".into())
}

pub async fn public_base(bin: &str, https_port: u16) -> Result<String, String> {
    let name = dns_name(bin).await?;
    Ok(if https_port == 443 { format!("https://{name}") } else { format!("https://{name}:{https_port}") })
}

pub async fn start_funnel(bin: &str, https_port: u16, local_port: u16) -> Result<String, String> {
    let https = format!("--https={https_port}");
    let target = format!("http://127.0.0.1:{local_port}");
    match ts(bin, &["funnel", "--bg", "--yes", &https, &target]).await {
        Err(e) if e.contains("not defined") => ts(bin, &["funnel", "--bg", &https, &target]).await,
        other => other,
    }
}

pub async fn stop_funnel(bin: &str, https_port: u16) -> Result<String, String> {
    let https = format!("--https={https_port}");
    ts(bin, &["funnel", &https, "off"]).await
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FunnelStartArgs {
    /// Local port to publish (default: this server's own port).
    pub port: Option<u16>,
    /// Public HTTPS port: 443 (default), 8443 or 10000.
    pub https_port: Option<u16>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FunnelStopArgs {
    pub https_port: Option<u16>,
    /// Must be true to stop the funnel this very session is using.
    #[serde(default)]
    pub confirm_disconnect: bool,
}

#[tool_router(router = tunnel_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Tailscale status: this node's name, tailnet address, peers online.")]
    async fn tailscale_status(&self) -> ToolResult {
        let bin = self.cfg.read().tunnel.tailscale_bin.clone();
        ok_text(ts(&bin, &["status"]).await?)
    }

    #[tool(description = "Publish a local port on the internet over Tailscale Funnel (HTTPS, background). \
With no port, publishes this MCP server itself and returns the connector URL.")]
    async fn funnel_start(&self, Parameters(a): Parameters<FunnelStartArgs>) -> ToolResult {
        let (bin, default_https) = {
            let c = self.cfg.read();
            (c.tunnel.tailscale_bin.clone(), c.tunnel.https_port)
        };
        let https = a.https_port.unwrap_or(default_https);
        let port = match a.port.or(self.http_port) {
            Some(p) => p,
            None => return err("This server runs over stdio; pass the local port to publish."),
        };
        let out = start_funnel(&bin, https, port).await?;
        let base = public_base(&bin, https).await.unwrap_or_default();
        let mut msg = format!("Funnel on: {base} -> http://127.0.0.1:{port}\n{}", out.trim());
        if a.port.is_none() || a.port == self.http_port {
            msg.push_str(&format!("\nMCP connector URL: {base}/mcp"));
        }
        ok_text(msg)
    }

    #[tool(description = "Turn a Funnel off. Turning off the funnel this server is reached through disconnects \
the remote session: that needs confirm_disconnect=true.")]
    async fn funnel_stop(&self, Parameters(a): Parameters<FunnelStopArgs>) -> ToolResult {
        let (bin, default_https) = {
            let c = self.cfg.read();
            (c.tunnel.tailscale_bin.clone(), c.tunnel.https_port)
        };
        let https = a.https_port.unwrap_or(default_https);
        if self.http_port.is_some() && https == default_https && !a.confirm_disconnect {
            return err("This funnel carries this MCP session. Call again with confirm_disconnect=true to stop it anyway.");
        }
        ok_text(format!("Funnel on :{https} stopped. {}", stop_funnel(&bin, https).await?.trim()))
    }

    #[tool(description = "Show what Tailscale Serve / Funnel is publishing.")]
    async fn funnel_status(&self) -> ToolResult {
        let bin = self.cfg.read().tunnel.tailscale_bin.clone();
        let text = ts(&bin, &["funnel", "status"]).await?;
        let base = public_base(&bin, 443).await.unwrap_or_default();
        ok_text(format!("{}\nNode URL: {base}", text.trim()))
    }
}
