//! Native KiCad design tools: projects, schematic editing by net name, board
//! sync/placement/routing/pours, KiCad's checks, fab packs and LCSC parts.

pub mod board;
pub mod fab;
pub mod lcsc;
pub mod libs;
pub mod sch;

use crate::kicad::pcb::{Board, Rules};
use crate::kicad::route::{autoroute, splice, RouteOptions};
use crate::server::{err, ok_json, Bifrost, ToolResult};
use board::Pcb;
use parking_lot::Mutex;
use rmcp::{handler::server::wrapper::Parameters, schemars, tool, tool_router};
use sch::{Netlist, Sch};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

static ACTIVE: Mutex<Option<PathBuf>> = Mutex::new(None);

#[derive(Debug, Clone)]
pub struct Project {
    pub dir: PathBuf,
    pub name: String,
}

impl Project {
    pub fn from_path(p: &Path) -> Result<Project, String> {
        let (dir, name) = if p.is_dir() {
            let pro = std::fs::read_dir(p)
                .map_err(|e| format!("{}: {e}", p.display()))?
                .flatten()
                .map(|e| e.path())
                .find(|f| f.extension().is_some_and(|x| x == "kicad_pro"))
                .ok_or_else(|| format!("no .kicad_pro in {}", p.display()))?;
            (p.to_path_buf(), pro.file_stem().unwrap().to_string_lossy().to_string())
        } else {
            let dir = p.parent().ok_or("bad project path")?.to_path_buf();
            (dir, p.file_stem().ok_or("bad project path")?.to_string_lossy().to_string())
        };
        if !dir.join(format!("{name}.kicad_pro")).exists() && !dir.join(format!("{name}.kicad_sch")).exists() {
            return Err(format!("no KiCad project '{name}' in {}", dir.display()));
        }
        Ok(Project { dir, name })
    }
    pub fn sch(&self) -> PathBuf {
        self.dir.join(format!("{}.kicad_sch", self.name))
    }
    pub fn pcb(&self) -> PathBuf {
        self.dir.join(format!("{}.kicad_pcb", self.name))
    }
    pub fn pro(&self) -> PathBuf {
        self.dir.join(format!("{}.kicad_pro", self.name))
    }
}

// ---------- arguments ----------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProjectArg {
    /// Project folder or .kicad_pro (default: the active project).
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateArgs {
    pub name: String,
    /// Parent folder (the project goes in <dir>/<name>). Default ~/Documents/KiCad.
    pub dir: Option<String>,
    /// [width_mm, height_mm]: draws a rectangular outline.
    pub board_size: Option<Vec<f64>>,
    /// 2 (default) or 4 copper layers.
    pub layers: Option<u32>,
    pub title: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct OpenArgs {
    /// Project folder or .kicad_pro file.
    pub path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CheckpointArgs {
    /// save | list | restore
    pub action: String,
    /// Name for save, or the checkpoint to restore (default: latest).
    pub name: Option<String>,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LibSearchArgs {
    /// Words to match, e.g. "ams1117", "usb c receptacle", "0402 resistor".
    pub query: String,
    /// symbol (default) | footprint
    pub kind: Option<String>,
    pub limit: Option<usize>,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SchReadArgs {
    /// summary (default) | components | pins | nets | unconnected
    pub query: Option<String>,
    /// Reference for query=pins.
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    /// Case-insensitive substring filter.
    pub filter: Option<String>,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SchApplyArgs {
    /// Ordered ops, each an object with "op". See the tool description.
    pub ops: Vec<Value>,
    /// Validate and report without writing.
    #[serde(default)]
    pub dry_run: bool,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PlaceArgs {
    /// References never to move.
    #[serde(default)]
    pub keep: Vec<String>,
    /// Re-place every footprint, not only new or badly placed ones.
    #[serde(default)]
    pub replace: bool,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PcbEditArgs {
    /// Ops: {"op":"outline","width":W,"height":H,"x"?:X,"y"?:Y} · {"op":"move","ref":"R1","x":..,"y":..,"rot"?:deg}
    /// · {"op":"lock","ref":"R1"} · {"op":"unroute","nets"?:[...]} · {"op":"auto_outline"}
    pub ops: Vec<Value>,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RouteArgs {
    /// Only these nets (default all unrouted).
    pub nets: Option<Vec<String>>,
    /// Remove all tracks first.
    #[serde(default)]
    pub unroute: bool,
    /// Remove these nets' tracks first, then route them again.
    pub unroute_nets: Option<Vec<String>>,
    /// Grid step mm (default 0.1).
    pub grid: Option<f64>,
    /// Seconds (default 120).
    pub time_limit_s: Option<u64>,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PourArgs {
    /// Net to pour (default GND).
    pub net: Option<String>,
    /// Copper layers (default F.Cu and B.Cu).
    pub layers: Option<Vec<String>>,
    /// Clearance mm (default 0.3).
    pub clearance: Option<f64>,
    /// Remove this net's pours instead.
    #[serde(default)]
    pub remove: bool,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VerifyArgs {
    /// erc and/or drc (default both when a board exists).
    pub what: Option<Vec<String>>,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BuildArgs {
    /// Board width mm, used when there is no outline (omit both to size from the parts).
    pub width: Option<f64>,
    pub height: Option<f64>,
    /// Replace an existing outline with width x height.
    #[serde(default)]
    pub replace_outline: bool,
    /// References not to move.
    #[serde(default)]
    pub keep: Vec<String>,
    /// Net for the copper pour (default GND when it exists; "" for none).
    pub pour: Option<String>,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FabArgs {
    /// jlcpcb (default) | generic
    pub profile: Option<String>,
    /// Also BOM + placement (default true).
    pub assembly: Option<bool>,
    /// Blockers you accept: erc, drc, unrouted, parity, parts, outline, empty, all.
    #[serde(default)]
    pub waive: Vec<String>,
    /// Output folder (default <project>/bifrost-out/fab).
    pub out_dir: Option<String>,
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PartsSearchArgs {
    /// Free text: "AMS1117-3.3", "USB-C receptacle 16p", "red LED".
    pub query: String,
    /// Package filter, e.g. 0402, SOT-23.
    pub package: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LcscArg {
    /// LCSC part number, e.g. C6186.
    pub lcsc: String,
    pub project: Option<String>,
}

// ---------- helpers ----------

fn jstr<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str())
}

fn jnum(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(|x| x.as_f64())
}

fn jlist(v: &Value, one: &str, many: &str) -> Vec<String> {
    let mut out = vec![];
    if let Some(s) = jstr(v, one) {
        out.push(s.to_string());
    }
    if let Some(a) = v.get(many).and_then(|x| x.as_array()) {
        out.extend(a.iter().filter_map(|x| x.as_str().map(str::to_string)));
    }
    out
}

fn pair(v: &Value, k: &str) -> Option<(f64, f64)> {
    let a = v.get(k)?.as_array()?;
    Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?))
}

/// "ld.A" -> "D1.A" when "ld" is a temporary id from this batch.
fn map_pin(spec: &str, ids: &BTreeMap<String, String>) -> String {
    match spec.split_once('.') {
        Some((head, pin)) => match ids.get(head) {
            Some(r) => format!("{r}.{pin}"),
            None => spec.to_string(),
        },
        None => spec.to_string(),
    }
}

fn metric(pkg: &str) -> Option<&'static str> {
    Some(match pkg {
        "0201" => "0603Metric",
        "0402" => "1005Metric",
        "0603" => "1608Metric",
        "0805" => "2012Metric",
        "1206" => "3216Metric",
        "1210" => "3225Metric",
        "2010" => "5025Metric",
        "2512" => "6332Metric",
        _ => return None,
    })
}

/// What a place op resolved to before the schematic is touched.
#[derive(Debug, Clone, Default)]
struct Resolved {
    lib_id: String,
    footprint: Option<String>,
    value: Option<String>,
    fields: BTreeMap<String, String>,
    note: String,
}

async fn resolve_lcsc(lcsc: &str, dir: &Path) -> Result<Resolved, String> {
    let imp = lcsc::import(lcsc, dir).await?;
    let mut fields = BTreeMap::new();
    fields.insert("LCSC".into(), imp.part.lcsc.clone());
    fields.insert("MPN".into(), imp.part.mpn());
    fields.insert("Manufacturer".into(), imp.part.manufacturer());
    if !imp.part.class().is_empty() {
        fields.insert("JLC Class".into(), imp.part.class());
    }
    Ok(Resolved {
        lib_id: imp.symbol.clone(),
        footprint: Some(imp.footprint.clone()),
        value: Some(imp.part.value()),
        fields,
        note: format!("{} {} ({}) imported from EasyEDA", imp.part.lcsc, imp.part.mpn(), imp.part.package()),
    })
}

async fn resolve_spec(spec: &str, dir: &Path) -> Result<Resolved, String> {
    let hit = lcsc::resolve_spec(spec).await?;
    let d = hit.description.to_lowercase();
    let pkg = hit.package.to_uppercase();
    let first = spec.split_whitespace().next().unwrap_or("").to_string();
    let stock = if d.contains("resistor") && !d.contains("thermistor") && !d.contains("array") {
        metric(&pkg).map(|m| ("Device:R", format!("Resistor_SMD:R_{pkg}_{m}"), first.trim_end_matches(['Ω', 'Ω']).to_string()))
    } else if d.contains("capacitor") && !d.contains("tantalum") && !d.contains("electrolytic") {
        metric(&pkg).map(|m| ("Device:C", format!("Capacitor_SMD:C_{pkg}_{m}"), first.clone()))
    } else if d.contains("inductor") {
        metric(&pkg).map(|m| ("Device:L", format!("Inductor_SMD:L_{pkg}_{m}"), first.clone()))
    } else if d.contains("led") || d.contains("light emitting") {
        let color = ["red", "green", "blue", "yellow", "white", "orange", "amber"].iter().find(|c| d.contains(*c)).map(|c| {
            let mut s = c.to_string();
            s[..1].make_ascii_uppercase();
            s
        });
        metric(&pkg).map(|m| ("Device:LED", format!("LED_SMD:LED_{pkg}_{m}"), color.unwrap_or("LED".into())))
    } else {
        None
    };
    if let Some((sym, fp, value)) = stock {
        if libs::load_footprint(&fp, Some(dir)).is_ok() && libs::load_symbol(sym, Some(dir)).is_ok() {
            let mut fields = BTreeMap::new();
            fields.insert("LCSC".into(), hit.lcsc.clone());
            fields.insert("MPN".into(), hit.mfr.clone());
            fields.insert("JLC Class".into(), hit.class.to_string());
            return Ok(Resolved {
                lib_id: sym.into(),
                footprint: Some(fp),
                value: Some(value),
                fields,
                note: format!("'{spec}' -> {} {} {} ({}{})", hit.lcsc, hit.mfr, hit.package, hit.class, hit.stock.map(|s| format!(", stock {s}")).unwrap_or_default()),
            });
        }
    }
    let mut r = resolve_lcsc(&hit.lcsc, dir).await?;
    r.note = format!("'{spec}' -> {}", r.note);
    Ok(r)
}

fn copy_dir_files(from: &Path, to: &Path, exts: &[&str]) -> Result<usize, String> {
    std::fs::create_dir_all(to).map_err(|e| e.to_string())?;
    let mut n = 0;
    for e in std::fs::read_dir(from).map_err(|e| e.to_string())?.flatten() {
        let p = e.path();
        let ok = p.is_file()
            && (exts.iter().any(|x| p.extension().is_some_and(|e| e == *x)) || exts.iter().any(|x| p.file_name().is_some_and(|f| f == *x)));
        if ok {
            std::fs::copy(&p, to.join(p.file_name().unwrap())).map_err(|e| e.to_string())?;
            n += 1;
        }
    }
    Ok(n)
}

fn pro_json(name: &str) -> Value {
    let tpl = libs::share_dir().join("template/kicad.kicad_pro");
    let mut v: Value = std::fs::read_to_string(tpl).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({"meta": {"version": 3}}));
    v["meta"]["filename"] = format!("{name}.kicad_pro").into();
    v["net_settings"] = json!({
        "classes": [{
            "name": "Default", "clearance": 0.2, "track_width": 0.25, "via_diameter": 0.6, "via_drill": 0.3,
            "microvia_diameter": 0.3, "microvia_drill": 0.1, "diff_pair_width": 0.2, "diff_pair_gap": 0.25,
            "wire_width": 6, "bus_width": 12, "line_style": 0, "pcb_color": "rgba(0, 0, 0, 0.000)",
            "schematic_color": "rgba(0, 0, 0, 0.000)", "priority": 2147483647
        }],
        "meta": {"version": 4}
    });
    v
}

impl Bifrost {
    fn project(&self, p: &Option<String>) -> Result<Project, String> {
        match p {
            Some(p) => {
                let pr = Project::from_path(&self.resolve_path(p)?)?;
                *ACTIVE.lock() = Some(pr.dir.join(format!("{}.kicad_pro", pr.name)));
                Ok(pr)
            }
            None => {
                let a = ACTIVE.lock().clone().ok_or("no active project: project_open(path) or project_create(name) first")?;
                // the active path was checked when set; re-check it is still allowed
                Project::from_path(&self.resolve_path(&a.to_string_lossy())?)
            }
        }
    }

    fn cli(&self) -> String {
        self.cfg.read().kicad.kicad_cli.clone()
    }

    async fn netlist_of(&self, pr: &Project) -> Result<Netlist, String> {
        sch::netlist(&self.cli(), &pr.sch()).await
    }

    fn checkpoint_save(pr: &Project, label: &str) -> Result<PathBuf, String> {
        let dir = pr.dir.join(".bifrost/checkpoints").join(format!("{}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), lcsc::sanitize(label)));
        copy_dir_files(&pr.dir, &dir, &["kicad_sch", "kicad_pcb", "kicad_pro", "sym-lib-table", "fp-lib-table"])?;
        if pr.dir.join("libs").is_dir() {
            let libs = dir.join("libs");
            copy_dir_files(&pr.dir.join("libs"), &libs, &["kicad_sym"])?;
            let pretty = pr.dir.join(format!("libs/{}.pretty", lcsc::LIB));
            if pretty.is_dir() {
                copy_dir_files(&pretty, &libs.join(format!("{}.pretty", lcsc::LIB)), &["kicad_mod"])?;
            }
        }
        // keep the last 30
        let base = pr.dir.join(".bifrost/checkpoints");
        let mut all: Vec<PathBuf> = std::fs::read_dir(&base).map_err(|e| e.to_string())?.flatten().map(|e| e.path()).collect();
        all.sort();
        while all.len() > 30 {
            let _ = std::fs::remove_dir_all(all.remove(0));
        }
        Ok(dir)
    }

    async fn do_sync(&self, pr: &Project) -> Result<(board::SyncReport, Netlist), String> {
        let nl = self.netlist_of(pr).await?;
        let path = pr.pcb();
        if !path.exists() {
            std::fs::write(&path, board::blank(&pr.name, 2).pretty()).map_err(|e| e.to_string())?;
        }
        let mut pcb = Pcb::load(&path)?;
        let park = match pcb.outline() {
            Some((_, y0, x1, _)) => (x1 + 10.0, y0),
            None => (100.0, 100.0),
        };
        let rep = pcb.sync(&nl, &pr.dir, park);
        pcb.save()?;
        Ok((rep, nl))
    }

    async fn do_route(&self, pr: &Project, nets: Option<Vec<String>>, grid: f64, time_limit_s: u64) -> Result<Value, String> {
        let path = pr.pcb();
        let rules = Rules::from_project(&path);
        let opt = RouteOptions {
            grid,
            rules,
            nets,
            skip_nets: vec![],
            via_cost: 10_000,
            max_iterations: 3_000_000,
            layers: None,
            time_limit_s,
            big_net_pads: 8,
        };
        let p2 = path.clone();
        tokio::task::spawn_blocking(move || -> Result<Value, String> {
            let (board, text) = Board::load(&p2)?;
            let (report, items) = autoroute(&board, &opt)?;
            if !items.is_empty() {
                std::fs::write(&p2, splice(&text, &items)?).map_err(|e| e.to_string())?;
            }
            Ok(json!({"routed": report.routed.len(), "failed": report.failed, "segments": report.segments_added,
                "vias": report.vias_added, "seconds": (report.seconds * 10.0).round() / 10.0, "notes": report.notes}))
        })
        .await
        .map_err(|e| e.to_string())?
    }

    fn has_zones(pr: &Project) -> bool {
        std::fs::read_to_string(pr.pcb()).is_ok_and(|t| t.contains("(zone"))
    }
}

#[tool_router(router = eda_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Create a KiCad project (.kicad_pro/.kicad_sch/.kicad_pcb) and make it active. Refuses to overwrite. \
board_size [w,h] mm draws an outline. Then: sch_apply (whole design), board_build, fab_export.")]
    async fn project_create(&self, Parameters(a): Parameters<CreateArgs>) -> ToolResult {
        let name = lcsc::sanitize(&a.name);
        if name.is_empty() {
            return err("give the project a name");
        }
        let parent = match &a.dir {
            Some(d) => self.resolve_path(d)?,
            None => self.resolve_path("~/Documents/KiCad")?,
        };
        let dir = if parent.file_name().is_some_and(|f| f.to_string_lossy() == name) { parent } else { parent.join(&name) };
        if dir.join(format!("{name}.kicad_pro")).exists() {
            return err(format!("{} already has a project '{name}': project_open it instead", dir.display()));
        }
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let pr = Project { dir: dir.clone(), name: name.clone() };
        let title = a.title.clone().unwrap_or(name.clone());
        std::fs::write(pr.pro(), serde_json::to_string_pretty(&pro_json(&name)).unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(pr.sch(), sch::blank(&title).pretty()).map_err(|e| e.to_string())?;
        let mut pcb_sx = board::blank(&title, a.layers.unwrap_or(2));
        if let Some(bs) = &a.board_size {
            if bs.len() == 2 {
                let mut p = Pcb { path: pr.pcb(), root: pcb_sx };
                p.set_outline(100.0, 100.0, bs[0], bs[1]);
                pcb_sx = p.root;
            }
        }
        std::fs::write(pr.pcb(), pcb_sx.pretty()).map_err(|e| e.to_string())?;
        *ACTIVE.lock() = Some(pr.pro());
        let erc = fab::erc(&self.cli(), &pr.sch()).await;
        ok_json(&json!({"project": pr.pro().display().to_string(), "active": true,
            "kicad_loads_schematic": erc.is_ok(), "next": "sch_apply(ops=[...]) with the whole design, then board_build()"}))
    }

    #[tool(description = "Make an existing KiCad project active (folder or .kicad_pro) and summarize it.")]
    async fn project_open(&self, Parameters(a): Parameters<OpenArgs>) -> ToolResult {
        let pr = self.project(&Some(a.path))?;
        self.project_summary(Parameters(ProjectArg { project: Some(pr.pro().display().to_string()) })).await
    }

    #[tool(description = "Active project at a glance: files, part and net counts, board outline, footprints, tracks, zones.")]
    async fn project_summary(&self, Parameters(a): Parameters<ProjectArg>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let mut out = json!({"project": pr.pro().display().to_string()});
        match self.netlist_of(&pr).await {
            Ok(nl) => {
                let parts: Vec<&sch::Comp> = nl.components.iter().filter(|c| !c.reference.starts_with('#')).collect();
                out["schematic"] = json!({"parts": parts.len(), "nets": nl.nets.len(),
                    "without_footprint": parts.iter().filter(|c| c.footprint.is_empty()).map(|c| c.reference.clone()).collect::<Vec<_>>(),
                    "without_lcsc": parts.iter().filter(|c| !c.fields.contains_key("LCSC")).map(|c| c.reference.clone()).collect::<Vec<_>>()});
            }
            Err(e) => out["schematic"] = json!({"error": e}),
        }
        if let Ok(p) = Pcb::load(&pr.pcb()) {
            let items = p.root.items();
            let count = |h: &str| items.iter().filter(|c| c.head() == Some(h)).count();
            out["board"] = json!({"outline_mm": p.outline().map(|(x0, y0, x1, y1)| [((x1 - x0) * 100.0).round() / 100.0, ((y1 - y0) * 100.0).round() / 100.0]),
                "footprints": count("footprint"), "tracks": count("segment") + count("arc"), "vias": count("via"), "zones": count("zone")});
        }
        ok_json(&out)
    }

    #[tool(description = "Snapshots of the project files: action=save (name), list, or restore (name, default latest). \
Restoring saves the current state first.")]
    async fn checkpoint(&self, Parameters(a): Parameters<CheckpointArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let base = pr.dir.join(".bifrost/checkpoints");
        let list = || -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(&base).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
            v.sort();
            v
        };
        match a.action.as_str() {
            "save" => {
                let d = Self::checkpoint_save(&pr, a.name.as_deref().unwrap_or("manual"))?;
                ok_json(&json!({"saved": d.file_name().unwrap().to_string_lossy()}))
            }
            "list" => ok_json(&json!({"checkpoints": list()})),
            "restore" => {
                let all = list();
                let pick = match &a.name {
                    Some(n) => all.iter().rev().find(|c| c.contains(n.as_str())).cloned(),
                    None => all.last().cloned(),
                }
                .ok_or("no such checkpoint")?;
                let before = Self::checkpoint_save(&pr, "before-restore")?;
                let src = base.join(&pick);
                copy_dir_files(&src, &pr.dir, &["kicad_sch", "kicad_pcb", "kicad_pro", "sym-lib-table", "fp-lib-table"])?;
                if src.join("libs").is_dir() {
                    copy_dir_files(&src.join("libs"), &pr.dir.join("libs"), &["kicad_sym"])?;
                    let pretty = src.join(format!("libs/{}.pretty", lcsc::LIB));
                    if pretty.is_dir() {
                        copy_dir_files(&pretty, &pr.dir.join(format!("libs/{}.pretty", lcsc::LIB)), &["kicad_mod"])?;
                    }
                }
                ok_json(&json!({"restored": pick, "previous_state_saved_as": before.file_name().unwrap().to_string_lossy()}))
            }
            other => err(format!("action '{other}': use save, list or restore")),
        }
    }

    #[tool(description = "Search the KiCad symbol or footprint libraries (stock + the project's own) by words. \
Returns Library:Name ids for sch_apply place lib_id / footprint.")]
    async fn library_search(&self, Parameters(a): Parameters<LibSearchArgs>) -> ToolResult {
        let dir = a.project.as_ref().map(|_| self.project(&a.project)).transpose()?.map(|p| p.dir).or_else(|| ACTIVE.lock().clone().and_then(|p| p.parent().map(Path::to_path_buf)));
        let limit = a.limit.unwrap_or(20).min(100);
        let q = a.query.clone();
        let kind = a.kind.clone().unwrap_or("symbol".into());
        let res = tokio::task::spawn_blocking(move || -> Value {
            if kind.starts_with("foot") {
                json!(libs::search_footprints(&q, limit, dir.as_deref()))
            } else {
                json!(libs::search_symbols(&q, limit, dir.as_deref()).into_iter().map(|(id, d)| json!({"id": id, "description": d})).collect::<Vec<_>>())
            }
        })
        .await
        .map_err(|e| e.to_string())?;
        ok_json(&res)
    }

    #[tool(description = "Read the schematic: query = summary | components (ref, value, lib_id, footprint, LCSC) | \
pins (of ref: number, name, net) | nets (net -> REF.PIN list) | unconnected (ERC's unconnected pins).")]
    async fn sch_read(&self, Parameters(a): Parameters<SchReadArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let nl = self.netlist_of(&pr).await?;
        let f = a.filter.clone().unwrap_or_default().to_lowercase();
        let keep = |s: &str| f.is_empty() || s.to_lowercase().contains(&f);
        match a.query.as_deref().unwrap_or("summary") {
            "components" => ok_json(
                &nl.components
                    .iter()
                    .filter(|c| !c.reference.starts_with('#'))
                    .filter(|c| keep(&format!("{} {} {} {}", c.reference, c.value, c.lib_id, c.footprint)))
                    .map(|c| json!({"ref": c.reference, "value": c.value, "lib_id": c.lib_id, "footprint": c.footprint, "lcsc": c.fields.get("LCSC")}))
                    .collect::<Vec<_>>(),
            ),
            "pins" => {
                let r = a.reference.ok_or("query=pins needs ref")?;
                let s = Sch::load(&pr.sch(), &pr.name)?;
                let pins = s.pins_of(&r)?;
                ok_json(
                    &pins
                        .iter()
                        .map(|p| json!({"pin": p.number, "name": p.name, "net": nl.net_of(&r, &p.number)}))
                        .collect::<Vec<_>>(),
                )
            }
            "nets" => ok_json(
                &nl.nets
                    .iter()
                    .filter(|(n, nodes)| keep(n) || nodes.iter().any(|(r, _, _)| keep(r)))
                    .map(|(n, nodes)| (n.clone(), nodes.iter().map(|(r, p, _)| format!("{r}.{p}")).collect::<Vec<_>>()))
                    .collect::<BTreeMap<_, _>>(),
            ),
            "unconnected" => {
                let e = fab::erc(&self.cli(), &pr.sch()).await?;
                ok_json(&e.findings.into_iter().filter(|x| x["type"] == "pin_not_connected").collect::<Vec<_>>())
            }
            _ => {
                let parts = nl.components.iter().filter(|c| !c.reference.starts_with('#')).count();
                ok_json(&json!({"parts": parts, "nets": nl.nets.len(),
                    "references": nl.components.iter().filter(|c| !c.reference.starts_with('#')).map(|c| c.reference.clone()).collect::<Vec<_>>()}))
            }
        }
    }

    #[tool(description = "Edit the schematic in ONE atomic batch (all ops succeed or nothing is written). Never compute coordinates: \
connect pins to nets by NAME and Bifrost draws the label or power symbol on the pin. Pins are 'REF.PIN' (number or name).\n\
ops:\n\
- place: one of lib_id 'Device:R' | lcsc 'C6186' | spec '10k 0402' / '100nF 0603' / 'red LED 0805' / 'AMS1117-3.3' (spec and lcsc get a real \
LCSC part, stock or Basic first); id (temporary name usable in pins: 'ld.A'), ref, value, footprint, fields {}, at [x,y], rot, mirror x|y, unit\n\
- connect: pin | pins [..], net (GND, +3V3, VBUS, +5V... become power symbols; others labels; kind 'global' for global labels)\n\
- no_connect: pin(s) · pwr_flag: net · disconnect: pin(s) · delete: ref | dangling: true\n\
- move: ref, at [x,y] | by [dx,dy], rot · set_field: ref, field, value | fields {} · rename_net: from, to · swap: ref, footprint\n\
Returns refs for ids, a netlist check of every connect, and KiCad's ERC with a fix per finding.")]
    async fn sch_apply(&self, Parameters(a): Parameters<SchApplyArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        // 1. resolve parts (network) before touching the schematic
        let mut resolved: BTreeMap<usize, Resolved> = BTreeMap::new();
        for (i, op) in a.ops.iter().enumerate() {
            if jstr(op, "op") != Some("place") {
                continue;
            }
            let r = if let Some(l) = jstr(op, "lcsc") {
                Some(resolve_lcsc(l, &pr.dir).await)
            } else if let Some(s) = jstr(op, "spec") {
                Some(resolve_spec(s, &pr.dir).await)
            } else {
                None
            };
            if let Some(r) = r {
                resolved.insert(i, r.map_err(|e| format!("op {i} (place): {e}; nothing was written"))?);
            }
        }
        // 2. apply in memory
        let mut s = Sch::load(&pr.sch(), &pr.name)?;
        let mut ids: BTreeMap<String, String> = BTreeMap::new();
        let mut placed = vec![];
        let mut expect: Vec<(String, String, String)> = vec![];
        let mut notes: Vec<String> = vec![];
        for (i, op) in a.ops.iter().enumerate() {
            let kind = jstr(op, "op").unwrap_or("");
            let fail = |e: String| format!("op {i} ({kind}): {e}; nothing was written");
            match kind {
                "place" => {
                    let res = match resolved.get(&i) {
                        Some(r) => r.clone(),
                        None => Resolved { lib_id: jstr(op, "lib_id").ok_or_else(|| fail("needs lib_id, lcsc or spec".into()))?.to_string(), ..Default::default() },
                    };
                    let sym = libs::load_symbol(&res.lib_id, Some(&pr.dir)).map_err(fail)?;
                    let mut fields = res.fields.clone();
                    if let Some(fo) = op.get("fields").and_then(|x| x.as_object()) {
                        for (k, v) in fo {
                            fields.insert(k.clone(), v.as_str().map(str::to_string).unwrap_or(v.to_string()));
                        }
                    }
                    let value = jstr(op, "value").map(str::to_string).or(res.value.clone());
                    let footprint = jstr(op, "footprint").map(str::to_string).or(res.footprint.clone());
                    if let Some(fp) = &footprint {
                        libs::load_footprint(fp, Some(&pr.dir)).map_err(|e| fail(format!("footprint: {e}")))?;
                    }
                    let r = s
                        .place(sym, jstr(op, "ref"), value.as_deref(), footprint.as_deref(), &fields, pair(op, "at"), jnum(op, "rot").unwrap_or(0.0), jstr(op, "mirror"), op.get("unit").and_then(|u| u.as_u64()).map(|u| u as u32))
                        .map_err(fail)?;
                    if let Some(id) = jstr(op, "id") {
                        ids.insert(id.to_string(), r.clone());
                    }
                    if !res.note.is_empty() {
                        notes.push(format!("{r}: {}", res.note));
                    }
                    if footprint.is_none() && s.find_ref(&r).first().is_some_and(|&ix| s.root.items()[ix].prop("Footprint").unwrap_or("").is_empty()) {
                        notes.push(format!("{r} has no footprint: set_field Footprint, or place by spec/lcsc"));
                    }
                    placed.push(r);
                }
                "connect" | "power" | "label" => {
                    let net = jstr(op, "net").ok_or_else(|| fail("needs net".into()))?;
                    let k = jstr(op, "kind").unwrap_or("auto");
                    let pins = jlist(op, "pin", "pins");
                    if pins.is_empty() {
                        return err(fail("needs pin or pins".into()));
                    }
                    for p in pins {
                        let refs = s.resolve_pin(&map_pin(&p, &ids)).map_err(fail)?;
                        for pin in refs {
                            s.connect_pin(&pin, net, k).map_err(fail)?;
                            expect.push((pin.reference.clone(), pin.number.clone(), net.to_string()));
                        }
                    }
                }
                "no_connect" => {
                    for p in jlist(op, "pin", "pins") {
                        for pin in s.resolve_pin(&map_pin(&p, &ids)).map_err(fail)? {
                            s.no_connect(&pin).map_err(fail)?;
                        }
                    }
                }
                "disconnect" => {
                    for p in jlist(op, "pin", "pins") {
                        for pin in s.resolve_pin(&map_pin(&p, &ids)).map_err(fail)? {
                            s.disconnect_pin(&pin);
                        }
                    }
                }
                "pwr_flag" => s.pwr_flag(jstr(op, "net").ok_or_else(|| fail("needs net".into()))?).map_err(fail)?,
                "delete" => {
                    if op.get("dangling").and_then(|d| d.as_bool()) == Some(true) {
                        notes.push(format!("removed {} dangling items", s.remove_dangling()));
                    } else {
                        let r = jstr(op, "ref").ok_or_else(|| fail("needs ref or dangling:true".into()))?;
                        s.delete(ids.get(r).map(String::as_str).unwrap_or(r)).map_err(fail)?;
                    }
                }
                "move" => {
                    let r = jstr(op, "ref").ok_or_else(|| fail("needs ref".into()))?;
                    s.move_symbol(ids.get(r).map(String::as_str).unwrap_or(r), pair(op, "at"), pair(op, "by"), jnum(op, "rot")).map_err(fail)?;
                }
                "set_field" => {
                    let r = jstr(op, "ref").ok_or_else(|| fail("needs ref".into()))?;
                    let r = ids.get(r).cloned().unwrap_or(r.to_string());
                    if let (Some(fld), Some(v)) = (jstr(op, "field"), op.get("value")) {
                        s.set_field(&r, fld, v.as_str().unwrap_or(&v.to_string())).map_err(fail)?;
                    }
                    if let Some(fo) = op.get("fields").and_then(|x| x.as_object()) {
                        for (k, v) in fo {
                            s.set_field(&r, k, v.as_str().unwrap_or(&v.to_string())).map_err(fail)?;
                        }
                    }
                }
                "swap" => {
                    let r = jstr(op, "ref").ok_or_else(|| fail("needs ref".into()))?;
                    let r = ids.get(r).cloned().unwrap_or(r.to_string());
                    let fp = jstr(op, "footprint").ok_or_else(|| fail("swap supports footprint (delete + place for a new symbol)".into()))?;
                    libs::load_footprint(fp, Some(&pr.dir)).map_err(fail)?;
                    s.set_field(&r, "Footprint", fp).map_err(fail)?;
                }
                "rename_net" => {
                    let (f, t) = (jstr(op, "from").ok_or_else(|| fail("needs from".into()))?, jstr(op, "to").ok_or_else(|| fail("needs to".into()))?);
                    let n = s.rename_net(f, t);
                    if n == 0 {
                        return err(fail(format!("no label named {f}")));
                    }
                }
                other => return err(format!("op {i}: unknown op '{other}'")),
            }
        }
        if a.dry_run {
            return ok_json(&json!({"dry_run": true, "would_place": placed, "refs": ids, "notes": notes, "connections": expect.len()}));
        }
        let _ = Self::checkpoint_save(&pr, "before-sch_apply");
        s.save()?;
        // 3. check with KiCad's own netlist and ERC
        let nl = self.netlist_of(&pr).await?;
        let mut wrong = vec![];
        for (r, p, net) in &expect {
            match nl.net_of(r, p) {
                Some(got) if Netlist::same_net(got, net) => {}
                got => wrong.push(json!({"pin": format!("{r}.{p}"), "wanted": net, "got": got})),
            }
        }
        let erc = fab::erc(&self.cli(), &pr.sch()).await?;
        ok_json(&json!({
            "placed": placed, "refs": ids, "notes": notes,
            "connections_checked": expect.len(), "connection_errors": wrong,
            "erc": {"errors": erc.errors, "warnings": erc.warnings, "findings": erc.findings},
            "next": if erc.errors == 0 && wrong.is_empty() { "board_build()" } else { "fix the findings above" }
        }))
    }

    #[tool(description = "Update the board from the schematic: add/replace/remove footprints, set pad nets. New footprints are parked \
beside the outline; pcb_place puts them on the board.")]
    async fn pcb_sync(&self, Parameters(a): Parameters<ProjectArg>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let (rep, _) = self.do_sync(&pr).await?;
        ok_json(&rep)
    }

    #[tool(description = "Place footprints inside the board outline, near the parts they connect to. Keeps well-placed parts unless \
replace=true; keep=[refs] never move. Sizes an outline from the parts when there is none.")]
    async fn pcb_place(&self, Parameters(a): Parameters<PlaceArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let mut pcb = Pcb::load(&pr.pcb())?;
        let made = if pcb.outline().is_none() { Some(pcb.auto_outline()) } else { None };
        let (moved, len, _) = pcb.auto_place(&a.keep, a.replace, 0.5)?;
        pcb.save()?;
        ok_json(&json!({"moved": moved, "ratsnest_mm": len.round(), "outline_created_mm": made}))
    }

    #[tool(description = "Board edits. ops: {op:outline, width, height, x?, y?} · {op:auto_outline} · {op:move, ref, x, y, rot?} · \
{op:lock, ref} · {op:unroute, nets?}.")]
    async fn pcb_edit(&self, Parameters(a): Parameters<PcbEditArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let mut pcb = Pcb::load(&pr.pcb())?;
        let mut done = vec![];
        for (i, op) in a.ops.iter().enumerate() {
            match jstr(op, "op").unwrap_or("") {
                "outline" => {
                    let (w, h) = (jnum(op, "width").ok_or("outline needs width")?, jnum(op, "height").ok_or("outline needs height")?);
                    pcb.set_outline(jnum(op, "x").unwrap_or(100.0), jnum(op, "y").unwrap_or(100.0), w, h);
                    done.push(format!("outline {w} x {h} mm"));
                }
                "auto_outline" => {
                    let (w, h) = pcb.auto_outline();
                    done.push(format!("outline {w} x {h} mm"));
                }
                "move" => {
                    let r = jstr(op, "ref").ok_or("move needs ref")?;
                    let ix = pcb.find_fp(r).ok_or_else(|| format!("no footprint {r}"))?;
                    let (ox, oy, orot) = Pcb::fp_pose(&pcb.root.items()[ix]);
                    Pcb::set_pose(&mut pcb.root.items_mut()[ix], jnum(op, "x").unwrap_or(ox), jnum(op, "y").unwrap_or(oy), jnum(op, "rot").unwrap_or(orot));
                    done.push(format!("moved {r}"));
                }
                "lock" => {
                    let r = jstr(op, "ref").ok_or("lock needs ref")?;
                    let ix = pcb.find_fp(r).ok_or_else(|| format!("no footprint {r}"))?;
                    let fp = &mut pcb.root.items_mut()[ix];
                    if fp.find("locked").is_none() {
                        fp.items_mut().insert(2, crate::kicad::sexpr::l("locked", vec![crate::kicad::sexpr::a("yes")]));
                    }
                    done.push(format!("locked {r}"));
                }
                "unroute" => {
                    let nets: Option<Vec<String>> = op.get("nets").and_then(|n| serde_json::from_value(n.clone()).ok());
                    done.push(format!("removed {} track/via items", pcb.remove_routing(nets.as_deref())));
                }
                other => return err(format!("op {i}: unknown op '{other}' (nothing written)")),
            }
        }
        pcb.save()?;
        ok_json(&json!({"done": done}))
    }

    #[tool(description = "Route unrouted connections with the built-in grid router (keeps existing tracks). unroute=true or \
unroute_nets=[..] rips up first. Zones are refilled afterwards.")]
    async fn pcb_route(&self, Parameters(a): Parameters<RouteArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        if a.unroute || a.unroute_nets.is_some() {
            let mut pcb = Pcb::load(&pr.pcb())?;
            pcb.remove_routing(if a.unroute { None } else { a.unroute_nets.as_deref() });
            pcb.save()?;
        }
        let mut rep = self.do_route(&pr, a.nets.clone(), a.grid.unwrap_or(0.1).clamp(0.05, 0.5), a.time_limit_s.unwrap_or(120)).await?;
        if Self::has_zones(&pr) {
            fab::refill(&self.cli(), &pr.pcb()).await?;
            rep["zones_refilled"] = true.into();
        }
        ok_json(&rep)
    }

    #[tool(description = "Copper pour for a net (default GND) over the whole board on the given layers (default F.Cu+B.Cu), \
filled by KiCad. remove=true deletes that net's pours.")]
    async fn pcb_pour(&self, Parameters(a): Parameters<PourArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let net = a.net.clone().unwrap_or("GND".into());
        let mut pcb = Pcb::load(&pr.pcb())?;
        // pad nets on the board carry KiCad's full names
        let full = pcb
            .root
            .items()
            .iter()
            .filter(|c| c.head() == Some("footprint"))
            .flat_map(|f| f.all("pad").filter_map(|p| p.val("net").map(str::to_string)).collect::<Vec<_>>())
            .find(|n| Netlist::same_net(n, &net))
            .ok_or_else(|| format!("no pad on net '{net}' (pcb_sync first?)"))?;
        if a.remove {
            pcb.root.items_mut().retain(|z| !(z.head() == Some("zone") && z.val("net") == Some(full.as_str())));
            pcb.save()?;
            return ok_json(&json!({"removed_pours_of": full}));
        }
        let layers = a.layers.clone().unwrap_or(vec!["F.Cu".into(), "B.Cu".into()]);
        pcb.add_pour(&full, &layers, a.clearance.unwrap_or(0.3))?;
        pcb.save()?;
        fab::refill(&self.cli(), &pr.pcb()).await?;
        ok_json(&json!({"poured": full, "layers": layers}))
    }

    #[tool(description = "KiCad's ERC and DRC (zones refilled in memory, schematic parity, unrouted) with findings grouped by type and \
a fix for each.")]
    async fn verify(&self, Parameters(a): Parameters<VerifyArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let what = a.what.clone().unwrap_or_else(|| if pr.pcb().exists() { vec!["erc".into(), "drc".into()] } else { vec!["erc".into()] });
        let mut out = json!({});
        if what.iter().any(|w| w == "erc") {
            out["erc"] = serde_json::to_value(fab::erc(&self.cli(), &pr.sch()).await?).unwrap();
        }
        if what.iter().any(|w| w == "drc") {
            out["drc"] = serde_json::to_value(fab::drc(&self.cli(), &pr.pcb(), true).await?).unwrap();
        }
        ok_json(&out)
    }

    #[tool(description = "The whole board in one call: sync from the schematic, outline (width/height, or sized from the parts), \
placement, routing, ground pour, then KiCad's ERC + DRC. Existing outline, placed parts and tracks are kept.")]
    async fn board_build(&self, Parameters(a): Parameters<BuildArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let _ = Self::checkpoint_save(&pr, "before-board_build");
        let mut stages = serde_json::Map::new();
        let (sync, nl) = self.do_sync(&pr).await?;
        if !nl.components.iter().any(|c| !c.reference.starts_with('#') && !c.footprint.is_empty()) {
            return err("the schematic has no parts with footprints yet: sch_apply first");
        }
        stages.insert("sync".into(), serde_json::to_value(&sync).unwrap());
        if !sync.errors.is_empty() {
            return ok_json(&json!({"stages": stages, "stopped": "footprints could not be loaded", "next": "fix the footprints named in sync.errors"}));
        }
        let mut pcb = Pcb::load(&pr.pcb())?;
        let outline = match (pcb.outline(), a.width, a.height) {
            (Some(_), _, _) if !a.replace_outline => "kept".to_string(),
            (_, Some(w), Some(h)) => {
                pcb.set_outline(100.0, 100.0, w, h);
                format!("{w} x {h} mm")
            }
            _ => {
                let (w, h) = pcb.auto_outline();
                format!("{w} x {h} mm (sized from the parts)")
            }
        };
        stages.insert("outline".into(), outline.into());
        match pcb.auto_place(&a.keep, false, 0.5) {
            Ok((moved, len, _)) => {
                stages.insert("place".into(), json!({"moved": moved, "ratsnest_mm": len.round()}));
            }
            Err(e) => {
                pcb.save()?;
                stages.insert("place".into(), json!({"error": e}));
                return ok_json(&json!({"stages": stages, "next": "board_build(width=.., height=.., replace_outline=true) with a bigger board"}));
            }
        }
        pcb.save()?;
        let route = self.do_route(&pr, None, 0.1, 120).await?;
        stages.insert("route".into(), route);
        let pour_net = match &a.pour {
            Some(n) if n.is_empty() => None,
            Some(n) => Some(n.clone()),
            None => nl.nets.keys().find(|k| Netlist::same_net(k, "GND")).cloned(),
        };
        if let Some(net) = pour_net {
            let full = nl.nets.keys().find(|k| Netlist::same_net(k, &net)).cloned().unwrap_or(net);
            let mut pcb = Pcb::load(&pr.pcb())?;
            pcb.add_pour(&full, &["F.Cu".into(), "B.Cu".into()], 0.3)?;
            pcb.save()?;
            fab::refill(&self.cli(), &pr.pcb()).await?;
            stages.insert("pour".into(), json!({"net": full, "layers": ["F.Cu", "B.Cu"]}));
        }
        let erc = fab::erc(&self.cli(), &pr.sch()).await?;
        let drc = fab::drc(&self.cli(), &pr.pcb(), true).await?;
        let ready = erc.errors == 0 && drc.errors == 0 && drc.unrouted == 0 && drc.parity == 0;
        let next = if ready {
            "fab_export()".to_string()
        } else if drc.unrouted > 0 {
            "pcb_route(unroute=true) to retry, or a bigger board / pcb_place(replace=true)".to_string()
        } else {
            "fix the findings above".to_string()
        };
        ok_json(&json!({"stages": stages,
            "erc": {"errors": erc.errors, "warnings": erc.warnings, "findings": erc.findings},
            "drc": {"errors": drc.errors, "warnings": drc.warnings, "unrouted": drc.unrouted, "parity": drc.parity, "findings": drc.findings},
            "fab_ready": ready, "next": next}))
    }

    #[tool(description = "Order pack for a fab: Gerbers + drill zipped, BOM and placement CSVs. profile jlcpcb (default; BOM \
'Comment,Designator,Footprint,LCSC Part #', CPL 'Designator,Mid X,Mid Y,Layer,Rotation') or generic. Refuses (FAB_BLOCKED) on ERC/DRC \
errors, unrouted nets, parity problems, no outline, or (jlcpcb) parts without LCSC numbers; waive=[codes] only for what the user accepts.")]
    async fn fab_export(&self, Parameters(a): Parameters<FabArgs>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let profile = a.profile.clone().unwrap_or("jlcpcb".into());
        if !matches!(profile.as_str(), "jlcpcb" | "generic") {
            return err(format!("profile '{profile}': use jlcpcb or generic"));
        }
        let out_dir = match &a.out_dir {
            Some(o) => self.resolve_path(o)?,
            None => pr.dir.join("bifrost-out/fab"),
        };
        std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
        let nl = self.netlist_of(&pr).await?;
        let opts = fab::FabOptions { profile, assembly: a.assembly.unwrap_or(true), waive: a.waive.clone(), out_dir };
        ok_json(&fab::export(&self.cli(), &pr.sch(), &pr.pcb(), &nl, &opts).await?)
    }

    #[tool(description = "Search LCSC/JLCPCB parts (Basic and in-stock first): part number, manufacturer part, package, class, stock, price.")]
    async fn parts_search(&self, Parameters(a): Parameters<PartsSearchArgs>) -> ToolResult {
        ok_json(&lcsc::search(&a.query, a.package.as_deref(), a.limit.unwrap_or(10).min(50)).await?)
    }

    #[tool(description = "Details of one LCSC part from EasyEDA: manufacturer part, value, package, JLC class, datasheet, pin list.")]
    async fn parts_get(&self, Parameters(a): Parameters<LcscArg>) -> ToolResult {
        let p = lcsc::fetch(&a.lcsc).await?;
        let pins: Vec<String> = p.json["dataStr"]["shape"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str())
            .filter(|s| s.starts_with("P~"))
            .map(|s| {
                let segs: Vec<&str> = s.split("^^").collect();
                let num = segs.first().and_then(|x| x.split('~').nth(3)).unwrap_or("");
                let name = segs.get(3).and_then(|x| x.split('~').nth(4)).unwrap_or("");
                format!("{num}:{name}")
            })
            .collect();
        ok_json(&json!({"lcsc": p.lcsc, "mpn": p.mpn(), "manufacturer": p.manufacturer(), "value": p.value(), "package": p.package(),
            "class": p.class(), "description": p.description(), "datasheet": p.datasheet(), "pins": pins}))
    }

    #[tool(description = "Import an LCSC part's symbol and footprint (converted from EasyEDA) into the project's 'lcsc' libraries. \
sch_apply place with lcsc does this for you.")]
    async fn parts_import(&self, Parameters(a): Parameters<LcscArg>) -> ToolResult {
        let pr = self.project(&a.project)?;
        let imp = lcsc::import(&a.lcsc, &pr.dir).await?;
        ok_json(&json!({"symbol": imp.symbol, "footprint": imp.footprint, "mpn": imp.part.mpn(), "package": imp.part.package()}))
    }
}
