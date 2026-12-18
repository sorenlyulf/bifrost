//! LCSC / JLCPCB parts: search (jlcsearch.tscircuit.com), part data
//! (EasyEDA's public component API), and conversion of EasyEDA symbols and
//! footprints into the project's own KiCad libraries (`lcsc`).

use crate::kicad::sexpr::{self, a, l, n, s, Sx};
use serde_json::Value;
use std::path::{Path, PathBuf};

const SEARCH: &str = "https://jlcsearch.tscircuit.com";
const EASYEDA: &str = "https://easyeda.com/api/products";
/// EasyEDA unit: 10 mil.
const U: f64 = 0.254;
pub const LIB: &str = "lcsc";

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("bifrost-kicad/0.2")
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap()
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Hit {
    pub lcsc: String,
    pub mfr: String,
    pub package: String,
    pub description: String,
    pub stock: Option<i64>,
    pub price: Option<f64>,
    pub class: &'static str,
}

fn hit(v: &Value) -> Option<Hit> {
    let lcsc = v.get("lcsc")?.as_i64()?;
    let price = v.get("price1").and_then(|p| p.as_f64()).or_else(|| {
        v.get("price")?.as_str()?.split(',').next()?.split(':').nth(1)?.parse().ok()
    });
    let class = if v.get("is_basic").and_then(|b| b.as_bool()) == Some(true) {
        "Basic"
    } else if v.get("is_preferred").and_then(|b| b.as_bool()) == Some(true) {
        "Preferred"
    } else {
        "Extended"
    };
    Some(Hit {
        lcsc: format!("C{lcsc}"),
        mfr: v.get("mfr").and_then(|m| m.as_str()).unwrap_or("").to_string(),
        package: v.get("package").and_then(|m| m.as_str()).unwrap_or("").to_string(),
        description: v.get("description").and_then(|m| m.as_str()).unwrap_or("").to_string(),
        stock: v.get("stock").and_then(|m| m.as_i64()),
        price,
        class,
    })
}

fn rank(hits: &mut [Hit]) {
    let k = |h: &Hit| match h.class {
        "Basic" => 0,
        "Preferred" => 1,
        _ => 2,
    };
    hits.sort_by(|a, b| k(a).cmp(&k(b)).then(b.stock.unwrap_or(0).cmp(&a.stock.unwrap_or(0))));
}

async fn get_list(path: &str, params: &[(&str, String)]) -> Result<Vec<Hit>, String> {
    let r = client()
        .get(format!("{SEARCH}/{path}"))
        .query(params)
        .send()
        .await
        .map_err(|e| format!("parts search unavailable: {e}"))?;
    let v: Value = r.json().await.map_err(|e| format!("parts search: bad reply: {e}"))?;
    let list = v.as_object().and_then(|o| o.values().find_map(|x| x.as_array())).cloned().unwrap_or_default();
    Ok(list.iter().filter_map(hit).collect())
}

/// Free-text search, best (basic, in stock) first.
pub async fn search(query: &str, package: Option<&str>, limit: usize) -> Result<Vec<Hit>, String> {
    let mut params = vec![("search", query.to_string()), ("limit", "100".to_string())];
    if let Some(p) = package {
        params.push(("package", p.to_string()));
    }
    let mut hits = get_list("components/list.json", &params).await?;
    rank(&mut hits);
    hits.truncate(limit);
    Ok(hits)
}

/// Value like "10k", "4.7k", "100R", "1M", "2k2" in ohms.
fn ohms(v: &str) -> Option<f64> {
    let t = v.trim().trim_end_matches(['Ω', 'Ω']).trim_end_matches("ohm").trim_end_matches("Ohm");
    let re = regex::Regex::new(r"^(\d+(?:\.\d+)?)([RrKkMm]?)(\d*)$").ok()?;
    let c = re.captures(t)?;
    let base: f64 = c[1].parse().ok()?;
    let mult = match &c[2] {
        "k" | "K" => 1e3,
        "M" | "m" => 1e6,
        _ => 1.0,
    };
    let frac: f64 = if c[3].is_empty() { 0.0 } else { format!("0.{}", &c[3]).parse().ok()? };
    Some((base + frac) * mult)
}

/// Value like "100nF", "10uF", "4.7µF", "22p" in farads.
fn farads(v: &str) -> Option<f64> {
    let re = regex::Regex::new(r"^(\d+(?:\.\d+)?)\s*([pnuµm])F?$").ok()?;
    let c = re.captures(v.trim())?;
    let base: f64 = c[1].parse().ok()?;
    Some(base
        * match &c[2] {
            "p" => 1e-12,
            "n" => 1e-9,
            "u" | "µ" => 1e-6,
            _ => 1e-3,
        })
}

/// Turn a spec ("10k 0402", "100nF 0603", "red LED 0805", "AMS1117-3.3") into an LCSC part.
pub async fn resolve_spec(spec: &str) -> Result<Hit, String> {
    let words: Vec<&str> = spec.split_whitespace().collect();
    let pkg_re = regex::Regex::new(r"(?i)^(0201|0402|0603|0805|1206|1210|1812|2010|2512|SOT-?\d+(-\d+)?|SOD-?\d+\w*|SOIC-?\d+|TSSOP-?\d+|QFN-?\d+|SMA|SMB|SMC|DO-\d+\w*)$").unwrap();
    let package = words.iter().find(|w| pkg_re.is_match(w)).map(|w| w.to_uppercase());
    let rest: Vec<&str> = words.iter().copied().filter(|w| !pkg_re.is_match(w)).collect();
    let low = spec.to_lowercase();
    let mut hits = vec![];
    if let Some(r) = rest.first().and_then(|w| if low.contains("led") || low.contains("ferrite") { None } else { ohms(w) }) {
        let mut p = vec![("resistance", format!("{r}")), ("limit", "200".into())];
        if let Some(pk) = &package {
            p.push(("package", pk.clone()));
        }
        hits = get_list("resistors/list.json", &p).await?;
        hits.retain(|h| h.description.contains("Resistor"));
    } else if let Some(f) = rest.first().and_then(|w| farads(w)) {
        let mut p = vec![("capacitance", format!("{f:e}")), ("limit", "200".into())];
        if let Some(pk) = &package {
            p.push(("package", pk.clone()));
        }
        hits = get_list("capacitors/list.json", &p).await?;
    }
    if hits.is_empty() {
        hits = search(&rest.join(" "), package.as_deref(), 100).await?;
        // every word should appear somewhere
        let keep: Vec<Hit> = hits
            .iter()
            .filter(|h| {
                let hay = format!("{} {} {}", h.mfr, h.description, h.package).to_lowercase();
                rest.iter().all(|w| hay.contains(&w.to_lowercase()))
            })
            .cloned()
            .collect();
        if !keep.is_empty() {
            hits = keep;
        }
    }
    if let Some(pk) = &package {
        hits.retain(|h| h.package.to_uppercase().contains(pk.as_str()));
    }
    hits.retain(|h| h.class == "Basic" || h.stock.unwrap_or(0) > 0);
    rank(&mut hits);
    hits.into_iter().next().ok_or_else(|| format!("no LCSC part in stock matches '{spec}'; try parts_search"))
}

// ---------- EasyEDA part data ----------

pub struct PartData {
    pub lcsc: String,
    pub json: Value,
}

pub async fn fetch(lcsc: &str) -> Result<PartData, String> {
    let lcsc = lcsc.trim().to_uppercase();
    if !lcsc.starts_with('C') || lcsc[1..].parse::<u64>().is_err() {
        return Err(format!("'{lcsc}' is not an LCSC part number (C followed by digits)"));
    }
    let r = client()
        .get(format!("{EASYEDA}/{lcsc}/components"))
        .query(&[("version", "6.4.19.5")])
        .send()
        .await
        .map_err(|e| format!("EasyEDA unavailable: {e}"))?;
    let v: Value = r.json().await.map_err(|e| format!("EasyEDA: bad reply: {e}"))?;
    if v.get("success").and_then(|b| b.as_bool()) != Some(true) || v.get("result").is_none_or(|r| r.is_null()) {
        return Err(format!("EasyEDA has no symbol/footprint for {lcsc}"));
    }
    Ok(PartData { lcsc, json: v["result"].clone() })
}

impl PartData {
    fn para(&self, k: &str) -> String {
        self.json["dataStr"]["head"]["c_para"][k].as_str().unwrap_or("").to_string()
    }
    pub fn mpn(&self) -> String {
        let m = self.para("Manufacturer Part");
        if m.is_empty() {
            self.para("name")
        } else {
            m
        }
    }
    pub fn value(&self) -> String {
        let v = self.para("Value");
        if v.is_empty() {
            self.mpn()
        } else {
            v.replace("Ω", "").trim().to_string()
        }
    }
    pub fn manufacturer(&self) -> String {
        self.para("Manufacturer")
    }
    pub fn class(&self) -> String {
        let c = self.para("JLCPCB Part Class");
        c.replace(" Part", "")
    }
    pub fn description(&self) -> String {
        let d = self.json["description"].as_str().unwrap_or("").trim().to_string();
        if !d.is_empty() {
            return d;
        }
        let tags: Vec<&str> = self.json["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).collect();
        format!("{} {}", self.mpn(), tags.join(", ")).trim().to_string()
    }
    pub fn datasheet(&self) -> String {
        self.json["packageDetail"]["dataStr"]["head"]["c_para"]["link"].as_str().unwrap_or("").to_string()
    }
    pub fn package(&self) -> String {
        self.json["packageDetail"]["title"].as_str().unwrap_or("").to_string()
    }
}

pub fn sanitize(s: &str) -> String {
    let t: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.+".contains(c) { c } else { '_' }).collect();
    t.trim_matches('_').to_string()
}

fn f(parts: &[&str], i: usize) -> f64 {
    parts.get(i).and_then(|v| v.trim().parse().ok()).unwrap_or(0.0)
}

fn layer_map(id: &str) -> Option<&'static str> {
    Some(match id {
        "3" => "F.SilkS",
        "4" => "B.SilkS",
        "12" => "Dwgs.User",
        "13" => "F.Fab",
        "14" => "B.Fab",
        "99" => "F.Fab",
        _ => return None,
    })
}

/// Points of an SVG-ish path made of M/L (+ Z); arcs reduced to endpoints.
fn path_points(p: &str) -> Vec<(f64, f64)> {
    let toks: Vec<&str> = p.split(|c: char| c.is_whitespace() || c == ',').filter(|t| !t.is_empty()).collect();
    let mut pts = vec![];
    let mut i = 0;
    while i < toks.len() {
        match toks[i] {
            "M" | "L" => {
                if i + 2 < toks.len() + 1 {
                    if let (Ok(x), Ok(y)) = (toks.get(i + 1).unwrap_or(&"").parse(), toks.get(i + 2).unwrap_or(&"").parse()) {
                        pts.push((x, y));
                    }
                }
                i += 3;
            }
            "A" => {
                if let (Some(x), Some(y)) = (toks.get(i + 6).and_then(|v| v.parse().ok()), toks.get(i + 7).and_then(|v| v.parse().ok())) {
                    pts.push((x, y));
                }
                i += 8;
            }
            "Z" | "z" => i += 1,
            t => {
                // implicit L
                if let (Ok(x), Some(Ok(y))) = (t.parse::<f64>(), toks.get(i + 1).map(|v| v.parse::<f64>())) {
                    pts.push((x, y));
                    i += 2;
                } else {
                    i += 1;
                }
            }
        }
    }
    pts
}

/// SVG arc "M x1 y1 A rx ry rot large sweep x2 y2" -> (start, mid, end).
fn svg_arc(p: &str) -> Option<((f64, f64), (f64, f64), (f64, f64))> {
    let toks: Vec<f64> = p
        .replace(['M', 'A', ','], " ")
        .split_whitespace()
        .filter_map(|t| t.parse().ok())
        .collect();
    if toks.len() < 9 {
        return None;
    }
    let (x1, y1, rx, _ry, _rot, large, sweep, x2, y2) = (toks[0], toks[1], toks[2].abs(), toks[3], toks[4], toks[5] != 0.0, toks[6] != 0.0, toks[7], toks[8]);
    let (dx, dy) = ((x2 - x1) / 2.0, (y2 - y1) / 2.0);
    let d2 = dx * dx + dy * dy;
    if d2 == 0.0 {
        return None;
    }
    let r = rx.max(d2.sqrt());
    let h = ((r * r - d2) / d2).max(0.0).sqrt();
    let sign = if large == sweep { -1.0 } else { 1.0 };
    let (mx, my) = ((x1 + x2) / 2.0, (y1 + y2) / 2.0);
    let (cx, cy) = (mx + sign * h * -dy, my + sign * h * dx);
    let a1 = (y1 - cy).atan2(x1 - cx);
    let mut a2 = (y2 - cy).atan2(x2 - cx);
    // sweep=1: positive angle direction (clockwise on screen, y down)
    if sweep && a2 < a1 {
        a2 += std::f64::consts::TAU;
    }
    if !sweep && a2 > a1 {
        a2 -= std::f64::consts::TAU;
    }
    let am = (a1 + a2) / 2.0;
    Some(((x1, y1), (cx + r * am.cos(), cy + r * am.sin()), (x2, y2)))
}

fn stroke(w: f64) -> Sx {
    l("stroke", vec![l("width", vec![n(w)]), l("type", vec![a("solid")])])
}

// ---------- footprint ----------

pub fn footprint(part: &PartData, name: &str) -> Result<Sx, String> {
    let ds = &part.json["packageDetail"]["dataStr"];
    let ox = ds["head"]["x"].as_f64().unwrap_or(0.0);
    let oy = ds["head"]["y"].as_f64().unwrap_or(0.0);
    let mm = |x: f64, y: f64| (((x - ox) * U * 1e4).round() / 1e4, ((y - oy) * U * 1e4).round() / 1e4);
    let shapes = ds["shape"].as_array().ok_or("EasyEDA footprint has no shapes")?;
    let mut items: Vec<Sx> = vec![];
    let mut th = false;
    let mut bb = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut grow = |x: f64, y: f64| bb = (bb.0.min(x), bb.1.min(y), bb.2.max(x), bb.3.max(y));
    for sh in shapes.iter().filter_map(|v| v.as_str()) {
        let p: Vec<&str> = sh.split('~').collect();
        match p[0] {
            "PAD" => {
                let shape = p[1];
                let (x, y) = mm(f(&p, 2), f(&p, 3));
                let (mut w, mut h) = (f(&p, 4) * U, f(&p, 5) * U);
                let layer = p.get(6).copied().unwrap_or("1");
                let num = p.get(8).copied().unwrap_or("");
                let hole_r = f(&p, 9) * U;
                let rot = f(&p, 11);
                let hole_len = f(&p, 13) * U;
                let plated = p.get(15).copied() != Some("N");
                let r90 = (rot % 180.0 - 90.0).abs() < 0.01;
                let axis = rot % 90.0 == 0.0;
                if r90 && shape != "POLYGON" {
                    std::mem::swap(&mut w, &mut h);
                }
                let (kind, layers): (&str, Vec<&str>) = match layer {
                    "11" => {
                        th = true;
                        (if plated { "thru_hole" } else { "np_thru_hole" }, vec!["*.Cu", "*.Mask"])
                    }
                    "2" => ("smd", vec!["B.Cu", "B.Paste", "B.Mask"]),
                    _ => ("smd", vec!["F.Cu", "F.Paste", "F.Mask"]),
                };
                let mut pad = vec![s(num), a(kind)];
                let poly_pts: Vec<(f64, f64)> =
                    p.get(10).map(|v| path_points(&format!("M {v}"))).unwrap_or_default().into_iter().map(|(px, py)| mm(px, py)).collect();
                let custom = shape == "POLYGON" || (!axis && shape == "RECT" && poly_pts.len() >= 3);
                let kshape = if custom {
                    "custom"
                } else {
                    match shape {
                        "ELLIPSE" => "circle",
                        "OVAL" => "oval",
                        _ => "rect",
                    }
                };
                pad.push(a(kshape));
                let ang = if axis || custom { 0.0 } else { (360.0 - rot) % 360.0 };
                pad.push(l("at", if ang == 0.0 { vec![n(x), n(y)] } else { vec![n(x), n(y), n(ang)] }));
                if custom {
                    let rel: Vec<Sx> = poly_pts.iter().map(|(px, py)| l("xy", vec![n(px - x), n(py - y)])).collect();
                    let m = poly_pts.iter().fold(0.1f64, |m, (px, py)| m.max((px - x).abs()).max((py - y).abs())) * 0.2;
                    pad.push(l("size", vec![n(m.max(0.1)), n(m.max(0.1))]));
                    if hole_r > 0.0 {
                        pad.push(l("drill", vec![n(hole_r * 2.0)]));
                    }
                    pad.push(Sx::List(std::iter::once(a("layers")).chain(layers.iter().map(|x| s(x))).collect()));
                    pad.push(l("options", vec![l("clearance", vec![a("outline")]), l("anchor", vec![a("circle")])]));
                    pad.push(l("primitives", vec![l("gr_poly", vec![l("pts", rel), l("width", vec![n(0.0)]), l("fill", vec![a("yes")])])]));
                    for (px, py) in &poly_pts {
                        grow(*px, *py);
                    }
                } else {
                    let (w2, h2) = if kshape == "circle" { (w.max(h), w.max(h)) } else { (w, h) };
                    pad.push(l("size", vec![n(w2), n(h2)]));
                    if hole_r > 0.0 {
                        if hole_len > 0.0 {
                            let d = hole_r * 2.0;
                            let (dw, dh) = if w2 >= h2 { (hole_len.max(d), d) } else { (d, hole_len.max(d)) };
                            pad.push(l("drill", vec![a("oval"), n(dw), n(dh)]));
                        } else {
                            pad.push(l("drill", vec![n(hole_r * 2.0)]));
                        }
                    }
                    pad.push(Sx::List(std::iter::once(a("layers")).chain(layers.iter().map(|x| s(x))).collect()));
                    grow(x - w2 / 2.0, y - h2 / 2.0);
                    grow(x + w2 / 2.0, y + h2 / 2.0);
                }
                pad.push(sexpr::uuid());
                items.push(l("pad", pad));
            }
            "HOLE" => {
                let (x, y) = mm(f(&p, 1), f(&p, 2));
                let d = f(&p, 3) * U * 2.0;
                th = true;
                items.push(l(
                    "pad",
                    vec![s(""), a("np_thru_hole"), a("circle"), l("at", vec![n(x), n(y)]), l("size", vec![n(d), n(d)]), l("drill", vec![n(d)]), l("layers", vec![s("*.Cu"), s("*.Mask")]), sexpr::uuid()],
                ));
                grow(x - d / 2.0, y - d / 2.0);
                grow(x + d / 2.0, y + d / 2.0);
            }
            "TRACK" => {
                let Some(layer) = p.get(2).and_then(|id| layer_map(id)) else { continue };
                let w = f(&p, 1) * U;
                let pts: Vec<(f64, f64)> = p.get(4).map(|v| path_points(&format!("M {v}"))).unwrap_or_default().into_iter().map(|(x, y)| mm(x, y)).collect();
                for wnd in pts.windows(2) {
                    items.push(l("fp_line", vec![l("start", vec![n(wnd[0].0), n(wnd[0].1)]), l("end", vec![n(wnd[1].0), n(wnd[1].1)]), stroke(w), l("layer", vec![s(layer)]), sexpr::uuid()]));
                    if layer.ends_with("SilkS") {
                        grow(wnd[0].0, wnd[0].1);
                        grow(wnd[1].0, wnd[1].1);
                    }
                }
            }
            "CIRCLE" => {
                let Some(layer) = p.get(5).and_then(|id| layer_map(id)) else { continue };
                let (cx, cy) = mm(f(&p, 1), f(&p, 2));
                let r = f(&p, 3) * U;
                items.push(l("fp_circle", vec![l("center", vec![n(cx), n(cy)]), l("end", vec![n(cx + r), n(cy)]), stroke(f(&p, 4) * U), l("fill", vec![a("no")]), l("layer", vec![s(layer)]), sexpr::uuid()]));
            }
            "ARC" => {
                let Some(layer) = p.get(2).and_then(|id| layer_map(id)) else { continue };
                if let Some((st, md, en)) = p.get(4).and_then(|path| svg_arc(path)) {
                    let (st, md, en) = (mm(st.0, st.1), mm(md.0, md.1), mm(en.0, en.1));
                    items.push(l("fp_arc", vec![l("start", vec![n(st.0), n(st.1)]), l("mid", vec![n(md.0), n(md.1)]), l("end", vec![n(en.0), n(en.1)]), stroke(f(&p, 1) * U), l("layer", vec![s(layer)]), sexpr::uuid()]));
                }
            }
            "SOLIDREGION" => {
                let Some(layer) = p.get(1).and_then(|id| layer_map(id)) else { continue };
                if !layer.ends_with("SilkS") {
                    continue;
                }
                let pts: Vec<Sx> = p.get(3).map(|v| path_points(v)).unwrap_or_default().into_iter().map(|(x, y)| {
                    let (x, y) = mm(x, y);
                    l("xy", vec![n(x), n(y)])
                }).collect();
                if pts.len() >= 3 {
                    items.push(l("fp_poly", vec![l("pts", pts), stroke(0.0), l("fill", vec![a("yes")]), l("layer", vec![s(layer)]), sexpr::uuid()]));
                }
            }
            _ => {}
        }
    }
    if bb.0 > bb.2 {
        return Err("EasyEDA footprint has no pads".into());
    }
    let m = 0.25;
    let (x0, y0, x1, y1) = (((bb.0 - m) * 100.0).floor() / 100.0, ((bb.1 - m) * 100.0).floor() / 100.0, ((bb.2 + m) * 100.0).ceil() / 100.0, ((bb.3 + m) * 100.0).ceil() / 100.0);
    let text = |name: &str, val: &str, y: f64, layer: &str, hide: bool| {
        let mut v = vec![s(name), s(val), l("at", vec![n(0.0), n(y), n(0.0)]), l("layer", vec![s(layer)])];
        if hide {
            v.push(l("hide", vec![a("yes")]));
        }
        v.push(sexpr::uuid());
        v.push(l("effects", vec![l("font", vec![l("size", vec![n(1.0), n(1.0)]), l("thickness", vec![n(0.15)])])]));
        l("property", v)
    };
    let mut fp = vec![
        s(name),
        l("version", vec![a("20241229")]),
        l("generator", vec![s("bifrost")]),
        l("layer", vec![s("F.Cu")]),
        l("descr", vec![s(&format!("{} {} ({}) — converted from the EasyEDA/LCSC library by Bifrost", part.mpn(), part.package(), part.lcsc))]),
        l("tags", vec![s(&format!("{} {} LCSC", part.lcsc, part.mpn()))]),
        text("Reference", "REF**", y0 - 1.0, "F.SilkS", false),
        text("Value", &part.value(), y1 + 1.0, "F.Fab", false),
        text("Datasheet", &part.datasheet(), 0.0, "F.Fab", true),
        text("Description", &part.description(), 0.0, "F.Fab", true),
        l("attr", vec![a(if th { "through_hole" } else { "smd" })]),
    ];
    fp.extend(items);
    fp.push(l("fp_rect", vec![l("start", vec![n(x0), n(y0)]), l("end", vec![n(x1), n(y1)]), stroke(0.05), l("fill", vec![a("no")]), l("layer", vec![s("F.CrtYd")]), sexpr::uuid()]));
    Ok(l("footprint", fp))
}

// ---------- symbol ----------

pub fn symbol(part: &PartData, name: &str, fp_id: &str) -> Result<Sx, String> {
    let units: Vec<&Value> = match part.json["subparts"].as_array() {
        Some(sp) if !sp.is_empty() => sp.iter().map(|u| &u["dataStr"]).collect(),
        _ => vec![&part.json["dataStr"]],
    };
    // grid offset from the first pin of the first unit
    let mut body: Vec<Sx> = vec![];
    let desc = format!("{} {} {}", part.description(), part.json["title"].as_str().unwrap_or(""), part.json["lcsc"]["url"].as_str().unwrap_or("")).to_lowercase();
    let regulator = ["regulator", "ldo", "dc-dc", "buck", "boost", "converter"].iter().any(|w| desc.contains(w));
    let mut all_hidden_names = true;
    let mut driven: std::collections::HashSet<String> = Default::default();
    let mut pin_count = 0;
    for (ui, ds) in units.iter().enumerate() {
        let ox = ds["head"]["x"].as_f64().unwrap_or(0.0);
        let oy = ds["head"]["y"].as_f64().unwrap_or(0.0);
        let shapes: Vec<&str> = ds["shape"].as_array().map(|v| v.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        let first_pin = shapes.iter().find(|s| s.starts_with("P~")).map(|s| {
            let p: Vec<&str> = s.split("^^").next().unwrap_or("").split('~').collect();
            ((f(&p, 4) - ox) * U, -(f(&p, 5) - oy) * U)
        });
        let (gx, gy) = first_pin.map(|(x, y)| (x - (x / 2.54).round() * 2.54, y - (y / 2.54).round() * 2.54)).unwrap_or((0.0, 0.0));
        let mm = |x: f64, y: f64| {
            let px = ((x - ox) * U - gx) * 1e4;
            let py = (-(y - oy) * U - gy) * 1e4;
            (px.round() / 1e4, py.round() / 1e4)
        };
        let mut graphics = vec![];
        let mut pins = vec![];
        for sh in &shapes {
            let segs: Vec<&str> = sh.split("^^").collect();
            let p: Vec<&str> = segs[0].split('~').collect();
            match p[0] {
                "P" => {
                    pin_count += 1;
                    let (x, y) = mm(f(&p, 4), f(&p, 5));
                    let number = segs.get(4).and_then(|s| s.split('~').nth(4)).filter(|v| !v.is_empty()).unwrap_or(p.get(3).copied().unwrap_or("")).to_string();
                    let name_seg: Vec<&str> = segs.get(3).map(|s| s.split('~').collect()).unwrap_or_default();
                    let mut pname = name_seg.get(4).copied().unwrap_or("").to_string();
                    let shown = name_seg.first().is_some_and(|v| *v != "0");
                    if pname.is_empty() || pname == number {
                        pname = "~".into();
                    }
                    if shown && pname != "~" {
                        all_hidden_names = false;
                    }
                    // direction from the path: "M x y h dx" / "v dy" / "L x2 y2"
                    let path = segs.get(2).and_then(|s| s.split('~').next()).unwrap_or("");
                    let toks: Vec<&str> = path.split_whitespace().collect();
                    let (mut dx, mut dy) = (0.0, 0.0);
                    if let Some(i) = toks.iter().position(|t| *t == "h" || t.starts_with('h')) {
                        dx = toks[i].trim_start_matches('h').parse().ok().or_else(|| toks.get(i + 1).and_then(|v| v.parse().ok())).unwrap_or(0.0);
                    } else if let Some(i) = toks.iter().position(|t| *t == "v" || t.starts_with('v')) {
                        dy = toks[i].trim_start_matches('v').parse().ok().or_else(|| toks.get(i + 1).and_then(|v| v.parse().ok())).unwrap_or(0.0);
                    } else if let Some(i) = toks.iter().position(|t| *t == "L") {
                        let (sx, sy) = (toks.get(1).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0), toks.get(2).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0));
                        dx = toks.get(i + 1).and_then(|v| v.parse::<f64>().ok()).unwrap_or(sx) - sx;
                        dy = toks.get(i + 2).and_then(|v| v.parse::<f64>().ok()).unwrap_or(sy) - sy;
                    }
                    let len = ((dx * dx + dy * dy).sqrt() * U * 100.0).round() / 100.0;
                    // body direction in symbol coords (y up)
                    let ang = if dx.abs() >= dy.abs() {
                        if dx < 0.0 { 180.0 } else { 0.0 }
                    } else if dy > 0.0 {
                        270.0
                    } else {
                        90.0
                    };
                    // passive keeps ERC quiet; a regulator's output drives its net
                    let up = pname.to_uppercase();
                    let etype = if regulator && driven.insert(up.clone()) && regex::Regex::new(r"^(V_?OUT|VO|OUT(PUT)?)\d*$").unwrap().is_match(&up) {
                        "power_out"
                    } else {
                        "passive"
                    };
                    pins.push(l(
                        "pin",
                        vec![
                            a(etype),
                            a("line"),
                            l("at", vec![n(x), n(y), n(ang)]),
                            l("length", vec![n(len.max(1.27))]),
                            l("name", vec![s(&pname), l("effects", vec![l("font", vec![l("size", vec![n(1.0), n(1.0)])])])]),
                            l("number", vec![s(&number), l("effects", vec![l("font", vec![l("size", vec![n(1.0), n(1.0)])])])]),
                        ],
                    ));
                }
                "R" => {
                    let (x, y) = mm(f(&p, 1), f(&p, 2));
                    let (x2, y2) = mm(f(&p, 1) + f(&p, 5), f(&p, 2) + f(&p, 6));
                    graphics.push(l("rectangle", vec![l("start", vec![n(x), n(y)]), l("end", vec![n(x2), n(y2)]), stroke(0.254), l("fill", vec![l("type", vec![a("background")])])]));
                }
                "E" => {
                    let (cx, cy) = mm(f(&p, 1), f(&p, 2));
                    graphics.push(l("circle", vec![l("center", vec![n(cx), n(cy)]), l("radius", vec![n(f(&p, 3) * U)]), stroke(0.254), l("fill", vec![l("type", vec![a("none")])])]));
                }
                "PL" | "PG" => {
                    let pts: Vec<Sx> = path_points(&format!("M {}", p.get(1).unwrap_or(&""))).into_iter().map(|(x, y)| {
                        let (x, y) = mm(x, y);
                        l("xy", vec![n(x), n(y)])
                    }).collect();
                    let mut pts = pts;
                    if p[0] == "PG" {
                        if let Some(first) = pts.first().cloned() {
                            pts.push(first);
                        }
                    }
                    if pts.len() >= 2 {
                        graphics.push(l("polyline", vec![l("pts", pts), stroke(0.254), l("fill", vec![l("type", vec![a(if p[0] == "PG" { "outline" } else { "none" })])])]));
                    }
                }
                "PT" => {
                    let pts: Vec<Sx> = path_points(p.get(1).unwrap_or(&"")).into_iter().map(|(x, y)| {
                        let (x, y) = mm(x, y);
                        l("xy", vec![n(x), n(y)])
                    }).collect();
                    if pts.len() >= 2 {
                        graphics.push(l("polyline", vec![l("pts", pts), stroke(0.254), l("fill", vec![l("type", vec![a("none")])])]));
                    }
                }
                "A" => {
                    if let Some((st, md, en)) = p.get(1).and_then(|path| svg_arc(path)) {
                        let (st, md, en) = (mm(st.0, st.1), mm(md.0, md.1), mm(en.0, en.1));
                        graphics.push(l("arc", vec![l("start", vec![n(st.0), n(st.1)]), l("mid", vec![n(md.0), n(md.1)]), l("end", vec![n(en.0), n(en.1)]), stroke(0.254), l("fill", vec![l("type", vec![a("none")])])]));
                    }
                }
                _ => {}
            }
        }
        let u = ui + 1;
        let mut sub = vec![s(&format!("{name}_{u}_1"))];
        sub.extend(graphics);
        sub.extend(pins);
        body.push(l("symbol", sub));
    }
    if pin_count == 0 {
        return Err("EasyEDA symbol has no pins".into());
    }
    let pre = part.para("pre").trim_end_matches('?').to_string();
    let pre = if pre.is_empty() { "U".to_string() } else { pre };
    let prop = |k: &str, v: &str, y: f64, hide: bool| {
        let mut items = vec![s(k), s(v), l("at", vec![n(0.0), n(y), n(0.0)])];
        if hide {
            items.push(l("hide", vec![a("yes")]));
        }
        items.push(l("effects", vec![l("font", vec![l("size", vec![n(1.27), n(1.27)])])]));
        l("property", items)
    };
    let mut sym = vec![s(name)];
    if all_hidden_names {
        sym.push(l("pin_names", vec![l("offset", vec![n(0.0)]), l("hide", vec![a("yes")])]));
    } else {
        sym.push(l("pin_names", vec![l("offset", vec![n(0.508)])]));
    }
    if pin_count <= 2 {
        sym.push(l("pin_numbers", vec![l("hide", vec![a("yes")])]));
    }
    for (k, v) in [("exclude_from_sim", "no"), ("in_bom", "yes"), ("on_board", "yes")] {
        sym.push(l(k, vec![a(v)]));
    }
    sym.push(prop("Reference", &pre, 2.54, false));
    sym.push(prop("Value", &part.value(), -2.54, false));
    sym.push(prop("Footprint", fp_id, 0.0, true));
    sym.push(prop("Datasheet", &part.datasheet(), 0.0, true));
    sym.push(prop("Description", &part.description(), 0.0, true));
    sym.push(prop("LCSC", &part.lcsc, 0.0, true));
    sym.push(prop("MPN", &part.mpn(), 0.0, true));
    sym.push(prop("Manufacturer", &part.manufacturer(), 0.0, true));
    if !part.class().is_empty() {
        sym.push(prop("JLC Class", &part.class(), 0.0, true));
    }
    sym.push(prop("ki_keywords", &format!("{} {}", part.lcsc, part.mpn()), 0.0, true));
    sym.extend(body);
    if units.len() > 1 {
        // unit sub-symbols are already numbered
    }
    Ok(l("symbol", sym))
}

// ---------- project library ----------

fn ensure_table(project_dir: &Path, file: &str, head: &str, uri: &str) -> Result<(), String> {
    let path = project_dir.join(file);
    let mut root = match std::fs::read_to_string(&path) {
        Ok(t) => sexpr::parse(&t)?,
        Err(_) => l(head, vec![l("version", vec![n(7.0)])]),
    };
    if !root.all("lib").any(|x| x.val("name") == Some(LIB)) {
        root.push(l(
            "lib",
            vec![
                l("name", vec![s(LIB)]),
                l("type", vec![s("KiCad")]),
                l("uri", vec![s(uri)]),
                l("options", vec![s("")]),
                l("descr", vec![s("LCSC/JLCPCB parts converted from the EasyEDA library by Bifrost")]),
            ],
        ));
        std::fs::write(&path, root.pretty()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub struct Imported {
    pub symbol: String,
    pub footprint: String,
    pub part: PartData,
}

/// Import an LCSC part into `<project>/libs/lcsc.*`. Reuses an earlier import.
pub async fn import(lcsc: &str, project_dir: &Path) -> Result<Imported, String> {
    let part = fetch(lcsc).await?;
    let libs = project_dir.join("libs");
    let pretty = libs.join(format!("{LIB}.pretty"));
    std::fs::create_dir_all(&pretty).map_err(|e| e.to_string())?;
    ensure_table(project_dir, "sym-lib-table", "sym_lib_table", &format!("${{KIPRJMOD}}/libs/{LIB}.kicad_sym"))?;
    ensure_table(project_dir, "fp-lib-table", "fp_lib_table", &format!("${{KIPRJMOD}}/libs/{LIB}.pretty"))?;

    // footprint: package name, unless a different footprint already has it
    let mut fp_name = sanitize(&part.package());
    if fp_name.is_empty() {
        fp_name = part.lcsc.clone();
    }
    let mut fp = footprint(&part, &fp_name)?;
    let mut fp_path: PathBuf = pretty.join(format!("{fp_name}.kicad_mod"));
    if let Ok(existing) = std::fs::read_to_string(&fp_path) {
        if !existing.contains(&part.lcsc) && !existing.contains("generator \"bifrost\"") {
            fp_name = format!("{fp_name}_{}", part.lcsc);
            fp.set_arg(0, s(&fp_name));
            fp_path = pretty.join(format!("{fp_name}.kicad_mod"));
        }
    }
    std::fs::write(&fp_path, fp.pretty()).map_err(|e| e.to_string())?;
    let fp_id = format!("{LIB}:{fp_name}");

    let sym_name = format!("{}_{}", sanitize(&part.mpn()), part.lcsc);
    let sym = symbol(&part, &sym_name, &fp_id)?;
    let sym_path = libs.join(format!("{LIB}.kicad_sym"));
    let mut lib = match std::fs::read_to_string(&sym_path) {
        Ok(t) => sexpr::parse(&t)?,
        Err(_) => l("kicad_symbol_lib", vec![l("version", vec![a("20241209")]), l("generator", vec![s("bifrost")]), l("generator_version", vec![s("10.0")])]),
    };
    lib.items_mut().retain(|x| !(x.head() == Some("symbol") && x.arg_text(0) == Some(sym_name.as_str())));
    lib.push(sym);
    std::fs::write(&sym_path, lib.pretty()).map_err(|e| e.to_string())?;
    Ok(Imported { symbol: format!("{LIB}:{sym_name}"), footprint: fp_id, part })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn values() {
        assert_eq!(ohms("10k"), Some(10_000.0));
        assert_eq!(ohms("4k7"), Some(4_700.0));
        assert_eq!(ohms("100R"), Some(100.0));
        assert_eq!(ohms("1M"), Some(1e6));
        assert!((farads("100nF").unwrap() - 1e-7).abs() < 1e-15);
        assert!((farads("4.7uF").unwrap() - 4.7e-6).abs() < 1e-12);
        assert_eq!(farads("10k"), None);
    }
    #[test]
    fn arc_mid_on_circle() {
        let (s0, m, e) = svg_arc("M 10 0 A 10 10 0 0 1 0 10").unwrap();
        assert_eq!(s0, (10.0, 0.0));
        assert_eq!(e, (0.0, 10.0));
        let r = (m.0 * m.0 + m.1 * m.1).sqrt();
        assert!((r - 10.0).abs() < 1e-6, "{m:?}");
    }
}
