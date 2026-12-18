//! A read-only model of a .kicad_pcb: copper layers, pads, tracks, vias,
//! outline, keepouts, plus connectivity (which nets are still unrouted).

use super::sexpr::{self, Sx};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub struct Pt {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone)]
pub enum Shape {
    /// Rotated rectangle: centre, half sizes, angle (deg).
    Rect { hw: f64, hh: f64, angle: f64 },
    Circle { r: f64 },
}

#[derive(Debug, Clone)]
pub struct Pad {
    pub footprint: String,
    pub number: String,
    pub at: Pt,
    pub shape: Shape,
    /// Copper layer indices.
    pub layers: Vec<usize>,
    pub net: String,
    /// Drill diameter (0 = SMD).
    pub drill: f64,
    /// Local clearance override (pad or footprint `(clearance x)`).
    pub clearance: Option<f64>,
}

/// Copper drawn as graphics (footprint fp_poly / fp_line ..., board gr_* on copper).
#[derive(Debug, Clone)]
pub struct CopperShape {
    pub segs: Vec<(Pt, Pt)>,
    /// Closed outline when filled.
    pub fill: Option<Vec<Pt>>,
    pub width: f64,
    pub layer: usize,
}

impl CopperShape {
    pub fn dist(&self, p: Pt) -> f64 {
        if let Some(poly) = &self.fill {
            if point_in_poly(p, poly) {
                return -1.0;
            }
        }
        self.segs.iter().map(|(a, b)| seg_dist(p, *a, *b)).fold(f64::MAX, f64::min) - self.width / 2.0
    }

    pub fn extent(&self) -> (Pt, f64) {
        let pts: Vec<Pt> = self.segs.iter().flat_map(|(a, b)| [*a, *b]).collect();
        let (mut lo, mut hi) = (pts[0], pts[0]);
        for p in &pts {
            lo = Pt { x: lo.x.min(p.x), y: lo.y.min(p.y) };
            hi = Pt { x: hi.x.max(p.x), y: hi.y.max(p.y) };
        }
        let c = Pt { x: (lo.x + hi.x) / 2.0, y: (lo.y + hi.y) / 2.0 };
        (c, ((hi.x - lo.x).powi(2) + (hi.y - lo.y).powi(2)).sqrt() / 2.0 + self.width / 2.0)
    }
}

pub fn point_in_poly(p: Pt, poly: &[Pt]) -> bool {
    let mut inside = false;
    let n = poly.len();
    if n < 3 {
        return false;
    }
    let mut j = n - 1;
    for i in 0..n {
        let (a, b) = (poly[i], poly[j]);
        if (a.y > p.y) != (b.y > p.y) && p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y) + a.x {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Outline of a graphic item (gr_* or fp_*), transformed by `xf`:
/// its segments and, when it is a closed shape, the polygon.
fn graphic_outline(g: &Sx, xf: &dyn Fn(Pt) -> Pt) -> Option<(Vec<(Pt, Pt)>, Option<Vec<Pt>>)> {
    let p = |name: &str| g.xy(name).map(|(x, y)| xf(Pt { x, y }));
    let kind = g.head()?.split('_').nth(1)?;
    let closed = |pts: Vec<Pt>| {
        let mut segs: Vec<(Pt, Pt)> = pts.windows(2).map(|w| (w[0], w[1])).collect();
        segs.push((*pts.last().unwrap(), pts[0]));
        (segs, Some(pts))
    };
    match kind {
        "line" => Some((vec![(p("start")?, p("end")?)], None)),
        "arc" => {
            let pts = arc_points(p("start")?, p("mid")?, p("end")?);
            Some((pts.windows(2).map(|w| (w[0], w[1])).collect(), None))
        }
        "rect" => {
            let (a, e) = (g.xy("start")?, g.xy("end")?);
            let pts = vec![
                xf(Pt { x: a.0, y: a.1 }),
                xf(Pt { x: e.0, y: a.1 }),
                xf(Pt { x: e.0, y: e.1 }),
                xf(Pt { x: a.0, y: e.1 }),
            ];
            Some(closed(pts))
        }
        "circle" => {
            let (c, e) = (g.xy("center")?, g.xy("end")?);
            let r = ((e.0 - c.0).powi(2) + (e.1 - c.1).powi(2)).sqrt();
            let pts = (0..48)
                .map(|i| {
                    let a = std::f64::consts::TAU * i as f64 / 48.0;
                    xf(Pt { x: c.0 + r * a.cos(), y: c.1 + r * a.sin() })
                })
                .collect();
            Some(closed(pts))
        }
        "poly" => {
            let pts: Vec<Pt> = g
                .find("pts")?
                .all("xy")
                .filter_map(|xy| Some(xf(Pt { x: xy.arg_num(0)?, y: xy.arg_num(1)? })))
                .collect();
            if pts.len() < 2 {
                return None;
            }
            Some(closed(pts))
        }
        _ => None,
    }
}

fn is_filled(g: &Sx) -> bool {
    matches!(g.val("fill"), Some("yes" | "solid"))
}

fn stroke_width(g: &Sx) -> f64 {
    g.find("stroke").and_then(|s| s.val("width")).or_else(|| g.val("width")).and_then(|v| v.parse().ok()).unwrap_or(0.0)
}

#[derive(Debug, Clone)]
pub struct Track {
    pub a: Pt,
    pub b: Pt,
    pub width: f64,
    pub layer: usize,
    pub net: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Via {
    pub at: Pt,
    pub size: f64,
    pub drill: f64,
    pub net: String,
}

#[derive(Debug, Clone)]
pub struct Keepout {
    pub poly: Vec<Pt>,
    pub layers: Vec<usize>,
    pub tracks: bool,
    pub vias: bool,
}

#[derive(Debug, Default)]
pub struct Board {
    pub version: String,
    pub copper: Vec<String>,
    pub pads: Vec<Pad>,
    pub tracks: Vec<Track>,
    pub vias: Vec<Via>,
    /// Board outline segments (Edge.Cuts), arcs flattened.
    pub edges: Vec<(Pt, Pt)>,
    pub keepouts: Vec<Keepout>,
    pub copper_shapes: Vec<CopperShape>,
    /// Net numbers when the file uses the numbered (KiCad <= 9) form.
    pub net_numbers: Option<HashMap<String, i64>>,
    pub footprints: usize,
}

impl Pad {
    /// Signed distance from p to the pad's copper (<= 0 inside).
    pub fn dist(&self, p: Pt) -> f64 {
        let (dx, dy) = (p.x - self.at.x, p.y - self.at.y);
        match self.shape {
            Shape::Circle { r } => (dx * dx + dy * dy).sqrt() - r,
            Shape::Rect { hw, hh, angle } => {
                let a = angle.to_radians();
                // rotate the point into the pad's frame (KiCad: y down, ccw positive)
                let lx = dx * a.cos() - dy * a.sin();
                let ly = dx * a.sin() + dy * a.cos();
                let qx = lx.abs() - hw;
                let qy = ly.abs() - hh;
                let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
                outside + qx.max(qy).min(0.0)
            }
        }
    }

    pub fn radius(&self) -> f64 {
        match self.shape {
            Shape::Circle { r } => r,
            Shape::Rect { hw, hh, .. } => (hw * hw + hh * hh).sqrt(),
        }
    }
}

pub fn seg_dist(p: Pt, a: Pt, b: Pt) -> f64 {
    let (vx, vy) = (b.x - a.x, b.y - a.y);
    let len2 = vx * vx + vy * vy;
    let t = if len2 == 0.0 { 0.0 } else { (((p.x - a.x) * vx + (p.y - a.y) * vy) / len2).clamp(0.0, 1.0) };
    let (cx, cy) = (a.x + t * vx, a.y + t * vy);
    ((p.x - cx).powi(2) + (p.y - cy).powi(2)).sqrt()
}

fn rot(p: Pt, deg: f64) -> Pt {
    let a = deg.to_radians();
    Pt { x: p.x * a.cos() + p.y * a.sin(), y: -p.x * a.sin() + p.y * a.cos() }
}

fn at3(n: &Sx) -> Option<(Pt, f64)> {
    let at = n.find("at")?;
    Some((Pt { x: at.arg_num(0)?, y: at.arg_num(1)? }, at.arg_num(2).unwrap_or(0.0)))
}

fn arc_points(s: Pt, m: Pt, e: Pt) -> Vec<Pt> {
    // circle through three points
    let d = 2.0 * (s.x * (m.y - e.y) + m.x * (e.y - s.y) + e.x * (s.y - m.y));
    if d.abs() < 1e-12 {
        return vec![s, e];
    }
    let s2 = s.x * s.x + s.y * s.y;
    let m2 = m.x * m.x + m.y * m.y;
    let e2 = e.x * e.x + e.y * e.y;
    let cx = (s2 * (m.y - e.y) + m2 * (e.y - s.y) + e2 * (s.y - m.y)) / d;
    let cy = (s2 * (e.x - m.x) + m2 * (s.x - e.x) + e2 * (m.x - s.x)) / d;
    let r = ((s.x - cx).powi(2) + (s.y - cy).powi(2)).sqrt();
    let a0 = (s.y - cy).atan2(s.x - cx);
    let am = (m.y - cy).atan2(m.x - cx);
    let a1 = (e.y - cy).atan2(e.x - cx);
    let norm = |a: f64| a.rem_euclid(std::f64::consts::TAU);
    let mut sweep = norm(a1 - a0);
    if norm(am - a0) > sweep {
        sweep -= std::f64::consts::TAU;
    }
    let n = ((sweep.abs() * r / 0.5).ceil() as usize).clamp(4, 64);
    (0..=n)
        .map(|i| {
            let a = a0 + sweep * i as f64 / n as f64;
            Pt { x: cx + r * a.cos(), y: cy + r * a.sin() }
        })
        .collect()
}

impl Board {
    pub fn load(path: &Path) -> Result<(Board, String), String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let root = sexpr::parse(&text)?;
        if root.head() != Some("kicad_pcb") {
            return Err(format!("{} is not a .kicad_pcb file", path.display()));
        }
        Ok((Board::from_sx(&root), text))
    }

    pub fn layer_index(&self, name: &str) -> Option<usize> {
        self.copper.iter().position(|l| l == name)
    }

    fn expand_layers(&self, n: &Sx) -> Vec<usize> {
        let mut out = vec![];
        for l in n.items().iter().skip(1).filter_map(|x| x.text()) {
            match l {
                "*.Cu" => out.extend(0..self.copper.len()),
                "F&B.Cu" => out.extend([0, self.copper.len().saturating_sub(1)]),
                _ => {
                    if let Some(i) = self.layer_index(l) {
                        out.push(i);
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn net_of(n: &Sx) -> (String, Option<i64>) {
        match n.find("net") {
            Some(net) => match (net.arg(0), net.arg(1)) {
                (Some(Sx::Str(name)), None) => (name.clone(), None),
                (Some(num), Some(name)) => (name.text().unwrap_or("").to_string(), num.num().map(|v| v as i64)),
                (Some(num), None) => (String::new(), num.num().map(|v| v as i64)),
                _ => (String::new(), None),
            },
            None => (String::new(), None),
        }
    }

    pub fn from_sx(root: &Sx) -> Board {
        let mut b = Board { version: root.val("version").unwrap_or("").into(), ..Default::default() };
        // Copper layers in stack order: F.Cu, In*.Cu, B.Cu.
        if let Some(layers) = root.find("layers") {
            let mut cu: Vec<String> = layers
                .items()
                .iter()
                .skip(1)
                .filter_map(|l| l.arg_text(0).map(|s| s.to_string()))
                .filter(|n| n.ends_with(".Cu"))
                .collect();
            cu.sort_by_key(|n| match n.as_str() {
                "F.Cu" => 0,
                "B.Cu" => 1000,
                n => n.trim_start_matches("In").trim_end_matches(".Cu").parse::<i32>().unwrap_or(500),
            });
            b.copper = cu;
        }
        // Numbered nets (KiCad <= 9): (net 3 "GND") at top level.
        let mut numbers: HashMap<i64, String> = HashMap::new();
        for n in root.all("net") {
            if let (Some(num), Some(name)) = (n.arg_num(0), n.arg_text(1)) {
                numbers.insert(num as i64, name.to_string());
            }
        }
        if !numbers.is_empty() {
            b.net_numbers = Some(numbers.iter().map(|(k, v)| (v.clone(), *k)).collect());
        }
        let net_name = |n: &Sx| -> String {
            let (name, num) = Board::net_of(n);
            if name.is_empty() { num.and_then(|k| numbers.get(&k).cloned()).unwrap_or_default() } else { name }
        };

        for fp in root.all("footprint").chain(root.all("module")) {
            b.footprints += 1;
            let (fat, frot) = at3(fp).unwrap_or((Pt { x: 0.0, y: 0.0 }, 0.0));
            let reference = fp
                .all("property")
                .find(|p| p.arg_text(0) == Some("Reference"))
                .and_then(|p| p.arg_text(1))
                .or_else(|| fp.all("fp_text").find(|t| t.arg_text(0) == Some("reference")).and_then(|t| t.arg_text(1)))
                .unwrap_or("?")
                .to_string();
            let fp_clearance: Option<f64> = fp.val("clearance").and_then(|v| v.parse().ok());
            let xf = |p: Pt| {
                let o = rot(p, frot);
                Pt { x: fat.x + o.x, y: fat.y + o.y }
            };
            for g in fp.items().iter().filter(|n| n.head().is_some_and(|h| h.starts_with("fp_"))) {
                let Some(layer_name) = g.val("layer") else { continue };
                if layer_name == "Edge.Cuts" {
                    if let Some((segs, _)) = graphic_outline(g, &xf) {
                        b.edges.extend(segs);
                    }
                } else if let Some(layer) = b.layer_index(layer_name) {
                    if let Some((segs, poly)) = graphic_outline(g, &xf) {
                        let fill = if is_filled(g) { poly } else { None };
                        b.copper_shapes.push(CopperShape { segs, fill, width: stroke_width(g), layer });
                    }
                }
            }
            for pad in fp.all("pad") {
                let Some((pat, prot)) = at3(pad) else { continue };
                let off = rot(pat, frot);
                let at = Pt { x: fat.x + off.x, y: fat.y + off.y };
                let size = pad.find("size");
                let (w, h) = (
                    size.and_then(|s| s.arg_num(0)).unwrap_or(0.0),
                    size.and_then(|s| s.arg_num(1)).unwrap_or(0.0),
                );
                let kind = pad.arg_text(1).unwrap_or("");
                let shape_name = pad.arg_text(2).unwrap_or("rect");
                let shape = if shape_name == "circle" {
                    Shape::Circle { r: w / 2.0 }
                } else {
                    Shape::Rect { hw: w / 2.0, hh: h / 2.0, angle: prot }
                };
                let drill = pad.find("drill").and_then(|d| d.items().iter().skip(1).find_map(|x| x.num())).unwrap_or(0.0);
                let layers = pad.find("layers").map(|l| b.expand_layers(l)).unwrap_or_default();
                let layers = if kind == "np_thru_hole" { (0..b.copper.len()).collect() } else { layers };
                let shape = if kind == "np_thru_hole" { Shape::Circle { r: drill.max(w) / 2.0 } } else { shape };
                b.pads.push(Pad {
                    footprint: reference.clone(),
                    number: pad.arg_text(0).unwrap_or("").to_string(),
                    at,
                    shape,
                    layers,
                    net: net_name(pad),
                    drill,
                    clearance: pad.val("clearance").and_then(|v| v.parse().ok()).or(fp_clearance),
                });
            }
        }
        for s in root.all("segment").chain(root.all("arc")) {
            let (Some(a), Some(e)) = (s.xy("start"), s.xy("end")) else { continue };
            let width = s.val("width").and_then(|v| v.parse().ok()).unwrap_or(0.25);
            let Some(layer) = s.val("layer").and_then(|l| b.layer_index(l)) else { continue };
            let net = net_name(s);
            let a = Pt { x: a.0, y: a.1 };
            let e = Pt { x: e.0, y: e.1 };
            let pts = match s.xy("mid") {
                Some(m) => arc_points(a, Pt { x: m.0, y: m.1 }, e),
                None => vec![a, e],
            };
            for w in pts.windows(2) {
                b.tracks.push(Track { a: w[0], b: w[1], width, layer, net: net.clone() });
            }
        }
        for v in root.all("via") {
            let Some((at, _)) = at3(v) else { continue };
            b.vias.push(Via {
                at,
                size: v.val("size").and_then(|s| s.parse().ok()).unwrap_or(0.6),
                drill: v.val("drill").and_then(|s| s.parse().ok()).unwrap_or(0.3),
                net: net_name(v),
            });
        }
        let ident = |p: Pt| p;
        for g in root.items().iter().filter(|n| n.head().is_some_and(|h| h.starts_with("gr_"))) {
            let Some(layer_name) = g.val("layer") else { continue };
            if layer_name == "Edge.Cuts" {
                if let Some((segs, _)) = graphic_outline(g, &ident) {
                    b.edges.extend(segs);
                }
            } else if let Some(layer) = b.layer_index(layer_name) {
                if let Some((segs, poly)) = graphic_outline(g, &ident) {
                    let fill = if is_filled(g) { poly } else { None };
                    b.copper_shapes.push(CopperShape { segs, fill, width: stroke_width(g), layer });
                }
            }
        }
        for z in root.all("zone") {
            let Some(k) = z.find("keepout") else { continue };
            let tracks = k.val("tracks") == Some("not_allowed");
            let vias = k.val("vias") == Some("not_allowed");
            if !tracks && !vias {
                continue;
            }
            let layers = match (z.find("layers"), z.val("layer")) {
                (Some(l), _) => b.expand_layers(l),
                (None, Some(l)) => b.layer_index(l).into_iter().collect(),
                _ => vec![],
            };
            if let Some(poly) = z.find("polygon").and_then(|p| p.find("pts")) {
                let pts: Vec<Pt> = poly.all("xy").filter_map(|xy| Some(Pt { x: xy.arg_num(0)?, y: xy.arg_num(1)? })).collect();
                if pts.len() >= 3 {
                    b.keepouts.push(Keepout { poly: pts, layers, tracks, vias });
                }
            }
        }
        b
    }

    pub fn bbox(&self) -> Option<(Pt, Pt)> {
        let pts: Vec<Pt> = if !self.edges.is_empty() {
            self.edges.iter().flat_map(|(a, b)| [*a, *b]).collect()
        } else {
            self.pads.iter().map(|p| p.at).collect()
        };
        if pts.is_empty() {
            return None;
        }
        let mut lo = pts[0];
        let mut hi = pts[0];
        for p in &pts {
            lo.x = lo.x.min(p.x);
            lo.y = lo.y.min(p.y);
            hi.x = hi.x.max(p.x);
            hi.y = hi.y.max(p.y);
        }
        if self.edges.is_empty() {
            lo.x -= 3.0;
            lo.y -= 3.0;
            hi.x += 3.0;
            hi.y += 3.0;
        }
        Some((lo, hi))
    }

    /// Connectivity islands per net: net -> list of islands, each a list of items.
    pub fn islands(&self) -> BTreeMap<String, Vec<Vec<Item>>> {
        let mut by_net: BTreeMap<String, Vec<Item>> = BTreeMap::new();
        for (i, p) in self.pads.iter().enumerate() {
            if !p.net.is_empty() && !p.layers.is_empty() {
                by_net.entry(p.net.clone()).or_default().push(Item::Pad(i));
            }
        }
        for (i, t) in self.tracks.iter().enumerate() {
            if !t.net.is_empty() {
                by_net.entry(t.net.clone()).or_default().push(Item::Track(i));
            }
        }
        for (i, v) in self.vias.iter().enumerate() {
            if !v.net.is_empty() {
                by_net.entry(v.net.clone()).or_default().push(Item::Via(i));
            }
        }
        let mut out = BTreeMap::new();
        for (net, items) in by_net {
            let n = items.len();
            let mut parent: Vec<usize> = (0..n).collect();
            fn find(p: &mut [usize], i: usize) -> usize {
                let mut r = i;
                while p[r] != r {
                    r = p[r];
                }
                let mut c = i;
                while p[c] != r {
                    let nx = p[c];
                    p[c] = r;
                    c = nx;
                }
                r
            }
            for i in 0..n {
                for j in i + 1..n {
                    if self.touch(&items[i], &items[j]) {
                        let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                        if a != b {
                            parent[a] = b;
                        }
                    }
                }
            }
            let mut groups: BTreeMap<usize, Vec<Item>> = BTreeMap::new();
            for i in 0..n {
                let r = find(&mut parent, i);
                groups.entry(r).or_default().push(items[i]);
            }
            // Only nets with at least two pads matter for routing.
            let pads = items.iter().filter(|i| matches!(i, Item::Pad(_))).count();
            if pads >= 2 {
                out.insert(net, groups.into_values().collect());
            }
        }
        out
    }

    fn item_layers(&self, it: &Item) -> Vec<usize> {
        match *it {
            Item::Pad(i) => self.pads[i].layers.clone(),
            Item::Track(i) => vec![self.tracks[i].layer],
            Item::Via(_) => (0..self.copper.len()).collect(),
        }
    }

    fn touch(&self, a: &Item, b: &Item) -> bool {
        let la = self.item_layers(a);
        if !self.item_layers(b).iter().any(|l| la.contains(l)) {
            return false;
        }
        const EPS: f64 = 0.005;
        match (*a, *b) {
            (Item::Pad(i), Item::Pad(j)) => {
                let (p, q) = (&self.pads[i], &self.pads[j]);
                p.dist(q.at) <= 0.0 || q.dist(p.at) <= 0.0
            }
            (Item::Pad(i), Item::Track(j)) | (Item::Track(j), Item::Pad(i)) => {
                let (p, t) = (&self.pads[i], &self.tracks[j]);
                p.dist(t.a) <= t.width / 2.0 + EPS || p.dist(t.b) <= t.width / 2.0 + EPS || seg_dist(p.at, t.a, t.b) <= t.width / 2.0
            }
            (Item::Pad(i), Item::Via(j)) | (Item::Via(j), Item::Pad(i)) => {
                self.pads[i].dist(self.vias[j].at) <= self.vias[j].size / 2.0
            }
            (Item::Track(i), Item::Track(j)) => {
                let (s, t) = (&self.tracks[i], &self.tracks[j]);
                let r = (s.width.max(t.width)) / 2.0 + EPS;
                seg_dist(s.a, t.a, t.b) <= r || seg_dist(s.b, t.a, t.b) <= r || seg_dist(t.a, s.a, s.b) <= r || seg_dist(t.b, s.a, s.b) <= r
            }
            (Item::Track(i), Item::Via(j)) | (Item::Via(j), Item::Track(i)) => {
                seg_dist(self.vias[j].at, self.tracks[i].a, self.tracks[i].b) <= self.vias[j].size / 2.0 + EPS
            }
            (Item::Via(i), Item::Via(j)) => {
                let (v, w) = (&self.vias[i], &self.vias[j]);
                ((v.at.x - w.at.x).powi(2) + (v.at.y - w.at.y).powi(2)).sqrt() <= (v.size + w.size) / 2.0
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Item {
    Pad(usize),
    Track(usize),
    Via(usize),
}

/// Design rules from the project's .kicad_pro (Default net class), if present.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    pub track_width: f64,
    pub clearance: f64,
    pub via_diameter: f64,
    pub via_drill: f64,
    pub edge_clearance: f64,
}

impl Default for Rules {
    fn default() -> Self {
        Self { track_width: 0.25, clearance: 0.2, via_diameter: 0.6, via_drill: 0.3, edge_clearance: 0.5 }
    }
}

impl Rules {
    pub fn from_project(pcb: &Path) -> Rules {
        let mut r = Rules::default();
        let pro = pcb.with_extension("kicad_pro");
        let Ok(text) = std::fs::read_to_string(pro) else { return r };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return r };
        if let Some(classes) = v.pointer("/net_settings/classes").and_then(|c| c.as_array()) {
            if let Some(d) = classes.iter().find(|c| c["name"] == "Default").or(classes.first()) {
                let f = |k: &str| d[k].as_f64();
                r.track_width = f("track_width").unwrap_or(r.track_width);
                r.clearance = f("clearance").unwrap_or(r.clearance);
                r.via_diameter = f("via_diameter").unwrap_or(r.via_diameter);
                r.via_drill = f("via_drill").unwrap_or(r.via_drill);
            }
        }
        if let Some(e) = v.pointer("/board/design_settings/rules/min_copper_edge_clearance").and_then(|x| x.as_f64()) {
            r.edge_clearance = e.max(0.1);
        }
        r
    }
}
