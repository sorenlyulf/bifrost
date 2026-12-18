//! The MCP server: one `Bifrost` handler whose tool router is the sum of every
//! tool group (files, processes, search, tunnel, KiCad, desktop).

use crate::config::{expand, Config};
use crate::tools::{desktop::DesktopState, process::ProcessTable, search::SearchTable};
use parking_lot::RwLock;
use rmcp::{
    handler::server::router::tool::ToolRouter,
    model::{CallToolResult, ContentBlock},
    tool_handler, ServerHandler,
};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub type ToolResult = Result<CallToolResult, String>;

pub fn ok_text(s: impl Into<String>) -> ToolResult {
    Ok(CallToolResult::success(vec![ContentBlock::text(s)]))
}

pub fn ok_json(v: &impl serde::Serialize) -> ToolResult {
    ok_text(serde_json::to_string_pretty(v).map_err(|e| e.to_string())?)
}

pub fn err<T>(e: impl std::fmt::Display) -> Result<T, String> {
    Err(e.to_string())
}

#[derive(Clone)]
pub struct Bifrost {
    pub cfg: Arc<RwLock<Config>>,
    pub cfg_path: Arc<PathBuf>,
    pub procs: Arc<ProcessTable>,
    pub searches: Arc<SearchTable>,
    pub desktop: Arc<tokio::sync::Mutex<DesktopState>>,
    /// Port the local HTTP server listens on (for funnel_start), if serving HTTP.
    pub http_port: Option<u16>,
    tool_router: ToolRouter<Bifrost>,
}

impl Bifrost {
    pub fn new(cfg: Arc<RwLock<Config>>, cfg_path: PathBuf, http_port: Option<u16>) -> Self {
        Self::with_shared(
            cfg,
            Arc::new(cfg_path),
            Arc::new(ProcessTable::default()),
            Arc::new(SearchTable::default()),
            Arc::new(tokio::sync::Mutex::new(DesktopState::default())),
            http_port,
        )
    }

    /// A handler for another MCP session sharing this one's state.
    pub fn session(&self) -> Self {
        Self::with_shared(
            self.cfg.clone(),
            self.cfg_path.clone(),
            self.procs.clone(),
            self.searches.clone(),
            self.desktop.clone(),
            self.http_port,
        )
    }

    fn with_shared(
        cfg: Arc<RwLock<Config>>,
        cfg_path: Arc<PathBuf>,
        procs: Arc<ProcessTable>,
        searches: Arc<SearchTable>,
        desktop: Arc<tokio::sync::Mutex<DesktopState>>,
        http_port: Option<u16>,
    ) -> Self {
        let tool_router = Self::fs_router()
            + Self::process_router()
            + Self::search_router()
            + Self::config_router()
            + Self::tunnel_router()
            + Self::kicad_router()
            + Self::desktop_router()
            + Self::eda_router()
            + Self::office_router()
            + Self::web_router()
            + Self::github_router()
            + Self::history_router();
        Self { cfg, cfg_path, procs, searches, desktop, http_port, tool_router }
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.tool_router.list_all().into_iter().map(|t| t.name.to_string()).collect()
    }

    pub fn all_tools(&self) -> Vec<rmcp::model::Tool> {
        self.tool_router.list_all()
    }

    pub fn tool_def(&self, name: &str) -> Option<rmcp::model::Tool> {
        self.tool_router.get(name).cloned()
    }

    /// Resolve a user-supplied path and check it against allowed_directories.
    pub fn resolve_path(&self, p: &str) -> Result<PathBuf, String> {
        let raw = expand(p.trim());
        let abs = if raw.is_absolute() {
            raw
        } else {
            std::env::current_dir().map_err(|e| e.to_string())?.join(raw)
        };
        let norm = normalize(&abs);
        // Resolve symlinks for the longest existing prefix so a link cannot escape.
        let real = canonical_prefix(&norm);
        let allowed = self.cfg.read().commander.allowed_directories.clone();
        if allowed.is_empty() || allowed.iter().any(|a| a == "/") {
            return Ok(norm);
        }
        for a in &allowed {
            let a = canonical_prefix(&normalize(&expand(a)));
            if real.starts_with(&a) {
                return Ok(norm);
            }
        }
        Err(format!(
            "Path {} is outside allowed_directories ({}). Change it with set_config_value.",
            norm.display(),
            allowed.join(", ")
        ))
    }
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonical_prefix(p: &Path) -> PathBuf {
    let mut existing = p.to_path_buf();
    let mut tail = Vec::new();
    while !existing.exists() {
        match (existing.file_name().map(|s| s.to_owned()), existing.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                existing = parent.to_path_buf();
            }
            _ => break,
        }
    }
    let mut base = std::fs::canonicalize(&existing).unwrap_or(existing);
    for t in tail.into_iter().rev() {
        base.push(t);
    }
    base
}


#[tool_handler(name = "bifrost", instructions = "Bifrost: remote access to this computer for Claude.\n\
Tools are behind search: search_tools(query) finds them (with their input schemas) and call_tool(name, arguments) runs one. \
An empty search_tools query lists every tool.\n\
- Files & shell (Desktop Commander style): read/write/edit files, directories, searches, and processes you start and poll.\n\
- Tailscale: status and the Funnel this server is reached through (stopping it from a remote session disconnects that session).\n\
- KiCad design: project_create / project_open, sch_apply (place parts by lib_id, LCSC number or spec like '10k 0402'; connect pins \
to nets by name), board_build (sync, outline, placement, routing, GND pour, ERC + DRC), fab_export (JLCPCB pack), parts_search, \
verify, checkpoint; plus kicad_* tools for existing boards and the KiCadRoutingTools pipeline.\n\
- Agent desktop: a headless sway session invisible to the user, with screenshots, clicks, typing and app launching.", router = self.tool_router)]
impl ServerHandler for Bifrost {
    async fn list_tools(
        &self,
        request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, rmcp::ErrorData> {
        rmcp::handler::server::common::reject_cursor(request.as_ref())?;
        let tools = if self.tool_mode_search() {
            crate::catalog::front_tools(self.tool_router.list_all().len())
        } else {
            self.tool_router.list_all()
        };
        Ok(rmcp::model::ListToolsResult {
            result_type: Some(rmcp::model::ResultType::COMPLETE),
            tools,
            meta: None,
            next_cursor: None,
            ttl_ms: None,
            cache_scope: None,
        })
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        if name == crate::catalog::SEARCH || name == crate::catalog::CALL {
            return crate::catalog::front_tools(0).into_iter().find(|t| t.name == name);
        }
        self.tool_router.get(name).cloned()
    }

    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        let request = match request.name.as_ref() {
            crate::catalog::SEARCH => {
                let args = request.arguments.clone().unwrap_or_default();
                let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(6) as usize;
                return Ok(self.search_tools(q, limit).into());
            }
            crate::catalog::CALL => match self.unwrap_call(&request) {
                Ok(inner) => inner,
                Err(e) => return Ok(CallToolResult::error(vec![ContentBlock::text(e)]).into()),
            },
            _ => request,
        };
        let name = request.name.to_string();
        let args = serde_json::Value::Object(request.arguments.clone().unwrap_or_default());
        let started = std::time::Instant::now();
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let res = self.tool_router.call(tcc).await;
        let ms = started.elapsed().as_millis() as u64;
        match &res {
            Ok(r) => {
                let v = match r {
                    rmcp::model::CallToolResponse::Complete(c) => serde_json::to_value(c).unwrap_or_default(),
                    _ => serde_json::json!({"content": [{"type": "text", "text": "(deferred result)"}]}),
                };
                let ok = v.get("isError").and_then(|x| x.as_bool()) != Some(true);
                let text: String = v["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| c.get("text").and_then(|t| t.as_str()).map(String::from).unwrap_or_else(|| format!("[{}]", c["type"].as_str().unwrap_or("content"))))
                    .collect::<Vec<_>>()
                    .join("\n");
                crate::history::record(&name, &args, ok, ms, &text);
            }
            Err(e) => crate::history::record(&name, &args, false, ms, &e.message),
        }
        res
    }
}
