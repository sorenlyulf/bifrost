//! Tool-call history and usage stats (Desktop Commander's get_recent_tool_calls
//! and get_usage_stats). Kept in memory and appended to
//! ~/.local/state/bifrost/tool-history.jsonl (last 1000 calls).

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

const KEEP: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub time: String,
    pub tool: String,
    pub arguments: Value,
    pub ok: bool,
    pub ms: u64,
    pub output: String,
}

fn path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/state"));
    base.join("bifrost/tool-history.jsonl")
}

fn store() -> &'static Mutex<VecDeque<Entry>> {
    static S: OnceLock<Mutex<VecDeque<Entry>>> = OnceLock::new();
    S.get_or_init(|| {
        let mut q = VecDeque::new();
        if let Ok(text) = std::fs::read_to_string(path()) {
            for line in text.lines() {
                if let Ok(e) = serde_json::from_str::<Entry>(line) {
                    q.push_back(e);
                }
            }
            while q.len() > KEEP {
                q.pop_front();
            }
        }
        Mutex::new(q)
    })
}

fn redact(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| {
                    let kl = k.to_lowercase();
                    if kl.contains("secret") || kl.contains("token") || kl.contains("password") || kl.contains("api_key") {
                        (k.clone(), Value::String("<redacted>".into()))
                    } else {
                        (k.clone(), redact(x))
                    }
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        Value::String(s) if s.len() > 2000 => Value::String(format!("{}… ({} chars)", &s[..s.floor_char_boundary(2000)], s.len())),
        other => other.clone(),
    }
}

pub fn record(tool: &str, args: &Value, ok: bool, ms: u64, output: &str) {
    if tool.starts_with("get_recent_tool_calls") || tool == "get_usage_stats" {
        return;
    }
    let out = if output.len() > 4096 { format!("{}…", &output[..output.floor_char_boundary(4096)]) } else { output.to_string() };
    let e = Entry { time: chrono::Local::now().to_rfc3339(), tool: tool.into(), arguments: redact(args), ok, ms, output: out };
    let line = serde_json::to_string(&e).unwrap_or_default();
    let rewrite = {
        let mut q = store().lock();
        q.push_back(e);
        if q.len() > KEEP + 200 {
            while q.len() > KEEP {
                q.pop_front();
            }
            Some(q.iter().map(|e| serde_json::to_string(e).unwrap_or_default()).collect::<Vec<_>>().join("\n") + "\n")
        } else {
            None
        }
    };
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match rewrite {
        Some(all) => {
            let _ = std::fs::write(&p, all);
        }
        None => {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

pub fn recent(max: usize, since: Option<&str>, tool: Option<&str>) -> Vec<Entry> {
    let since = since.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
    let q = store().lock();
    let mut v: Vec<Entry> = q
        .iter()
        .rev()
        .filter(|e| tool.is_none_or(|t| e.tool == t))
        .filter(|e| since.is_none_or(|s| chrono::DateTime::parse_from_rfc3339(&e.time).is_ok_and(|t| t >= s)))
        .take(max)
        .cloned()
        .collect();
    v.reverse();
    v
}

pub fn stats() -> Value {
    use std::collections::BTreeMap;
    let q = store().lock();
    let mut per: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    for e in q.iter() {
        let s = per.entry(e.tool.clone()).or_default();
        s.0 += 1;
        if !e.ok {
            s.1 += 1;
        }
        s.2 += e.ms;
    }
    let total = q.len() as u64;
    let failed = q.iter().filter(|e| !e.ok).count() as u64;
    let mut tools: Vec<_> = per.into_iter().collect();
    tools.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    serde_json::json!({
        "total_calls": total,
        "successful": total - failed,
        "failed": failed,
        "first_call": q.front().map(|e| e.time.clone()),
        "last_call": q.back().map(|e| e.time.clone()),
        "history_file": path(),
        "by_tool": tools.into_iter().map(|(t, (n, f, ms))| serde_json::json!({
            "tool": t, "calls": n, "failed": f, "avg_ms": if n > 0 { ms / n } else { 0 }
        })).collect::<Vec<_>>(),
    })
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RecentArgs {
    /// Most calls to return (default 50, max 1000).
    #[serde(alias = "maxResults")]
    pub max_results: Option<usize>,
    /// Only calls at or after this time (RFC 3339, e.g. 2026-12-17T10:00:00Z).
    pub since: Option<String>,
    /// Only this tool.
    #[serde(alias = "toolName")]
    pub tool_name: Option<String>,
}

use crate::server::{ok_json, Bifrost, ToolResult};
use rmcp::{handler::server::wrapper::Parameters, schemars, tool, tool_router};

#[tool_router(router = history_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Recent tool calls with their arguments, outcome, time taken and (truncated) output. Survives restarts \
(last 1000 calls). Use it to pick up context after a dropped connection.")]
    async fn get_recent_tool_calls(&self, Parameters(a): Parameters<RecentArgs>) -> ToolResult {
        let v = recent(a.max_results.unwrap_or(50).clamp(1, 1000), a.since.as_deref(), a.tool_name.as_deref());
        ok_json(&serde_json::json!({"count": v.len(), "calls": v}))
    }

    #[tool(description = "Usage statistics: calls per tool, failures and average time.")]
    async fn get_usage_stats(&self) -> ToolResult {
        ok_json(&stats())
    }
}
