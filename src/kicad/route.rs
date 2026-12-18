//! In-process autorouter: KiCadRoutingTools' grid A* kernel (grid_router crate)
//! driven from Rust. Routes every net that is not yet fully connected, net by
//! net, growing a tree from the net's first island to each other island, and
//! appends the new tracks and vias to the board file.

use super::pcb::{point_in_poly, seg_dist, Board, Item, Pt, Rules};
use super::sexpr::quote;
use grid_router::{GridObstacleMap, GridRouter, TrackMarginArg};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct RouteOptions {
    pub grid: f64,
    pub rules: Rules,
    pub nets: Option<Vec<String>>,
    pub skip_nets: Vec<String>,
    pub via_cost: i32,
    pub max_iterations: u32,
    pub layers: Option<Vec<String>>,
    pub time_limit_s: u64,
    /// Nets with at least this many pads (power, ground) are routed first.
    pub big_net_pads: usize,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct RouteReport {
    pub routed: Vec<String>,
    pub failed: Vec<String>,
    pub already_connected: usize,
    pub segments_added: usize,
    pub vias_added: usize,
    pub seconds: f64,
    pub notes: Vec<String>,
}

struct Grid {
    step: f64,
    nl: usize,
}

impl Grid {
    fn g(&self, v: f64) -> i32 {
        (v / self.step).round() as i32
    }
    fn w(&self, g: i32) -> f64 {
        g as f64 * self.step
    }
    /// Grid cells whose centres satisfy `pred`, within the box around (c, r).
    fn cells(&self, c: Pt, r: f64, mut pred: impl FnMut(Pt) -> bool) -> Vec<(i32, i32)> {
        let (x0, x1) = (self.g(c.x - r) - 1, self.g(c.x + r) + 1);
        let (y0, y1) = (self.g(c.y - r) - 1, self.g(c.y + r) + 1);
        let mut out = vec![];
        for gx in x0..=x1 {
            for gy in y0..=y1 {
                if pred(Pt { x: self.w(gx), y: self.w(gy) }) {
                    out.push((gx, gy));
                }
            }
        }
        out
    }
}

/// Cells (per layer) and via cells a net's copper blocks for everyone else.
#[derive(Default, Clone)]
struct Stamp {
    cells: Vec<(i32, i32, usize)>,
    vias: Vec<(i32, i32)>,
}

impl Stamp {
    fn add_to(&self, m: &mut GridObstacleMap) {
        for &(x, y, l) in &self.cells {
            m.add_blocked_cell(x, y, l);
        }
        for &(x, y) in &self.vias {
            m.add_blocked_via(x, y);
        }
    }
    fn remove_from(&self, m: &mut GridObstacleMap) {
        for &(x, y, l) in &self.cells {
            m.remove_blocked_cell(x, y, l);
        }
        for &(x, y) in &self.vias {
            m.remove_blocked_via(x, y);
        }
    }
}

/// Copper geometry: distance from a point, and the layers it is on.
enum Geo {
    Pad(usize),
    Seg(Pt, Pt, f64),
    Disc(Pt, f64),
    Shape(usize),
}

struct Ctx<'a> {
    b: &'a Board,
    g: Grid,
    r: Rules,
    /// Copper layers routing may use.
    allowed: Vec<bool>,
}

impl Ctx<'_> {
    fn dist(&self, geo: &Geo, p: Pt) -> f64 {
        match *geo {
            Geo::Pad(i) => self.b.pads[i].dist(p),
            Geo::Seg(a, b, w) => seg_dist(p, a, b) - w / 2.0,
            Geo::Disc(c, r) => ((p.x - c.x).powi(2) + (p.y - c.y).powi(2)).sqrt() - r,
            Geo::Shape(i) => self.b.copper_shapes[i].dist(p),
        }
    }

    fn extent(&self, geo: &Geo) -> (Pt, f64) {
        match *geo {
            Geo::Pad(i) => (self.b.pads[i].at, self.b.pads[i].radius()),
            Geo::Seg(a, b, w) => {
                let c = Pt { x: (a.x + b.x) / 2.0, y: (a.y + b.y) / 2.0 };
                (c, ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt() / 2.0 + w / 2.0)
            }
            Geo::Disc(c, r) => (c, r),
            Geo::Shape(i) => self.b.copper_shapes[i].extent(),
        }
    }

    /// Stamp one piece of copper on `layers`.
    fn stamp(&self, geo: &Geo, layers: &[usize], s: &mut Stamp) {
        self.stamp_cl(geo, layers, self.r.clearance, s)
    }

    fn stamp_cl(&self, geo: &Geo, layers: &[usize], clearance: f64, s: &mut Stamp) {
        // + a small margin: segments between cell centres can pass a little
        // closer to a corner than the centres themselves.
        let m = self.g.step * 0.15;
        let track_r = clearance + self.r.track_width / 2.0 + m;
        let via_r = clearance + self.r.via_diameter / 2.0 + m;
        let (c, ext) = self.extent(geo);
        for (gx, gy) in self.g.cells(c, ext + track_r, |p| self.dist(geo, p) < track_r) {
            for &l in layers {
                s.cells.push((gx, gy, l));
            }
        }
        if !layers.is_empty() {
            s.vias.extend(self.g.cells(c, ext + via_r, |p| self.dist(geo, p) < via_r));
        }
    }

    /// Cells inside an item's copper where a route may start or end.
    fn terminals(&self, it: &Item) -> Vec<(i32, i32, u8)> {
        let mut out = vec![];
        match *it {
            Item::Pad(i) => {
                let p = &self.b.pads[i];
                let inside = self.g.cells(p.at, p.radius(), |q| p.dist(q) <= -0.01);
                let cells = if inside.is_empty() { vec![(self.g.g(p.at.x), self.g.g(p.at.y))] } else { inside };
                for (x, y) in cells {
                    for &l in &p.layers {
                        if self.allowed[l] {
                            out.push((x, y, l as u8));
                        }
                    }
                }
            }
            Item::Track(i) => {
                let t = &self.b.tracks[i];
                if self.allowed[t.layer] {
                    let geo = Geo::Seg(t.a, t.b, t.width);
                    let (c, ext) = self.extent(&geo);
                    for (x, y) in self.g.cells(c, ext, |q| seg_dist(q, t.a, t.b) <= (t.width / 2.0 - 0.01).max(0.01)) {
                        out.push((x, y, t.layer as u8));
                    }
                }
            }
            Item::Via(i) => {
                let v = &self.b.vias[i];
                for l in 0..self.b.copper.len() {
                    if self.allowed[l] {
                        out.push((self.g.g(v.at.x), self.g.g(v.at.y), l as u8));
                    }
                }
            }
        }
        out
    }

    fn item_stamp(&self, it: &Item) -> Stamp {
        let mut s = Stamp::default();
        match *it {
            Item::Pad(i) => {
                let p = &self.b.pads[i];
                // Drilled pads take every layer's space around the hole.
                let layers: Vec<usize> = if p.drill > 0.0 { (0..self.g.nl).collect() } else { p.layers.clone() };
                let cl = p.clearance.unwrap_or(0.0).max(self.r.clearance);
                self.stamp_cl(&Geo::Pad(i), &layers, cl, &mut s);
            }
            Item::Track(i) => {
                let t = &self.b.tracks[i];
                self.stamp(&Geo::Seg(t.a, t.b, t.width), &[t.layer], &mut s);
            }
            Item::Via(i) => {
                let v = &self.b.vias[i];
                self.stamp(&Geo::Disc(v.at, v.size / 2.0), &(0..self.g.nl).collect::<Vec<_>>(), &mut s);
            }
        }
        s
    }
}

fn fmt(v: f64) -> String {
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

/// Route the board; returns the report and the text to splice into the file.
pub fn autoroute(board: &Board, opt: &RouteOptions) -> Result<(RouteReport, String), String> {
    let started = Instant::now();
    let nl = board.copper.len();
    if nl == 0 {
        return Err("no copper layers found".into());
    }
    let mut allowed = vec![true; nl];
    if let Some(ls) = &opt.layers {
        allowed = (0..nl).map(|i| ls.iter().any(|l| l == &board.copper[i])).collect();
        if !allowed.iter().any(|a| *a) {
            return Err(format!("none of {ls:?} is a copper layer ({:?})", board.copper));
        }
    }
    let ctx = Ctx { b: board, g: Grid { step: opt.grid, nl }, r: opt.rules, allowed: allowed.clone() };
    let g = &ctx.g;
    let (lo, hi) = board.bbox().ok_or("board has no outline and no pads")?;
    let cells = ((hi.x - lo.x) / opt.grid) * ((hi.y - lo.y) / opt.grid);
    if cells > 25_000_000.0 {
        return Err(format!("grid too fine for this board ({cells:.0} cells): raise grid"));
    }
    let mut report = RouteReport::default();
    let mut map = GridObstacleMap::new(nl);

    // Board edge and everything outside it: permanent keep-out.
    let (gx0, gx1, gy0, gy1) = (g.g(lo.x) - 3, g.g(hi.x) + 3, g.g(lo.y) - 3, g.g(hi.y) + 3);
    let edge_track = opt.rules.edge_clearance + opt.rules.track_width / 2.0 + opt.grid * 0.5;
    let edge_via = opt.rules.edge_clearance + opt.rules.via_diameter / 2.0 + opt.grid * 0.5;
    let has_outline = !board.edges.is_empty();
    for gy in gy0..=gy1 {
        let y = g.w(gy);
        // Crossings of this row with the outline (even-odd fill).
        let mut xs: Vec<f64> = vec![];
        if has_outline {
            for (a, b) in &board.edges {
                if (a.y > y) != (b.y > y) {
                    xs.push(a.x + (y - a.y) * (b.x - a.x) / (b.y - a.y));
                }
            }
            xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        }
        for gx in gx0..=gx1 {
            let x = g.w(gx);
            let frame = gx <= gx0 + 1 || gx >= gx1 - 1 || gy <= gy0 + 1 || gy >= gy1 - 1;
            let inside = if has_outline { xs.iter().filter(|&&c| c < x).count() % 2 == 1 } else { !frame };
            let (mut block_t, mut block_v) = (frame || !inside, frame || !inside);
            if !block_t && has_outline {
                let p = Pt { x, y };
                let d = board.edges.iter().map(|(a, b)| seg_dist(p, *a, *b)).fold(f64::MAX, f64::min);
                block_t = d < edge_track;
                block_v = d < edge_via;
            }
            for l in 0..nl {
                if block_t || !allowed[l] {
                    map.add_static_blocked_cell(gx, gy, l);
                }
            }
            if block_v {
                map.add_static_blocked_via(gx, gy);
            }
        }
    }
    for k in &board.keepouts {
        let (mut klo, mut khi) = (k.poly[0], k.poly[0]);
        for p in &k.poly {
            klo = Pt { x: klo.x.min(p.x), y: klo.y.min(p.y) };
            khi = Pt { x: khi.x.max(p.x), y: khi.y.max(p.y) };
        }
        for gx in g.g(klo.x) - 1..=g.g(khi.x) + 1 {
            for gy in g.g(klo.y) - 1..=g.g(khi.y) + 1 {
                if point_in_poly(Pt { x: g.w(gx), y: g.w(gy) }, &k.poly) {
                    if k.tracks {
                        for &l in &k.layers {
                            map.add_static_blocked_cell(gx, gy, l);
                        }
                    }
                    if k.vias {
                        map.add_static_blocked_via(gx, gy);
                    }
                }
            }
        }
    }
    if board.keepouts.iter().any(|k| k.layers.is_empty()) {
        report.notes.push("a keepout with no copper layers was ignored".into());
    }

    // Stamp all existing copper, by net (unnamed copper and NPTH holes are permanent).
    let mut stamps: HashMap<String, Stamp> = HashMap::new();
    let mut all_items: Vec<(String, Item)> = vec![];
    for (i, p) in board.pads.iter().enumerate() {
        all_items.push((p.net.clone(), Item::Pad(i)));
    }
    for (i, t) in board.tracks.iter().enumerate() {
        all_items.push((t.net.clone(), Item::Track(i)));
    }
    for (i, v) in board.vias.iter().enumerate() {
        all_items.push((v.net.clone(), Item::Via(i)));
    }
    for (net, it) in &all_items {
        let s = ctx.item_stamp(it);
        if net.is_empty() {
            s.add_to(&mut map);
        } else {
            s.add_to(&mut map);
            let e = stamps.entry(net.clone()).or_default();
            e.cells.extend(s.cells);
            e.vias.extend(s.vias);
        }
    }

    for (i, cs) in board.copper_shapes.iter().enumerate() {
        if cs.segs.is_empty() {
            continue;
        }
        let mut s = Stamp::default();
        ctx.stamp(&Geo::Shape(i), &[cs.layer], &mut s);
        s.add_to(&mut map);
    }

    let router = GridRouter::new(
        opt.via_cost,
        1.0,
        None,
        Some(1),
        0,
        0,
        None,
        None,
        None,
        0,
        0,
        0,
        None,
    );

    let islands = board.islands();
    // Short nets first: they are easiest and leave room for the long ones.
    let mut order: Vec<(&String, &Vec<Vec<Item>>)> = islands.iter().collect();
    let span = |isl: &Vec<Vec<Item>>| -> f64 {
        let pts: Vec<Pt> = isl
            .iter()
            .flatten()
            .filter_map(|it| if let Item::Pad(i) = it { Some(board.pads[*i].at) } else { None })
            .collect();
        let (mut a, mut b) = (pts[0], pts[0]);
        for p in &pts {
            a = Pt { x: a.x.min(p.x), y: a.y.min(p.y) };
            b = Pt { x: b.x.max(p.x), y: b.y.max(p.y) };
        }
        (b.x - a.x) + (b.y - a.y)
    };
    let pad_count = |isl: &Vec<Vec<Item>>| isl.iter().flatten().filter(|i| matches!(i, Item::Pad(_))).count();
    order.sort_by(|x, y| {
        let (bx, by) = (pad_count(x.1) >= opt.big_net_pads, pad_count(y.1) >= opt.big_net_pads);
        by.cmp(&bx).then(span(x.1).partial_cmp(&span(y.1)).unwrap())
    });

    let mut out = String::new();
    let wfmt = fmt(opt.rules.track_width);
    let net_ref = |net: &str| -> String {
        match &board.net_numbers {
            Some(m) => format!("(net {})", m.get(net).copied().unwrap_or(0)),
            None => format!("(net {})", quote(net)),
        }
    };

    for (net, isl) in order {
        if let Some(only) = &opt.nets {
            if !only.iter().any(|n| n == net) {
                continue;
            }
        }
        if opt.skip_nets.iter().any(|n| n == net) {
            continue;
        }
        if isl.len() < 2 {
            report.already_connected += 1;
            continue;
        }
        if started.elapsed().as_secs() > opt.time_limit_s {
            report.failed.push(net.clone());
            continue;
        }
        let own = stamps.remove(net).unwrap_or_default();
        own.remove_from(&mut map);
        let mut new_stamp = Stamp::default();

        // island membership of every terminal cell
        let mut groups: Vec<Vec<(i32, i32, u8)>> = isl
            .iter()
            .map(|items| {
                let mut v: Vec<(i32, i32, u8)> = items.iter().flat_map(|it| ctx.terminals(it)).collect();
                v.sort();
                v.dedup();
                v
            })
            .collect();
        // pad centre of each terminal cell, for the stub into the pad
        let mut pad_center: HashMap<(i32, i32, u8), Pt> = HashMap::new();
        for items in isl {
            for it in items {
                if let Item::Pad(i) = it {
                    for c in ctx.terminals(it) {
                        pad_center.insert(c, board.pads[*i].at);
                    }
                }
            }
        }
        if groups.iter().any(|g| g.is_empty()) {
            report.failed.push(net.clone());
            report.notes.push(format!("{net}: a pad is on no routable layer"));
            own.add_to(&mut map);
            stamps.insert(net.clone(), own);
            continue;
        }
        let mut tree: Vec<(i32, i32, u8)> = groups.remove(0);
        let mut ok = true;
        let mut net_segments = String::new();
        let mut segs = 0usize;
        let mut vias = 0usize;
        while !groups.is_empty() {
            let mut owner: HashMap<(i32, i32, u8), usize> = HashMap::new();
            let mut targets = vec![];
            for (gi, grp) in groups.iter().enumerate() {
                for &c in grp {
                    owner.insert(c, gi);
                    targets.push(c);
                }
            }
            for &(x, y, l) in tree.iter().chain(targets.iter()) {
                map.add_source_target_cell(x, y, l as usize);
            }
            let (path, _iters, _stats) = router.route_multi(
                &map,
                tree.clone(),
                targets.clone(),
                opt.max_iterations,
                false,
                0,
                None,
                None,
                2,
                TrackMarginArg::Scalar(0.0),
                0,
                2.0,
                2.0,
                0,
                0,
            );
            map.clear_source_target_cells();
            let Some(path) = path else {
                ok = false;
                break;
            };
            let end = *path.last().unwrap();
            let start = path[0];
            let reached = owner.get(&end).or_else(|| owner.get(&start)).copied();
            let Some(reached) = reached else {
                ok = false;
                break;
            };
            // Path -> segments (merge straight runs) and vias.
            let mut run_start = 0usize;
            let emit_seg = |a: Pt, b: Pt, layer: u8, s: &mut String| {
                if (a.x - b.x).abs() < 1e-9 && (a.y - b.y).abs() < 1e-9 {
                    return false;
                }
                s.push_str(&format!(
                    "\t(segment\n\t\t(start {} {})\n\t\t(end {} {})\n\t\t(width {wfmt})\n\t\t(layer {})\n\t\t{}\n\t\t(uuid {})\n\t)\n",
                    fmt(a.x), fmt(a.y), fmt(b.x), fmt(b.y),
                    quote(&board.copper[layer as usize]),
                    net_ref(net),
                    quote(&uuid::Uuid::new_v4().to_string())
                ));
                true
            };
            let cell_pt = |c: (i32, i32, u8)| Pt { x: g.w(c.0), y: g.w(c.1) };
            // stubs from pad centres into the first/last cell
            for &c in [start, end].iter() {
                if let Some(pc) = pad_center.get(&c) {
                    if emit_seg(*pc, cell_pt(c), c.2, &mut net_segments) {
                        segs += 1;
                    }
                }
            }
            let mut i = 1;
            while i <= path.len() {
                let boundary = i == path.len()
                    || path[i].2 != path[i - 1].2
                    || (i - run_start >= 2 && {
                        let d0 = (path[i - 1].0 - path[i - 2].0, path[i - 1].1 - path[i - 2].1);
                        let d1 = (path[i].0 - path[i - 1].0, path[i].1 - path[i - 1].1);
                        d0 != d1
                    });
                if boundary {
                    let a = cell_pt(path[run_start]);
                    let b = cell_pt(path[i - 1]);
                    let layer = path[i - 1].2;
                    if emit_seg(a, b, layer, &mut net_segments) {
                        segs += 1;
                        ctx.stamp(&Geo::Seg(a, b, opt.rules.track_width), &[layer as usize], &mut new_stamp);
                    }
                    if i < path.len() && path[i].2 != path[i - 1].2 {
                        // via (the kernel changes layer in place)
                        let v = cell_pt(path[i]);
                        net_segments.push_str(&format!(
                            "\t(via\n\t\t(at {} {})\n\t\t(size {})\n\t\t(drill {})\n\t\t(layers {} {})\n\t\t{}\n\t\t(uuid {})\n\t)\n",
                            fmt(v.x), fmt(v.y), fmt(opt.rules.via_diameter), fmt(opt.rules.via_drill),
                            quote(&board.copper[0]), quote(&board.copper[nl - 1]),
                            net_ref(net), quote(&uuid::Uuid::new_v4().to_string())
                        ));
                        vias += 1;
                        ctx.stamp(&Geo::Disc(v, opt.rules.via_diameter / 2.0), &(0..nl).collect::<Vec<_>>(), &mut new_stamp);
                        // the via is on every layer: make it part of the tree everywhere
                        for l in 0..nl {
                            if allowed[l] {
                                tree.push((path[i].0, path[i].1, l as u8));
                            }
                        }
                    }
                    let layer_change = i < path.len() && path[i].2 != path[i - 1].2;
                    run_start = if layer_change || i == path.len() { i } else { i - 1 };
                }
                i += 1;
            }
            // grow the tree: the path's cells and the reached island
            tree.extend(path.iter().copied());
            tree.extend(groups.remove(reached));
            let set: HashSet<_> = tree.drain(..).collect();
            tree = set.into_iter().collect();
        }
        let partial = !ok && segs > 0;
        if partial {
            report.notes.push(format!("{net}: connected partly ({} island(s) left unrouted)", groups.len()));
        }
        if ok || partial {
            out.push_str(&net_segments);
            report.segments_added += segs;
            report.vias_added += vias;
            if ok {
                report.routed.push(net.clone());
            } else {
                report.failed.push(net.clone());
            }
            new_stamp.add_to(&mut map);
            own.add_to(&mut map);
            let mut merged = own;
            merged.cells.extend(new_stamp.cells);
            merged.vias.extend(new_stamp.vias);
            stamps.insert(net.clone(), merged);
        } else {
            report.failed.push(net.clone());
            own.add_to(&mut map);
            stamps.insert(net.clone(), own);
        }
    }
    report.seconds = started.elapsed().as_secs_f64();
    if !report.failed.is_empty() {
        report.notes.push(
            "Failed nets: try a finer grid, routing them first (nets=[...]), more layers, or krt_autoroute \
(rip-up and reroute)."
                .into(),
        );
    }
    Ok((report, out))
}

/// Insert generated items before the board's final ')'.
pub fn splice(original: &str, items: &str) -> Result<String, String> {
    let end = original.rfind(')').ok_or("malformed board file")?;
    let mut s = String::with_capacity(original.len() + items.len());
    s.push_str(original[..end].trim_end());
    s.push('\n');
    s.push_str(items);
    s.push_str(&original[end..]);
    Ok(s)
}
