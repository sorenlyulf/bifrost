//! Board editing on .kicad_pcb: sync footprints from the schematic's netlist,
//! outline, automatic placement, footprint moves, copper pours.

use super::libs;
use super::sch::Netlist;
use crate::kicad::sexpr::{self, a, l, n, s, Sx};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub struct Pcb {
    pub path: PathBuf,
    pub root: Sx,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct SyncReport {
    pub added: Vec<String>,
    pub updated: usize,
    pub replaced: Vec<String>,
    pub removed: Vec<String>,
    pub no_footprint: Vec<String>,
    pub errors: Vec<String>,
}

/// Rotate a local footprint offset into board coordinates (KiCad: CCW, y down).
pub fn rot(x: f64, y: f64, deg: f64) -> (f64, f64) {
    let r = deg.to_radians();
    (x * r.cos() + y * r.sin(), -x * r.sin() + y * r.cos())
}

fn norm(a: f64) -> f64 {
    let mut a = a % 360.0;
    if a < 0.0 {
        a += 360.0;
    }
    if (a - 360.0).abs() < 1e-6 {
        0.0
    } else {
        a
    }
}

impl Pcb {
    pub fn load(path: &Path) -> Result<Pcb, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Pcb { path: path.to_path_buf(), root: sexpr::parse(&text).map_err(|e| format!("{}: {e}", path.display()))? })
    }

    pub fn save(&self) -> Result<(), String> {
        let tmp = self.path.with_extension("kicad_pcb.tmp");
        std::fs::write(&tmp, self.root.pretty()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
    }

    fn insert_item(&mut self, item: Sx) {
        let items = self.root.items_mut();
        let pos = items.iter().position(|c| c.head() == Some("embedded_fonts")).unwrap_or(items.len());
        items.insert(pos, item);
    }

    pub fn footprint_indices(&self) -> Vec<usize> {
        self.root.items().iter().enumerate().filter(|(_, c)| c.head() == Some("footprint")).map(|(i, _)| i).collect()
    }

    pub fn fp_ref(fp: &Sx) -> String {
        fp.prop("Reference").unwrap_or("").to_string()
    }

    pub fn find_fp(&self, r: &str) -> Option<usize> {
        self.footprint_indices().into_iter().find(|&i| Self::fp_ref(&self.root.items()[i]) == r)
    }

    pub fn fp_pose(fp: &Sx) -> (f64, f64, f64) {
        let at = fp.find("at");
        (
            at.and_then(|a| a.arg_num(0)).unwrap_or(0.0),
            at.and_then(|a| a.arg_num(1)).unwrap_or(0.0),
            at.and_then(|a| a.arg_num(2)).unwrap_or(0.0),
        )
    }

    // ---------- outline ----------

    /// Bounding box of Edge.Cuts: (x0, y0, x1, y1).
    pub fn outline(&self) -> Option<(f64, f64, f64, f64)> {
        let mut b = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        let mut any = false;
        for g in self.root.items() {
            if !g.head().is_some_and(|h| h.starts_with("gr_")) || g.val("layer") != Some("Edge.Cuts") {
                continue;
            }
            for key in ["start", "end", "center", "mid"] {
                if let Some((x, y)) = g.xy(key) {
                    if g.head() == Some("gr_circle") && key == "end" {
                        let (cx, cy) = g.xy("center").unwrap_or((x, y));
                        let r = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
                        b = (b.0.min(cx - r), b.1.min(cy - r), b.2.max(cx + r), b.3.max(cy + r));
                    } else {
                        b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
                    }
                    any = true;
                }
            }
            if let Some(pts) = g.find("pts") {
                for xy in pts.all("xy") {
                    if let (Some(x), Some(y)) = (xy.arg_num(0), xy.arg_num(1)) {
                        b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
                        any = true;
                    }
                }
            }
        }
        any.then_some(b)
    }

    pub fn set_outline(&mut self, x0: f64, y0: f64, w: f64, h: f64) {
        self.root.items_mut().retain(|g| !(g.head().is_some_and(|h| h.starts_with("gr_")) && g.val("layer") == Some("Edge.Cuts")));
        self.insert_item(l(
            "gr_rect",
            vec![
                l("start", vec![n(x0), n(y0)]),
                l("end", vec![n(x0 + w), n(y0 + h)]),
                l("stroke", vec![l("width", vec![n(0.05)]), l("type", vec![a("solid")])]),
                l("fill", vec![a("no")]),
                l("layer", vec![s("Edge.Cuts")]),
                sexpr::uuid(),
            ],
        ));
    }

    // ---------- sync ----------

    /// Bring footprints in line with the schematic netlist.
    pub fn sync(&mut self, nl: &Netlist, project_dir: &Path, park: (f64, f64)) -> SyncReport {
        let mut rep = SyncReport::default();
        let by_path: HashMap<String, usize> = self
            .footprint_indices()
            .into_iter()
            .filter_map(|i| Some((self.root.items()[i].val("path")?.to_string(), i)))
            .collect();
        // pin -> net per reference
        let mut pin_nets: HashMap<(String, String), String> = HashMap::new();
        let mut pin_funcs: HashMap<(String, String), String> = HashMap::new();
        for (net, nodes) in &nl.nets {
            for (r, p, f) in nodes {
                pin_nets.insert((r.clone(), p.clone()), net.clone());
                pin_funcs.insert((r.clone(), p.clone()), f.clone());
            }
        }
        let mut keep_paths: Vec<String> = vec![];
        let mut park_x = park.0;
        for c in &nl.components {
            if c.reference.starts_with('#') || c.props.contains_key("exclude_from_board") {
                continue;
            }
            keep_paths.push(c.path.clone());
            if c.footprint.is_empty() {
                rep.no_footprint.push(c.reference.clone());
                continue;
            }
            let existing = by_path.get(&c.path).copied();
            let needs_new = match existing {
                Some(i) => self.root.items()[i].arg_text(0) != Some(c.footprint.as_str()),
                None => true,
            };
            let idx = if needs_new {
                let fp = match libs::load_footprint(&c.footprint, Some(project_dir)) {
                    Ok(f) => f,
                    Err(e) => {
                        rep.errors.push(format!("{}: {e}", c.reference));
                        continue;
                    }
                };
                let (pose, layer) = match existing {
                    Some(i) => {
                        let old = &self.root.items()[i];
                        (Self::fp_pose(old), old.val("layer").unwrap_or("F.Cu").to_string())
                    }
                    None => ((park_x, park.1, 0.0), "F.Cu".to_string()),
                };
                let inst = instantiate(fp, &c.footprint, c, pose);
                let _ = layer;
                match existing {
                    Some(i) => {
                        self.root.items_mut()[i] = inst;
                        rep.replaced.push(c.reference.clone());
                        i
                    }
                    None => {
                        self.insert_item(inst);
                        rep.added.push(c.reference.clone());
                        park_x += 6.0;
                        self.footprint_indices().into_iter().find(|&i| self.root.items()[i].val("path") == Some(c.path.as_str())).unwrap()
                    }
                }
            } else {
                rep.updated += 1;
                existing.unwrap()
            };
            // fields + pad nets
            let fp = &mut self.root.items_mut()[idx];
            if let Some(p) = fp.property_mut("Reference") {
                p.set_arg(1, s(&c.reference));
            }
            if let Some(p) = fp.property_mut("Value") {
                p.set_arg(1, s(&c.value));
            }
            // the symbol's other fields, as KiCad's update-from-schematic does
            for (k, v) in &c.fields {
                if matches!(k.as_str(), "Reference" | "Value" | "Footprint") {
                    continue;
                }
                match fp.property_mut(k) {
                    Some(p) => p.set_arg(1, s(v)),
                    None => {
                        let pos = fp.items().iter().rposition(|x| x.head() == Some("property")).map(|p| p + 1).unwrap_or(fp.items().len());
                        fp.items_mut().insert(
                            pos,
                            l("property", vec![s(k), s(v), l("at", vec![n(0.0), n(0.0), n(0.0)]), l("layer", vec![s("F.Fab")]), l("hide", vec![a("yes")]), sexpr::uuid(),
                                l("effects", vec![l("font", vec![l("size", vec![n(1.0), n(1.0)]), l("thickness", vec![n(0.15)])])])]),
                        );
                    }
                }
            }
            for pad in fp.all_mut("pad") {
                let num = pad.arg_text(0).unwrap_or("").to_string();
                pad.items_mut().retain(|x| !matches!(x.head(), Some("net") | Some("pinfunction") | Some("pintype")));
                if let Some(net) = pin_nets.get(&(c.reference.clone(), num.clone())) {
                    let pos = pad.items().iter().position(|x| x.head() == Some("uuid")).unwrap_or(pad.items().len());
                    pad.items_mut().insert(pos, l("net", vec![s(net)]));
                    if let Some(f) = pin_funcs.get(&(c.reference.clone(), num)) {
                        if !f.is_empty() {
                            pad.items_mut().insert(pos + 1, l("pinfunction", vec![s(f)]));
                        }
                    }
                }
            }
        }
        // footprints whose symbol is gone
        let mut kill = vec![];
        for i in self.footprint_indices() {
            let fp = &self.root.items()[i];
            if let Some(p) = fp.val("path") {
                if !keep_paths.iter().any(|k| k == p) {
                    rep.removed.push(Self::fp_ref(fp));
                    kill.push(i);
                }
            }
        }
        for i in kill.into_iter().rev() {
            self.root.items_mut().remove(i);
        }
        // tracks / zones on nets that no longer exist
        let nets: Vec<&String> = nl.nets.keys().collect();
        self.root.items_mut().retain(|c| {
            !(matches!(c.head(), Some("segment") | Some("arc") | Some("via"))
                && c.val("net").is_some_and(|nn| !nn.is_empty() && !nets.iter().any(|k| k.as_str() == nn)))
        });
        rep
    }

    // ---------- geometry for placement ----------

    /// Local courtyard-ish box (x0, y0, x1, y1) of a footprint, unrotated.
    pub fn local_box(fp: &Sx) -> (f64, f64, f64, f64) {
        let mut b = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        let mut add = |x: f64, y: f64| b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
        let crt = |g: &Sx| matches!(g.val("layer"), Some("F.CrtYd") | Some("B.CrtYd"));
        let has_crt = fp.items().iter().any(|g| g.head().is_some_and(|h| h.starts_with("fp_")) && crt(g));
        for g in fp.items() {
            if !g.head().is_some_and(|h| h.starts_with("fp_")) {
                continue;
            }
            let use_it = if has_crt { crt(g) } else { matches!(g.val("layer"), Some("F.Fab") | Some("F.SilkS")) };
            if !use_it {
                continue;
            }
            for k in ["start", "end", "mid"] {
                if let Some((x, y)) = g.xy(k) {
                    add(x, y);
                }
            }
            if g.head() == Some("fp_circle") {
                if let (Some((cx, cy)), Some((ex, ey))) = (g.xy("center"), g.xy("end")) {
                    let r = ((ex - cx).powi(2) + (ey - cy).powi(2)).sqrt();
                    add(cx - r, cy - r);
                    add(cx + r, cy + r);
                }
            }
            if let Some(pts) = g.find("pts") {
                for xy in pts.all("xy") {
                    if let (Some(x), Some(y)) = (xy.arg_num(0), xy.arg_num(1)) {
                        add(x, y);
                    }
                }
            }
        }
        for p in fp.all("pad") {
            if let (Some(at), Some(sz)) = (p.find("at"), p.find("size")) {
                let (x, y) = (at.arg_num(0).unwrap_or(0.0), at.arg_num(1).unwrap_or(0.0));
                let (w, h) = (sz.arg_num(0).unwrap_or(0.0), sz.arg_num(1).unwrap_or(0.0));
                let r = w.max(h) / 2.0;
                add(x - r, y - r);
                add(x + r, y + r);
            }
        }
        if b.0 > b.2 {
            return (-1.0, -1.0, 1.0, 1.0);
        }
        b
    }

    /// Board-space box of a footprint at a pose.
    pub fn box_at(local: (f64, f64, f64, f64), x: f64, y: f64, r: f64) -> (f64, f64, f64, f64) {
        let mut b = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for (lx, ly) in [(local.0, local.1), (local.2, local.1), (local.0, local.3), (local.2, local.3)] {
            let (dx, dy) = rot(lx, ly, r);
            b = (b.0.min(x + dx), b.1.min(y + dy), b.2.max(x + dx), b.3.max(y + dy));
        }
        b
    }

    /// Pads with nets: (local x, local y, net).
    fn pad_nets(fp: &Sx) -> Vec<(f64, f64, String)> {
        fp.all("pad")
            .filter_map(|p| {
                let at = p.find("at")?;
                let net = p.val("net")?.to_string();
                Some((at.arg_num(0)?, at.arg_num(1)?, net))
            })
            .collect()
    }

    /// Move / rotate a footprint (pads and texts keep their relative orientation).
    pub fn set_pose(fp: &mut Sx, x: f64, y: f64, r: f64) {
        let (_, _, old) = Self::fp_pose(fp);
        let delta = r - old;
        let r = norm(r);
        let mut at = vec![n(x), n(y)];
        if r != 0.0 {
            at.push(n(r));
        }
        fp.set(l("at", at));
        if delta.abs() < 1e-9 {
            return;
        }
        for c in fp.items_mut().iter_mut() {
            if matches!(c.head(), Some("pad") | Some("property") | Some("fp_text")) {
                let is_pad = c.head() == Some("pad");
                if let Some(at) = c.find_mut("at") {
                    let (px, py) = (at.arg_num(0).unwrap_or(0.0), at.arg_num(1).unwrap_or(0.0));
                    let pa = norm(at.arg_num(2).unwrap_or(0.0) + delta);
                    let mut v = vec![n(px), n(py)];
                    if pa != 0.0 || !is_pad {
                        v.push(n(pa));
                    }
                    *at = l("at", v);
                }
            }
        }
    }

    /// Place footprints inside the outline. Footprints already inside (and not
    /// overlapping) stay put unless `replace`; `keep` are never moved.
    pub fn auto_place(&mut self, keep: &[String], replace: bool, gap: f64) -> Result<(usize, f64, f64), String> {
        let (bx0, by0, bx1, by1) = self.outline().ok_or("the board has no outline; set one first")?;
        let edge = 0.5;
        let inside = |b: (f64, f64, f64, f64)| b.0 >= bx0 + edge && b.1 >= by0 + edge && b.2 <= bx1 - edge && b.3 <= by1 - edge;
        let overlaps = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| {
            !(a.2 + gap <= b.0 || b.2 + gap <= a.0 || a.3 + gap <= b.1 || b.3 + gap <= a.1)
        };
        struct Item {
            idx: usize,
            local: (f64, f64, f64, f64),
            pads: Vec<(f64, f64, String)>,
            pose: (f64, f64, f64),
            fixed: bool,
        }
        let mut items: Vec<Item> = vec![];
        for i in self.footprint_indices() {
            let fp = &self.root.items()[i];
            let r = Self::fp_ref(fp);
            let pose = Self::fp_pose(fp);
            let local = Self::local_box(fp);
            let locked = fp.find("locked").is_some() || fp.items().iter().any(|c| c.text() == Some("locked"));
            items.push(Item {
                idx: i,
                local,
                pads: Self::pad_nets(fp),
                pose,
                fixed: keep.contains(&r) || locked,
            });
        }
        // decide which are already well placed
        let mut placed: Vec<usize> = vec![];
        let mut todo: Vec<usize> = vec![];
        for (k, it) in items.iter().enumerate() {
            let b = Self::box_at(it.local, it.pose.0, it.pose.1, it.pose.2);
            let ok = inside(b)
                && placed.iter().all(|&j| {
                    let o = &items[j];
                    !overlaps(b, Self::box_at(o.local, o.pose.0, o.pose.1, o.pose.2))
                });
            if it.fixed || (!replace && ok) {
                placed.push(k);
            } else {
                todo.push(k);
            }
        }
        // biggest (most pads) first
        todo.sort_by(|&a, &b| items[b].pads.len().cmp(&items[a].pads.len()).then(
            ((items[b].local.2 - items[b].local.0) * (items[b].local.3 - items[b].local.1))
                .partial_cmp(&((items[a].local.2 - items[a].local.0) * (items[a].local.3 - items[a].local.1)))
                .unwrap_or(std::cmp::Ordering::Equal),
        ));
        let (cx, cy) = ((bx0 + bx1) / 2.0, (by0 + by1) / 2.0);
        let step = ((bx1 - bx0).min(by1 - by0) / 60.0).clamp(0.25, 1.0);
        let mut moved = 0;
        for k in todo {
            // net -> placed pad positions
            let mut targets: HashMap<&str, Vec<(f64, f64)>> = HashMap::new();
            for &j in &placed {
                let o = &items[j];
                for (px, py, net) in &o.pads {
                    let (dx, dy) = rot(*px, *py, o.pose.2);
                    targets.entry(net.as_str()).or_default().push((o.pose.0 + dx, o.pose.1 + dy));
                }
            }
            let it = &items[k];
            let mut best: Option<(f64, (f64, f64, f64))> = None;
            for r in [0.0, 90.0, 180.0, 270.0] {
                let mut y = by0 + edge;
                while y <= by1 - edge {
                    let mut x = bx0 + edge;
                    while x <= bx1 - edge {
                        let b = Self::box_at(it.local, x, y, r);
                        if inside(b)
                            && placed.iter().all(|&j| {
                                let o = &items[j];
                                !overlaps(b, Self::box_at(o.local, o.pose.0, o.pose.1, o.pose.2))
                            })
                        {
                            let mut cost = 0.0;
                            let mut linked = false;
                            for (px, py, net) in &it.pads {
                                if let Some(ts) = targets.get(net.as_str()) {
                                    let (dx, dy) = rot(*px, *py, r);
                                    let (ax, ay) = (x + dx, y + dy);
                                    let d = ts.iter().map(|t| ((t.0 - ax).powi(2) + (t.1 - ay).powi(2)).sqrt()).fold(f64::MAX, f64::min);
                                    cost += d;
                                    linked = true;
                                }
                            }
                            // unconnected parts drift to the centre, lightly
                            cost += 0.05 * ((x - cx).powi(2) + (y - cy).powi(2)).sqrt() * if linked { 1.0 } else { 4.0 };
                            cost += r / 3600.0; // prefer 0° on ties
                            if best.is_none_or(|(c, _)| cost < c) {
                                best = Some((cost, (x, y, r)));
                            }
                        }
                        x += step;
                    }
                    y += step;
                }
            }
            let Some((_, pose)) = best else {
                return Err(format!(
                    "{} does not fit on the board ({:.1} x {:.1} mm); make the board bigger",
                    Self::fp_ref(&self.root.items()[it.idx]),
                    bx1 - bx0,
                    by1 - by0
                ));
            };
            let pose = ((pose.0 / 0.05).round() * 0.05, (pose.1 / 0.05).round() * 0.05, pose.2);
            items[k].pose = pose;
            Self::set_pose(&mut self.root.items_mut()[items[k].idx], pose.0, pose.1, pose.2);
            placed.push(k);
            moved += 1;
        }
        // total ratsnest length, roughly (star to nearest)
        let mut by_net: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
        for it in &items {
            for (px, py, net) in &it.pads {
                let (dx, dy) = rot(*px, *py, it.pose.2);
                by_net.entry(net.clone()).or_default().push((it.pose.0 + dx, it.pose.1 + dy));
            }
        }
        let mut total = 0.0;
        for pts in by_net.values() {
            for w in 1..pts.len() {
                total += pts[..w].iter().map(|p| ((p.0 - pts[w].0).powi(2) + (p.1 - pts[w].1).powi(2)).sqrt()).fold(f64::MAX, f64::min);
            }
        }
        Ok((moved, total, step))
    }

    /// Size an outline to fit the footprints' total area (with room to route).
    pub fn auto_outline(&mut self) -> (f64, f64) {
        let mut area = 0.0;
        let mut maxw: f64 = 0.0;
        for i in self.footprint_indices() {
            let b = Self::local_box(&self.root.items()[i]);
            let (w, h) = (b.2 - b.0 + 1.0, b.3 - b.1 + 1.0);
            area += w * h;
            maxw = maxw.max(w.max(h));
        }
        let side = (area * 3.0).sqrt().max(maxw + 4.0).max(15.0);
        let (w, h) = ((side * 1.25).ceil(), side.ceil());
        self.set_outline(100.0, 100.0, w, h);
        (w, h)
    }

    // ---------- pours ----------

    pub fn add_pour(&mut self, net: &str, layers: &[String], clearance: f64) -> Result<(), String> {
        let (x0, y0, x1, y1) = self.outline().ok_or("the board has no outline")?;
        // replace any earlier pour of this net on these layers
        self.root.items_mut().retain(|z| {
            !(z.head() == Some("zone")
                && z.val("net") == Some(net)
                && z.val("layer").is_some_and(|ly| layers.iter().any(|x| x == ly)))
        });
        for layer in layers {
            self.insert_item(l(
                "zone",
                vec![
                    l("net", vec![s(net)]),
                    l("layer", vec![s(layer)]),
                    sexpr::uuid(),
                    l("hatch", vec![a("edge"), n(0.5)]),
                    l("connect_pads", vec![l("clearance", vec![n(clearance)])]),
                    l("min_thickness", vec![n(0.25)]),
                    l(
                        "fill",
                        vec![
                            a("yes"),
                            l("thermal_gap", vec![n(0.5)]),
                            l("thermal_bridge_width", vec![n(0.5)]),
                            l("island_removal_mode", vec![n(1.0)]),
                            l("island_area_min", vec![n(10.0)]),
                        ],
                    ),
                    l(
                        "polygon",
                        vec![l(
                            "pts",
                            vec![
                                l("xy", vec![n(x0), n(y0)]),
                                l("xy", vec![n(x1), n(y0)]),
                                l("xy", vec![n(x1), n(y1)]),
                                l("xy", vec![n(x0), n(y1)]),
                            ],
                        )],
                    ),
                ],
            ));
        }
        Ok(())
    }

    pub fn remove_routing(&mut self, nets: Option<&[String]>) -> usize {
        let before = self.root.items().len();
        self.root.items_mut().retain(|c| {
            if !matches!(c.head(), Some("segment") | Some("arc") | Some("via")) {
                return true;
            }
            match nets {
                Some(ns) => !c.val("net").is_some_and(|nn| ns.iter().any(|x| x == nn || x.trim_start_matches('/') == nn.trim_start_matches('/'))),
                None => false,
            }
        });
        before - self.root.items().len()
    }
}

/// A library footprint turned into a board footprint for this component.
fn instantiate(mut fp: Sx, lib_id: &str, c: &super::sch::Comp, pose: (f64, f64, f64)) -> Sx {
    fp.set_arg(0, s(lib_id));
    fp.items_mut().retain(|x| !matches!(x.head(), Some("version") | Some("generator") | Some("generator_version") | Some("uuid") | Some("at") | Some("path") | Some("sheetname") | Some("sheetfile")));
    if fp.find("layer").is_none() {
        fp.items_mut().insert(1, l("layer", vec![s("F.Cu")]));
    }
    let lpos = fp.items().iter().position(|x| x.head() == Some("layer")).unwrap_or(1);
    fp.items_mut().insert(lpos + 1, sexpr::uuid());
    fp.items_mut().insert(lpos + 2, l("at", vec![n(pose.0), n(pose.1)]));
    // properties get uuids; path ties the footprint to its symbol
    for p in fp.all_mut("property") {
        if p.find("uuid").is_none() {
            p.push(sexpr::uuid());
        }
    }
    let after_props = fp.items().iter().rposition(|x| x.head() == Some("property")).map(|p| p + 1).unwrap_or(fp.items().len());
    let sheetname = c.props.get("Sheetname").cloned().unwrap_or_else(|| "/".into());
    let sheetfile = c.props.get("Sheetfile").cloned().unwrap_or_default();
    fp.items_mut().insert(after_props, l("path", vec![s(&c.path)]));
    fp.items_mut().insert(after_props + 1, l("sheetname", vec![s(&sheetname)]));
    fp.items_mut().insert(after_props + 2, l("sheetfile", vec![s(&sheetfile)]));
    for pad in fp.all_mut("pad") {
        if pad.find("uuid").is_none() {
            pad.push(sexpr::uuid());
        }
    }
    for g in fp.items_mut().iter_mut() {
        if g.head().is_some_and(|h| h.starts_with("fp_")) && g.find("uuid").is_none() {
            g.push(sexpr::uuid());
        }
    }
    if pose.2 != 0.0 {
        Pcb::set_pose(&mut fp, pose.0, pose.1, pose.2);
    }
    fp
}

/// An empty KiCad 10 two- or four-layer board.
pub fn blank(title: &str, layers: u32) -> Sx {
    let mut ls = vec![l("0", vec![s("F.Cu"), a("signal")])];
    if layers >= 4 {
        ls.push(l("4", vec![s("In1.Cu"), a("power")]));
        ls.push(l("6", vec![s("In2.Cu"), a("power")]));
    }
    ls.push(l("2", vec![s("B.Cu"), a("signal")]));
    for (id, name) in [
        ("9", "F.Adhes"),
        ("11", "B.Adhes"),
        ("13", "F.Paste"),
        ("15", "B.Paste"),
        ("5", "F.SilkS"),
        ("7", "B.SilkS"),
        ("1", "F.Mask"),
        ("3", "B.Mask"),
        ("17", "Dwgs.User"),
        ("19", "Cmts.User"),
        ("21", "Eco1.User"),
        ("23", "Eco2.User"),
        ("25", "Edge.Cuts"),
        ("27", "Margin"),
        ("31", "F.CrtYd"),
        ("29", "B.CrtYd"),
        ("35", "F.Fab"),
        ("33", "B.Fab"),
    ] {
        ls.push(l(id, vec![s(name), a("user")]));
    }
    l(
        "kicad_pcb",
        vec![
            l("version", vec![a("20260206")]),
            l("generator", vec![s("pcbnew")]),
            l("generator_version", vec![s("10.0")]),
            l("general", vec![l("thickness", vec![n(1.6)]), l("legacy_teardrops", vec![a("no")])]),
            l("paper", vec![s("A4")]),
            l(
                "title_block",
                vec![l("title", vec![s(title)]), l("date", vec![s(&chrono::Local::now().format("%Y-%m-%d").to_string())]), l("rev", vec![s("1")])],
            ),
            Sx::List(std::iter::once(a("layers")).chain(ls).collect()),
            l("setup", vec![l("pad_to_mask_clearance", vec![n(0.0)]), l("allow_soldermask_bridges_in_footprints", vec![a("no")])]),
            l("embedded_fonts", vec![a("no")]),
        ],
    )
}
