//! GitHub through the logged-in `gh` CLI on this machine: search, files,
//! issues, pull requests, commits, and a raw REST/GraphQL passthrough.
//! Anything that writes to GitHub is outward-facing: Claude must confirm with
//! the user before calling those tools.

use crate::server::{err, ok_json, ok_text, Bifrost, ToolResult};
use rmcp::{handler::server::wrapper::Parameters, schemars, tool, tool_router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::process::Command;

async fn gh(args: &[String], stdin: Option<String>) -> Result<String, String> {
    let mut cmd = Command::new("gh");
    cmd.args(args).env("GH_PROMPT_DISABLED", "1").env("NO_COLOR", "1");
    if stdin.is_some() {
        cmd.stdin(std::process::Stdio::piped());
    }
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("cannot run gh ({e}); install GitHub CLI and run `gh auth login`"))?;
    if let Some(body) = stdin {
        use tokio::io::AsyncWriteExt;
        if let Some(mut si) = child.stdin.take() {
            si.write_all(body.as_bytes()).await.map_err(|e| e.to_string())?;
        }
    }
    let out = tokio::time::timeout(std::time::Duration::from_secs(90), child.wait_with_output())
        .await
        .map_err(|_| "gh timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let so = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        let se = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("gh {}: {}{}", args.first().map(String::as_str).unwrap_or(""), se, if so.trim().is_empty() { String::new() } else { format!("\n{}", so.trim()) }));
    }
    Ok(so)
}

async fn api(path: &str, extra: &[&str]) -> Result<Value, String> {
    let mut args = vec!["api".to_string(), path.to_string(), "-H".into(), "Accept: application/vnd.github+json".into()];
    args.extend(extra.iter().map(|s| s.to_string()));
    let out = gh(&args, None).await?;
    if out.trim().is_empty() {
        return Ok(Value::Null);
    }
    // --paginate concatenates arrays as separate JSON documents: merge them
    let mut merged: Vec<Value> = vec![];
    let mut single: Option<Value> = None;
    for v in serde_json::Deserializer::from_str(&out).into_iter::<Value>() {
        match v.map_err(|e| format!("gh returned non-JSON: {e}"))? {
            Value::Array(a) => merged.extend(a),
            other => single = Some(other),
        }
    }
    Ok(single.unwrap_or(Value::Array(merged)))
}

fn repo_ok(r: &str) -> Result<(), String> {
    let ok = r.split('/').count() == 2 && r.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c)) && !r.contains("..");
    if ok { Ok(()) } else { Err(format!("repo must look like owner/name, got '{r}'")) }
}

fn trim_user(u: &Value) -> Value {
    u.get("login").cloned().unwrap_or(Value::Null)
}

fn issue_brief(i: &Value) -> Value {
    json!({
        "number": i["number"], "title": i["title"], "state": i["state"], "author": trim_user(&i["user"]),
        "labels": i["labels"].as_array().map(|l| l.iter().map(|x| x["name"].clone()).collect::<Vec<_>>()),
        "comments": i["comments"], "created": i["created_at"], "updated": i["updated_at"], "url": i["html_url"],
        "is_pr": i.get("pull_request").is_some(), "draft": i.get("draft"),
    })
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GhApiArgs {
    /// REST path like "repos/{owner}/{repo}/releases" or "graphql".
    pub endpoint: String,
    /// GET (default), POST, PATCH, PUT, DELETE. Anything but GET changes GitHub: confirm with the user first.
    pub method: Option<String>,
    /// Request body (JSON object) for POST/PATCH/PUT, or GraphQL {"query": ..., "variables": ...}.
    pub body: Option<Value>,
    /// Follow pagination and merge pages (GET lists).
    #[serde(default)]
    pub paginate: bool,
    /// jq filter applied by gh to the response, e.g. ".[].name".
    pub jq: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GhSearchArgs {
    /// repos | code | issues | prs | commits | users
    pub kind: String,
    /// GitHub search syntax, e.g. "language:rust stars:>100 mcp" or "repo:owner/name is:open bug".
    pub query: String,
    /// Results (default 10, max 100).
    pub limit: Option<u32>,
    /// Sort field (stars, forks, updated, created, comments, ...).
    pub sort: Option<String>,
    /// asc | desc
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GhFileArgs {
    /// owner/name
    pub repo: String,
    /// File or directory path ("" for the root).
    #[serde(default)]
    pub path: String,
    /// Branch, tag or commit (default: the repo's default branch).
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GhListArgs {
    /// owner/name
    pub repo: String,
    /// open (default) | closed | all
    pub state: Option<String>,
    /// Comma-separated labels (issues only).
    pub labels: Option<String>,
    /// Results (default 20, max 100).
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GhNumberArgs {
    /// owner/name
    pub repo: String,
    pub number: u64,
    /// Pull requests: include the diff (truncated to 60000 characters).
    #[serde(default)]
    pub diff: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GhCommitsArgs {
    /// owner/name
    pub repo: String,
    /// Branch, tag or SHA (default branch if omitted). With `sha` set to one commit and limit 1, shows that commit's files.
    pub sha: Option<String>,
    /// Only commits touching this path.
    pub path: Option<String>,
    /// Results (default 20, max 100).
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GhWriteArgs {
    /// issue_create | comment | issue_update | pr_create | pr_merge. These change GitHub: confirm with the user first.
    pub action: String,
    /// owner/name
    pub repo: String,
    /// Issue or PR number (comment, issue_update, pr_merge).
    pub number: Option<u64>,
    pub title: Option<String>,
    /// Issue/PR body or comment text (markdown).
    pub body: Option<String>,
    /// issue_update: open | closed
    pub state: Option<String>,
    pub labels: Option<Vec<String>>,
    pub assignees: Option<Vec<String>>,
    /// pr_create: branch with the changes.
    pub head: Option<String>,
    /// pr_create: branch to merge into (default: repo default branch).
    pub base: Option<String>,
    /// pr_create: open as draft.
    #[serde(default)]
    pub draft: bool,
    /// pr_merge: merge | squash | rebase (default merge)
    pub merge_method: Option<String>,
}

#[tool_router(router = github_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Who the GitHub CLI (gh) on this machine is logged in as, and its API rate limit.")]
    async fn github_whoami(&self) -> ToolResult {
        let me = api("user", &[]).await?;
        let rate = api("rate_limit", &[]).await.ok();
        ok_json(&json!({"login": me["login"], "name": me["name"], "public_repos": me["public_repos"],
            "rate_remaining": rate.as_ref().map(|r| r["rate"]["remaining"].clone())}))
    }

    #[tool(description = "Search GitHub: kind = repos | code | issues | prs | commits | users, with GitHub search syntax \
(e.g. \"repo:owner/name is:open label:bug\", \"language:rust mcp server\", \"filename:Cargo.toml rmcp\").")]
    async fn github_search(&self, Parameters(a): Parameters<GhSearchArgs>) -> ToolResult {
        let n = a.limit.unwrap_or(10).clamp(1, 100);
        let (ep, q) = match a.kind.as_str() {
            "repos" | "repositories" => ("search/repositories", a.query.clone()),
            "code" => ("search/code", a.query.clone()),
            "issues" => ("search/issues", if a.query.contains("is:") { a.query.clone() } else { format!("{} is:issue", a.query) }),
            "prs" | "pulls" | "pull_requests" => ("search/issues", if a.query.contains("is:pr") { a.query.clone() } else { format!("{} is:pr", a.query) }),
            "commits" => ("search/commits", a.query.clone()),
            "users" => ("search/users", a.query.clone()),
            k => return err(format!("unknown kind '{k}': repos, code, issues, prs, commits or users")),
        };
        let mut url = format!("{ep}?q={}&per_page={n}", urlencoding::encode(&q));
        if let Some(s) = &a.sort {
            url.push_str(&format!("&sort={}", urlencoding::encode(s)));
        }
        if let Some(o) = &a.order {
            url.push_str(&format!("&order={}", urlencoding::encode(o)));
        }
        let v = api(&url, &[]).await?;
        let items = v["items"].as_array().cloned().unwrap_or_default();
        let brief: Vec<Value> = items
            .iter()
            .map(|i| match a.kind.as_str() {
                "repos" | "repositories" => json!({"repo": i["full_name"], "description": i["description"], "stars": i["stargazers_count"],
                    "language": i["language"], "updated": i["pushed_at"], "url": i["html_url"]}),
                "code" => json!({"repo": i["repository"]["full_name"], "path": i["path"], "url": i["html_url"]}),
                "commits" => json!({"repo": i["repository"]["full_name"], "sha": i["sha"], "message": i["commit"]["message"].as_str().map(|m| m.lines().next().unwrap_or("")),
                    "author": i["commit"]["author"]["name"], "date": i["commit"]["author"]["date"], "url": i["html_url"]}),
                "users" => json!({"login": i["login"], "type": i["type"], "url": i["html_url"]}),
                _ => {
                    let mut b = issue_brief(i);
                    b["repo"] = i["repository_url"].as_str().map(|u| u.trim_start_matches("https://api.github.com/repos/").to_string()).into();
                    b
                }
            })
            .collect();
        ok_json(&json!({"total": v["total_count"], "query": q, "results": brief}))
    }

    #[tool(description = "Read a file from a GitHub repository (text), or list a directory. Uses ref or the default branch.")]
    async fn github_file(&self, Parameters(a): Parameters<GhFileArgs>) -> ToolResult {
        repo_ok(&a.repo)?;
        let path = a.path.trim_matches('/');
        let mut url = format!("repos/{}/contents/{}", a.repo, path.split('/').map(|s| urlencoding::encode(s).to_string()).collect::<Vec<_>>().join("/"));
        if let Some(r) = &a.git_ref {
            url.push_str(&format!("?ref={}", urlencoding::encode(r)));
        }
        let v = api(&url, &[]).await?;
        if let Some(list) = v.as_array() {
            let rows: Vec<String> = list.iter().map(|e| format!("[{}] {}", if e["type"] == "dir" { "DIR" } else { "FILE" }, e["path"].as_str().unwrap_or(""))).collect();
            return ok_text(rows.join("\n"));
        }
        let content = v["content"].as_str().unwrap_or("").replace('\n', "");
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.decode(content).map_err(|e| e.to_string())?;
        if bytes.iter().take(8000).any(|&b| b == 0) {
            return ok_text(format!("{} is binary ({} bytes). Download: {}", a.path, bytes.len(), v["download_url"].as_str().unwrap_or("")));
        }
        let text = String::from_utf8_lossy(&bytes);
        ok_text(format!("{}@{} ({} bytes, sha {})\n\n{}", a.repo, a.path, v["size"], v["sha"].as_str().unwrap_or(""), text))
    }

    #[tool(description = "List issues in a repository (state open|closed|all, optional labels). Excludes pull requests.")]
    async fn github_issues(&self, Parameters(a): Parameters<GhListArgs>) -> ToolResult {
        repo_ok(&a.repo)?;
        let n = a.limit.unwrap_or(20).clamp(1, 100);
        let mut url = format!("repos/{}/issues?state={}&per_page={n}", a.repo, a.state.as_deref().unwrap_or("open"));
        if let Some(l) = &a.labels {
            url.push_str(&format!("&labels={}", urlencoding::encode(l)));
        }
        let v = api(&url, &[]).await?;
        let rows: Vec<Value> = v.as_array().into_iter().flatten().filter(|i| i.get("pull_request").is_none()).map(issue_brief).collect();
        ok_json(&rows)
    }

    #[tool(description = "One issue with its body and comments.")]
    async fn github_issue(&self, Parameters(a): Parameters<GhNumberArgs>) -> ToolResult {
        repo_ok(&a.repo)?;
        let i = api(&format!("repos/{}/issues/{}", a.repo, a.number), &[]).await?;
        let comments = api(&format!("repos/{}/issues/{}/comments?per_page=100", a.repo, a.number), &[]).await?;
        let mut out = issue_brief(&i);
        out["body"] = i["body"].clone();
        out["comments"] = comments
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| json!({"author": trim_user(&c["user"]), "created": c["created_at"], "body": c["body"]}))
            .collect::<Vec<_>>()
            .into();
        ok_json(&out)
    }

    #[tool(description = "List pull requests in a repository (state open|closed|all).")]
    async fn github_pulls(&self, Parameters(a): Parameters<GhListArgs>) -> ToolResult {
        repo_ok(&a.repo)?;
        let n = a.limit.unwrap_or(20).clamp(1, 100);
        let v = api(&format!("repos/{}/pulls?state={}&per_page={n}", a.repo, a.state.as_deref().unwrap_or("open")), &[]).await?;
        let rows: Vec<Value> = v
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| json!({"number": p["number"], "title": p["title"], "state": p["state"], "draft": p["draft"], "author": trim_user(&p["user"]),
                "head": p["head"]["ref"], "base": p["base"]["ref"], "updated": p["updated_at"], "url": p["html_url"]}))
            .collect();
        ok_json(&rows)
    }

    #[tool(description = "One pull request: description, changed files, reviews, checks; diff=true adds the diff.")]
    async fn github_pull(&self, Parameters(a): Parameters<GhNumberArgs>) -> ToolResult {
        repo_ok(&a.repo)?;
        let p = api(&format!("repos/{}/pulls/{}", a.repo, a.number), &[]).await?;
        let files = api(&format!("repos/{}/pulls/{}/files?per_page=100", a.repo, a.number), &[]).await.unwrap_or(Value::Null);
        let reviews = api(&format!("repos/{}/pulls/{}/reviews?per_page=50", a.repo, a.number), &[]).await.unwrap_or(Value::Null);
        let sha = p["head"]["sha"].as_str().unwrap_or("").to_string();
        let checks = if sha.is_empty() { Value::Null } else { api(&format!("repos/{}/commits/{sha}/check-runs?per_page=50", a.repo), &[]).await.unwrap_or(Value::Null) };
        let mut out = json!({
            "number": p["number"], "title": p["title"], "state": p["state"], "draft": p["draft"], "merged": p["merged"],
            "mergeable": p["mergeable"], "author": trim_user(&p["user"]), "head": p["head"]["ref"], "base": p["base"]["ref"],
            "additions": p["additions"], "deletions": p["deletions"], "url": p["html_url"], "body": p["body"],
            "files": files.as_array().into_iter().flatten().map(|f| json!({"file": f["filename"], "status": f["status"], "+": f["additions"], "-": f["deletions"]})).collect::<Vec<_>>(),
            "reviews": reviews.as_array().into_iter().flatten().map(|r| json!({"by": trim_user(&r["user"]), "state": r["state"], "body": r["body"]})).collect::<Vec<_>>(),
            "checks": checks["check_runs"].as_array().into_iter().flatten().map(|c| json!({"name": c["name"], "status": c["status"], "conclusion": c["conclusion"]})).collect::<Vec<_>>(),
        });
        if a.diff {
            let d = gh(&["api".into(), format!("repos/{}/pulls/{}", a.repo, a.number), "-H".into(), "Accept: application/vnd.github.diff".into()], None).await?;
            let cut: String = d.chars().take(60_000).collect();
            out["diff"] = if cut.len() < d.len() { format!("{cut}\n… (diff truncated)") } else { cut }.into();
        }
        ok_json(&out)
    }

    #[tool(description = "Recent commits on a branch (or touching a path). With sha = a commit and limit = 1, shows that commit and its changed files.")]
    async fn github_commits(&self, Parameters(a): Parameters<GhCommitsArgs>) -> ToolResult {
        repo_ok(&a.repo)?;
        if let (Some(sha), Some(1)) = (&a.sha, a.limit) {
            let c = api(&format!("repos/{}/commits/{}", a.repo, urlencoding::encode(sha)), &[]).await?;
            return ok_json(&json!({"sha": c["sha"], "author": c["commit"]["author"], "message": c["commit"]["message"], "url": c["html_url"],
                "stats": c["stats"], "files": c["files"].as_array().into_iter().flatten().map(|f| json!({"file": f["filename"], "status": f["status"], "+": f["additions"], "-": f["deletions"]})).collect::<Vec<_>>()}));
        }
        let n = a.limit.unwrap_or(20).clamp(1, 100);
        let mut url = format!("repos/{}/commits?per_page={n}", a.repo);
        if let Some(s) = &a.sha {
            url.push_str(&format!("&sha={}", urlencoding::encode(s)));
        }
        if let Some(p) = &a.path {
            url.push_str(&format!("&path={}", urlencoding::encode(p)));
        }
        let v = api(&url, &[]).await?;
        let rows: Vec<Value> = v
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| json!({"sha": c["sha"].as_str().map(|s| &s[..s.len().min(10)]), "message": c["commit"]["message"].as_str().map(|m| m.lines().next().unwrap_or("")),
                "author": c["commit"]["author"]["name"], "date": c["commit"]["author"]["date"]}))
            .collect();
        ok_json(&rows)
    }

    #[tool(description = "Change GitHub: create an issue, comment on an issue/PR, update an issue (state, title, labels), open or merge a pull request. \
These are visible to others: only call after the user has confirmed the exact action and text.")]
    async fn github_write(&self, Parameters(a): Parameters<GhWriteArgs>) -> ToolResult {
        repo_ok(&a.repo)?;
        let num = || a.number.ok_or_else(|| "number is required".to_string());
        let (method, path, body) = match a.action.as_str() {
            "issue_create" => ("POST", format!("repos/{}/issues", a.repo), json!({"title": a.title.clone().ok_or("title is required")?, "body": a.body, "labels": a.labels, "assignees": a.assignees})),
            "comment" => ("POST", format!("repos/{}/issues/{}/comments", a.repo, num()?), json!({"body": a.body.clone().ok_or("body is required")?})),
            "issue_update" => {
                let mut b = json!({});
                if let Some(t) = &a.title { b["title"] = t.clone().into(); }
                if let Some(t) = &a.body { b["body"] = t.clone().into(); }
                if let Some(s) = &a.state { b["state"] = s.clone().into(); }
                if let Some(l) = &a.labels { b["labels"] = json!(l); }
                if let Some(x) = &a.assignees { b["assignees"] = json!(x); }
                ("PATCH", format!("repos/{}/issues/{}", a.repo, num()?), b)
            }
            "pr_create" => {
                let base = match &a.base {
                    Some(b) => b.clone(),
                    None => api(&format!("repos/{}", a.repo), &[]).await?["default_branch"].as_str().unwrap_or("main").to_string(),
                };
                ("POST", format!("repos/{}/pulls", a.repo), json!({"title": a.title.clone().ok_or("title is required")?, "body": a.body, "head": a.head.clone().ok_or("head is required")?, "base": base, "draft": a.draft}))
            }
            "pr_merge" => ("PUT", format!("repos/{}/pulls/{}/merge", a.repo, num()?), json!({"merge_method": a.merge_method.clone().unwrap_or("merge".into())})),
            other => return err(format!("unknown action '{other}'")),
        };
        let out = gh(&["api".into(), "-X".into(), method.into(), path, "--input".into(), "-".into()], Some(body.to_string())).await?;
        let v: Value = serde_json::from_str(&out).unwrap_or(Value::String(out));
        ok_json(&json!({"done": a.action, "number": v.get("number"), "url": v.get("html_url"), "merged": v.get("merged"), "message": v.get("message")}))
    }

    #[tool(description = "Any GitHub REST or GraphQL call through gh (e.g. \"repos/{owner}/{repo}/releases/latest\", \"graphql\" with body {query}). \
GET reads; other methods change GitHub and need the user's confirmation first.")]
    async fn github_api(&self, Parameters(a): Parameters<GhApiArgs>) -> ToolResult {
        let method = a.method.clone().unwrap_or_else(|| if a.endpoint == "graphql" { "POST".into() } else { "GET".into() }).to_uppercase();
        if !matches!(method.as_str(), "GET" | "POST" | "PATCH" | "PUT" | "DELETE") {
            return err("method must be GET, POST, PATCH, PUT or DELETE");
        }
        let ep = a.endpoint.trim_start_matches('/').trim_start_matches("https://api.github.com/").to_string();
        let mut args: Vec<String> = vec!["api".into(), "-X".into(), method.clone(), ep];
        if a.paginate {
            args.push("--paginate".into());
        }
        if let Some(j) = &a.jq {
            args.push("--jq".into());
            args.push(j.clone());
        }
        let stdin = a.body.as_ref().map(|b| b.to_string());
        if stdin.is_some() {
            args.push("--input".into());
            args.push("-".into());
        }
        let out = gh(&args, stdin).await?;
        let cut: String = out.chars().take(100_000).collect();
        ok_text(if cut.len() < out.len() { format!("{cut}\n… (truncated; use jq or paging)") } else { cut })
    }
}
