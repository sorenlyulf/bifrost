//! KiCad symbol and footprint libraries: the lib tables, loading a symbol or
//! footprint by `Library:Name`, searching, and symbol pin geometry.

use crate::kicad::sexpr::{self, Sx};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Sym,
    Fp,
}

impl Kind {
    fn file(self) -> &'static str {
        match self {
            Kind::Sym => "sym-lib-table",
            Kind::Fp => "fp-lib-table",
        }
    }
}

fn kicad_config_dir() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| crate::config::home().join(".config")).join("kicad");
    // newest version folder
    let mut best: Option<(u32, PathBuf)> = None;
    if let Ok(rd) = std::fs::read_dir(&base) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(major) = name.split('.').next().and_then(|m| m.parse::<u32>().ok()) {
                if best.as_ref().is_none_or(|(b, _)| major > *b) {
                    best = Some((major, e.path()));
                }
            }
        }
    }
    best.map(|b| b.1).unwrap_or(base.join("10.0"))
}

pub fn share_dir() -> PathBuf {
    for p in ["/usr/share/kicad", "/usr/local/share/kicad", "/opt/kicad/share/kicad"] {
        if Path::new(p).is_dir() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from("/usr/share/kicad")
}

/// Expand `${VAR}` the way KiCad does, with its stock paths as defaults.
pub fn expand_vars(uri: &str, project_dir: Option<&Path>) -> PathBuf {
    let re = regex::Regex::new(r"\$\{([A-Za-z0-9_]+)\}").unwrap();
    let out = re.replace_all(uri, |c: &regex::Captures| {
        let var = &c[1];
        if let Ok(v) = std::env::var(var) {
            return v;
        }
        if var == "KIPRJMOD" {
            return project_dir.map(|p| p.display().to_string()).unwrap_or_default();
        }
        let share = share_dir();
        if var.ends_with("_SYMBOL_DIR") {
            return share.join("symbols").display().to_string();
        }
        if var.ends_with("_FOOTPRINT_DIR") {
            return share.join("footprints").display().to_string();
        }
        if var.ends_with("_3DMODEL_DIR") {
            return share.join("3dmodels").display().to_string();
        }
        if var.ends_with("_TEMPLATE_DIR") {
            return share.join("template").display().to_string();
        }
        if var.ends_with("_3RD_PARTY") {
            let v = kicad_config_dir().file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or("10.0".into());
            return dirs::data_dir()
                .unwrap_or_default()
                .join("kicad")
                .join(v)
                .join("3rdparty")
                .display()
                .to_string();
        }
        String::new()
    });
    PathBuf::from(out.to_string())
}

/// `name -> path` for one kind of library, project table first.
pub fn table(kind: Kind, project_dir: Option<&Path>) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = vec![];
    let mut seen_tables: Vec<PathBuf> = vec![];
    fn read(
        path: &Path,
        project_dir: Option<&Path>,
        out: &mut Vec<(String, PathBuf)>,
        seen: &mut Vec<PathBuf>,
        kind: Kind,
    ) {
        let canon = path.canonicalize().unwrap_or(path.to_path_buf());
        if seen.contains(&canon) {
            return;
        }
        seen.push(canon);
        let Ok(text) = std::fs::read_to_string(path) else { return };
        let Ok(root) = sexpr::parse(&text) else { return };
        for lib in root.all("lib") {
            let (Some(name), Some(uri)) = (lib.val("name"), lib.val("uri")) else { continue };
            if lib.find("disabled").is_some() {
                continue;
            }
            let p = expand_vars(uri, project_dir);
            if lib.val("type") == Some("Table") {
                read(&p, project_dir, out, seen, kind);
            } else if !out.iter().any(|(n, _)| n == name) {
                out.push((name.to_string(), p));
            }
        }
    }
    if let Some(d) = project_dir {
        read(&d.join(kind.file()), project_dir, &mut out, &mut seen_tables, kind);
    }
    read(&kicad_config_dir().join(kind.file()), project_dir, &mut out, &mut seen_tables, kind);
    // KiCad's stock table, in case the user's table does not reach it.
    read(&share_dir().join("template").join(kind.file()), project_dir, &mut out, &mut seen_tables, kind);
    out
}

fn lib_path(kind: Kind, lib: &str, project_dir: Option<&Path>) -> Result<PathBuf, String> {
    table(kind, project_dir)
        .into_iter()
        .find(|(n, _)| n == lib)
        .map(|(_, p)| p)
        .ok_or_else(|| {
            format!(
                "{} library '{lib}' is not in any lib table (project, ~/.config/kicad, or KiCad's stock table)",
                if kind == Kind::Sym { "symbol" } else { "footprint" }
            )
        })
}

pub fn split_id(id: &str) -> Result<(&str, &str), String> {
    id.split_once(':').ok_or_else(|| format!("'{id}' is not a Library:Name id"))
}

static SYM_CACHE: OnceLock<Mutex<HashMap<PathBuf, (std::time::SystemTime, Arc<Sx>)>>> = OnceLock::new();

fn load_sym_file(path: &Path) -> Result<Arc<Sx>, String> {
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).map_err(|e| format!("{}: {e}", path.display()))?;
    let cache = SYM_CACHE.get_or_init(Default::default);
    if let Some((t, sx)) = cache.lock().get(path) {
        if *t == mtime {
            return Ok(sx.clone());
        }
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let sx = Arc::new(sexpr::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?);
    cache.lock().insert(path.to_path_buf(), (mtime, sx.clone()));
    Ok(sx)
}

/// A symbol by `Library:Name`, with `extends` flattened, named `Library:Name`
/// (ready for a schematic's lib_symbols).
pub fn load_symbol(lib_id: &str, project_dir: Option<&Path>) -> Result<Sx, String> {
    let (lib, name) = split_id(lib_id)?;
    let file = load_sym_file(&lib_path(Kind::Sym, lib, project_dir)?)?;
    let find = |n: &str| file.all("symbol").find(|s| s.arg_text(0) == Some(n)).cloned();
    let mut sym = find(name).ok_or_else(|| format!("symbol '{name}' not found in library '{lib}'"))?;
    if let Some(parent_name) = sym.val("extends").map(str::to_string) {
        let parent = find(&parent_name).ok_or_else(|| format!("{lib_id} extends missing '{parent_name}'"))?;
        let mut flat = parent.clone();
        flat.set_arg(0, sexpr::s(name));
        // child's properties win; keep parent's units, renamed
        for prop in sym.all("property") {
            let pname = prop.arg_text(0).unwrap_or("").to_string();
            match flat.property_mut(&pname) {
                Some(p) => *p = prop.clone(),
                None => flat.push(prop.clone()),
            }
        }
        for unit in flat.all_mut("symbol") {
            if let Some(u) = unit.arg_text(0).map(str::to_string) {
                if let Some(rest) = u.strip_prefix(&parent_name) {
                    unit.set_arg(0, sexpr::s(&format!("{name}{rest}")));
                }
            }
        }
        flat.items_mut().retain(|c| c.head() != Some("extends"));
        sym = flat;
    }
    sym.set_arg(0, sexpr::s(lib_id));
    Ok(sym)
}

pub fn load_footprint(lib_id: &str, project_dir: Option<&Path>) -> Result<Sx, String> {
    let (lib, name) = split_id(lib_id)?;
    let dir = lib_path(Kind::Fp, lib, project_dir)?;
    let f = dir.join(format!("{name}.kicad_mod"));
    let text = std::fs::read_to_string(&f).map_err(|_| format!("footprint '{name}' not found in library '{lib}' ({})", dir.display()))?;
    sexpr::parse(&text).map_err(|e| format!("{}: {e}", f.display()))
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct PinDef {
    pub number: String,
    pub name: String,
    pub etype: String,
    /// Connection point, symbol coordinates (y up).
    pub x: f64,
    pub y: f64,
    /// Direction from the connection point into the body, degrees.
    pub angle: f64,
    pub unit: u32,
}

/// Pins of a (flattened) symbol for `unit` (0 = all units).
pub fn pins(sym: &Sx, unit: u32) -> Vec<PinDef> {
    let base = sym.arg_text(0).unwrap_or("").rsplit(':').next().unwrap_or("").to_string();
    let mut out = vec![];
    for sub in sym.all("symbol") {
        let sub_name = sub.arg_text(0).unwrap_or("");
        let suffix = sub_name.strip_prefix(&base).unwrap_or(sub_name);
        let mut parts = suffix.trim_start_matches('_').split('_');
        let u: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let style: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1);
        if style > 1 || (unit != 0 && u != 0 && u != unit) {
            continue;
        }
        for p in sub.all("pin") {
            let Some(at) = p.find("at") else { continue };
            out.push(PinDef {
                number: p.find("number").and_then(|n| n.arg_text(0)).unwrap_or("").to_string(),
                name: p.find("name").and_then(|n| n.arg_text(0)).unwrap_or("").to_string(),
                etype: p.arg_text(0).unwrap_or("passive").to_string(),
                x: at.arg_num(0).unwrap_or(0.0),
                y: at.arg_num(1).unwrap_or(0.0),
                angle: at.arg_num(2).unwrap_or(0.0),
                unit: u,
            });
        }
    }
    out
}

/// Number of units (1 if not multi-unit).
pub fn unit_count(sym: &Sx) -> u32 {
    let base = sym.arg_text(0).unwrap_or("").rsplit(':').next().unwrap_or("").to_string();
    sym.all("symbol")
        .filter_map(|s| s.arg_text(0)?.strip_prefix(&base)?.trim_start_matches('_').split('_').next()?.parse::<u32>().ok())
        .max()
        .unwrap_or(1)
        .max(1)
}

/// Bounding box (symbol coordinates, y up) of pins and graphics: (xmin, ymin, xmax, ymax).
pub fn bbox(sym: &Sx, unit: u32) -> (f64, f64, f64, f64) {
    let mut b = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut add = |x: f64, y: f64| {
        b.0 = b.0.min(x);
        b.1 = b.1.min(y);
        b.2 = b.2.max(x);
        b.3 = b.3.max(y);
    };
    fn walk(n: &Sx, add: &mut dyn FnMut(f64, f64)) {
        for c in n.items() {
            match c.head() {
                Some("xy") | Some("start") | Some("end") | Some("center") | Some("mid") => {
                    if let (Some(x), Some(y)) = (c.arg_num(0), c.arg_num(1)) {
                        add(x, y);
                    }
                }
                Some("property") | Some("pin") => {}
                Some(_) => walk(c, add),
                None => {}
            }
        }
    }
    for sub in sym.all("symbol") {
        walk(sub, &mut add);
    }
    for p in pins(sym, unit) {
        add(p.x, p.y);
    }
    if b.0 > b.2 {
        return (-2.54, -2.54, 2.54, 2.54);
    }
    b
}

// ---------- search ----------

#[derive(Clone)]
struct SymEntry {
    id: String,
    text: String,
    desc: String,
}

static SYM_INDEX: OnceLock<Mutex<Option<(Vec<PathBuf>, Arc<Vec<SymEntry>>)>>> = OnceLock::new();

fn sym_index(project_dir: Option<&Path>) -> Arc<Vec<SymEntry>> {
    let libs = table(Kind::Sym, project_dir);
    let key: Vec<PathBuf> = libs.iter().map(|l| l.1.clone()).collect();
    let cell = SYM_INDEX.get_or_init(Default::default);
    if let Some((k, idx)) = cell.lock().as_ref() {
        if *k == key {
            return idx.clone();
        }
    }
    let mut entries = vec![];
    for (lib, path) in &libs {
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        let mut cur: Option<SymEntry> = None;
        for line in text.lines() {
            let t = line.trim_start();
            let depth = line.len() - t.len();
            if depth <= 1 && t.starts_with("(symbol \"") {
                if let Some(e) = cur.take() {
                    entries.push(e);
                }
                let name = t[9..].split('"').next().unwrap_or("");
                cur = Some(SymEntry { id: format!("{lib}:{name}"), text: name.to_lowercase(), desc: String::new() });
            } else if let Some(e) = cur.as_mut() {
                for key in ["(property \"Description\" \"", "(property \"ki_keywords\" \"", "(property \"Value\" \""] {
                    if let Some(rest) = t.strip_prefix(key) {
                        let v = rest.split('"').next().unwrap_or("");
                        if key.contains("Description") {
                            e.desc = v.to_string();
                        }
                        e.text.push(' ');
                        e.text.push_str(&v.to_lowercase());
                    }
                }
            }
        }
        if let Some(e) = cur.take() {
            entries.push(e);
        }
    }
    let idx = Arc::new(entries);
    *cell.lock() = Some((key, idx.clone()));
    idx
}

fn score(hay: &str, id: &str, words: &[String]) -> Option<i32> {
    let mut sc = 0;
    let name = id.rsplit(':').next().unwrap_or(id).to_lowercase();
    for w in words {
        if !hay.contains(w.as_str()) && !id.to_lowercase().contains(w.as_str()) {
            return None;
        }
        if name == *w {
            sc += 50;
        } else if name.starts_with(w.as_str()) {
            sc += 20;
        } else if name.contains(w.as_str()) {
            sc += 10;
        } else {
            sc += 1;
        }
    }
    Some(sc - name.len() as i32 / 8)
}

pub fn search_symbols(query: &str, limit: usize, project_dir: Option<&Path>) -> Vec<(String, String)> {
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_string).collect();
    let idx = sym_index(project_dir);
    let mut hits: Vec<(i32, &SymEntry)> =
        idx.iter().filter_map(|e| score(&e.text, &e.id, &words).map(|s| (s, e))).collect();
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.len().cmp(&b.1.id.len())));
    hits.into_iter().take(limit).map(|(_, e)| (e.id.clone(), e.desc.clone())).collect()
}

pub fn search_footprints(query: &str, limit: usize, project_dir: Option<&Path>) -> Vec<String> {
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_string).collect();
    let mut hits = vec![];
    for (lib, dir) in table(Kind::Fp, project_dir) {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let f = e.file_name().to_string_lossy().to_string();
            let Some(name) = f.strip_suffix(".kicad_mod") else { continue };
            let id = format!("{lib}:{name}");
            if let Some(s) = score(&id.to_lowercase(), &id, &words) {
                hits.push((s, id));
            }
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.len().cmp(&b.1.len())));
    hits.into_iter().take(limit).map(|h| h.1).collect()
}
