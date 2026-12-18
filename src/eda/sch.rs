//! Schematic editing on KiCad's own .kicad_sch files: place symbols, connect
//! pins by net name (a short wire plus a label or power symbol), move, delete.
//! Connectivity is always checked with KiCad's netlist export, never guessed.

use super::libs;
use crate::kicad::sexpr::{self, a, l, n, s, Sx};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const STUB: f64 = 2.54;
const EPS: f64 = 0.01;

#[derive(Clone, Copy, Debug)]
pub struct Xf {
    pub x: f64,
    pub y: f64,
    pub rot: f64,
    pub mirror_x: bool,
    pub mirror_y: bool,
}

impl Xf {
    /// Symbol coordinates (y up) -> sheet coordinates (y down).
    pub fn point(&self, px: f64, py: f64) -> (f64, f64) {
        let (dx, dy) = self.dir(px, py);
        (snap(self.x + dx, 0.0001), snap(self.y + dy, 0.0001))
    }
    /// Rotate/mirror a vector given in symbol coordinates; result in sheet coordinates.
    pub fn dir(&self, px: f64, py: f64) -> (f64, f64) {
        let (mut u, mut v) = (px, -py);
        if self.mirror_y {
            u = -u;
        }
        if self.mirror_x {
            v = -v;
        }
        let r = self.rot.to_radians();
        let (c, s) = (r.cos(), r.sin());
        (u * c + v * s, -u * s + v * c)
    }
}

fn snap(v: f64, g: f64) -> f64 {
    let r = (v / g).round() * g;
    if r.abs() < 1e-9 {
        0.0
    } else {
        r
    }
}

fn near(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() < EPS && (a.1 - b.1).abs() < EPS
}

fn font() -> Sx {
    l("effects", vec![l("font", vec![l("size", vec![n(1.27), n(1.27)])])])
}

pub struct Sch {
    pub path: PathBuf,
    pub project: String,
    pub root: Sx,
}

#[derive(Debug, Clone)]
pub struct PinRef {
    pub reference: String,
    pub number: String,
    pub name: String,
    /// Sheet position of the connection point.
    pub at: (f64, f64),
    /// Outward direction (sheet coordinates, unit vector).
    pub out: (f64, f64),
    pub sym_index: usize,
}

impl Sch {
    pub fn load(path: &Path, project: &str) -> Result<Sch, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let root = sexpr::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Sch { path: path.to_path_buf(), project: project.to_string(), root })
    }

    pub fn save(&self) -> Result<(), String> {
        let tmp = self.path.with_extension("kicad_sch.tmp");
        std::fs::write(&tmp, self.root.pretty()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
    }

    pub fn dir(&self) -> PathBuf {
        self.path.parent().unwrap_or(Path::new(".")).to_path_buf()
    }

    pub fn root_uuid(&self) -> String {
        self.root.val("uuid").unwrap_or("").to_string()
    }

    /// Indices of top-level placed symbols.
    pub fn symbol_indices(&self) -> Vec<usize> {
        self.root.items().iter().enumerate().filter(|(_, c)| c.head() == Some("symbol")).map(|(i, _)| i).collect()
    }

    pub fn reference_of(sym: &Sx) -> String {
        if let Some(r) = sym
            .find("instances")
            .and_then(|i| i.find("project"))
            .and_then(|p| p.find("path"))
            .and_then(|p| p.val("reference"))
        {
            return r.to_string();
        }
        sym.prop("Reference").unwrap_or("?").to_string()
    }

    pub fn xf_of(sym: &Sx) -> Xf {
        let at = sym.find("at");
        let mirror = sym.val("mirror").unwrap_or("");
        Xf {
            x: at.and_then(|a| a.arg_num(0)).unwrap_or(0.0),
            y: at.and_then(|a| a.arg_num(1)).unwrap_or(0.0),
            rot: at.and_then(|a| a.arg_num(2)).unwrap_or(0.0),
            mirror_x: mirror == "x",
            mirror_y: mirror == "y",
        }
    }

    pub fn lib_symbol(&self, lib_id: &str) -> Option<&Sx> {
        self.root.find("lib_symbols")?.all("symbol").find(|s| s.arg_text(0) == Some(lib_id))
    }

    fn ensure_lib_symbol(&mut self, sym: Sx) {
        let id = sym.arg_text(0).unwrap_or("").to_string();
        if self.root.find("lib_symbols").is_none() {
            let pos = self.root.items().iter().position(|c| c.head() == Some("paper")).map(|p| p + 1).unwrap_or(1);
            self.root.items_mut().insert(pos, l("lib_symbols", vec![]));
        }
        let ls = self.root.find_mut("lib_symbols").unwrap();
        if let Some(existing) = ls.items_mut().iter_mut().find(|s| s.arg_text(0) == Some(id.as_str())) {
            *existing = sym;
        } else {
            ls.push(sym);
        }
    }

    pub fn references(&self) -> Vec<String> {
        self.symbol_indices().iter().map(|&i| Self::reference_of(&self.root.items()[i])).collect()
    }

    pub fn find_ref(&self, r: &str) -> Vec<usize> {
        self.symbol_indices().into_iter().filter(|&i| Self::reference_of(&self.root.items()[i]) == r).collect()
    }

    pub fn next_ref(&self, prefix: &str) -> String {
        let mut max = 0u32;
        for r in self.references() {
            if let Some(num) = r.strip_prefix(prefix) {
                if let Ok(v) = num.parse::<u32>() {
                    max = max.max(v);
                }
            }
        }
        format!("{prefix}{}", max + 1)
    }

    /// Every pin of the placed symbol(s) with this reference.
    pub fn pins_of(&self, r: &str) -> Result<Vec<PinRef>, String> {
        let idx = self.find_ref(r);
        if idx.is_empty() {
            return Err(format!("no symbol {r} on this sheet"));
        }
        let mut out = vec![];
        for i in idx {
            let sym = &self.root.items()[i];
            let lib_id = sym.val("lib_id").unwrap_or("");
            let unit: u32 = sym.val("unit").and_then(|u| u.parse().ok()).unwrap_or(1);
            let Some(lib) = self.lib_symbol(lib_id) else { continue };
            let xf = Self::xf_of(sym);
            for p in libs::pins(lib, unit) {
                let a = p.angle.to_radians();
                let (ox, oy) = xf.dir(-a.cos(), -a.sin());
                out.push(PinRef {
                    reference: r.to_string(),
                    number: p.number,
                    name: p.name,
                    at: xf.point(p.x, p.y),
                    out: (snap(ox, 1e-6), snap(oy, 1e-6)),
                    sym_index: i,
                });
            }
        }
        Ok(out)
    }

    /// Resolve "REF.PIN" (pin number, or a name: all pins with that name).
    pub fn resolve_pin(&self, spec: &str) -> Result<Vec<PinRef>, String> {
        let (r, p) = spec.split_once('.').ok_or_else(|| format!("'{spec}' is not REF.PIN"))?;
        let pins = self.pins_of(r)?;
        let by_num: Vec<_> = pins.iter().filter(|x| x.number == p).cloned().collect();
        if !by_num.is_empty() {
            return Ok(by_num);
        }
        let by_name: Vec<_> = pins.iter().filter(|x| x.name == p).cloned().collect();
        if !by_name.is_empty() {
            return Ok(by_name);
        }
        let ci: Vec<_> = pins.iter().filter(|x| x.name.eq_ignore_ascii_case(p)).cloned().collect();
        if !ci.is_empty() {
            return Ok(ci);
        }
        let list: Vec<String> = pins
            .iter()
            .map(|x| if x.name.is_empty() || x.name == "~" { x.number.clone() } else { format!("{}({})", x.number, x.name) })
            .collect();
        Err(format!("{r} has no pin '{p}'. Its pins: {}", list.join(", ")))
    }

    // ---------- geometry of wires / labels ----------

    fn wires(&self) -> Vec<(usize, (f64, f64), (f64, f64))> {
        let mut out = vec![];
        for (i, c) in self.root.items().iter().enumerate() {
            if c.head() != Some("wire") {
                continue;
            }
            let pts: Vec<(f64, f64)> = c
                .find("pts")
                .map(|p| p.all("xy").filter_map(|xy| Some((xy.arg_num(0)?, xy.arg_num(1)?))).collect())
                .unwrap_or_default();
            if pts.len() == 2 {
                out.push((i, pts[0], pts[1]));
            }
        }
        out
    }

    /// Label / power symbol attached at a point: (index, net name).
    fn net_marker_at(&self, p: (f64, f64)) -> Option<(usize, String)> {
        for (i, c) in self.root.items().iter().enumerate() {
            match c.head() {
                Some("label") | Some("global_label") | Some("hierarchical_label") => {
                    let at = c.find("at")?;
                    if near((at.arg_num(0)?, at.arg_num(1)?), p) {
                        return Some((i, c.arg_text(0)?.to_string()));
                    }
                }
                Some("symbol") => {
                    if c.val("lib_id").is_some_and(|id| id.starts_with("power:")) {
                        let xf = Self::xf_of(c);
                        if near((xf.x, xf.y), p) {
                            return Some((i, c.prop("Value").unwrap_or("").to_string()));
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// The net a pin's stub leads to, if it has one.
    pub fn stub_net(&self, pin: &PinRef) -> Option<String> {
        for (_, a, b) in self.wires() {
            let other = if near(a, pin.at) {
                b
            } else if near(b, pin.at) {
                a
            } else {
                continue;
            };
            if let Some((_, net)) = self.net_marker_at(other) {
                return Some(net);
            }
        }
        // a marker sitting on the pin itself, other than the pin's own (power) symbol
        self.net_marker_at(pin.at).filter(|m| m.0 != pin.sym_index).map(|m| m.1)
    }

    fn has_no_connect(&self, p: (f64, f64)) -> Option<usize> {
        self.root.items().iter().position(|c| {
            c.head() == Some("no_connect")
                && c.find("at").and_then(|a| Some((a.arg_num(0)?, a.arg_num(1)?))).is_some_and(|q| near(q, p))
        })
    }

    // ---------- edits ----------

    /// Place a symbol. Returns its reference.
    #[allow(clippy::too_many_arguments)]
    pub fn place(
        &mut self,
        lib_sym: Sx,
        reference: Option<&str>,
        value: Option<&str>,
        footprint: Option<&str>,
        fields: &BTreeMap<String, String>,
        at: Option<(f64, f64)>,
        rot: f64,
        mirror: Option<&str>,
        unit: Option<u32>,
    ) -> Result<String, String> {
        let lib_id = lib_sym.arg_text(0).unwrap_or("").to_string();
        let is_power = lib_sym.find("power").is_some();
        let prefix = {
            let p = lib_sym.prop("Reference").unwrap_or("U");
            let p = p.trim_end_matches(|c: char| c == '?' || c.is_ascii_digit());
            if p.is_empty() {
                "U".to_string()
            } else {
                p.to_string()
            }
        };
        let reference = match reference {
            Some(r) => {
                if !self.find_ref(r).is_empty() {
                    return Err(format!("{r} is already used on this sheet"));
                }
                r.to_string()
            }
            None => self.next_ref(&prefix),
        };
        let units: Vec<u32> = match unit {
            Some(u) => vec![u],
            None => (1..=libs::unit_count(&lib_sym)).collect(),
        };
        self.ensure_lib_symbol(lib_sym.clone());
        let root_uuid = self.root_uuid();
        let (bx0, by0, bx1, by1) = libs::bbox(&lib_sym, 1);
        let mut pos = at;
        for u in units {
            let (x, y) = match pos {
                Some(p) => (snap(p.0, 1.27), snap(p.1, 1.27)),
                None => self.free_spot(bx1 - bx0, by1 - by0, (bx0, by1)),
            };
            let xf = Xf { x, y, rot, mirror_x: mirror == Some("x"), mirror_y: mirror == Some("y") };
            let mut sym = l(
                "symbol",
                vec![
                    l("lib_id", vec![s(&lib_id)]),
                    l("at", vec![n(x), n(y), n(rot)]),
                ],
            );
            if let Some(m) = mirror {
                sym.push(l("mirror", vec![a(m)]));
            }
            for (k, v) in [
                ("unit", u.to_string()),
                ("body_style", "1".into()),
                ("exclude_from_sim", "no".into()),
                ("in_bom", if is_power { "no" } else { "yes" }.into()),
                ("on_board", if is_power { "no" } else { "yes" }.into()),
                ("in_pos_files", if is_power { "no" } else { "yes" }.into()),
                ("dnp", "no".into()),
                ("fields_autoplaced", "yes".into()),
            ] {
                sym.push(l(k, vec![a(&v)]));
            }
            sym.push(sexpr::uuid());
            // properties from the library, positioned for this instance
            for prop in lib_sym.all("property") {
                let name = prop.arg_text(0).unwrap_or("").to_string();
                if name.starts_with("ki_") {
                    continue;
                }
                let mut p = prop.clone();
                let val = match name.as_str() {
                    "Reference" => Some(reference.clone()),
                    "Value" => value.map(str::to_string),
                    "Footprint" => footprint.map(str::to_string),
                    other => fields.get(other).cloned(),
                };
                if let Some(v) = val {
                    p.set_arg(1, s(&v));
                }
                if let Some(at) = prop.find("at") {
                    let (px, py) = (at.arg_num(0).unwrap_or(0.0), at.arg_num(1).unwrap_or(0.0));
                    let (ax, ay) = xf.point(px, py);
                    let mut ang = at.arg_num(2).unwrap_or(0.0);
                    if rot == 90.0 || rot == 270.0 {
                        ang = if ang == 0.0 { 90.0 } else { 0.0 };
                    }
                    p.set(l("at", vec![n(ax), n(ay), n(ang)]));
                }
                sym.push(p);
            }
            for (k, v) in fields {
                if sym.property(k).is_none() {
                    sym.push(l(
                        "property",
                        vec![
                            s(k),
                            s(v),
                            l("at", vec![n(x), n(y), n(0.0)]),
                            l("hide", vec![a("yes")]),
                            font(),
                        ],
                    ));
                }
            }
            for p in libs::pins(&lib_sym, u) {
                sym.push(l("pin", vec![s(&p.number), sexpr::uuid()]));
            }
            sym.push(l(
                "instances",
                vec![l(
                    "project",
                    vec![
                        s(&self.project),
                        l(
                            "path",
                            vec![
                                s(&format!("/{root_uuid}")),
                                l("reference", vec![s(&reference)]),
                                l("unit", vec![n(u as f64)]),
                            ],
                        ),
                    ],
                )],
            ));
            self.insert_item(sym);
            if at.is_some() {
                // further units go to the right of the first
                pos = Some((x + (bx1 - bx0) + 15.24, y));
            }
        }
        Ok(reference)
    }

    /// Insert before sheet_instances / embedded_fonts so the file stays tidy.
    fn insert_item(&mut self, item: Sx) {
        let items = self.root.items_mut();
        let pos = items
            .iter()
            .position(|c| matches!(c.head(), Some("sheet_instances") | Some("embedded_fonts")))
            .unwrap_or(items.len());
        items.insert(pos, item);
    }

    /// Occupied rectangles (sheet coordinates) of symbols, with room for stubs and labels.
    fn occupied(&self) -> Vec<(f64, f64, f64, f64)> {
        let mut out = vec![];
        for i in self.symbol_indices() {
            let sym = &self.root.items()[i];
            let Some(lib) = sym.val("lib_id").and_then(|id| self.lib_symbol(id)) else { continue };
            let unit: u32 = sym.val("unit").and_then(|u| u.parse().ok()).unwrap_or(1);
            let (x0, y0, x1, y1) = libs::bbox(lib, unit);
            let xf = Self::xf_of(sym);
            let corners = [xf.point(x0, y0), xf.point(x1, y1), xf.point(x0, y1), xf.point(x1, y0)];
            let (mut a0, mut b0, mut a1, mut b1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for (cx, cy) in corners {
                a0 = a0.min(cx);
                b0 = b0.min(cy);
                a1 = a1.max(cx);
                b1 = b1.max(cy);
            }
            out.push((a0, b0, a1, b1));
        }
        for c in self.root.items() {
            if matches!(c.head(), Some("label") | Some("global_label")) {
                if let Some(at) = c.find("at") {
                    let (x, y) = (at.arg_num(0).unwrap_or(0.0), at.arg_num(1).unwrap_or(0.0));
                    out.push((x - 2.0, y - 2.0, x + 2.0, y + 2.0));
                }
            }
        }
        out
    }

    /// A free spot for a symbol of this size; `anchor` = bbox's (xmin, ymax) in symbol coords.
    fn free_spot(&self, w: f64, h: f64, anchor: (f64, f64)) -> (f64, f64) {
        let margin = 17.78; // stub + label text
        let occ = self.occupied();
        let page_w = match self.root.val("paper") {
            Some("A4") => 297.0,
            Some("A2") => 594.0,
            Some("A1") => 841.0,
            _ => 420.0,
        };
        let step = 12.7;
        let mut y = 38.1;
        while y < 2000.0 {
            let mut x = 38.1;
            while x + w + margin < page_w - 20.0 {
                // candidate rect for the symbol body placed with top-left at (x, y)
                let r = (x - margin, y - margin, x + w + margin, y + h + margin);
                if occ.iter().all(|o| r.2 <= o.0 || r.0 >= o.2 || r.3 <= o.1 || r.1 >= o.3) {
                    // origin so that the bbox's top-left lands on (x, y)
                    return (snap(x - anchor.0, 2.54), snap(y + anchor.1, 2.54));
                }
                x += step;
            }
            y += step;
        }
        (snap(38.1 - anchor.0, 2.54), snap(38.1 + anchor.1, 2.54))
    }

    /// Connect one pin to a net: wire stub + label or power symbol.
    /// `kind`: "auto" (power symbol if KiCad's power library has the net, else label), "label", "global".
    pub fn connect_pin(&mut self, pin: &PinRef, net: &str, kind: &str) -> Result<bool, String> {
        if let Some(existing) = self.stub_net(pin) {
            if existing == net {
                return Ok(false);
            }
            return Err(format!(
                "{}.{} is already on net {existing}; disconnect it first",
                pin.reference, pin.number
            ));
        }
        if let Some(i) = self.has_no_connect(pin.at) {
            self.root.items_mut().remove(i);
        }
        let q = (snap(pin.at.0 + pin.out.0 * STUB, 0.0001), snap(pin.at.1 + pin.out.1 * STUB, 0.0001));
        self.insert_item(l(
            "wire",
            vec![
                l("pts", vec![l("xy", vec![n(pin.at.0), n(pin.at.1)]), l("xy", vec![n(q.0), n(q.1)])]),
                l("stroke", vec![l("width", vec![n(0.0)]), l("type", vec![a("default")])]),
                sexpr::uuid(),
            ],
        ));
        let power = if kind == "auto" { libs::load_symbol(&format!("power:{net}"), Some(&self.dir())).ok() } else { None };
        match power {
            Some(psym) => self.place_power(psym, q, pin.out)?,
            None => {
                let ang = if pin.out.0 > 0.5 {
                    0.0
                } else if pin.out.0 < -0.5 {
                    180.0
                } else if pin.out.1 < -0.5 {
                    90.0
                } else {
                    270.0
                };
                let justify = if ang == 0.0 || ang == 90.0 { "left" } else { "right" };
                let head = if kind == "global" { "global_label" } else { "label" };
                let mut lab = vec![s(net)];
                if kind == "global" {
                    lab.push(l("shape", vec![a("bidirectional")]));
                }
                lab.push(l("at", vec![n(q.0), n(q.1), n(ang)]));
                lab.push(l(
                    "effects",
                    vec![
                        l("font", vec![l("size", vec![n(1.27), n(1.27)])]),
                        l("justify", vec![a(justify), a("bottom")]),
                    ],
                ));
                lab.push(sexpr::uuid());
                self.insert_item(l(head, lab));
            }
        }
        Ok(true)
    }

    /// Power symbol at `q`, turned so its body points along `out`.
    fn place_power(&mut self, psym: Sx, q: (f64, f64), out: (f64, f64)) -> Result<(), String> {
        let pins = libs::pins(&psym, 1);
        let body = pins.first().map(|p| p.angle).unwrap_or(90.0);
        let mut rot = 0.0;
        for r in [0.0, 90.0, 180.0, 270.0] {
            let xf = Xf { x: 0.0, y: 0.0, rot: r, mirror_x: false, mirror_y: false };
            let b = body.to_radians();
            let d = xf.dir(b.cos(), b.sin());
            if (d.0 - out.0).abs() < 0.1 && (d.1 - out.1).abs() < 0.1 {
                rot = r;
                break;
            }
        }
        let prefix = if psym.arg_text(0) == Some("power:PWR_FLAG") { "#FLG" } else { "#PWR" };
        let r = self.next_ref(prefix);
        // the power pin is at the symbol origin
        let (px, py) = pins.first().map(|p| (p.x, p.y)).unwrap_or((0.0, 0.0));
        let xf = Xf { x: 0.0, y: 0.0, rot, mirror_x: false, mirror_y: false };
        let off = xf.dir(px, py);
        self.place(psym, Some(&r), None, None, &BTreeMap::new(), Some((q.0 - off.0, q.1 - off.1)), rot, None, Some(1))?;
        Ok(())
    }

    /// PWR_FLAG on a net (silences "power input not driven" for nets fed from a connector).
    pub fn pwr_flag(&mut self, net: &str) -> Result<(), String> {
        let flag = libs::load_symbol("power:PWR_FLAG", Some(&self.dir()))?;
        let r = self.place(flag, None, None, None, &BTreeMap::new(), None, 0.0, None, Some(1))?;
        let pins = self.pins_of(&r)?;
        let kind = if libs::load_symbol(&format!("power:{net}"), Some(&self.dir())).is_ok() { "auto" } else { "label" };
        self.connect_pin(&pins[0], net, kind)?;
        Ok(())
    }

    pub fn no_connect(&mut self, pin: &PinRef) -> Result<(), String> {
        if let Some(net) = self.stub_net(pin) {
            return Err(format!("{}.{} is on net {net}; disconnect it first", pin.reference, pin.number));
        }
        if self.has_no_connect(pin.at).is_none() {
            self.insert_item(l("no_connect", vec![l("at", vec![n(pin.at.0), n(pin.at.1)]), sexpr::uuid()]));
        }
        Ok(())
    }

    /// Remove a pin's stub, its label / power symbol, and any no-connect flag.
    pub fn disconnect_pin(&mut self, pin: &PinRef) -> Option<String> {
        let mut removed_net = None;
        let mut kill: Vec<usize> = vec![];
        for (i, a, b) in self.wires() {
            let other = if near(a, pin.at) {
                b
            } else if near(b, pin.at) {
                a
            } else {
                continue;
            };
            kill.push(i);
            // only remove the marker if no other wire ends there
            let shared = self.wires().iter().filter(|(_, p, q)| near(*p, other) || near(*q, other)).count() > 1;
            if let Some((mi, net)) = self.net_marker_at(other) {
                removed_net = Some(net);
                if !shared {
                    kill.push(mi);
                }
            }
        }
        if let Some(i) = self.has_no_connect(pin.at) {
            kill.push(i);
        }
        kill.sort_unstable();
        kill.dedup();
        for i in kill.into_iter().rev() {
            self.root.items_mut().remove(i);
        }
        removed_net
    }

    /// Nets of every pin of a reference (pin number -> net), via stubs.
    pub fn pin_nets(&self, r: &str) -> Result<Vec<(String, String)>, String> {
        Ok(self.pins_of(r)?.iter().filter_map(|p| Some((p.number.clone(), self.stub_net(p)?))).collect())
    }

    pub fn delete(&mut self, r: &str) -> Result<(), String> {
        let pins = self.pins_of(r)?;
        for p in &pins {
            self.disconnect_pin(p);
        }
        let mut idx = self.find_ref(r);
        idx.sort_unstable();
        for i in idx.into_iter().rev() {
            self.root.items_mut().remove(i);
        }
        Ok(())
    }

    pub fn move_symbol(&mut self, r: &str, at: Option<(f64, f64)>, by: Option<(f64, f64)>, rot: Option<f64>) -> Result<(), String> {
        let nets = self.pin_nets(r)?;
        let ncs: Vec<String> =
            self.pins_of(r)?.iter().filter(|p| self.has_no_connect(p.at).is_some()).map(|p| p.number.clone()).collect();
        for p in self.pins_of(r)? {
            self.disconnect_pin(&p);
        }
        let idx = self.find_ref(r);
        let first = Self::xf_of(&self.root.items()[idx[0]]);
        let (nx, ny) = match (at, by) {
            (Some(p), _) => (snap(p.0, 1.27), snap(p.1, 1.27)),
            (None, Some(d)) => (snap(first.x + d.0, 1.27), snap(first.y + d.1, 1.27)),
            _ => (first.x, first.y),
        };
        for i in idx {
            let sym = &mut self.root.items_mut()[i];
            let old = Self::xf_of(sym);
            let new_rot = rot.unwrap_or(old.rot);
            let (dx, dy) = (nx - first.x, ny - first.y);
            sym.set(l("at", vec![n(old.x + dx), n(old.y + dy), n(new_rot)]));
            for p in sym.all_mut("property") {
                if let Some(at) = p.find("at").cloned() {
                    let (px, py, pa) = (at.arg_num(0).unwrap_or(0.0), at.arg_num(1).unwrap_or(0.0), at.arg_num(2).unwrap_or(0.0));
                    p.set(l("at", vec![n(px + dx), n(py + dy), n(pa)]));
                }
            }
        }
        for (num, net) in nets {
            let pin = self.resolve_pin(&format!("{r}.{num}"))?;
            self.connect_pin(&pin[0], &net, "auto")?;
        }
        for num in ncs {
            let pin = self.resolve_pin(&format!("{r}.{num}"))?;
            self.no_connect(&pin[0])?;
        }
        Ok(())
    }

    pub fn set_field(&mut self, r: &str, field: &str, value: &str) -> Result<(), String> {
        let idx = self.find_ref(r);
        if idx.is_empty() {
            return Err(format!("no symbol {r}"));
        }
        for i in idx {
            let sym = &mut self.root.items_mut()[i];
            let xf = Self::xf_of(sym);
            match sym.property_mut(field) {
                Some(p) => p.set_arg(1, s(value)),
                None => sym.push(l(
                    "property",
                    vec![s(field), s(value), l("at", vec![n(xf.x), n(xf.y), n(0.0)]), l("hide", vec![a("yes")]), font()],
                )),
            }
            if field == "Reference" {
                if let Some(path) = sym.find_mut("instances").and_then(|i| i.find_mut("project")).and_then(|p| p.find_mut("path")) {
                    path.set(l("reference", vec![s(value)]));
                }
            }
        }
        Ok(())
    }

    pub fn rename_net(&mut self, from: &str, to: &str) -> usize {
        let mut count = 0;
        for c in self.root.items_mut() {
            if matches!(c.head(), Some("label") | Some("global_label")) && c.arg_text(0) == Some(from) {
                c.set_arg(0, s(to));
                count += 1;
            }
        }
        count
    }

    pub fn remove_dangling(&mut self) -> usize {
        // wires with a free end that touches nothing, and their labels
        let pins: Vec<(f64, f64)> = self
            .references()
            .iter()
            .filter_map(|r| self.pins_of(r).ok())
            .flatten()
            .map(|p| p.at)
            .collect();
        let wires = self.wires();
        let mut kill = vec![];
        for (i, a, b) in &wires {
            let touches = |p: (f64, f64)| {
                pins.iter().any(|q| near(*q, p))
                    || wires.iter().any(|(j, c, d)| j != i && (near(*c, p) || near(*d, p)))
            };
            if !touches(*a) && !touches(*b) {
                kill.push(*i);
                for p in [a, b] {
                    if let Some((mi, _)) = self.net_marker_at(*p) {
                        kill.push(mi);
                    }
                }
            }
        }
        kill.sort_unstable();
        kill.dedup();
        let c = kill.len();
        for i in kill.into_iter().rev() {
            self.root.items_mut().remove(i);
        }
        c
    }
}

/// An empty KiCad 10 schematic.
pub fn blank(title: &str) -> Sx {
    l(
        "kicad_sch",
        vec![
            l("version", vec![a("20260306")]),
            l("generator", vec![s("eeschema")]),
            l("generator_version", vec![s("10.0")]),
            sexpr::uuid(),
            l("paper", vec![s("A3")]),
            l(
                "title_block",
                vec![
                    l("title", vec![s(title)]),
                    l("date", vec![s(&chrono::Local::now().format("%Y-%m-%d").to_string())]),
                    l("rev", vec![s("1")]),
                ],
            ),
            l("lib_symbols", vec![]),
            l("sheet_instances", vec![l("path", vec![s("/"), l("page", vec![s("1")])])]),
            l("embedded_fonts", vec![a("no")]),
        ],
    )
}

// ---------- netlist (KiCad's own connectivity) ----------

#[derive(Debug, Default, Clone)]
pub struct Netlist {
    pub components: Vec<Comp>,
    /// net name -> [(ref, pin, pinfunction)]
    pub nets: BTreeMap<String, Vec<(String, String, String)>>,
}

#[derive(Debug, Default, Clone)]
pub struct Comp {
    pub reference: String,
    pub value: String,
    pub footprint: String,
    pub lib_id: String,
    pub fields: BTreeMap<String, String>,
    /// Netlist properties (Sheetname, Sheetfile, ...).
    pub props: BTreeMap<String, String>,
    /// Symbol uuid path for the board (e.g. "/<uuid>").
    pub path: String,
    pub dnp: bool,
}

pub async fn netlist(kicad_cli: &str, sch: &Path) -> Result<Netlist, String> {
    let out = std::env::temp_dir().join(format!("bifrost-net-{}.net", uuid::Uuid::new_v4()));
    let o = tokio::process::Command::new(kicad_cli)
        .args(["sch", "export", "netlist", "--format", "kicadsexpr", "-o"])
        .arg(&out)
        .arg(sch)
        .output()
        .await
        .map_err(|e| format!("kicad-cli: {e}"))?;
    let text = std::fs::read_to_string(&out).map_err(|_| {
        format!("netlist export failed: {}", String::from_utf8_lossy(&o.stderr).trim())
    })?;
    let _ = std::fs::remove_file(&out);
    let root = sexpr::parse(&text)?;
    let mut nl = Netlist::default();
    if let Some(comps) = root.find("components") {
        for c in comps.all("comp") {
            let mut fields = BTreeMap::new();
            if let Some(fs) = c.find("fields") {
                for f in fs.all("field") {
                    if let (Some(k), Some(v)) = (f.val("name"), f.arg_text(1)) {
                        fields.insert(k.to_string(), v.to_string());
                    }
                }
            }
            let mut props = BTreeMap::new();
            for p in c.all("property") {
                if let Some(k) = p.val("name") {
                    props.insert(k.to_string(), p.val("value").unwrap_or("").to_string());
                }
            }
            let ls = c.find("libsource");
            let sheet = c.find("sheetpath").and_then(|s| s.val("tstamps")).unwrap_or("/");
            let ts = c.find("tstamps").and_then(|t| t.arg_text(0)).unwrap_or("");
            nl.components.push(Comp {
                reference: c.val("ref").unwrap_or("").to_string(),
                value: c.val("value").unwrap_or("").to_string(),
                footprint: c.val("footprint").unwrap_or("").to_string(),
                lib_id: format!("{}:{}", ls.and_then(|l| l.val("lib")).unwrap_or(""), ls.and_then(|l| l.val("part")).unwrap_or("")),
                dnp: props.contains_key("dnp"),
                fields,
                props,
                path: format!("{sheet}{ts}"),
            });
        }
    }
    if let Some(nets) = root.find("nets") {
        for net in nets.all("net") {
            let name = net.val("name").unwrap_or("").to_string();
            let nodes = net
                .all("node")
                .map(|nd| {
                    (
                        nd.val("ref").unwrap_or("").to_string(),
                        nd.val("pin").unwrap_or("").to_string(),
                        nd.val("pinfunction").unwrap_or("").to_string(),
                    )
                })
                .collect();
            nl.nets.insert(name, nodes);
        }
    }
    Ok(nl)
}

impl Netlist {
    /// Net of REF.PIN.
    pub fn net_of(&self, r: &str, pin: &str) -> Option<&str> {
        self.nets.iter().find(|(_, nodes)| nodes.iter().any(|(nr, np, _)| nr == r && np == pin)).map(|(n, _)| n.as_str())
    }

    /// Does the netlist name match the label name? ("/VIN" == "VIN")
    pub fn same_net(full: &str, label: &str) -> bool {
        full == label || full.rsplit('/').next() == Some(label)
    }
}
