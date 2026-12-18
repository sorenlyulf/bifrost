//! KiCad's ERC/DRC with a next step per finding, and fab packs
//! (Gerbers + drill zipped, BOM and placement CSVs) for JLCPCB or any fab.

use super::sch::Netlist;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::process::Command;

async fn cli(kicad_cli: &str, args: &[&str]) -> Result<(bool, String), String> {
    let out = tokio::time::timeout(std::time::Duration::from_secs(300), Command::new(kicad_cli).args(args).output())
        .await
        .map_err(|_| "kicad-cli timed out".to_string())?
        .map_err(|e| format!("cannot run {kicad_cli}: {e}"))?;
    Ok((out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))))
}

fn tmp(ext: &str) -> PathBuf {
    std::env::temp_dir().join(format!("bifrost-{}.{ext}", uuid::Uuid::new_v4()))
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Check {
    pub errors: usize,
    pub warnings: usize,
    pub unrouted: usize,
    pub parity: usize,
    /// Grouped findings: type, severity, count, refs/items, fix.
    pub findings: Vec<Value>,
}

fn erc_fix(t: &str, refs: &[String]) -> String {
    let pins = refs.iter().filter(|r| r.contains('.')).cloned().collect::<Vec<_>>();
    match t {
        "pin_not_connected" => format!("connect the pin(s) or mark them unused: sch_apply ops=[{{\"op\":\"no_connect\",\"pins\":{:?}}}]", pins),
        "power_pin_not_driven" | "pin_not_driven" => "a power input has no source on its net: if it is fed from a connector or off-board, sch_apply ops=[{\"op\":\"pwr_flag\",\"net\":\"<net>\"}]".into(),
        "label_dangling" | "wire_dangling" | "unconnected_wire_endpoint" => "sch_apply ops=[{\"op\":\"delete\",\"dangling\":true}]".into(),
        "multiple_net_names" => "two names on one net: sch_apply rename_net, or disconnect one pin".into(),
        "lib_symbol_issues" | "lib_symbol_mismatch" | "footprint_link_issues" => "library bookkeeping only (symbol differs from or is missing in a library); safe to ignore".into(),
        "endpoint_off_grid" => "cosmetic; safe to ignore".into(),
        "missing_power_pin" | "missing_unit" => "place the symbol's other units: sch_apply place with unit=N".into(),
        _ => "see the message".into(),
    }
}

fn drc_fix(t: &str) -> String {
    match t {
        "unconnected_items" => "pcb_route() (or board_build())".into(),
        "clearance" | "tracks_crossing" | "shorting_items" | "hole_clearance" | "track_dangling" => {
            "pcb_route(unroute_nets=[<nets listed>]) to re-route those nets, or pcb_route(unroute=true) for all".into()
        }
        "copper_edge_clearance" => "move the part away from the edge (pcb_edit move) or make the board bigger, then pcb_route".into(),
        "courtyards_overlap" => "pcb_place(replace=true) or pcb_edit move".into(),
        "lib_footprint_issues" | "lib_footprint_mismatch" => "library bookkeeping only; safe to ignore".into(),
        "silk_overlap" | "silk_over_copper" | "silk_edge_clearance" | "text_height" | "text_thickness" => "cosmetic silkscreen; fabs clip it".into(),
        "starved_thermal" | "isolated_copper" => "pour detail: pcb_pour again, or ignore".into(),
        "invalid_outline" => "pcb_edit ops=[{\"op\":\"outline\",\"width\":W,\"height\":H}]".into(),
        "missing_footprint" | "extra_footprint" | "net_conflict" | "footprint_symbol_mismatch" => "pcb_sync()".into(),
        _ => "see the message".into(),
    }
}

fn group(list: &[Value], fixer: &dyn Fn(&str, &[String]) -> String) -> Vec<Value> {
    let mut groups: BTreeMap<(String, String), (usize, String, Vec<String>)> = BTreeMap::new();
    for v in list {
        let t = v["type"].as_str().unwrap_or("?").to_string();
        let sev = v["severity"].as_str().unwrap_or("").to_string();
        let e = groups.entry((t, sev)).or_insert((0, v["description"].as_str().unwrap_or("").to_string(), vec![]));
        e.0 += 1;
        for it in v["items"].as_array().into_iter().flatten() {
            let d = it["description"].as_str().unwrap_or("");
            // "Pin 1 [Passive] of R1" style -> R1.1 where possible
            let re = regex::Regex::new(r"Pin (\S+) .*of (\S+)").unwrap();
            let s = match re.captures(d) {
                Some(c) => format!("{}.{}", &c[2], &c[1]),
                None => format!("{} @({:.2},{:.2})", d, it["pos"]["x"].as_f64().unwrap_or(0.0), it["pos"]["y"].as_f64().unwrap_or(0.0)),
            };
            if e.2.len() < 12 && !e.2.contains(&s) {
                e.2.push(s);
            }
        }
    }
    groups
        .into_iter()
        .map(|((t, sev), (count, msg, refs))| {
            let fix = fixer(&t, &refs);
            json!({"type": t, "severity": sev, "count": count, "message": msg, "items": refs, "fix": fix})
        })
        .collect()
}

pub async fn erc(kicad_cli: &str, sch: &Path) -> Result<Check, String> {
    let out = tmp("json");
    let (_, log) = cli(kicad_cli, &["sch", "erc", "--format", "json", "--severity-error", "--severity-warning", "-o", &out.to_string_lossy(), &sch.to_string_lossy()]).await?;
    let text = std::fs::read_to_string(&out).map_err(|_| format!("ERC did not run: {}", log.trim()))?;
    let _ = std::fs::remove_file(&out);
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut all = vec![];
    for s in v["sheets"].as_array().into_iter().flatten() {
        all.extend(s["violations"].as_array().cloned().unwrap_or_default());
    }
    let mut c = Check::default();
    for x in &all {
        if x["severity"] == "error" {
            c.errors += 1;
        } else {
            c.warnings += 1;
        }
    }
    c.findings = group(&all, &|t, r| erc_fix(t, r));
    Ok(c)
}

/// DRC on a copy with zones refilled (the board file is not changed).
pub async fn drc(kicad_cli: &str, pcb: &Path, parity: bool) -> Result<Check, String> {
    let out = tmp("json");
    let mut args = vec!["pcb", "drc", "--format", "json", "--severity-error", "--severity-warning", "--refill-zones"];
    if parity {
        args.push("--schematic-parity");
    }
    let o = out.to_string_lossy().to_string();
    let p = pcb.to_string_lossy().to_string();
    args.extend(["-o", &o, &p]);
    let (_, log) = cli(kicad_cli, &args).await?;
    let text = std::fs::read_to_string(&out).map_err(|_| format!("DRC did not run: {}", log.trim()))?;
    let _ = std::fs::remove_file(&out);
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut c = Check::default();
    let viol = v["violations"].as_array().cloned().unwrap_or_default();
    let unc = v["unconnected_items"].as_array().cloned().unwrap_or_default();
    let par = v["schematic_parity"].as_array().cloned().unwrap_or_default();
    for x in &viol {
        if x["severity"] == "error" {
            c.errors += 1;
        } else {
            c.warnings += 1;
        }
    }
    c.unrouted = unc.len();
    c.parity = par.len();
    let mut all = viol;
    all.extend(unc);
    all.extend(par);
    c.findings = group(&all, &|t, _| drc_fix(t));
    Ok(c)
}

/// Fill zones in the board file itself.
pub async fn refill(kicad_cli: &str, pcb: &Path) -> Result<(), String> {
    let out = tmp("rpt");
    let (_, log) = cli(kicad_cli, &["pcb", "drc", "--refill-zones", "--save-board", "-o", &out.to_string_lossy(), &pcb.to_string_lossy()]).await?;
    let _ = std::fs::remove_file(&out);
    if !out.exists() && log.to_lowercase().contains("error") && !log.contains("violation") {
        return Err(format!("zone fill failed: {}", log.trim()));
    }
    Ok(())
}

pub struct FabOptions {
    pub profile: String,
    pub assembly: bool,
    pub waive: Vec<String>,
    pub out_dir: PathBuf,
}

const GERBER_LAYERS: &str = "F.Cu,B.Cu,In1.Cu,In2.Cu,F.Paste,B.Paste,F.SilkS,B.SilkS,F.Mask,B.Mask,Edge.Cuts";

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

pub async fn export(kicad_cli: &str, sch: &Path, pcb: &Path, nl: &Netlist, o: &FabOptions) -> Result<Value, String> {
    let waived = |k: &str| o.waive.iter().any(|w| w == k || w == "all");
    // ---- blockers ----
    let e = erc(kicad_cli, sch).await?;
    let d = drc(kicad_cli, pcb, true).await?;
    let board = crate::kicad::pcb::Board::load(pcb).map(|b| b.0).map_err(|e| e.to_string())?;
    let mut blockers = vec![];
    if e.errors > 0 && !waived("erc") {
        blockers.push(json!({"code": "erc", "message": format!("{} ERC error(s)", e.errors), "fix": "verify(what=['erc'])"}));
    }
    if d.errors > 0 && !waived("drc") {
        blockers.push(json!({"code": "drc", "message": format!("{} DRC error(s)", d.errors), "fix": "verify(what=['drc'])"}));
    }
    if d.unrouted > 0 && !waived("unrouted") {
        blockers.push(json!({"code": "unrouted", "message": format!("{} unrouted connection(s)", d.unrouted), "fix": "pcb_route()"}));
    }
    if d.parity > 0 && !waived("parity") {
        blockers.push(json!({"code": "parity", "message": format!("{} schematic/board mismatch(es)", d.parity), "fix": "pcb_sync()"}));
    }
    if board.edges.is_empty() && !waived("outline") {
        blockers.push(json!({"code": "outline", "message": "no board outline", "fix": "pcb_edit outline"}));
    }
    if board.pads.is_empty() && !waived("empty") {
        blockers.push(json!({"code": "empty", "message": "the board has no footprints with pads", "fix": "pcb_sync()"}));
    }
    let parts: Vec<&super::sch::Comp> = nl.components.iter().filter(|c| !c.reference.starts_with('#') && !c.dnp && !c.footprint.is_empty()).collect();
    if o.profile == "jlcpcb" && o.assembly {
        let missing: Vec<String> = parts.iter().filter(|c| c.fields.get("LCSC").is_none_or(|v| v.is_empty())).map(|c| c.reference.clone()).collect();
        if !missing.is_empty() && !waived("parts") {
            blockers.push(json!({"code": "parts", "message": format!("no LCSC part number: {}", missing.join(", ")),
                "fix": "sch_apply set_field LCSC, or place parts with lcsc/spec; waive=['parts'] to leave them out of assembly"}));
        }
    }
    if !blockers.is_empty() {
        return Err(serde_json::to_string_pretty(&json!({"error": "FAB_BLOCKED", "blockers": blockers,
            "hint": "fix them, or pass waive=[codes] for what you consciously accept"})).unwrap());
    }

    // ---- outputs ----
    let name = pcb.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or("board".into());
    let gdir = o.out_dir.join("gerbers");
    let _ = std::fs::remove_dir_all(&gdir);
    std::fs::create_dir_all(&gdir).map_err(|e| e.to_string())?;
    let g = gdir.to_string_lossy().to_string() + "/";
    let p = pcb.to_string_lossy().to_string();
    let mut gargs = vec!["pcb", "export", "gerbers", "-o", &g, "--layers", GERBER_LAYERS, "--check-zones"];
    if o.profile == "jlcpcb" {
        gargs.push("--no-x2");
    }
    gargs.push(&p);
    let (ok, log) = cli(kicad_cli, &gargs).await?;
    if !ok {
        return Err(format!("gerber export failed: {}", log.trim()));
    }
    let (ok, log) = cli(kicad_cli, &["pcb", "export", "drill", "-o", &g, "--format", "excellon", "--excellon-separate-th", "--drill-origin", "absolute", "--excellon-units", "mm", &p]).await?;
    if !ok {
        return Err(format!("drill export failed: {}", log.trim()));
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&gdir).map_err(|e| e.to_string())?.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    files.sort();
    if files.len() < 6 {
        return Err(format!("only {} gerber/drill files were written", files.len()));
    }
    let zip_path = o.out_dir.join(format!("{name}-{}.zip", o.profile));
    {
        let f = std::fs::File::create(&zip_path).map_err(|e| e.to_string())?;
        let mut z = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for fpath in &files {
            z.start_file(fpath.file_name().unwrap().to_string_lossy(), opts).map_err(|e| e.to_string())?;
            z.write_all(&std::fs::read(fpath).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        }
        z.finish().map_err(|e| e.to_string())?;
    }
    let mut result = json!({
        "profile": o.profile,
        "gerber_zip": zip_path.display().to_string(),
        "gerber_files": files.iter().map(|f| f.file_name().unwrap().to_string_lossy().to_string()).collect::<Vec<_>>(),
        "copper_layers": board.copper.len(),
        "checks": {"erc_errors": e.errors, "drc_errors": d.errors, "unrouted": d.unrouted},
    });
    if let Some((a, b)) = board.bbox() {
        result["board_mm"] = json!([((b.x - a.x) * 100.0).round() / 100.0, ((b.y - a.y) * 100.0).round() / 100.0]);
    }
    if !o.assembly {
        return Ok(result);
    }

    // ---- BOM ----
    let mut groups: BTreeMap<(String, String, String), Vec<String>> = BTreeMap::new();
    for c in &parts {
        let lcsc = c.fields.get("LCSC").cloned().unwrap_or_default();
        if o.profile == "jlcpcb" && lcsc.is_empty() {
            continue;
        }
        let fp = c.footprint.rsplit(':').next().unwrap_or("").to_string();
        groups.entry((c.value.clone(), fp, lcsc)).or_default().push(c.reference.clone());
    }
    let mut bom = if o.profile == "jlcpcb" { "Comment,Designator,Footprint,LCSC Part #\n".to_string() } else { "Qty,Value,Designators,Footprint,LCSC,MPN,Manufacturer\n".to_string() };
    let mut classes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for ((value, fp, lcsc), mut refs) in groups {
        refs.sort_by_key(|r| (r.trim_end_matches(|c: char| c.is_ascii_digit()).to_string(), r.trim_start_matches(|c: char| !c.is_ascii_digit()).parse::<u32>().unwrap_or(0)));
        let any = parts.iter().find(|c| c.reference == refs[0]).unwrap();
        if let Some(cl) = any.fields.get("JLC Class") {
            classes.entry(cl.clone()).or_default().extend(refs.clone());
        }
        if o.profile == "jlcpcb" {
            bom += &format!("{},{},{},{}\n", csv_field(&value), csv_field(&refs.join(",")), csv_field(&fp), csv_field(&lcsc));
        } else {
            bom += &format!(
                "{},{},{},{},{},{},{}\n",
                refs.len(),
                csv_field(&value),
                csv_field(&refs.join(",")),
                csv_field(&fp),
                csv_field(&lcsc),
                csv_field(any.fields.get("MPN").map(|s| s.as_str()).unwrap_or("")),
                csv_field(any.fields.get("Manufacturer").map(|s| s.as_str()).unwrap_or(""))
            );
        }
    }
    let bom_path = o.out_dir.join(format!("{name}-BOM-{}.csv", o.profile));
    std::fs::write(&bom_path, bom).map_err(|e| e.to_string())?;

    // ---- placement ----
    let pos = tmp("csv");
    let (ok, log) = cli(kicad_cli, &["pcb", "export", "pos", "--format", "csv", "--units", "mm", "--side", "both", "--exclude-dnp", "-o", &pos.to_string_lossy(), &p]).await?;
    if !ok {
        return Err(format!("position export failed: {}", log.trim()));
    }
    let text = std::fs::read_to_string(&pos).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&pos);
    let mut rdr = text.lines();
    let header: Vec<String> = rdr.next().unwrap_or("").split(',').map(|h| h.trim_matches('"').to_string()).collect();
    let col = |n: &str| header.iter().position(|h| h == n);
    let (ir, ix, iy, irot, iside) = (col("Ref"), col("PosX"), col("PosY"), col("Rot"), col("Side"));
    let mut cpl = if o.profile == "jlcpcb" { "Designator,Mid X,Mid Y,Layer,Rotation\n".to_string() } else { "Designator,X(mm),Y(mm),Side,Rotation\n".to_string() };
    let mut placements = 0;
    let in_bom: Vec<String> = parts.iter().filter(|c| o.profile != "jlcpcb" || c.fields.get("LCSC").is_some_and(|v| !v.is_empty())).map(|c| c.reference.clone()).collect();
    for line in rdr {
        let f: Vec<String> = line.split(',').map(|h| h.trim_matches('"').to_string()).collect();
        let get = |i: Option<usize>| i.and_then(|i| f.get(i)).cloned().unwrap_or_default();
        let r = get(ir);
        if r.is_empty() || !in_bom.contains(&r) {
            continue;
        }
        let side = if get(iside).starts_with('b') { "Bottom" } else { "Top" };
        cpl += &format!("{},{}mm,{}mm,{},{}\n", r, get(ix), get(iy), side, get(irot));
        placements += 1;
    }
    let cpl_path = o.out_dir.join(format!("{name}-CPL-{}.csv", o.profile));
    std::fs::write(&cpl_path, cpl).map_err(|e| e.to_string())?;
    result["bom"] = bom_path.display().to_string().into();
    result["placement"] = cpl_path.display().to_string().into();
    result["placements"] = placements.into();
    if !classes.is_empty() {
        let ext = classes.get("Extended").cloned().unwrap_or_default();
        result["jlc_classes"] = json!(classes.iter().map(|(k, v)| (k.clone(), v.len())).collect::<BTreeMap<_, _>>());
        if !ext.is_empty() {
            result["extended_parts"] = json!(ext);
            result["note"] = "JLCPCB charges a setup fee per unique Extended part".into();
        }
    }
    Ok(result)
}
