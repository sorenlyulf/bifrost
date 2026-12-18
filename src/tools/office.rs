//! File formats Desktop Commander handles: PDF (read, create, edit pages),
//! Excel (read, write, range edit), Word .docx (outline, raw XML, create from
//! markdown, XML find/replace). PDF uses poppler (pdftotext, pdfinfo,
//! pdfseparate, pdfunite, pdftoppm) and LibreOffice for rendering.

use crate::server::{err, ok_json, Bifrost, ToolResult};
use base64::Engine;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tokio::process::Command;

pub fn ext(p: &Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

pub fn is_excel(p: &Path) -> bool {
    matches!(ext(p).as_str(), "xlsx" | "xlsm" | "xls" | "ods")
}

fn tmpdir(tag: &str) -> Result<PathBuf, String> {
    let d = std::env::temp_dir().join(format!("bifrost-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    Ok(d)
}

async fn run(bin: &str, args: &[&str]) -> Result<String, String> {
    let out = tokio::time::timeout(std::time::Duration::from_secs(180), Command::new(bin).args(args).output())
        .await
        .map_err(|_| format!("{bin} timed out"))?
        .map_err(|e| format!("cannot run {bin}: {e} (install poppler / LibreOffice)"))?;
    if !out.status.success() {
        return Err(format!("{bin} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

// ======================= PDF =======================

pub async fn pdf_pages(path: &Path) -> Result<usize, String> {
    let info = run("pdfinfo", &[&path.to_string_lossy()]).await?;
    info.lines()
        .find_map(|l| l.strip_prefix("Pages:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
        .ok_or_else(|| "pdfinfo gave no page count".to_string())
}

/// Text of pages [offset, offset+length) as markdown sections; scanned pages
/// (no text) come back as images.
pub async fn pdf_read(path: &Path, offset: i64, length: Option<usize>) -> Result<Vec<ContentBlock>, String> {
    let total = pdf_pages(path).await?;
    let start = if offset < 0 { total.saturating_sub((-offset) as usize) } else { (offset as usize).min(total) };
    let end = (start + length.unwrap_or(total).max(1)).min(total);
    if start >= end {
        return Ok(vec![ContentBlock::text(format!("PDF has {total} pages; nothing in that range"))]);
    }
    let p = path.to_string_lossy().to_string();
    let text = run("pdftotext", &["-f", &(start + 1).to_string(), "-l", &end.to_string(), "-layout", &p, "-"]).await?;
    let mut blocks = vec![];
    let mut md = format!("# {} ({} pages{})\n", path.file_name().unwrap_or_default().to_string_lossy(), total,
        if start > 0 || end < total { format!(", showing {}-{}", start + 1, end) } else { String::new() });
    let mut images = 0;
    for (i, page) in text.split('\u{c}').enumerate().take(end - start) {
        let n = start + i + 1;
        md.push_str(&format!("\n## Page {n}\n\n"));
        let body = page.trim_end();
        if body.trim().is_empty() {
            md.push_str("(no text layer: page image attached)\n");
            if images < 3 {
                let dir = tmpdir("pdfimg")?;
                let prefix = dir.join("p");
                let pre = prefix.to_string_lossy().to_string();
                if run("pdftoppm", &["-f", &n.to_string(), "-l", &n.to_string(), "-r", "80", "-png", &p, &pre]).await.is_ok() {
                    if let Some(img) = std::fs::read_dir(&dir).ok().and_then(|mut r| r.next()).and_then(|e| e.ok()) {
                        if let Ok(b) = std::fs::read(img.path()) {
                            blocks.push(ContentBlock::image(base64::engine::general_purpose::STANDARD.encode(b), "image/png"));
                            images += 1;
                        }
                    }
                }
                let _ = std::fs::remove_dir_all(&dir);
            }
        } else {
            md.push_str(body);
            md.push('\n');
        }
    }
    blocks.insert(0, ContentBlock::text(md));
    Ok(blocks)
}

pub fn markdown_to_html(md: &str, title: &str) -> String {
    use pulldown_cmark::{html, Options, Parser};
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    let mut body = String::new();
    html::push_html(&mut body, Parser::new_ext(md, opts));
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{}</title><style>\
body{{font-family:'Liberation Sans',Arial,sans-serif;font-size:11pt;line-height:1.4}}\
h1{{font-size:20pt}}h2{{font-size:15pt}}h3{{font-size:12.5pt}}\
table{{border-collapse:collapse}}td,th{{border:1px solid #999;padding:3px 6px}}th{{background:#eee}}\
code,pre{{font-family:'Liberation Mono',monospace;font-size:9.5pt}}pre{{background:#f4f4f4;padding:6px}}\
</style></head><body>{}</body></html>",
        html_escape(title),
        body
    )
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Render markdown (with HTML/CSS) to a PDF with LibreOffice.
/// Render markdown (with HTML/CSS) to a PDF with LibreOffice. LibreOffice's HTML
/// import ignores CSS page breaks, so the markdown is split at each page-break
/// marker, every part rendered in one LibreOffice run, and the parts joined.
pub async fn markdown_to_pdf(md: &str, out: &Path) -> Result<(), String> {
    let brk = regex::Regex::new(
        r#"(?i)<div[^>]*style\s*=\s*["'][^"']*page-break-(?:before|after)\s*:\s*always[^"']*["'][^>]*>\s*</div>|<!--\s*page-?break\s*-->|\\(?:newpage|pagebreak)\b"#,
    )
    .unwrap();
    let parts: Vec<&str> = brk.split(md).filter(|p| !p.trim().is_empty()).collect();
    let parts = if parts.is_empty() { vec![" "] } else { parts };
    let dir = tmpdir("pdf")?;
    let mut htmls = vec![];
    for (i, part) in parts.iter().enumerate() {
        let h = dir.join(format!("part{i:03}.html"));
        std::fs::write(&h, markdown_to_html(part, "document")).map_err(|e| e.to_string())?;
        htmls.push(h);
    }
    let profile = format!("-env:UserInstallation=file://{}", dir.join("lo").display());
    let outdir = dir.to_string_lossy().to_string();
    let soffice = if which("soffice") { "soffice" } else { "libreoffice" };
    let mut args: Vec<String> = vec![profile, "--headless".into(), "--convert-to".into(), "pdf:writer_web_pdf_Export".into(), "--outdir".into(), outdir];
    args.extend(htmls.iter().map(|h| h.to_string_lossy().to_string()));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = async {
        run(soffice, &refs).await?;
        let pdfs: Vec<PathBuf> = htmls.iter().map(|h| h.with_extension("pdf")).collect();
        if let Some(missing) = pdfs.iter().find(|p| !p.exists()) {
            return Err(format!("LibreOffice did not write {}", missing.file_name().unwrap_or_default().to_string_lossy()));
        }
        if pdfs.len() == 1 {
            std::fs::copy(&pdfs[0], out).map_err(|e| e.to_string())?;
        } else {
            let mut u: Vec<String> = pdfs.iter().map(|p| p.to_string_lossy().to_string()).collect();
            u.push(out.to_string_lossy().to_string());
            let r: Vec<&str> = u.iter().map(String::as_str).collect();
            run("pdfunite", &r).await?;
        }
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}

pub fn which(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

/// Split a PDF into one file per page; returns the page files in order.
async fn split_pages(pdf: &Path, dir: &Path, tag: &str) -> Result<Vec<PathBuf>, String> {
    let n = pdf_pages(pdf).await?;
    let pat = dir.join(format!("{tag}-%d.pdf"));
    run("pdfseparate", &[&pdf.to_string_lossy(), &pat.to_string_lossy()]).await?;
    Ok((1..=n).map(|i| dir.join(format!("{tag}-{i}.pdf"))).collect())
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WritePdfArgs {
    /// New PDF to create, or the existing PDF to modify.
    pub path: String,
    /// Markdown string (create), or a list of page operations (modify):
    /// {"type":"delete","pageIndexes":[0,2]} · {"type":"insert","pageIndex":1,"markdown":"# New page"} ·
    /// {"type":"insert","pageIndex":0,"sourcePdfPath":"/abs/other.pdf"}
    pub content: Value,
    /// Where to write when modifying (must differ from path). Optional when creating.
    #[serde(alias = "outputPath")]
    pub output_path: Option<String>,
}

// ======================= Excel =======================

fn col_name(mut c: usize) -> String {
    let mut s = String::new();
    c += 1;
    while c > 0 {
        let r = (c - 1) % 26;
        s.insert(0, (b'A' + r as u8) as char);
        c = (c - 1) / 26;
    }
    s
}

/// "B3" -> (col 1, row 2), 0-based.
fn parse_cell(a: &str) -> Option<(usize, usize)> {
    let a = a.trim().replace('$', "");
    let split = a.find(|c: char| c.is_ascii_digit())?;
    let (letters, digits) = a.split_at(split);
    if letters.is_empty() {
        return None;
    }
    let mut col = 0usize;
    for ch in letters.to_ascii_uppercase().chars() {
        if !ch.is_ascii_uppercase() {
            return None;
        }
        col = col * 26 + (ch as usize - 'A' as usize + 1);
    }
    let row: usize = digits.parse().ok()?;
    Some((col - 1, row.checked_sub(1)?))
}

/// "Sheet!A1:C3" -> (Some(sheet), (c0,r0), (c1,r1))
fn parse_range(r: &str) -> Result<(Option<String>, (usize, usize), Option<(usize, usize)>), String> {
    let (sheet, cells) = match r.rsplit_once('!') {
        Some((s, c)) => (Some(s.trim_matches('\'').to_string()), c),
        None => (None, r),
    };
    let (a, b) = match cells.split_once(':') {
        Some((a, b)) => (a, Some(b)),
        None => (cells, None),
    };
    let a = parse_cell(a).ok_or_else(|| format!("bad cell '{a}' in range '{r}'"))?;
    let b = match b {
        Some(b) => Some(parse_cell(b).ok_or_else(|| format!("bad cell '{b}' in range '{r}'"))?),
        None => None,
    };
    Ok((sheet, a, b))
}

fn cell_json(d: &calamine::Data) -> Value {
    use calamine::Data;
    match d {
        Data::Empty => Value::Null,
        Data::String(s) => s.clone().into(),
        Data::Float(f) => json!(f),
        Data::Int(i) => json!(i),
        Data::Bool(b) => json!(b),
        Data::DateTime(dt) => dt.to_string().into(),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone().into(),
        Data::Error(e) => format!("#ERR {e:?}").into(),
        #[allow(unreachable_patterns)]
        _ => d.to_string().into(),
    }
}

pub fn excel_sheets(path: &Path) -> Result<Vec<Value>, String> {
    use calamine::Reader;
    let mut wb = calamine::open_workbook_auto(path).map_err(|e| e.to_string())?;
    let names = wb.sheet_names().to_vec();
    Ok(names
        .into_iter()
        .map(|n| {
            let (r, c) = wb.worksheet_range(&n).map(|rg| rg.get_size()).unwrap_or((0, 0));
            json!({"name": n, "rowCount": r, "colCount": c})
        })
        .collect())
}

/// Read a sheet (name or 0-based index) as a 2D JSON array, optionally a range or rows offset/length.
pub fn excel_read(path: &Path, sheet: Option<&str>, range: Option<&str>, offset: i64, length: Option<usize>) -> Result<String, String> {
    use calamine::Reader;
    let mut wb = calamine::open_workbook_auto(path).map_err(|e| e.to_string())?;
    let names = wb.sheet_names().to_vec();
    if names.is_empty() {
        return Err("workbook has no sheets".into());
    }
    let (rsheet, a, b) = match range {
        Some(r) => {
            let (s, a, b) = parse_range(r)?;
            (s, Some(a), b)
        }
        None => (None, None, None),
    };
    let want = rsheet.or(sheet.map(str::to_string));
    let name = match want {
        Some(s) => match s.parse::<usize>() {
            Ok(i) if !names.contains(&s) => names.get(i).cloned().ok_or_else(|| format!("no sheet {i}; sheets: {names:?}"))?,
            _ => names.iter().find(|n| **n == s).cloned().ok_or_else(|| format!("no sheet '{s}'; sheets: {names:?}"))?,
        },
        None => names[0].clone(),
    };
    let rg = wb.worksheet_range(&name).map_err(|e| e.to_string())?;
    let (h, w) = rg.get_size();
    let origin = rg.start().map(|(r, c)| (r as usize, c as usize)).unwrap_or((0, 0));
    let get = |r: usize, c: usize| -> Value {
        if r < origin.0 || c < origin.1 {
            return Value::Null;
        }
        rg.get((r - origin.0, c - origin.1)).map(cell_json).unwrap_or(Value::Null)
    };
    let (r0, r1, c0, c1) = match a {
        Some((ac, ar)) => {
            let (bc, br) = b.unwrap_or((ac, ar));
            (ar.min(br), ar.max(br), ac.min(bc), ac.max(bc))
        }
        None => {
            let last_r = origin.0 + h;
            let start = if offset < 0 { last_r.saturating_sub((-offset) as usize) } else { origin.0 + offset as usize };
            let end = length.map(|l| (start + l).min(last_r)).unwrap_or(last_r);
            (start, end.saturating_sub(1), 0, (origin.1 + w).saturating_sub(1))
        }
    };
    if h == 0 {
        return Ok(json!({"sheet": name, "sheets": names, "rows": []}).to_string());
    }
    let mut rows = vec![];
    for r in r0..=r1.min(origin.0 + h + 1000) {
        rows.push(Value::Array((c0..=c1).map(|c| get(r, c)).collect()));
        if rows.len() > 5000 {
            break;
        }
    }
    let shown = format!("{}{}:{}{}", col_name(c0), r0 + 1, col_name(c1), r1 + 1);
    Ok(serde_json::to_string(&json!({"sheet": name, "sheets": names, "range": shown, "total_rows": origin.0 + h, "rows": rows})).unwrap())
}

fn set_cell(ws: &mut umya_spreadsheet::Worksheet, col: usize, row: usize, v: &Value) {
    let cell = ws.cell_mut(((col + 1) as u32, (row + 1) as u32));
    match v {
        Value::Null => {
            cell.set_value("");
        }
        Value::Bool(b) => {
            cell.set_value_bool(*b);
        }
        Value::Number(n) => {
            cell.set_value_number(n.as_f64().unwrap_or(0.0));
        }
        Value::String(s) if s.starts_with('=') && s.len() > 1 => {
            cell.set_formula(&s[1..]);
        }
        Value::String(s) => {
            cell.set_value(s.clone());
        }
        other => {
            cell.set_value(other.to_string());
        }
    }
}

fn as_rows(v: &Value) -> Result<Vec<Vec<Value>>, String> {
    let v = match v {
        Value::String(s) => serde_json::from_str(s).map_err(|e| format!("content is not JSON: {e}"))?,
        v => v.clone(),
    };
    match v {
        Value::Array(rows) => rows
            .into_iter()
            .map(|r| match r {
                Value::Array(c) => Ok(c),
                single => Ok(vec![single]),
            })
            .collect(),
        _ => Err("expected a 2D array like [[\"Name\",\"Age\"],[\"Alice\",30]]".into()),
    }
}

/// Write a new workbook: a 2D array, or {"Sheet": [[...]], ...}.
pub fn excel_write(path: &Path, content: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(content).map_err(|e| format!("Excel content must be JSON: {e}"))?;
    let sheets: Vec<(String, Vec<Vec<Value>>)> = match &v {
        Value::Object(m) => m.iter().map(|(k, x)| Ok((k.clone(), as_rows(x)?))).collect::<Result<_, String>>()?,
        _ => vec![("Sheet1".into(), as_rows(&v)?)],
    };
    if ext(path) == "xls" || ext(path) == "ods" {
        return Err("writing .xls/.ods is not supported: use .xlsx".into());
    }
    let mut book = umya_spreadsheet::new_file();
    for (i, (name, rows)) in sheets.iter().enumerate() {
        if i == 0 {
            book.sheet_mut(0).map_err(|e| e.to_string())?.set_name(name.clone());
        } else {
            book.new_sheet(name.clone()).map_err(|e| e.to_string())?;
        }
        let ws = book.sheet_by_name_mut(name).map_err(|e| e.to_string())?;
        for (r, row) in rows.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                set_cell(ws, c, r, v);
            }
        }
    }
    umya_spreadsheet::writer::xlsx::write(&book, path).map_err(|e| e.to_string())?;
    Ok(format!("Wrote {} sheet(s) to {}", sheets.len(), path.display()))
}

/// Overwrite a range "Sheet!A1:C3" with a 2D array (keeps the rest of the workbook).
pub fn excel_edit(path: &Path, range: &str, content: &Value) -> Result<String, String> {
    if !matches!(ext(path).as_str(), "xlsx" | "xlsm") {
        return Err("range edits work on .xlsx / .xlsm".into());
    }
    let (sheet, (c0, r0), _) = parse_range(range)?;
    let rows = as_rows(content)?;
    let mut book = umya_spreadsheet::reader::xlsx::read(path).map_err(|e| e.to_string())?;
    let ws = match &sheet {
        Some(s) => match book.sheet_by_name_mut(s) {
            Ok(w) => w,
            Err(_) => book.new_sheet(s.clone()).map_err(|e| e.to_string())?,
        },
        None => book.sheet_mut(0).map_err(|e| e.to_string())?,
    };
    let mut n = 0;
    for (r, row) in rows.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            set_cell(ws, c0 + c, r0 + r, v);
            n += 1;
        }
    }
    umya_spreadsheet::writer::xlsx::write(&book, path).map_err(|e| e.to_string())?;
    Ok(format!("Updated {n} cell(s) from {} in {}", range, path.display()))
}

// ======================= Word (.docx) =======================

fn zip_read(path: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut z = zip::ZipArchive::new(f).map_err(|e| format!("not a .docx (zip): {e}"))?;
    let mut out = vec![];
    for i in 0..z.len() {
        let mut e = z.by_index(i).map_err(|e| e.to_string())?;
        let mut b = vec![];
        e.read_to_end(&mut b).map_err(|e| e.to_string())?;
        out.push((e.name().to_string(), b));
    }
    Ok(out)
}

fn zip_write(path: &Path, entries: &[(String, Vec<u8>)]) -> Result<(), String> {
    let tmp = path.with_extension("docx.tmp");
    {
        let f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        let mut z = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, b) in entries {
            z.start_file(name.as_str(), opts).map_err(|e| e.to_string())?;
            z.write_all(b).map_err(|e| e.to_string())?;
        }
        z.finish().map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// One element per line, indented; text stays on its element's line, so
/// collapsing whitespace between tags restores the original exactly.
pub fn xml_pretty(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len() * 2);
    let mut depth: usize = 0;
    let mut i = 0;
    let b = xml.as_bytes();
    let mut prev_was_tag = false;
    while i < b.len() {
        if b[i] == b'<' {
            let end = xml[i..].find('>').map(|e| i + e + 1).unwrap_or(b.len());
            let tag = &xml[i..end];
            let closing = tag.starts_with("</");
            let selfclose = tag.ends_with("/>") || tag.starts_with("<?") || tag.starts_with("<!");
            if closing {
                depth = depth.saturating_sub(1);
            }
            if prev_was_tag && !out.is_empty() {
                out.push('\n');
                out.push_str(&"  ".repeat(depth));
            }
            out.push_str(tag);
            if !closing && !selfclose {
                depth += 1;
            }
            prev_was_tag = true;
            i = end;
        } else {
            let end = xml[i..].find('<').map(|e| i + e).unwrap_or(b.len());
            let text = &xml[i..end];
            if text.trim().is_empty() && prev_was_tag {
                // formatting whitespace between tags
            } else {
                out.push_str(text);
                prev_was_tag = false;
            }
            i = end;
        }
    }
    out
}

pub fn xml_compact(pretty: &str) -> String {
    let re = regex::Regex::new(r">\n[ ]*<").unwrap();
    re.replace_all(pretty, "><").to_string()
}

fn entity(name: &str) -> String {
    match name {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" => "'".into(),
        n if n.starts_with("#x") => u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32).map(String::from).unwrap_or_default(),
        n if n.starts_with('#') => n[1..].parse::<u32>().ok().and_then(char::from_u32).map(String::from).unwrap_or_default(),
        _ => String::new(),
    }
}

fn docx_part<'a>(entries: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
    entries.iter().find(|(n, _)| n == name).map(|(_, b)| b.as_slice())
}

/// Outline of the body: paragraphs with style and text, tables with cell text.
pub fn docx_outline(path: &Path) -> Result<String, String> {
    use quick_xml::events::Event;
    let entries = zip_read(path)?;
    let doc = docx_part(&entries, "word/document.xml").ok_or("no word/document.xml")?;
    let mut r = quick_xml::Reader::from_reader(doc);
    let mut buf = vec![];
    let mut depth = 0i32; // depth relative to w:body
    let mut in_body = false;
    let mut idx = 0usize;
    let mut out: Vec<String> = vec![];
    let mut kind = String::new();
    let mut style = String::new();
    let mut text = String::new();
    let mut in_t = false;
    let mut images = 0;
    let mut table_rows: Vec<Vec<String>> = vec![];
    let mut cell = String::new();
    loop {
        match r.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_string();
                if name == "w:body" {
                    in_body = true;
                    depth = 0;
                } else if in_body {
                    depth += 1;
                    if depth == 1 {
                        kind = name.clone();
                        style.clear();
                        text.clear();
                        images = 0;
                        table_rows.clear();
                    }
                    match name.as_str() {
                        "w:t" => in_t = true,
                        "w:tr" => table_rows.push(vec![]),
                        "w:tc" => cell.clear(),
                        "w:drawing" | "w:pict" => images += 1,
                        _ => {}
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name().as_ref().to_string();
                if in_body {
                    if name == "w:pStyle" && depth <= 3 && kind == "w:p" {
                        if let Some(v) = e.attributes().flatten().find(|a| a.key.as_ref() == "w:val") {
                            style = v.value.to_string();
                        }
                    }
                    if name == "w:tab" {
                        text.push('\t');
                    }
                    if name == "w:br" {
                        text.push('\n');
                    }
                    if depth == 0 && name != "w:sectPr" {
                        out.push(format!("[{idx}] <{name}/>"));
                        idx += 1;
                    }
                }
            }
            Ok(ev @ (Event::Text(_) | Event::GeneralRef(_))) if in_t => {
                let s = match &ev {
                    Event::Text(t) => t.to_string(),
                    Event::GeneralRef(g) => entity(g),
                    _ => String::new(),
                };
                if kind == "w:tbl" {
                    cell.push_str(&s);
                } else {
                    text.push_str(&s);
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name().as_ref().to_string();
                if name == "w:body" {
                    break;
                }
                if in_body {
                    match name.as_str() {
                        "w:t" => in_t = false,
                        "w:tc" => {
                            if let Some(row) = table_rows.last_mut() {
                                row.push(cell.trim().to_string());
                            }
                        }
                        _ => {}
                    }
                    if depth == 1 {
                        match kind.as_str() {
                            "w:p" => {
                                let st = if style.is_empty() { String::new() } else { format!(" ({style})") };
                                let img = if images > 0 { format!(" [{images} image(s)]") } else { String::new() };
                                if !text.trim().is_empty() || images > 0 {
                                    out.push(format!("[{idx}]{st} {}{img}", text.trim()));
                                }
                            }
                            "w:tbl" => {
                                let cols = table_rows.iter().map(|r| r.len()).max().unwrap_or(0);
                                out.push(format!("[{idx}] table {} x {}:", table_rows.len(), cols));
                                for row in table_rows.iter().take(50) {
                                    out.push(format!("    | {} |", row.join(" | ")));
                                }
                            }
                            "w:sectPr" => {}
                            other => out.push(format!("[{idx}] <{other}>")),
                        }
                        idx += 1;
                    }
                    depth -= 1;
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("document.xml: {e}")),
            _ => {}
        }
        buf.clear();
    }
    Ok(format!(
        "{} — outline ({} body elements). read_file with offset>=1 shows the raw XML for edit_block.\n{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        idx,
        out.join("\n")
    ))
}

pub fn docx_xml(path: &Path) -> Result<String, String> {
    let entries = zip_read(path)?;
    let doc = docx_part(&entries, "word/document.xml").ok_or("no word/document.xml")?;
    Ok(xml_pretty(&String::from_utf8_lossy(doc)))
}

/// Find/replace in the pretty-printed XML of the body (then headers/footers).
pub fn docx_edit(path: &Path, old: &str, new: &str, expected: usize) -> Result<String, String> {
    let mut entries = zip_read(path)?;
    let mut parts: Vec<String> = vec!["word/document.xml".into()];
    parts.extend(entries.iter().map(|(n, _)| n.clone()).filter(|n| (n.starts_with("word/header") || n.starts_with("word/footer")) && n.ends_with(".xml")));
    for part in parts {
        let Some(i) = entries.iter().position(|(n, _)| *n == part) else { continue };
        let pretty = xml_pretty(&String::from_utf8_lossy(&entries[i].1));
        let count = pretty.matches(old).count();
        if count == 0 {
            continue;
        }
        if count != expected {
            return Err(format!("found {count} occurrences in {part} but expected_replacements is {expected}"));
        }
        let edited = xml_compact(&pretty.replace(old, new));
        // must still be well-formed XML
        let mut rd = quick_xml::Reader::from_str(&edited);
        loop {
            match rd.read_event() {
                Ok(quick_xml::events::Event::Eof) => break,
                Err(e) => return Err(format!("the edit makes {part} invalid XML: {e}; nothing written")),
                _ => {}
            }
        }
        entries[i].1 = edited.into_bytes();
        zip_write(path, &entries)?;
        return Ok(format!("Replaced {count} occurrence(s) in {part} of {}", path.display()));
    }
    Err("old_string not found in the document XML (copy it from read_file with offset>=1, which shows that XML)".into())
}

fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A new .docx from markdown: headings, paragraphs, bold/italic/code, lists, code blocks, tables.
pub fn docx_from_markdown(path: &Path, md: &str) -> Result<String, String> {
    use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
    let mut body = String::new();
    let mut runs = String::new();
    let (mut bold, mut italic) = (false, false);
    let mut style: Option<String> = None;
    let mut list_depth: Vec<Option<u64>> = vec![];
    let mut pending_prefix = String::new();
    let mut in_code_block = false;
    let mut table: Vec<Vec<String>> = vec![];
    let mut cell = String::new();
    let mut in_table = false;
    let run = |t: &str, b: bool, i: bool, c: bool| -> String {
        let mut rpr = String::new();
        if b {
            rpr.push_str("<w:b/>");
        }
        if i {
            rpr.push_str("<w:i/>");
        }
        if c {
            rpr.push_str("<w:rFonts w:ascii=\"Courier New\" w:hAnsi=\"Courier New\"/>");
        }
        let rpr = if rpr.is_empty() { String::new() } else { format!("<w:rPr>{rpr}</w:rPr>") };
        format!("<w:r>{rpr}<w:t xml:space=\"preserve\">{}</w:t></w:r>", xml_esc(t))
    };
    let para = |style: &Option<String>, runs: &str| -> String {
        let ppr = style.as_ref().map(|s| format!("<w:pPr><w:pStyle w:val=\"{s}\"/></w:pPr>")).unwrap_or_default();
        format!("<w:p>{ppr}{runs}</w:p>")
    };
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    for ev in Parser::new_ext(md, opts) {
        match ev {
            Event::Start(Tag::Heading { level, .. }) => {
                style = Some(match level {
                    HeadingLevel::H1 => "Heading1",
                    HeadingLevel::H2 => "Heading2",
                    _ => "Heading3",
                }.into());
            }
            Event::End(TagEnd::Heading(_)) | Event::End(TagEnd::Paragraph) => {
                if !in_table {
                    body.push_str(&para(&style, &runs));
                    runs.clear();
                    style = None;
                }
            }
            Event::Start(Tag::Paragraph) => {
                if !pending_prefix.is_empty() {
                    runs.push_str(&run(&pending_prefix, false, false, false));
                    pending_prefix.clear();
                }
            }
            Event::Start(Tag::List(start)) => list_depth.push(start),
            Event::End(TagEnd::List(_)) => {
                list_depth.pop();
            }
            Event::Start(Tag::Item) => {
                let indent = "    ".repeat(list_depth.len().saturating_sub(1));
                let marker = match list_depth.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => "• ".to_string(),
                };
                pending_prefix = format!("{indent}{marker}");
            }
            Event::End(TagEnd::Item) => {
                if !runs.is_empty() || !pending_prefix.is_empty() {
                    if !pending_prefix.is_empty() {
                        runs.insert_str(0, &run(&pending_prefix, false, false, false));
                        pending_prefix.clear();
                    }
                    body.push_str(&para(&None, &runs));
                    runs.clear();
                }
            }
            Event::Start(Tag::Strong) => bold = true,
            Event::End(TagEnd::Strong) => bold = false,
            Event::Start(Tag::Emphasis) => italic = true,
            Event::End(TagEnd::Emphasis) => italic = false,
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Start(Tag::Table(_)) => {
                in_table = true;
                table.clear();
            }
            Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => table.push(vec![]),
            Event::Start(Tag::TableCell) => cell.clear(),
            Event::End(TagEnd::TableCell) => {
                if let Some(r) = table.last_mut() {
                    r.push(cell.clone());
                }
            }
            Event::End(TagEnd::Table) => {
                in_table = false;
                let mut t = String::from("<w:tbl><w:tblPr><w:tblStyle w:val=\"TableGrid\"/><w:tblW w:w=\"0\" w:type=\"auto\"/><w:tblBorders>");
                for side in ["top", "left", "bottom", "right", "insideH", "insideV"] {
                    t.push_str(&format!("<w:{side} w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"999999\"/>"));
                }
                t.push_str("</w:tblBorders></w:tblPr>");
                for (ri, row) in table.iter().enumerate() {
                    t.push_str("<w:tr>");
                    for c in row {
                        t.push_str(&format!("<w:tc><w:p>{}</w:p></w:tc>", run(c, ri == 0, false, false)));
                    }
                    t.push_str("</w:tr>");
                }
                t.push_str("</w:tbl>");
                body.push_str(&t);
            }
            Event::Code(t) => {
                if in_table {
                    cell.push_str(&t);
                } else {
                    runs.push_str(&run(&t, bold, italic, true));
                }
            }
            Event::Text(t) => {
                if in_table {
                    cell.push_str(&t);
                } else if in_code_block {
                    for line in t.trim_end_matches('\n').split('\n') {
                        body.push_str(&para(&None, &run(line, false, false, true)));
                    }
                } else {
                    if !pending_prefix.is_empty() {
                        runs.push_str(&run(&pending_prefix, false, false, false));
                        pending_prefix.clear();
                    }
                    runs.push_str(&run(&t, bold, italic, false));
                }
            }
            // Raw HTML in markdown has no Word equivalent: keep it as literal text.
            Event::InlineHtml(t) | Event::Html(t) => {
                if in_table {
                    cell.push_str(&t);
                } else {
                    runs.push_str(&run(t.trim_end_matches('\n'), bold, italic, false));
                }
            }
            Event::SoftBreak => runs.push_str(&run(" ", false, false, false)),
            Event::HardBreak => runs.push_str("<w:r><w:br/></w:r>"),
            Event::Rule => body.push_str("<w:p><w:pPr><w:pBdr><w:bottom w:val=\"single\" w:sz=\"6\" w:space=\"1\" w:color=\"999999\"/></w:pBdr></w:pPr></w:p>"),
            _ => {}
        }
    }
    if !runs.is_empty() {
        body.push_str(&para(&style, &runs));
    }
    let document = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{body}\
<w:sectPr><w:pgSz w:w=\"11906\" w:h=\"16838\"/><w:pgMar w:top=\"1440\" w:right=\"1440\" w:bottom=\"1440\" w:left=\"1440\" w:header=\"708\" w:footer=\"708\" w:gutter=\"0\"/></w:sectPr></w:body></w:document>"
    );
    let heading = |id: &str, name: &str, size: u32| {
        format!("<w:style w:type=\"paragraph\" w:styleId=\"{id}\"><w:name w:val=\"{name}\"/><w:basedOn w:val=\"Normal\"/><w:next w:val=\"Normal\"/><w:qFormat/>\
<w:pPr><w:keepNext/><w:spacing w:before=\"240\" w:after=\"80\"/><w:outlineLvl w:val=\"{}\"/></w:pPr><w:rPr><w:b/><w:sz w:val=\"{size}\"/></w:rPr></w:style>",
            id.chars().last().and_then(|c| c.to_digit(10)).unwrap_or(1) - 1)
    };
    let styles = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:styles xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
<w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii=\"Calibri\" w:hAnsi=\"Calibri\"/><w:sz w:val=\"22\"/></w:rPr></w:rPrDefault>\
<w:pPrDefault><w:pPr><w:spacing w:after=\"120\" w:line=\"264\" w:lineRule=\"auto\"/></w:pPr></w:pPrDefault></w:docDefaults>\
<w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\"><w:name w:val=\"Normal\"/><w:qFormat/></w:style>\
{}{}{}<w:style w:type=\"table\" w:styleId=\"TableGrid\"><w:name w:val=\"Table Grid\"/></w:style></w:styles>",
        heading("Heading1", "heading 1", 36),
        heading("Heading2", "heading 2", 30),
        heading("Heading3", "heading 3", 26)
    );
    let entries: Vec<(String, Vec<u8>)> = vec![
        ("[Content_Types].xml".into(), "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>\
<Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\
<Override PartName=\"/word/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml\"/></Types>".into()),
        ("_rels/.rels".into(), "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>".into()),
        ("word/_rels/document.xml.rels".into(), "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/></Relationships>".into()),
        ("word/document.xml".into(), document.into_bytes()),
        ("word/styles.xml".into(), styles.into_bytes()),
    ];
    zip_write(path, &entries)?;
    Ok(format!("Wrote {} (Word document from markdown)", path.display()))
}

#[tool_router(router = office_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Create a PDF from markdown, or modify an existing PDF's pages.\n\
CREATE: content = markdown string (HTML/CSS allowed; images as <img src=\"/abs/path.png\"> or ![](/abs/path.png); \
page break: <div style=\"page-break-before: always;\"></div> or <!-- pagebreak -->). path = the new file.\n\
MODIFY: content = list of operations, output_path = a different file: {\"type\":\"delete\",\"pageIndexes\":[0,2]} · \
{\"type\":\"insert\",\"pageIndex\":1,\"markdown\":\"# New page\"} · {\"type\":\"insert\",\"pageIndex\":0,\"sourcePdfPath\":\"/abs/other.pdf\"}. \
Page indexes are 0-based and refer to the original document. Rendering uses LibreOffice.")]
    async fn write_pdf(&self, Parameters(a): Parameters<WritePdfArgs>) -> ToolResult {
        let path = self.resolve_path(&a.path)?;
        let out = match &a.output_path {
            Some(o) => Some(self.resolve_path(o)?),
            None => None,
        };
        match &a.content {
            Value::String(md) => {
                let target = out.unwrap_or(path.clone());
                if let Some(d) = target.parent() {
                    std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
                }
                markdown_to_pdf(md, &target).await?;
                let pages = pdf_pages(&target).await.unwrap_or(0);
                ok_json(&json!({"created": target.display().to_string(), "pages": pages}))
            }
            Value::Array(ops) => {
                let out = out.ok_or("modifying a PDF needs output_path (a different file)")?;
                if out == path {
                    return err("output_path must differ from path");
                }
                let dir = tmpdir("pdfedit")?;
                let result = async {
                    let orig = split_pages(&path, &dir, "orig").await?;
                    let mut delete: Vec<usize> = vec![];
                    let mut inserts: Vec<(usize, Vec<PathBuf>)> = vec![];
                    for (k, op) in ops.iter().enumerate() {
                        match op.get("type").and_then(|t| t.as_str()) {
                            Some("delete") => {
                                for i in op.get("pageIndexes").and_then(|v| v.as_array()).ok_or(format!("op {k}: delete needs pageIndexes"))? {
                                    let i = i.as_u64().ok_or(format!("op {k}: page index must be a number"))? as usize;
                                    if i >= orig.len() {
                                        return Err(format!("op {k}: page {i} does not exist ({} pages)", orig.len()));
                                    }
                                    delete.push(i);
                                }
                            }
                            Some("insert") => {
                                let at = op.get("pageIndex").and_then(|v| v.as_u64()).ok_or(format!("op {k}: insert needs pageIndex"))? as usize;
                                let src = if let Some(md) = op.get("markdown").and_then(|v| v.as_str()) {
                                    let p = dir.join(format!("ins{k}.pdf"));
                                    markdown_to_pdf(md, &p).await?;
                                    p
                                } else if let Some(s) = op.get("sourcePdfPath").and_then(|v| v.as_str()) {
                                    self.resolve_path(s)?
                                } else {
                                    return Err(format!("op {k}: insert needs markdown or sourcePdfPath"));
                                };
                                inserts.push((at.min(orig.len()), split_pages(&src, &dir, &format!("ins{k}p")).await?));
                            }
                            other => return Err(format!("op {k}: unknown type {other:?} (delete or insert)")),
                        }
                    }
                    let mut seq: Vec<PathBuf> = vec![];
                    for i in 0..=orig.len() {
                        for (at, pages) in &inserts {
                            if *at == i {
                                seq.extend(pages.iter().cloned());
                            }
                        }
                        if i < orig.len() && !delete.contains(&i) {
                            seq.push(orig[i].clone());
                        }
                    }
                    if seq.is_empty() {
                        return Err("that would leave no pages".to_string());
                    }
                    if let Some(d) = out.parent() {
                        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
                    }
                    let mut args: Vec<String> = seq.iter().map(|p| p.to_string_lossy().to_string()).collect();
                    args.push(out.to_string_lossy().to_string());
                    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    if seq.len() == 1 {
                        std::fs::copy(&seq[0], &out).map_err(|e| e.to_string())?;
                    } else {
                        run("pdfunite", &refs).await?;
                    }
                    Ok(json!({"original": path.display().to_string(), "output": out.display().to_string(),
                        "pages_before": orig.len(), "pages_after": seq.len()}))
                }
                .await;
                let _ = std::fs::remove_dir_all(&dir);
                ok_json(&result?)
            }
            _ => err("content must be a markdown string (create) or a list of operations (modify)"),
        }
    }
}

/// Image block for read_multiple_files and URLs.
pub fn image_block(bytes: Vec<u8>, mime: &str) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::image(base64::engine::general_purpose::STANDARD.encode(bytes), mime)])
}
