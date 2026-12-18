//! KiCad tools: board inspection, the in-process autorouter, kicad-cli checks
//! and exports, and the KiCadRoutingTools Python pipeline.

use crate::kicad::{
    pcb::{Board, Item, Rules},
    route::{autoroute, splice, RouteOptions},
};
use crate::server::{err, ok_json, ok_text, Bifrost, ToolResult};
use crate::tools::process::report;
use base64::Engine;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PcbArg {
    /// Path to a .kicad_pcb file.
    pub pcb: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AutorouteArgs {
    /// Board to route (.kicad_pcb).
    pub pcb: String,
    /// Where to write the routed board (default: <name>_routed.kicad_pcb next to it).
    /// Writing over the input needs overwrite=true; a .bak copy is kept.
    pub output: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    /// Only these nets (default: every net that is not fully connected).
    pub nets: Option<Vec<String>>,
    /// Nets to leave alone (e.g. GND when it will be a pour).
    #[serde(default)]
    pub skip_nets: Vec<String>,
    /// Copper layers routing may use, e.g. ["F.Cu","B.Cu"] (default: all).
    pub layers: Option<Vec<String>>,
    /// Grid step in mm (default 0.1). Finer finds more routes but is slower.
    pub grid: Option<f64>,
    /// Override the project's Default net class (mm).
    pub track_width: Option<f64>,
    pub clearance: Option<f64>,
    pub via_diameter: Option<f64>,
    pub via_drill: Option<f64>,
    /// Cost of a via in grid steps (default 10).
    pub via_cost_steps: Option<i32>,
    /// Stop starting new nets after this many seconds (default 300).
    pub time_limit_s: Option<u64>,
    /// Nets with at least this many pads (power/ground) are routed first (default 8; 0 = no priority).
    pub big_net_pads: Option<usize>,
    /// Report what would be routed without writing a file.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DrcArgs {
    pub pcb: String,
    /// Also check the board against its schematic.
    #[serde(default)]
    pub schematic_parity: bool,
    /// Refill zones first (in memory; the file is not changed).
    #[serde(default)]
    pub refill_zones: bool,
    /// Most violations to list (default 40).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ErcArgs {
    /// Path to a .kicad_sch file (the root sheet).
    pub sch: String,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExportArgs {
    /// .kicad_pcb (gerbers, drill, pos, step, svg, pdf) or .kicad_sch (bom, netlist, pdf, svg).
    pub file: String,
    /// gerbers | drill | pos | step | svg | pdf | bom | netlist
    pub kind: String,
    /// Output folder (default: <project>/bifrost-out/<kind>).
    pub output_dir: Option<String>,
    /// Layers for svg/pdf of a board, e.g. "F.Cu,B.Cu,Edge.Cuts".
    pub layers: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RenderArgs {
    pub pcb: String,
    /// top (default) | bottom | left | right | front | back
    pub side: Option<String>,
    /// Image width in px (default 1600).
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// e.g. "-45,0,45" for an isometric view.
    pub rotate: Option<String>,
    pub zoom: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct KicadCliArgs {
    /// Arguments for kicad-cli, e.g. ["sch", "export", "python-bom", "board.kicad_sch"].
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub timeout_s: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct KrtAutorouteArgs {
    pub pcb: String,
    /// Default: <name>_routed.kicad_pcb.
    pub output: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    /// Further autoroute.py options.
    #[serde(default)]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct KrtRunArgs {
    /// Script inside the KiCadRoutingTools checkout, e.g. "py_router/check_drc.py",
    /// "py_router/route_planes.py", "py_router/bga_fanout.py", "py_placer/place_simple.py".
    pub script: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Wait this long for first output, ms (default 15000). It keeps running after.
    pub timeout_ms: Option<u64>,
}

fn default_out_dir(file: &Path, kind: &str) -> PathBuf {
    file.parent().unwrap_or(Path::new(".")).join("bifrost-out").join(kind)
}

impl Bifrost {
    async fn kicad_cli_run(&self, args: &[String], timeout: Duration) -> Result<(bool, String, String), String> {
        let bin = self.cfg.read().kicad.kicad_cli.clone();
        let fut = Command::new(&bin).args(args).output();
        let out = tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| format!("kicad-cli timed out after {}s", timeout.as_secs()))?
            .map_err(|e| format!("cannot run {bin}: {e} (is KiCad installed?)"))?;
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        ))
    }

    fn krt_home(&self) -> Result<PathBuf, String> {
        let home = crate::config::expand(&self.cfg.read().kicad.krt_home);
        if !home.join("py_router").is_dir() {
            return Err(format!(
                "KiCadRoutingTools not found at {} (set kicad.krt_home with set_config_value)",
                home.display()
            ));
        }
        Ok(home)
    }

    async fn krt_spawn(&self, script: &str, args: Vec<String>, wait: Duration) -> ToolResult {
        let home = self.krt_home()?;
        if script.contains("..") || script.starts_with('/') {
            return err("script must be a path inside the KiCadRoutingTools checkout");
        }
        let path = home.join(script);
        if !path.is_file() {
            return err(format!("{} does not exist", path.display()));
        }
        let python = self.cfg.read().kicad.python.clone();
        let mut cmd = Command::new(&python);
        cmd.arg(&path).args(&args).current_dir(&home).env("PYTHONUNBUFFERED", "1");
        let label = format!("{python} {script} {}", args.join(" "));
        let sess = self.procs.spawn(cmd, label)?;
        sess.wait_output(wait, Duration::from_millis(3000)).await;
        let mut text = report(&sess, sess.take_new());
        if sess.exited().is_none() {
            text.push_str(&format!("\n\nStill running: poll with read_process_output pid={}", sess.pid));
        }
        ok_text(text)
    }
}

fn summarize_violations(json: &serde_json::Value, keys: &[&str], limit: usize) -> serde_json::Value {
    let mut by_type: std::collections::BTreeMap<String, usize> = Default::default();
    let mut items = vec![];
    let mut push = |v: &serde_json::Value, sheet: Option<&str>| {
        let t = v["type"].as_str().unwrap_or("?").to_string();
        *by_type.entry(format!("{} [{}]", t, v["severity"].as_str().unwrap_or(""))).or_default() += 1;
        if items.len() < limit {
            let objs: Vec<String> = v["items"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|i| {
                            format!(
                                "{} @({:.3},{:.3})",
                                i["description"].as_str().unwrap_or(""),
                                i["pos"]["x"].as_f64().unwrap_or(0.0),
                                i["pos"]["y"].as_f64().unwrap_or(0.0)
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut e = serde_json::json!({"type": t, "severity": v["severity"], "message": v["description"], "items": objs});
            if let Some(s) = sheet {
                e["sheet"] = s.into();
            }
            items.push(e);
        }
    };
    for k in keys {
        if let Some(arr) = json[*k].as_array() {
            for v in arr {
                push(v, None);
            }
        }
    }
    if let Some(sheets) = json["sheets"].as_array() {
        for s in sheets {
            for v in s["violations"].as_array().into_iter().flatten() {
                push(v, s["path"].as_str());
            }
        }
    }
    serde_json::json!({ "counts": by_type, "first": items })
}

#[tool_router(router = kicad_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Summarize a .kicad_pcb: copper layers, outline size, footprints, pads, tracks, vias, \
design rules, and which nets are not yet fully connected.")]
    async fn kicad_board_info(&self, Parameters(a): Parameters<PcbArg>) -> ToolResult {
        let path = self.resolve_path(&a.pcb)?;
        let v = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
            let (b, _) = Board::load(&path)?;
            let islands = b.islands();
            let mut unrouted = vec![];
            let mut connected = 0;
            for (net, isl) in &islands {
                if isl.len() > 1 {
                    let pads: Vec<String> = isl
                        .iter()
                        .flatten()
                        .filter_map(|it| match it {
                            Item::Pad(i) => Some(format!("{}.{}", b.pads[*i].footprint, b.pads[*i].number)),
                            _ => None,
                        })
                        .collect();
                    unrouted.push(serde_json::json!({"net": net, "islands": isl.len(), "pads": pads}));
                } else {
                    connected += 1;
                }
            }
            let bbox = b.bbox().map(|(lo, hi)| {
                serde_json::json!({"x": lo.x, "y": lo.y, "width": hi.x - lo.x, "height": hi.y - lo.y})
            });
            let rules = Rules::from_project(&path);
            Ok(serde_json::json!({
                "file": path, "format_version": b.version, "copper_layers": b.copper,
                "outline": bbox, "has_outline": !b.edges.is_empty(),
                "footprints": b.footprints, "pads": b.pads.len(), "tracks": b.tracks.len(), "vias": b.vias.len(),
                "keepouts": b.keepouts.len(),
                "rules": {"track_width": rules.track_width, "clearance": rules.clearance,
                          "via_diameter": rules.via_diameter, "via_drill": rules.via_drill,
                          "edge_clearance": rules.edge_clearance},
                "nets_connected": connected, "nets_unrouted": unrouted.len(), "unrouted": unrouted,
            }))
        })
        .await
        .map_err(|e| e.to_string())??;
        ok_json(&v)
    }

    #[tool(description = "Autoroute a board in-process with the grid A* router kernel (from KiCadRoutingTools): \
routes every net that is not fully connected, keeps existing copper, writes a new board file. Fast; no rip-up. \
Check the result with kicad_drc. For difficult boards use krt_autoroute.")]
    async fn kicad_autoroute(&self, Parameters(a): Parameters<AutorouteArgs>) -> ToolResult {
        let path = self.resolve_path(&a.pcb)?;
        let output = match &a.output {
            Some(o) => self.resolve_path(o)?,
            None => {
                let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or("board".into());
                path.with_file_name(format!("{stem}_routed.kicad_pcb"))
            }
        };
        if output == path && !a.overwrite && !a.dry_run {
            return err("output is the input file: pass overwrite=true (a .bak copy is kept)");
        }
        let mut rules = Rules::from_project(&path);
        if let Some(v) = a.track_width { rules.track_width = v; }
        if let Some(v) = a.clearance { rules.clearance = v; }
        if let Some(v) = a.via_diameter { rules.via_diameter = v; }
        if let Some(v) = a.via_drill { rules.via_drill = v; }
        let grid = a.grid.unwrap_or(0.1).clamp(0.02, 1.0);
        let opt = RouteOptions {
            grid,
            rules,
            nets: a.nets.clone(),
            skip_nets: a.skip_nets.clone(),
            via_cost: a.via_cost_steps.unwrap_or(10) * 1000,
            max_iterations: 3_000_000,
            layers: a.layers.clone(),
            time_limit_s: a.time_limit_s.unwrap_or(300),
            big_net_pads: a.big_net_pads.unwrap_or(8),
        };
        let dry = a.dry_run;
        let (out_path, in_path) = (output.clone(), path.clone());
        let rep = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
            let (board, text) = Board::load(&in_path)?;
            if dry {
                let isl = board.islands();
                let todo: Vec<&String> = isl.iter().filter(|(_, v)| v.len() > 1).map(|(k, _)| k).collect();
                return Ok(serde_json::json!({"dry_run": true, "nets_to_route": todo, "grid": opt.grid,
                    "rules": format!("{:?}", opt.rules)}));
            }
            let (report, items) = autoroute(&board, &opt)?;
            if !items.is_empty() {
                if out_path == in_path {
                    std::fs::copy(&in_path, in_path.with_extension("kicad_pcb.bak")).map_err(|e| e.to_string())?;
                }
                std::fs::write(&out_path, splice(&text, &items)?).map_err(|e| e.to_string())?;
            }
            let mut v = serde_json::to_value(&report).map_err(|e| e.to_string())?;
            v["output"] = if items.is_empty() { "nothing routed, no file written".into() } else { out_path.display().to_string().into() };
            v["grid_mm"] = opt.grid.into();
            Ok(v)
        })
        .await
        .map_err(|e| e.to_string())??;
        ok_json(&rep)
    }

    #[tool(description = "Run KiCad's DRC on a board (kicad-cli): violation counts by type and the first few with positions, \
plus unconnected items.")]
    async fn kicad_drc(&self, Parameters(a): Parameters<DrcArgs>) -> ToolResult {
        let path = self.resolve_path(&a.pcb)?;
        let tmp = std::env::temp_dir().join(format!("bifrost-drc-{}.json", uuid::Uuid::new_v4()));
        let mut args: Vec<String> = vec!["pcb".into(), "drc".into(), "--format".into(), "json".into(), "--severity-all".into()];
        if a.schematic_parity { args.push("--schematic-parity".into()); }
        if a.refill_zones { args.push("--refill-zones".into()); }
        args.extend(["-o".into(), tmp.display().to_string(), path.display().to_string()]);
        let (_ok, stdout, stderr) = self.kicad_cli_run(&args, Duration::from_secs(300)).await?;
        let text = tokio::fs::read_to_string(&tmp).await.map_err(|_| format!("DRC produced no report:\n{stdout}{stderr}"))?;
        let _ = tokio::fs::remove_file(&tmp).await;
        let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let mut v = summarize_violations(&json, &["violations", "unconnected_items", "schematic_parity"], a.limit.unwrap_or(40));
        v["violations"] = json["violations"].as_array().map(|x| x.len()).unwrap_or(0).into();
        v["unconnected_items"] = json["unconnected_items"].as_array().map(|x| x.len()).unwrap_or(0).into();
        v["schematic_parity_issues"] = json["schematic_parity"].as_array().map(|x| x.len()).unwrap_or(0).into();
        ok_json(&v)
    }

    #[tool(description = "Run KiCad's ERC on a schematic (kicad-cli): counts by type and the first few violations.")]
    async fn kicad_erc(&self, Parameters(a): Parameters<ErcArgs>) -> ToolResult {
        let path = self.resolve_path(&a.sch)?;
        let tmp = std::env::temp_dir().join(format!("bifrost-erc-{}.json", uuid::Uuid::new_v4()));
        let args: Vec<String> = vec![
            "sch".into(), "erc".into(), "--format".into(), "json".into(), "--severity-all".into(),
            "-o".into(), tmp.display().to_string(), path.display().to_string(),
        ];
        let (_ok, stdout, stderr) = self.kicad_cli_run(&args, Duration::from_secs(180)).await?;
        let text = tokio::fs::read_to_string(&tmp).await.map_err(|_| format!("ERC produced no report:\n{stdout}{stderr}"))?;
        let _ = tokio::fs::remove_file(&tmp).await;
        let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        ok_json(&summarize_violations(&json, &[], a.limit.unwrap_or(40)))
    }

    #[tool(description = "Export fabrication or documentation files with kicad-cli: gerbers, drill, pos (placement), \
step, svg, pdf from a board; bom, netlist, pdf, svg from a schematic.")]
    async fn kicad_export(&self, Parameters(a): Parameters<ExportArgs>) -> ToolResult {
        let file = self.resolve_path(&a.file)?;
        let is_sch = file.extension().is_some_and(|e| e == "kicad_sch");
        let dir = match &a.output_dir {
            Some(d) => self.resolve_path(d)?,
            None => default_out_dir(&file, &a.kind),
        };
        tokio::fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
        let stem = file.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or("out".into());
        let f = file.display().to_string();
        let d = format!("{}/", dir.display());
        let o = |ext: &str| dir.join(format!("{stem}.{ext}")).display().to_string();
        let args: Vec<String> = match (is_sch, a.kind.as_str()) {
            (false, "gerbers") => vec!["pcb", "export", "gerbers", "-o", &d, &f].into_iter().map(String::from).collect(),
            (false, "drill") => vec!["pcb", "export", "drill", "-o", &d, &f].into_iter().map(String::from).collect(),
            (false, "pos") => vec!["pcb".into(), "export".into(), "pos".into(), "--format".into(), "csv".into(),
                "--units".into(), "mm".into(), "-o".into(), o("pos.csv"), f.clone()],
            (false, "step") => vec!["pcb".into(), "export".into(), "step".into(), "-o".into(), o("step"), f.clone()],
            (false, "svg") | (false, "pdf") => {
                let layers = a.layers.clone().unwrap_or_else(|| "F.Cu,B.Cu,F.SilkS,B.SilkS,Edge.Cuts".into());
                let mut v: Vec<String> = vec!["pcb".into(), "export".into(), a.kind.clone(), "--layers".into(), layers];
                if a.kind == "svg" {
                    v.extend(["--mode-single".into(), "-o".into(), o("svg")]);
                } else {
                    v.extend(["-o".into(), o("pdf")]);
                }
                v.push(f.clone());
                v
            }
            (true, "bom") => vec!["sch".into(), "export".into(), "bom".into(), "-o".into(), o("bom.csv"), f.clone()],
            (true, "netlist") => vec!["sch".into(), "export".into(), "netlist".into(), "-o".into(), o("net"), f.clone()],
            (true, "pdf") => vec!["sch".into(), "export".into(), "pdf".into(), "-o".into(), o("pdf"), f.clone()],
            (true, "svg") => vec!["sch".into(), "export".into(), "svg".into(), "-o".into(), d.clone(), f.clone()],
            (s, k) => return err(format!("cannot export '{k}' from a {}", if s { "schematic" } else { "board" })),
        };
        let (ok, stdout, stderr) = self.kicad_cli_run(&args, Duration::from_secs(300)).await?;
        if !ok {
            return err(format!("kicad-cli {} failed:\n{stdout}{stderr}", args.join(" ")));
        }
        let mut files: Vec<String> = std::fs::read_dir(&dir)
            .map(|rd| rd.flatten().map(|e| e.path().display().to_string()).collect())
            .unwrap_or_default();
        files.sort();
        ok_text(format!("Exported {} to {}\n{}", a.kind, dir.display(), files.join("\n")))
    }

    #[tool(description = "Render a board in 3D with kicad-cli and return the PNG.")]
    async fn kicad_render(&self, Parameters(a): Parameters<RenderArgs>) -> ToolResult {
        let path = self.resolve_path(&a.pcb)?;
        let tmp = std::env::temp_dir().join(format!("bifrost-render-{}.png", uuid::Uuid::new_v4()));
        let mut args: Vec<String> = vec![
            "pcb".into(), "render".into(), "-o".into(), tmp.display().to_string(),
            "--side".into(), a.side.clone().unwrap_or_else(|| "top".into()),
            "--width".into(), a.width.unwrap_or(1600).to_string(),
            "--height".into(), a.height.unwrap_or(900).to_string(),
        ];
        if let Some(r) = &a.rotate { args.extend(["--rotate".into(), r.clone()]); }
        if let Some(z) = a.zoom { args.extend(["--zoom".into(), z.to_string()]); }
        args.push(path.display().to_string());
        let (_ok, stdout, stderr) = self.kicad_cli_run(&args, Duration::from_secs(180)).await?;
        let bytes = tokio::fs::read(&tmp).await.map_err(|_| format!("render failed:\n{stdout}{stderr}"))?;
        let _ = tokio::fs::remove_file(&tmp).await;
        Ok(CallToolResult::success(vec![ContentBlock::image(
            base64::engine::general_purpose::STANDARD.encode(bytes),
            "image/png",
        )]))
    }

    #[tool(description = "Run kicad-cli with any arguments (for anything the other KiCad tools do not cover).")]
    async fn kicad_cli(&self, Parameters(a): Parameters<KicadCliArgs>) -> ToolResult {
        let bin = self.cfg.read().kicad.kicad_cli.clone();
        let mut cmd = Command::new(&bin);
        cmd.args(&a.args);
        if let Some(c) = &a.cwd {
            cmd.current_dir(self.resolve_path(c)?);
        }
        let out = tokio::time::timeout(Duration::from_secs(a.timeout_s.unwrap_or(300)), cmd.output())
            .await
            .map_err(|_| "kicad-cli timed out".to_string())?
            .map_err(|e| e.to_string())?;
        ok_text(format!(
            "exit {}\n{}{}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }

    #[tool(description = "Route a whole board with KiCadRoutingTools' autoroute.py (rip-up and reroute, diff pairs, \
planes, fanout, cleanup). Runs as a background session: poll it with read_process_output.")]
    async fn krt_autoroute(&self, Parameters(a): Parameters<KrtAutorouteArgs>) -> ToolResult {
        let path = self.resolve_path(&a.pcb)?;
        let output = match &a.output {
            Some(o) => self.resolve_path(o)?,
            None => {
                let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or("board".into());
                path.with_file_name(format!("{stem}_routed.kicad_pcb"))
            }
        };
        let mut args = vec![path.display().to_string(), output.display().to_string()];
        if a.dry_run {
            args.push("--dry-run".into());
        }
        args.extend(a.extra_args);
        self.krt_spawn("py_router/autoroute.py", args, Duration::from_secs(15)).await
    }

    #[tool(description = "Run any KiCadRoutingTools script (check_drc.py, check_connected.py, route_planes.py, \
bga_fanout.py, route_render.py, place_simple.py ...) as a background session. Pass --help in args to see its options.")]
    async fn krt_run(&self, Parameters(a): Parameters<KrtRunArgs>) -> ToolResult {
        self.krt_spawn(&a.script, a.args, Duration::from_millis(a.timeout_ms.unwrap_or(15_000))).await
    }
}
