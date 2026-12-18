//! Desktop Commander style filesystem tools.

use crate::server::{err, ok_json, ok_text, Bifrost, ToolResult};
use base64::Engine;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
};
use crate::tools::office;
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadFileArgs {
    /// Absolute path (or ~/...) of the file, or a URL with is_url=true.
    pub path: String,
    /// Text: first line, 0-based; negative reads from the end (-20 = last 20 lines). PDF: first page.
    /// Excel: first row. DOCX: 0 = outline, >=1 = raw XML from that line.
    #[serde(default)]
    pub offset: i64,
    /// Maximum lines (text, DOCX XML), pages (PDF) or rows (Excel). Default: file_read_line_limit.
    pub length: Option<usize>,
    /// Fetch `path` as a URL (always read in full).
    #[serde(default, alias = "isUrl")]
    pub is_url: bool,
    /// Excel: sheet name, or 0-based index as a string.
    pub sheet: Option<String>,
    /// Excel: range like "A1:D100" or "Sheet1!B2:B50".
    pub range: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadManyArgs {
    pub paths: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WriteFileArgs {
    pub path: String,
    pub content: String,
    /// "rewrite" (default) or "append". Write big files in chunks: rewrite the first, append the rest.
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PathArg {
    pub path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListDirArgs {
    pub path: String,
    /// How many levels to descend (default 2).
    pub depth: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MoveArgs {
    pub source: String,
    pub destination: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct EditBlockArgs {
    #[serde(alias = "path")]
    pub file_path: String,
    /// Exact text to find (include enough context to be unique). For .docx: XML copied from read_file with offset>=1.
    #[serde(default)]
    pub old_string: Option<String>,
    #[serde(default)]
    pub new_string: Option<String>,
    /// How many occurrences must be replaced (default 1).
    pub expected_replacements: Option<usize>,
    /// Excel only: range to overwrite, e.g. "Sheet1!A1:C3".
    pub range: Option<String>,
    /// Excel only: 2D array of values for `range` (strings starting with = are formulas).
    pub content: Option<serde_json::Value>,
}

fn image_mime(p: &Path) -> Option<&'static str> {
    match p.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

#[tool_router(router = fs_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Read a text file (with line offset/length paging) or an image (returned as an image). \
Negative offset reads from the end, like tail.")]
    async fn read_file(&self, Parameters(a): Parameters<ReadFileArgs>) -> ToolResult {
        if a.is_url || a.path.starts_with("http://") || a.path.starts_with("https://") {
            let max = self.cfg.read().web.max_download_bytes;
            return match crate::tools::web::fetch(&a.path, "markdown", max).await? {
                crate::tools::web::Fetched::Image { bytes, mime } => Ok(office::image_block(bytes, &mime)),
                crate::tools::web::Fetched::Blocks(b) => Ok(CallToolResult::success(b)),
                crate::tools::web::Fetched::Text { url, text, .. } => ok_text(format!("URL: {url}\n\n{text}")),
            };
        }
        let path = self.resolve_path(&a.path)?;
        if let Some(mime) = image_mime(&path) {
            let bytes = tokio::fs::read(&path).await.map_err(|e| e.to_string())?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            return Ok(CallToolResult::success(vec![ContentBlock::image(b64, mime)]));
        }
        match office::ext(&path).as_str() {
            "pdf" => return Ok(CallToolResult::success(office::pdf_read(&path, a.offset, a.length).await?)),
            "xlsx" | "xlsm" | "xls" | "ods" => {
                let (p, sh, rg, off, len) = (path.clone(), a.sheet.clone(), a.range.clone(), a.offset, a.length);
                let out = tokio::task::spawn_blocking(move || office::excel_read(&p, sh.as_deref(), rg.as_deref(), off, len))
                    .await
                    .map_err(|e| e.to_string())??;
                return ok_text(out);
            }
            "docx" => {
                if a.offset <= 0 {
                    return ok_text(office::docx_outline(&path)?);
                }
                let xml = office::docx_xml(&path)?;
                return ok_text(page_lines(&xml, a.offset - 1, a.length.or(Some(self.cfg.read().commander.file_read_line_limit))));
            }
            _ => {}
        }
        let bytes = tokio::fs::read(&path).await.map_err(|e| format!("{}: {e}", path.display()))?;
        if bytes.iter().take(8000).any(|&b| b == 0) {
            return err(format!("{} looks binary ({} bytes); use a process tool (xxd, file) to inspect it", path.display(), bytes.len()));
        }
        let text = String::from_utf8_lossy(&bytes);
        ok_text(page_lines(&text, a.offset, a.length.or(Some(self.cfg.read().commander.file_read_line_limit))))
    }

    #[tool(description = "Read several files at once (text only); each is prefixed with its path.")]
    async fn read_multiple_files(&self, Parameters(a): Parameters<ReadManyArgs>) -> ToolResult {
        let mut blocks: Vec<ContentBlock> = vec![];
        for p in a.paths {
            let args = ReadFileArgs { path: p.clone(), offset: 0, length: None, is_url: false, sheet: None, range: None };
            match self.read_file(Parameters(args)).await {
                Ok(r) => {
                    blocks.push(ContentBlock::text(format!("=== {p} ===")));
                    blocks.extend(r.content);
                }
                Err(e) => blocks.push(ContentBlock::text(format!("=== {p} ===\nERROR: {e}"))),
            }
        }
        Ok(CallToolResult::success(blocks))
    }

    #[tool(description = "Write or append to a file, creating parent folders. mode: rewrite (default) | append.")]
    async fn write_file(&self, Parameters(a): Parameters<WriteFileArgs>) -> ToolResult {
        let path = self.resolve_path(&a.path)?;
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(|e| e.to_string())?;
        }
        let append = matches!(a.mode.as_deref(), Some("append"));
        match office::ext(&path).as_str() {
            "xlsx" | "xlsm" | "xls" | "ods" if !append => {
                let (p, c) = (path.clone(), a.content.clone());
                return ok_text(tokio::task::spawn_blocking(move || office::excel_write(&p, &c)).await.map_err(|e| e.to_string())??);
            }
            "docx" if !append => return ok_text(office::docx_from_markdown(&path, &a.content)?),
            "pdf" => return err("use write_pdf to create PDFs"),
            "xlsx" | "xlsm" | "xls" | "ods" | "docx" => return err("append is for text files; edit Excel with edit_block range/content, Word with edit_block"),
            _ => {}
        }
        if append {
            use tokio::io::AsyncWriteExt;
            let mut f = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .await
                .map_err(|e| e.to_string())?;
            f.write_all(a.content.as_bytes()).await.map_err(|e| e.to_string())?;
        } else {
            tokio::fs::write(&path, a.content.as_bytes()).await.map_err(|e| e.to_string())?;
        }
        let lines = a.content.lines().count();
        let limit = self.cfg.read().commander.file_write_line_limit;
        let mut msg = format!(
            "{} {} lines to {}",
            if append { "Appended" } else { "Wrote" },
            lines,
            path.display()
        );
        if lines > limit {
            msg.push_str(&format!(" (tip: chunks of ~{limit} lines are more reliable)"));
        }
        ok_text(msg)
    }

    #[tool(description = "Create a directory (and parents).")]
    async fn create_directory(&self, Parameters(a): Parameters<PathArg>) -> ToolResult {
        let path = self.resolve_path(&a.path)?;
        tokio::fs::create_dir_all(&path).await.map_err(|e| e.to_string())?;
        ok_text(format!("Created {}", path.display()))
    }

    #[tool(description = "List a directory recursively to `depth` levels. Entries are [DIR] or [FILE].")]
    async fn list_directory(&self, Parameters(a): Parameters<ListDirArgs>) -> ToolResult {
        let root = self.resolve_path(&a.path)?;
        let depth = a.depth.unwrap_or(2).max(1);
        let out = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            fn walk(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<String>) {
                let Ok(rd) = std::fs::read_dir(dir) else {
                    out.push(format!("[DENIED] {prefix}"));
                    return;
                };
                let mut entries: Vec<_> = rd.flatten().collect();
                entries.sort_by_key(|e| e.file_name());
                for e in entries {
                    let name = e.file_name().to_string_lossy().to_string();
                    let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
                    let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    out.push(format!("[{}] {}", if is_dir { "DIR" } else { "FILE" }, rel));
                    if out.len() > 5000 {
                        return;
                    }
                    if is_dir && depth > 1 {
                        walk(&e.path(), &rel, depth - 1, out);
                    }
                }
            }
            walk(&root, "", depth, &mut out);
            out
        })
        .await
        .map_err(|e| e.to_string())?;
        ok_text(out.join("\n"))
    }

    #[tool(description = "Move or rename a file or directory.")]
    async fn move_file(&self, Parameters(a): Parameters<MoveArgs>) -> ToolResult {
        let src = self.resolve_path(&a.source)?;
        let dst = self.resolve_path(&a.destination)?;
        if let Some(dir) = dst.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(|e| e.to_string())?;
        }
        tokio::fs::rename(&src, &dst).await.map_err(|e| e.to_string())?;
        ok_text(format!("Moved {} -> {}", src.display(), dst.display()))
    }

    #[tool(description = "Size, times, permissions and type of a file or directory (and line count for text files).")]
    async fn get_file_info(&self, Parameters(a): Parameters<PathArg>) -> ToolResult {
        let path = self.resolve_path(&a.path)?;
        let md = tokio::fs::symlink_metadata(&path).await.map_err(|e| e.to_string())?;
        let ts = |t: std::io::Result<std::time::SystemTime>| {
            t.ok().map(|t| chrono::DateTime::<chrono::Local>::from(t).to_rfc3339())
        };
        #[cfg(unix)]
        let perms = {
            use std::os::unix::fs::PermissionsExt;
            format!("{:o}", md.permissions().mode() & 0o7777)
        };
        #[cfg(not(unix))]
        let perms = String::new();
        let mut info = serde_json::json!({
            "path": path,
            "size": md.len(),
            "is_directory": md.is_dir(),
            "is_file": md.is_file(),
            "is_symlink": md.file_type().is_symlink(),
            "modified": ts(md.modified()),
            "created": ts(md.created()),
            "accessed": ts(md.accessed()),
            "permissions": perms,
        });
        if md.is_file() && md.len() < 20_000_000 {
            if let Ok(b) = tokio::fs::read(&path).await {
                if !b.contains(&0) {
                    let n = bytecount_lines(&b);
                    info["line_count"] = n.into();
                    info["last_line"] = n.saturating_sub(1).into();
                    info["append_position"] = n.into();
                }
            }
        }
        if md.is_file() && office::is_excel(&path) {
            if let Ok(sheets) = office::excel_sheets(&path) {
                info["sheets"] = sheets.into();
            }
        }
        if md.is_file() && office::ext(&path) == "pdf" {
            if let Ok(n) = office::pdf_pages(&path).await {
                info["pages"] = n.into();
            }
        }
        ok_json(&info)
    }

    #[tool(description = "Surgical text replacement in a file: old_string must occur exactly expected_replacements \
times (default 1). Prefer this over rewriting whole files. Excel (.xlsx): give range (\"Sheet1!A1:C3\") and content \
(2D array) instead. Word (.docx): old_string/new_string are XML copied from read_file with offset>=1.")]
    async fn edit_block(&self, Parameters(a): Parameters<EditBlockArgs>) -> ToolResult {
        let path = self.resolve_path(&a.file_path)?;
        if office::is_excel(&path) {
            let range = a.range.clone().ok_or("Excel edits need range (e.g. \"Sheet1!A1:C3\") and content (2D array)")?;
            let content = a.content.clone().ok_or("Excel edits need content: a 2D array")?;
            let p = path.clone();
            return ok_text(tokio::task::spawn_blocking(move || office::excel_edit(&p, &range, &content)).await.map_err(|e| e.to_string())??);
        }
        let old_string = a.old_string.clone().unwrap_or_default();
        let new_string = a.new_string.clone().ok_or("new_string is required")?;
        if old_string.is_empty() {
            return err("old_string must not be empty");
        }
        if office::ext(&path) == "docx" {
            return ok_text(office::docx_edit(&path, &old_string, &new_string, a.expected_replacements.unwrap_or(1))?);
        }
        let text = tokio::fs::read_to_string(&path).await.map_err(|e| e.to_string())?;
        // Accept the edit with either line ending if the file uses CRLF.
        let (old, new) = if text.contains("\r\n") && !old_string.contains("\r\n") {
            (old_string.replace('\n', "\r\n"), new_string.replace('\n', "\r\n"))
        } else {
            (old_string.clone(), new_string.clone())
        };
        let count = text.matches(&old).count();
        let expected = a.expected_replacements.unwrap_or(1);
        if count == 0 {
            let hint = closest_line_hint(&text, &old_string);
            return err(format!("old_string not found in {}.{hint}", path.display()));
        }
        if count != expected {
            return err(format!(
                "Found {count} occurrences but expected_replacements is {expected}. Add context to make it unique, \
or set expected_replacements to {count}."
            ));
        }
        let updated = text.replace(&old, &new);
        tokio::fs::write(&path, updated).await.map_err(|e| e.to_string())?;
        ok_text(format!("Replaced {count} occurrence(s) in {}", path.display()))
    }
}

fn page_lines(text: &str, offset: i64, length: Option<usize>) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let limit = length.unwrap_or(1000).max(1);
    let (start, end) = if offset < 0 {
        (total.saturating_sub((-offset) as usize), total)
    } else {
        let s = (offset as usize).min(total);
        (s, (s + limit).min(total))
    };
    let mut out = String::new();
    if start > 0 || end < total {
        out.push_str(&format!("[Lines {}-{} of {}]\n", start + 1, end, total));
    }
    out.push_str(&lines[start..end].join("\n"));
    out
}

fn bytecount_lines(b: &[u8]) -> usize {
    let n = b.iter().filter(|&&c| c == b'\n').count();
    if b.last().is_some_and(|&c| c != b'\n') { n + 1 } else { n }
}

/// Point at the line most like the first line of a failed search.
fn closest_line_hint(text: &str, needle: &str) -> String {
    let first = needle.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if first.is_empty() {
        return String::new();
    }
    let mut best: Option<(usize, usize, &str)> = None;
    for (i, line) in text.lines().enumerate() {
        let l = line.trim();
        let common = first.chars().zip(l.chars()).take_while(|(a, b)| a == b).count();
        if common > 3 && best.is_none_or(|(c, _, _)| common > c) {
            best = Some((common, i + 1, line));
        }
    }
    match best {
        Some((_, n, line)) => format!(" Closest line {n}: {line:?} (check whitespace and exact text)."),
        None => String::new(),
    }
}
