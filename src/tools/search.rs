//! Background file / content search (ripgrep's walker) and config tools.

use crate::server::{err, ok_json, ok_text, Bifrost, ToolResult};
use parking_lot::Mutex;
use rmcp::{handler::server::wrapper::Parameters, schemars, tool, tool_router};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Search {
    pub id: String,
    pub root: String,
    pub pattern: String,
    pub kind: String,
    pub started: Instant,
    results: Mutex<Vec<String>>,
    done: AtomicBool,
    cancel: AtomicBool,
    error: Mutex<Option<String>>,
}

#[derive(Default)]
pub struct SearchTable {
    searches: Mutex<BTreeMap<String, Arc<Search>>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StartSearchArgs {
    /// Folder to search.
    pub path: String,
    /// What to find: part of a file name (files) or a regex / literal (content).
    pub pattern: String,
    /// "files" (default) or "content".
    pub search_type: Option<String>,
    /// Only files matching this glob, e.g. "*.rs" (content search).
    pub file_pattern: Option<String>,
    #[serde(default)]
    pub ignore_case: bool,
    /// Treat pattern as plain text instead of a regex.
    #[serde(default)]
    pub literal_search: bool,
    /// Lines of context around content matches.
    pub context_lines: Option<usize>,
    /// Stop after this many results (default 1000).
    pub max_results: Option<usize>,
    /// Include hidden and git-ignored files.
    #[serde(default)]
    pub include_hidden: bool,
    /// Wait this long for first results, ms (default 3000).
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MoreResultsArgs {
    pub session_id: String,
    /// Result index to start at (default 0). Negative = from the end.
    #[serde(default)]
    pub offset: i64,
    /// How many results (default 100).
    pub length: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionIdArg {
    pub session_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SetConfigArgs {
    /// Dotted key, e.g. "commander.allowed_directories", "commander.blocked_commands",
    /// "commander.default_shell", "desktop.autostart", "kicad.krt_home".
    pub key: String,
    /// New value as JSON (a string, number, boolean or array).
    pub value: serde_json::Value,
}

fn run_search(s: Arc<Search>, a: StartSearchArgs, root: std::path::PathBuf) {
    let max = a.max_results.unwrap_or(1000);
    let content = a.search_type.as_deref() == Some("content");
    let mut wb = ignore::WalkBuilder::new(&root);
    wb.hidden(!a.include_hidden).git_ignore(!a.include_hidden).ignore(!a.include_hidden);
    if let Some(glob) = &a.file_pattern {
        let mut ob = ignore::overrides::OverrideBuilder::new(&root);
        for g in glob.split(',') {
            if let Err(e) = ob.add(g.trim()) {
                *s.error.lock() = Some(e.to_string());
            }
        }
        if let Ok(o) = ob.build() {
            wb.overrides(o);
        }
    }
    let re = if content {
        let pat = if a.literal_search { regex::escape(&a.pattern) } else { a.pattern.clone() };
        match regex::RegexBuilder::new(&pat).case_insensitive(a.ignore_case).build() {
            Ok(r) => Some(r),
            Err(e) => {
                *s.error.lock() = Some(format!("bad regex: {e}"));
                s.done.store(true, Ordering::SeqCst);
                return;
            }
        }
    } else {
        None
    };
    let needle = if a.ignore_case { a.pattern.to_lowercase() } else { a.pattern.clone() };
    let ctx = a.context_lines.unwrap_or(0);
    let mut count = 0usize;
    'walk: for entry in wb.build().flatten() {
        if s.cancel.load(Ordering::Relaxed) {
            break;
        }
        let path = entry.path();
        if let Some(re) = &re {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Ok(bytes) = std::fs::read(path) else { continue };
            if bytes.len() > 50_000_000 || bytes.iter().take(8000).any(|&b| b == 0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if re.is_match(line) {
                    let mut r = format!("{}:{}: {}", path.display(), i + 1, truncate(line, 300));
                    if ctx > 0 {
                        let lo = i.saturating_sub(ctx);
                        let hi = (i + ctx + 1).min(lines.len());
                        r = format!("{}:{}:\n{}", path.display(), i + 1, lines[lo..hi].join("\n"));
                    }
                    s.results.lock().push(r);
                    count += 1;
                    if count >= max {
                        break 'walk;
                    }
                }
            }
        } else {
            let name = entry.file_name().to_string_lossy();
            let hay = if a.ignore_case { name.to_lowercase() } else { name.to_string() };
            let hit = if needle.contains('*') || needle.contains('?') {
                glob::Pattern::new(&needle).map(|p| p.matches(&hay)).unwrap_or(false)
            } else {
                hay.contains(&needle)
            };
            if hit && entry.depth() > 0 {
                let kind = if entry.file_type().is_some_and(|t| t.is_dir()) { "[DIR] " } else { "" };
                s.results.lock().push(format!("{kind}{}", path.display()));
                count += 1;
                if count >= max {
                    break;
                }
            }
        }
    }
    s.done.store(true, Ordering::SeqCst);
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { s.chars().take(n).collect::<String>() + "…" }
}

fn page(s: &Search, offset: i64, length: usize) -> String {
    let res = s.results.lock();
    let total = res.len();
    let start = if offset < 0 { total.saturating_sub((-offset) as usize) } else { (offset as usize).min(total) };
    let end = (start + length).min(total);
    let state = if s.done.load(Ordering::SeqCst) { "complete" } else { "still running" };
    let mut out = format!(
        "Search {} ({state}, {}s): results {}-{} of {total}\n",
        s.id,
        s.started.elapsed().as_secs(),
        if total == 0 { 0 } else { start + 1 },
        end
    );
    if let Some(e) = s.error.lock().as_ref() {
        out.push_str(&format!("warning: {e}\n"));
    }
    out.push_str(&res[start..end].join("\n"));
    if end < total || !s.done.load(Ordering::SeqCst) {
        out.push_str(&format!("\n(more: get_more_search_results session_id={} offset={end})", s.id));
    }
    out
}

#[tool_router(router = search_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Search for files by name (search_type=files, substring or glob) or for text inside files \
(search_type=content, regex). Runs in the background; returns the first results and a session_id for paging.")]
    async fn start_search(&self, Parameters(a): Parameters<StartSearchArgs>) -> ToolResult {
        let root = self.resolve_path(&a.path)?;
        let id = format!("search_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let s = Arc::new(Search {
            id: id.clone(),
            root: root.display().to_string(),
            pattern: a.pattern.clone(),
            kind: a.search_type.clone().unwrap_or_else(|| "files".into()),
            started: Instant::now(),
            results: Mutex::new(Vec::new()),
            done: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        self.searches.searches.lock().insert(id.clone(), s.clone());
        let wait = Duration::from_millis(a.timeout_ms.unwrap_or(3000));
        let s2 = s.clone();
        tokio::task::spawn_blocking(move || run_search(s2, a, root));
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline && !s.done.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        ok_text(page(&s, 0, 100))
    }

    #[tool(description = "Page through the results of a search started with start_search.")]
    async fn get_more_search_results(&self, Parameters(a): Parameters<MoreResultsArgs>) -> ToolResult {
        let s = self.searches.searches.lock().get(&a.session_id).cloned();
        let s = s.ok_or_else(|| format!("No search {}", a.session_id))?;
        ok_text(page(&s, a.offset, a.length.unwrap_or(100)))
    }

    #[tool(description = "Stop a running search (its results so far stay readable).")]
    async fn stop_search(&self, Parameters(a): Parameters<SessionIdArg>) -> ToolResult {
        let s = self.searches.searches.lock().get(&a.session_id).cloned();
        let s = s.ok_or_else(|| format!("No search {}", a.session_id))?;
        s.cancel.store(true, Ordering::SeqCst);
        ok_text(format!("Stopped {}", a.session_id))
    }

    #[tool(description = "List searches and their state.")]
    async fn list_searches(&self) -> ToolResult {
        let rows: Vec<_> = self
            .searches
            .searches
            .lock()
            .values()
            .map(|s| {
                serde_json::json!({
                    "session_id": s.id, "type": s.kind, "pattern": s.pattern, "path": s.root,
                    "results": s.results.lock().len(), "done": s.done.load(Ordering::SeqCst),
                })
            })
            .collect();
        ok_json(&rows)
    }
}

#[tool_router(router = config_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Show Bifrost's configuration (secrets redacted) and the tools it serves.")]
    async fn get_config(&self) -> ToolResult {
        let mut cfg = serde_json::to_value(&*self.cfg.read()).map_err(|e| e.to_string())?;
        for key in ["/auth/github_client_secret", "/web/brave_api_key", "/web/tavily_api_key"] {
            if let Some(s) = cfg.pointer_mut(key) {
                if s.as_str().is_some_and(|v| !v.is_empty()) {
                    *s = "<set>".into();
                }
            }
        }
        cfg["config_file"] = self.cfg_path.display().to_string().into();
        cfg["tools"] = self.tool_names().into();
        cfg["version"] = env!("CARGO_PKG_VERSION").into();
        ok_json(&cfg)
    }

    #[tool(description = "Change one configuration value and save it to the config file. Auth and server \
settings cannot be changed from a session.")]
    async fn set_config_value(&self, Parameters(a): Parameters<SetConfigArgs>) -> ToolResult {
        let parts: Vec<&str> = a.key.split('.').collect();
        if parts.len() != 2 {
            return err("key must look like section.field, e.g. commander.allowed_directories");
        }
        if matches!(parts[0], "auth" | "server") || parts[1].ends_with("api_key") {
            return err("auth.*, server.* and API keys can only be changed in the config file, not by a session");
        }
        let mut cfg = serde_json::to_value(&*self.cfg.read()).map_err(|e| e.to_string())?;
        let section = cfg.get_mut(parts[0]).ok_or_else(|| format!("unknown section {}", parts[0]))?;
        if section.get(parts[1]).is_none() {
            return err(format!("unknown key {}", a.key));
        }
        section[parts[1]] = a.value.clone();
        let new: crate::config::Config =
            serde_json::from_value(cfg).map_err(|e| format!("invalid value for {}: {e}", a.key))?;
        new.save(&self.cfg_path).map_err(|e| e.to_string())?;
        *self.cfg.write() = new;
        ok_text(format!("Set {} = {}", a.key, a.value))
    }
}
