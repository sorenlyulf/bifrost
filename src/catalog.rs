//! Tool catalogue front end. In `search` mode (the default) tools/list shows
//! only `search_tools` and `call_tool`: the client finds what it needs by
//! search and calls it through `call_tool`, so its context holds two small
//! definitions instead of every schema. Real tool names still work when called
//! directly. `server.tool_mode = "all"` lists every tool as usual.

use crate::server::Bifrost;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, JsonObject, Tool};
use serde_json::{json, Value};
use std::sync::Arc;

pub const SEARCH: &str = "search_tools";
pub const CALL: &str = "call_tool";

fn schema(v: Value) -> Arc<JsonObject> {
    Arc::new(v.as_object().cloned().unwrap_or_default())
}

pub fn front_tools(count: usize) -> Vec<Tool> {
    vec![
        Tool::new(
            SEARCH,
            format!(
                "Find tools on this server ({count} in all: files & shell, processes, search, Tailscale Funnel, KiCad design \
(schematic, board, routing, checks, fab packs, LCSC parts), and an invisible agent desktop). Give a few words about the task, \
e.g. 'edit file', 'run command', 'place parts schematic', 'route board', 'screenshot desktop'; you get the best matches with \
their full input schemas. An empty query lists every tool name with a one-line summary. Then run one with call_tool."
            ),
            schema(json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "What you want to do, in a few words. Empty: list all tools."},
                    "limit": {"type": "integer", "description": "Max tools with schemas (default 6, max 20)."}
                }
            })),
        ),
        Tool::new(
            CALL,
            "Run a tool found with search_tools: name = its exact name, arguments = an object matching its input schema.",
            schema(json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Exact tool name from search_tools."},
                    "arguments": {"type": "object", "description": "The tool's arguments.", "additionalProperties": true}
                },
                "required": ["name"]
            })),
        ),
    ]
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1)
        .map(|w| w.trim_end_matches('s').to_string())
        .filter(|w| !w.is_empty())
        .collect()
}

/// A few task words that tool texts phrase differently.
fn synonyms(w: &str) -> &'static [&'static str] {
    match w {
        "pcb" | "board" => &["pcb", "board"],
        "schematic" | "sch" => &["sch", "schematic"],
        "shell" | "command" | "terminal" | "run" | "exec" | "bash" => &["start", "process", "command", "shell"],
        "edit" | "modify" | "change" | "replace" | "patch" => &["edit", "block"],
        "place" | "wire" | "connect" | "symbol" | "net" => &["place", "sch", "apply"],
        "text" | "content" | "contain" => &["start", "search"],
        "dir" | "folder" | "directory" | "ls" => &["directory", "folder"],
        "grep" | "rg" | "ripgrep" => &["start", "search"],
        "find" | "search" => &["search", "find"],
        "web" | "internet" | "google" | "online" | "duckduckgo" | "brave" => &["web", "search"],
        "url" | "http" | "https" | "scrape" | "download" => &["fetch", "url"],
        "page" | "website" | "site" => &["web", "fetch"],
        "github" | "gh" | "repo" | "repository" => &["github"],
        "issue" | "bug" | "ticket" => &["github", "issue"],
        "pr" | "pull" | "review" => &["github", "pull"],
        "open" | "merge" | "comment" | "post" => &["write"],
        "commit" | "history" | "log" => &["commit", "recent", "github"],
        "pdf" => &["pdf", "read", "file"],
        "excel" | "xlsx" | "spreadsheet" | "sheet" | "csv" | "word" | "docx" | "document" => &["file", "excel", "docx"],
        "usage" | "stats" | "statistics" | "recent" | "calls" => &["usage", "stats", "recent", "tool", "call"],
        "tunnel" | "public" | "funnel" => &["funnel", "tailscale", "tunnel"],
        "screen" | "screenshot" | "gui" | "click" => &["desktop", "screenshot", "click"],
        "part" | "component" | "lcsc" | "jlc" | "bom" => &["part", "lcsc", "component"],
        "gerber" | "fab" | "order" | "manufacture" => &["fab", "gerber", "export"],
        "check" | "drc" | "erc" | "verify" => &["verify", "drc", "erc", "check"],
        _ => &[],
    }
}

fn score(t: &Tool, q: &[String], raw: &[String]) -> i32 {
    let name = t.name.to_lowercase();
    let name_w = words(&name.replace('_', " "));
    let desc = t.description.as_deref().unwrap_or("").to_lowercase();
    let mut sc = 0;
    let mut hit_tokens: std::collections::HashSet<&str> = Default::default();
    for w in q {
        let mut best = 0;
        let mut alts: Vec<&str> = vec![w.as_str()];
        alts.extend(synonyms(w).iter().map(|a| a.trim_end_matches('s')));
        for (k, alt) in alts.iter().enumerate() {
            let weight = if k == 0 { 2 } else { 2 };
            if let Some(n) = name_w.iter().find(|n| n == alt) {
                hit_tokens.insert(n.as_str());
                best = best.max(6 * weight);
            } else if name.contains(alt) {
                best = best.max(4 * weight);
            } else if desc.contains(alt) {
                best = best.max(2 * weight);
            }
        }
        sc += best;
        // the word itself in the description, even when a synonym matched the name
        if desc.contains(w.as_str()) {
            sc += 1;
        }
    }
    // a tool whose name is covered by several of the words fits better
    sc += 5 * hit_tokens.len() as i32;
    // exact (untrimmed) word in the name: "issues" prefers github_issues over github_issue
    let raw_name: Vec<&str> = name.split('_').collect();
    sc += 3 * raw.iter().filter(|w| raw_name.contains(&w.as_str())).count() as i32;
    if q.len() > 1 && q.iter().all(|w| name.contains(w.as_str())) {
        sc += 10;
    }
    sc
}

fn first_sentence(d: &str) -> String {
    let line = d.lines().next().unwrap_or("");
    let end = line.find(". ").map(|i| i + 1).unwrap_or(line.len());
    line[..end].chars().take(160).collect()
}

impl Bifrost {
    pub fn tool_mode_search(&self) -> bool {
        self.cfg.read().server.tool_mode != "all"
    }

    pub fn search_tools(&self, query: &str, limit: usize) -> CallToolResult {
        let all = self.all_tools();
        let q = words(query);
        if q.is_empty() {
            let list: Vec<String> = all
                .iter()
                .map(|t| format!("{} — {}", t.name, first_sentence(t.description.as_deref().unwrap_or(""))))
                .collect();
            return CallToolResult::success(vec![ContentBlock::text(format!(
                "{} tools. search_tools with a query returns their input schemas.\n{}",
                all.len(),
                list.join("\n")
            ))]);
        }
        // an exact name wins outright
        if let Some(t) = all.iter().find(|t| t.name == query.trim()) {
            return CallToolResult::success(vec![ContentBlock::text(serde_json::to_string_pretty(&describe(t)).unwrap())]);
        }
        let raw: Vec<String> = query.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 1).map(String::from).collect();
        let mut ranked: Vec<(i32, &Tool)> = all.iter().map(|t| (score(t, &q, &raw), t)).filter(|(s, _)| *s > 0).collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.name.cmp(&b.1.name)));
        let limit = limit.clamp(1, 20);
        let shown: Vec<Value> = ranked.iter().take(limit).map(|(_, t)| describe(t)).collect();
        let more: Vec<&str> = ranked.iter().skip(limit).take(10).map(|(_, t)| t.name.as_ref()).collect();
        let out = if shown.is_empty() {
            json!({"matches": [], "hint": "no tool matched; search_tools with an empty query lists them all"})
        } else {
            json!({"matches": shown, "also_matching": more, "next": "call_tool(name, arguments)"})
        };
        CallToolResult::success(vec![ContentBlock::text(serde_json::to_string_pretty(&out).unwrap())])
    }

    /// Unwrap a call_tool request into the real tool's request.
    pub fn unwrap_call(&self, request: &CallToolRequestParams) -> Result<CallToolRequestParams, String> {
        let args = request.arguments.clone().unwrap_or_default();
        let name = args.get("name").and_then(|n| n.as_str()).ok_or("call_tool needs name (find it with search_tools)")?.to_string();
        if name == SEARCH || name == CALL {
            return Err(format!("call {name} directly, not through call_tool"));
        }
        if self.tool_def(&name).is_none() {
            return Err(format!("no tool named '{name}'; search_tools(query) finds the right one"));
        }
        let inner = match args.get("arguments") {
            None | Some(Value::Null) => JsonObject::new(),
            Some(Value::Object(o)) => o.clone(),
            // some clients send the arguments as a JSON string
            Some(Value::String(s)) => serde_json::from_str::<JsonObject>(s).map_err(|e| format!("arguments is not a JSON object: {e}"))?,
            Some(_) => return Err("arguments must be an object".into()),
        };
        Ok(CallToolRequestParams::new(name).with_arguments(inner))
    }
}

fn describe(t: &Tool) -> Value {
    json!({"name": t.name, "description": t.description, "input_schema": t.input_schema})
}
