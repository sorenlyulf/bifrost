//! Web access: fetch any URL as markdown/text (PDFs and images too), and web
//! search through Brave or Tavily (API key) or DuckDuckGo's HTML page (no key).

use crate::server::{err, ok_json, Bifrost, ToolResult};
use crate::tools::office;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
};
use serde::Deserialize;
use serde_json::{json, Value};

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) Bifrost/0.2 (+MCP)")
        .timeout(std::time::Duration::from_secs(45))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .unwrap()
}

pub enum Fetched {
    Text { url: String, content_type: String, text: String },
    Image { bytes: Vec<u8>, mime: String },
    Blocks(Vec<ContentBlock>),
}

fn html_to_markdown(html: &str) -> String {
    let conv = htmd::HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "noscript", "svg", "iframe", "nav", "footer", "form", "button", "head"])
        .build();
    let md = conv.convert(html).unwrap_or_else(|_| html.to_string());
    // collapse runs of blank lines
    let re = regex::Regex::new(r"\n{3,}").unwrap();
    re.replace_all(md.trim(), "\n\n").to_string()
}

fn html_to_text(html: &str) -> String {
    let md = html_to_markdown(html);
    let link = regex::Regex::new(r"!?\[([^\]]*)\]\([^)]*\)").unwrap();
    link.replace_all(&md, "$1").replace("**", "").replace("__", "")
}

pub async fn fetch(url: &str, format: &str, max_bytes: usize) -> Result<Fetched, String> {
    let u = url::Url::parse(url).map_err(|e| format!("bad URL '{url}': {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("only http and https URLs".into());
    }
    let resp = client().get(u.clone()).send().await.map_err(|e| format!("fetch failed: {e}"))?;
    let status = resp.status();
    let final_url = resp.url().to_string();
    let ctype = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    if let Some(len) = resp.content_length() {
        if len as usize > max_bytes {
            return Err(format!("{final_url} is {len} bytes, over web.max_download_bytes ({max_bytes})"));
        }
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() > max_bytes {
        return Err(format!("{final_url} is over web.max_download_bytes ({max_bytes})"));
    }
    if !status.is_success() && bytes.is_empty() {
        return Err(format!("{final_url}: HTTP {status}"));
    }
    let head = &bytes[..bytes.len().min(8)];
    if ctype.starts_with("image/") {
        let mime = ctype.split(';').next().unwrap_or("image/png").to_string();
        return Ok(Fetched::Image { bytes: bytes.to_vec(), mime });
    }
    if ctype.contains("pdf") || head.starts_with(b"%PDF") {
        let tmp = std::env::temp_dir().join(format!("bifrost-url-{}.pdf", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
        let r = office::pdf_read(&tmp, 0, None).await;
        let _ = std::fs::remove_file(&tmp);
        let mut blocks = r?;
        blocks.insert(0, ContentBlock::text(format!("Source: {final_url}")));
        return Ok(Fetched::Blocks(blocks));
    }
    let raw = String::from_utf8_lossy(&bytes).to_string();
    let is_html = ctype.contains("html") || raw.trim_start().get(..15).is_some_and(|s| s.to_lowercase().starts_with("<!doctype html") || s.to_lowercase().starts_with("<html"));
    let title = if is_html {
        regex::Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap().captures(&raw).map(|c| strip_tags(c[1].trim()))
    } else {
        None
    };
    let text = if is_html {
        match format {
            "html" | "raw" => raw,
            "text" => html_to_text(&raw),
            _ => html_to_markdown(&raw),
        }
    } else {
        raw
    };
    let text = match title {
        Some(t) if !t.is_empty() && format != "html" && format != "raw" => format!("Title: {t}\n\n{text}"),
        _ => text,
    };
    let text = if status.is_success() { text } else { format!("(HTTP {status})\n{text}") };
    Ok(Fetched::Text { url: final_url, content_type: ctype, text })
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WebFetchArgs {
    pub url: String,
    /// markdown (default) | text | html
    pub format: Option<String>,
    /// Character offset to start from (for long pages; the reply says where the next part starts).
    pub offset: Option<usize>,
    /// Characters to return (default 20000).
    #[serde(alias = "maxChars")]
    pub max_chars: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WebSearchArgs {
    pub query: String,
    /// Results (default 8, max 20).
    pub count: Option<usize>,
    /// Restrict to a site, e.g. "kicad.org".
    pub site: Option<String>,
    /// Only results from the last day | week | month | year (Brave and Tavily).
    pub freshness: Option<String>,
}

async fn search_brave(key: &str, q: &str, n: usize, fresh: Option<&str>) -> Result<Vec<Value>, String> {
    let mut req = client()
        .get("https://api.search.brave.com/res/v1/web/search")
        .header("X-Subscription-Token", key)
        .header("Accept", "application/json")
        .query(&[("q", q), ("count", &n.to_string())]);
    if let Some(f) = fresh {
        let code = match f {
            "day" => "pd",
            "week" => "pw",
            "month" => "pm",
            _ => "py",
        };
        req = req.query(&[("freshness", code)]);
    }
    let v: Value = req.send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
    if let Some(e) = v.get("error") {
        return Err(format!("Brave: {e}"));
    }
    Ok(v["web"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| json!({"title": r["title"], "url": r["url"], "snippet": strip_tags(r["description"].as_str().unwrap_or("")), "age": r["age"]}))
        .collect())
}

async fn search_tavily(key: &str, q: &str, n: usize, fresh: Option<&str>) -> Result<Vec<Value>, String> {
    let mut body = json!({"query": q, "max_results": n, "search_depth": "basic"});
    if let Some(f) = fresh {
        body["time_range"] = f.into();
    }
    let v: Value = client()
        .post("https://api.tavily.com/search")
        .bearer_auth(key)
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    if let Some(e) = v.get("detail").or(v.get("error")) {
        return Err(format!("Tavily: {e}"));
    }
    Ok(v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| json!({"title": r["title"], "url": r["url"], "snippet": r["content"]}))
        .collect())
}

fn strip_tags(s: &str) -> String {
    let re = regex::Regex::new(r"<[^>]+>").unwrap();
    let t = re.replace_all(s, "");
    t.replace("&#x27;", "'").replace("&quot;", "\"").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&#39;", "'")
}

async fn search_ddg(q: &str, n: usize) -> Result<Vec<Value>, String> {
    let html = client()
        .post("https://html.duckduckgo.com/html/")
        .form(&[("q", q)])
        .send()
        .await
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    let a = regex::Regex::new(r#"class="result__a" href="([^"]+)"[^>]*>(.*?)</a>"#).unwrap();
    let sn = regex::Regex::new(r#"class="result__snippet"[^>]*>(.*?)</a>"#).unwrap();
    let snippets: Vec<String> = sn.captures_iter(&html).map(|c| strip_tags(&c[1])).collect();
    let mut out = vec![];
    for (i, c) in a.captures_iter(&html).enumerate() {
        let mut href = c[1].to_string();
        // redirect links: //duckduckgo.com/l/?uddg=<url>
        if let Some(p) = href.find("uddg=") {
            let enc = href[p + 5..].split('&').next().unwrap_or("");
            href = urlencoding::decode(enc).map(|s| s.to_string()).unwrap_or(href.clone());
        }
        if href.contains("duckduckgo.com/y.js") {
            continue; // ads
        }
        out.push(json!({"title": strip_tags(&c[2]), "url": href, "snippet": snippets.get(i).cloned().unwrap_or_default()}));
        if out.len() >= n {
            break;
        }
    }
    if out.is_empty() && html.contains("anomaly") {
        return Err("DuckDuckGo refused the automated search (rate limit); set web.brave_api_key or web.tavily_api_key".into());
    }
    Ok(out)
}

#[tool_router(router = web_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Fetch a web page as markdown (default), plain text or HTML. PDFs come back as text per page, images as images. \
Long pages are paged: offset/max_chars (default 20000 characters); the reply says where the next part starts.")]
    async fn web_fetch(&self, Parameters(a): Parameters<WebFetchArgs>) -> ToolResult {
        let max = self.cfg.read().web.max_download_bytes;
        match fetch(&a.url, a.format.as_deref().unwrap_or("markdown"), max).await? {
            Fetched::Image { bytes, mime } => Ok(office::image_block(bytes, &mime)),
            Fetched::Blocks(b) => Ok(CallToolResult::success(b)),
            Fetched::Text { url, content_type, text } => {
                let total = text.chars().count();
                let off = a.offset.unwrap_or(0).min(total);
                let n = a.max_chars.unwrap_or(20_000).clamp(500, 200_000);
                let part: String = text.chars().skip(off).take(n).collect();
                let end = off + part.chars().count();
                let mut head = format!("URL: {url}\nContent-Type: {content_type}\n");
                if off > 0 || end < total {
                    head.push_str(&format!("Characters {off}-{end} of {total}{}\n", if end < total { format!("; next: offset={end}") } else { String::new() }));
                }
                Ok(CallToolResult::success(vec![ContentBlock::text(format!("{head}\n{part}"))]))
            }
        }
    }

    #[tool(description = "Search the web: titles, URLs and snippets. Uses Brave or Tavily when an API key is configured \
(web.brave_api_key / web.tavily_api_key or env BRAVE_API_KEY / TAVILY_API_KEY), otherwise DuckDuckGo. Read a result with web_fetch.")]
    async fn web_search(&self, Parameters(a): Parameters<WebSearchArgs>) -> ToolResult {
        let n = a.count.unwrap_or(8).clamp(1, 20);
        let q = match &a.site {
            Some(s) => format!("{} site:{s}", a.query),
            None => a.query.clone(),
        };
        let w = self.cfg.read().web.clone();
        let provider = match w.search_provider.as_str() {
            "auto" | "" => {
                if !w.brave_api_key.is_empty() {
                    "brave"
                } else if !w.tavily_api_key.is_empty() {
                    "tavily"
                } else {
                    "duckduckgo"
                }
            }
            p => p,
        }
        .to_string();
        let results = match provider.as_str() {
            "brave" if !w.brave_api_key.is_empty() => search_brave(&w.brave_api_key, &q, n, a.freshness.as_deref()).await?,
            "tavily" if !w.tavily_api_key.is_empty() => search_tavily(&w.tavily_api_key, &q, n, a.freshness.as_deref()).await?,
            "duckduckgo" => search_ddg(&q, n).await?,
            p => return err(format!("search provider '{p}' has no API key configured")),
        };
        ok_json(&json!({"provider": provider, "query": q, "results": results}))
    }
}
