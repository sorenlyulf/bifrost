//! `bifrost desktop view`: watch, and by default control, the invisible agent
//! desktop from the host. Frames are grabbed with grim from the headless output
//! and streamed as MJPEG to a page on 127.0.0.1 behind a random token, opened in
//! the host's browser. Mouse and keyboard events from the page are sent back and
//! injected into the agent desktop: the pointer through sway's IPC socket (seat
//! cursor commands), keys and scrolling through Bifrost's virtual keyboard and
//! pointer (`bifrost vinput`). `--view-only` turns input off.

use crate::tools::desktop::DesktopState;
use anyhow::{bail, Result};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::Mutex;

struct View {
    token: String,
    frame_gap: Duration,
    quality: u8,
    scale: f32,
    interactive: bool,
    /// The host:port the page is served on, to refuse cross-site requests.
    host: String,
    input: Mutex<Injector>,
}

async fn grab(v: &View) -> Option<Vec<u8>> {
    // Re-read every frame, so a restarted desktop (new display) is picked up.
    let desktop = DesktopState::load();
    if !desktop.running() {
        return None;
    }
    let (Some(wd), Some(sock)) = (&desktop.wayland_display, &desktop.swaysock) else { return None };
    let mut c = tokio::process::Command::new("grim");
    c.env("WAYLAND_DISPLAY", wd).env("SWAYSOCK", sock).env_remove("DISPLAY");
    c.args(["-o", "HEADLESS-1", "-t", "jpeg", "-q", &v.quality.to_string()]);
    if (v.scale - 1.0).abs() > 0.01 {
        c.args(["-s", &v.scale.to_string()]);
    }
    c.arg("-");
    let out = c.output().await.ok()?;
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

// ---------------------------------------------------------------- input

/// One event from the page. x and y are fractions (0..1) of the desktop.
#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Ev {
    Move { x: f64, y: f64 },
    Down { b: u8, x: f64, y: f64 },
    Up { b: u8 },
    Wheel { dy: i32, dx: i32, x: f64, y: f64 },
    Text { s: String },
    Key { k: String },
}

/// A persistent connection to the agent desktop's sway IPC socket, re-opened
/// when the desktop restarts, plus what is needed to run `bifrost vinput`.
#[derive(Default)]
struct Injector {
    sock_path: Option<String>,
    sock: Option<UnixStream>,
    size: (i32, i32),
    size_at: Option<Instant>,
    down: [bool; 3],
}

impl Injector {
    async fn ipc(&mut self, desktop: &DesktopState, kind: u32, payload: &str) -> Result<String> {
        let path = desktop.swaysock.clone().unwrap_or_default();
        if self.sock_path.as_deref() != Some(path.as_str()) {
            self.sock = None;
            self.sock_path = Some(path.clone());
            self.size = (0, 0);
        }
        for attempt in 0..2 {
            if self.sock.is_none() {
                self.sock = Some(UnixStream::connect(&path).await?);
            }
            let s = self.sock.as_mut().unwrap();
            let mut msg = b"i3-ipc".to_vec();
            msg.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            msg.extend_from_slice(&kind.to_le_bytes());
            msg.extend_from_slice(payload.as_bytes());
            let res: std::io::Result<String> = async {
                s.write_all(&msg).await?;
                let mut head = [0u8; 14];
                s.read_exact(&mut head).await?;
                let len = u32::from_le_bytes(head[6..10].try_into().unwrap()) as usize;
                let mut body = vec![0u8; len];
                s.read_exact(&mut body).await?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            .await;
            match res {
                Ok(r) => return Ok(r),
                Err(e) if attempt == 1 => return Err(e.into()),
                Err(_) => self.sock = None, // stale socket: reconnect once
            }
        }
        unreachable!()
    }

    async fn cmd(&mut self, desktop: &DesktopState, command: &str) -> Result<()> {
        let r = self.ipc(desktop, 0, command).await?;
        if r.contains("\"success\": false") || r.contains("\"success\":false") {
            bail!("sway refused `{command}`: {r}");
        }
        Ok(())
    }

    /// Logical size of the headless output, asked once per desktop.
    async fn size(&mut self, desktop: &DesktopState) -> Result<(i32, i32)> {
        // Re-asked every few seconds: the desktop can be resized while you watch.
        if self.size.0 <= 0 || self.size_at.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            let _ = self.ipc(desktop, 3, "").await?; // make sure the socket is current
            let r = self.ipc(desktop, 3, "").await?;
            let outs: serde_json::Value = serde_json::from_str(&r)?;
            let o = outs
                .as_array()
                .and_then(|a| a.iter().find(|o| o["name"] == "HEADLESS-1").or(a.first()))
                .ok_or_else(|| anyhow::anyhow!("the agent desktop has no output"))?;
            self.size = (o["rect"]["width"].as_i64().unwrap_or(1920) as i32, o["rect"]["height"].as_i64().unwrap_or(1080) as i32);
            self.size_at = Some(Instant::now());
        }
        Ok(self.size)
    }

    async fn point(&mut self, desktop: &DesktopState, x: f64, y: f64) -> Result<()> {
        let (w, h) = self.size(desktop).await?;
        let px = (x.clamp(0.0, 1.0) * (w - 1) as f64).round() as i32;
        let py = (y.clamp(0.0, 1.0) * (h - 1) as f64).round() as i32;
        self.cmd(desktop, &format!("seat - cursor set {px} {py}")).await
    }

    async fn vinput(&self, desktop: &DesktopState, args: &[&str]) -> Result<()> {
        let (Some(wd), Some(sock)) = (&desktop.wayland_display, &desktop.swaysock) else {
            bail!("the agent desktop is not running")
        };
        let exe = std::env::current_exe()?;
        let out = tokio::process::Command::new(exe)
            .arg("vinput")
            .args(args)
            .env("WAYLAND_DISPLAY", wd)
            .env("SWAYSOCK", sock)
            .env_remove("DISPLAY")
            .env("RUST_LOG", "error")
            .output()
            .await?;
        if !out.status.success() {
            bail!("virtual input: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    async fn apply(&mut self, desktop: &DesktopState, ev: Ev) -> Result<()> {
        let button = |b: u8| match b {
            1 => "button2",
            2 => "button3",
            _ => "button1",
        };
        match ev {
            Ev::Move { x, y } => self.point(desktop, x, y).await,
            Ev::Down { b, x, y } => {
                self.point(desktop, x, y).await?;
                self.down[(b as usize).min(2)] = true;
                self.cmd(desktop, &format!("seat - cursor press {}", button(b))).await
            }
            Ev::Up { b } => {
                self.down[(b as usize).min(2)] = false;
                self.cmd(desktop, &format!("seat - cursor release {}", button(b))).await
            }
            Ev::Wheel { dy, dx, x, y } => {
                self.point(desktop, x, y).await?;
                let (dy, dx) = (dy.clamp(-10, 10), dx.clamp(-10, 10));
                self.vinput(desktop, &["scroll", &dy.to_string(), &dx.to_string()]).await
            }
            Ev::Text { s } if !s.is_empty() => self.vinput(desktop, &["type", &s]).await,
            Ev::Text { .. } => Ok(()),
            Ev::Key { k } => self.vinput(desktop, &["key", &k]).await,
        }
    }

    /// Release any button still held (page closed or lost focus mid-drag).
    async fn release_all(&mut self, desktop: &DesktopState) {
        for b in 0..3u8 {
            if self.down[b as usize] {
                let _ = self.apply(desktop, Ev::Up { b }).await;
            }
        }
    }
}

// ---------------------------------------------------------------- page

const PAGE: &str = r#"<!DOCTYPE html><html><head><meta charset="utf-8"><title>Agent desktop</title>
<style>
html,body{margin:0;height:100%;background:#111;color:#bbb;font:13px system-ui,sans-serif;overflow:hidden}
#bar{position:fixed;top:0;left:0;right:0;padding:4px 10px;background:rgba(0,0,0,.6);display:flex;gap:14px;z-index:1;align-items:center}
#bar b{color:#eee}#stat.off,#err{color:#f77}#mode.on{color:#7d7}
#bar label{cursor:pointer;user-select:none}
img{display:block;width:100%;height:100%;object-fit:contain;user-select:none;-webkit-user-drag:none}
img.ctl{cursor:crosshair}
</style></head><body>
<div id="bar"><b>Agent desktop</b><span id="mode"></span><span id="stat">live</span><span id="err"></span></div>
<img id="v" src="stream.mjpg" alt="agent desktop" draggable="false">
<script>
const INTERACTIVE=__INTERACTIVE__;
const img=document.getElementById('v'),stat=document.getElementById('stat'),mode=document.getElementById('mode'),errEl=document.getElementById('err');
let up=true;
async function poll(){
  let ok=false;
  try{ok=(await (await fetch('status',{cache:'no-store'})).json()).running}catch(e){stat.textContent='viewer stopped';stat.className='off';up=false;return setTimeout(poll,3000)}
  if(ok&&!up){img.src='stream.mjpg?'+Date.now()}
  up=ok;stat.textContent=ok?'live':'desktop stopped (waiting for it to start)';stat.className=ok?'':'off';
  img.style.opacity=ok?1:.35;setTimeout(poll,2000)}
poll();

if(!INTERACTIVE){mode.textContent='view only'}else{
  let control=true;
  mode.innerHTML='<label><input type="checkbox" id="ctl" checked> control</label>';
  const box=document.getElementById('ctl');
  const setCtl=c=>{control=c;box.checked=c;img.classList.toggle('ctl',c);mode.className=c?'on':''};
  box.onchange=()=>setCtl(box.checked);setCtl(true);
  // position on the picture (object-fit: contain) as a fraction of the desktop
  function frac(e){
    const r=img.getBoundingClientRect(),nw=img.naturalWidth||16,nh=img.naturalHeight||9;
    const s=Math.min(r.width/nw,r.height/nh),w=nw*s,h=nh*s,ox=r.left+(r.width-w)/2,oy=r.top+(r.height-h)/2;
    return {x:(e.clientX-ox)/w,y:(e.clientY-oy)/h,inside:e.clientX>=ox&&e.clientX<=ox+w&&e.clientY>=oy&&e.clientY<=oy+h}}
  // ordered queue, one request in flight, consecutive moves merged, typing batched
  let q=[],busy=false;
  function push(ev){
    const last=q[q.length-1];
    if(ev.t==='move'&&last&&last.t==='move'){q[q.length-1]=ev}
    else if(ev.t==='text'&&last&&last.t==='text'){last.s+=ev.s}
    else q.push(ev);
    if(!busy)setTimeout(flush,ev.t==='text'?40:0)}
  async function flush(){
    if(busy||!q.length)return;busy=true;const batch=q;q=[];
    try{const r=await fetch('input',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(batch)});
      errEl.textContent=r.ok?'':(await r.text()).slice(0,140)}catch(e){errEl.textContent='input not sent'}
    busy=false;if(q.length)flush()}
  let held=new Set(),lastMove=0;
  img.addEventListener('mousemove',e=>{if(!control)return;const n=performance.now();if(n-lastMove<30&&!held.size)return;lastMove=n;const p=frac(e);if(p.inside||held.size)push({t:'move',x:p.x,y:p.y})});
  img.addEventListener('mousedown',e=>{if(!control)return;const p=frac(e);if(!p.inside)return;e.preventDefault();held.add(e.button);push({t:'down',b:e.button,x:p.x,y:p.y})});
  window.addEventListener('mouseup',e=>{if(!control||!held.has(e.button))return;held.delete(e.button);push({t:'up',b:e.button})});
  img.addEventListener('contextmenu',e=>{if(control)e.preventDefault()});
  let wheelAcc=0,wheelX=0;
  img.addEventListener('wheel',e=>{if(!control)return;e.preventDefault();const k=e.deltaMode===1?1:1/60;wheelAcc+=e.deltaY*k;wheelX+=e.deltaX*k;
    const dy=Math.trunc(wheelAcc),dx=Math.trunc(wheelX);if(!dy&&!dx)return;wheelAcc-=dy;wheelX-=dx;const p=frac(e);push({t:'wheel',dy,dx,x:p.x,y:p.y})},{passive:false});
  const NAMES={Enter:'Return',Tab:'Tab',Escape:'Escape',Backspace:'BackSpace',Delete:'Delete',Insert:'Insert',Home:'Home',End:'End',
    ArrowLeft:'Left',ArrowRight:'Right',ArrowUp:'Up',ArrowDown:'Down',PageUp:'Page_Up',PageDown:'Page_Down',ContextMenu:'Menu',' ':'space'};
  window.addEventListener('keydown',e=>{
    if(!control||e.isComposing)return;
    if(['Shift','Control','Alt','Meta','CapsLock','NumLock','AltGraph','OS'].includes(e.key))return;
    const named=NAMES[e.key]||(/^F([1-9]|1[0-9]|2[0-4])$/.test(e.key)?e.key:null);
    const chord=e.ctrlKey||e.altKey||e.metaKey;
    e.preventDefault();
    if(!chord&&!named&&e.key.length===1){push({t:'text',s:e.shiftKey&&/^[a-z]$/.test(e.key)?e.key.toUpperCase():e.key});return}
    if(!named&&e.key.length!==1)return;
    let k=named||e.key.toLowerCase();if(k==='space'&&!chord){push({t:'text',s:' '});return}
    const mods=[];if(e.ctrlKey)mods.push('ctrl');if(e.altKey)mods.push('alt');if(e.metaKey)mods.push('super');
    if(e.shiftKey&&(named||chord))mods.push('shift');
    push({t:'key',k:mods.concat([k]).join('+')})});
  window.addEventListener('blur',()=>{for(const b of held)push({t:'up',b});held.clear()});
  window.addEventListener('paste',e=>{if(!control)return;const s=e.clipboardData.getData('text');if(s){e.preventDefault();push({t:'text',s})}});
}
</script></body></html>"#;

fn ok_token(v: &View, t: &str) -> bool {
    t == v.token
}

async fn page(State(v): State<Arc<View>>, Path(t): Path<String>) -> Response {
    if !ok_token(&v, &t) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let html = PAGE.replace("__INTERACTIVE__", if v.interactive { "true" } else { "false" });
    // The page can only talk to this server; no third-party content.
    ([(header::CONTENT_SECURITY_POLICY, "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self'")], Html(html))
        .into_response()
}

async fn status(State(v): State<Arc<View>>, Path(t): Path<String>) -> Response {
    if !ok_token(&v, &t) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let d = DesktopState::load();
    ([(header::CACHE_CONTROL, "no-store")], Json(serde_json::json!({"running": d.running(), "display": d.wayland_display, "interactive": v.interactive})))
        .into_response()
}

async fn input(State(v): State<Arc<View>>, Path(t): Path<String>, headers: HeaderMap, body: String) -> Response {
    if !ok_token(&v, &t) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !v.interactive {
        return (StatusCode::FORBIDDEN, "this viewer is view only").into_response();
    }
    // Only the viewer page itself may send input (no cross-site posts).
    let same = |h: &str| headers.get(h).and_then(|o| o.to_str().ok()).is_none_or(|o| o == format!("http://{}", v.host));
    if !same("origin") {
        return (StatusCode::FORBIDDEN, "cross-site input refused").into_response();
    }
    let evs: Vec<Ev> = match serde_json::from_str(&body) {
        Ok(e) => e,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("bad input events: {e}")).into_response(),
    };
    let desktop = DesktopState::load();
    if !desktop.running() {
        return (StatusCode::SERVICE_UNAVAILABLE, "agent desktop is not running").into_response();
    }
    let mut inj = v.input.lock().await;
    for ev in evs.into_iter().take(500) {
        if let Err(e) = inj.apply(&desktop, ev).await {
            inj.release_all(&desktop).await;
            return (StatusCode::BAD_GATEWAY, e.to_string()).into_response();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn frame(State(v): State<Arc<View>>, Path(t): Path<String>) -> Response {
    if !ok_token(&v, &t) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match grab(&v).await {
        Some(j) => ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")], j).into_response(),
        None => (StatusCode::SERVICE_UNAVAILABLE, "agent desktop is not running").into_response(),
    }
}

async fn stream(State(v): State<Arc<View>>, Path(t): Path<String>) -> Response {
    if !ok_token(&v, &t) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if grab(&v).await.is_none() {
        return (StatusCode::SERVICE_UNAVAILABLE, "agent desktop is not running").into_response();
    }
    let s = futures::stream::unfold((v, None::<Instant>), |(v, last)| async move {
        if let Some(l) = last {
            let el = l.elapsed();
            if el < v.frame_gap {
                tokio::time::sleep(v.frame_gap - el).await;
            }
        }
        let started = Instant::now();
        let jpeg = grab(&v).await?; // desktop gone: end the stream
        let mut part = format!("--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len()).into_bytes();
        part.extend_from_slice(&jpeg);
        part.extend_from_slice(b"\r\n");
        Some((Ok::<_, std::io::Error>(part), (v, Some(started))))
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "multipart/x-mixed-replace; boundary=frame")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(s))
        .unwrap()
}

pub struct ViewOpts {
    pub port: u16,
    pub fps: u32,
    pub quality: u8,
    pub scale: f32,
    pub open: bool,
    pub interactive: bool,
}

pub async fn run(o: ViewOpts) -> Result<()> {
    if !DesktopState::load().running() {
        bail!("the agent desktop is not running: start it with `bifrost desktop on` (or viewport-on)");
    }
    let which = |b: &str| std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(b).is_file()));
    if !which("grim") {
        bail!("grim is needed to capture the agent desktop");
    }
    let token = uuid::Uuid::new_v4().simple().to_string();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", o.port)).await?;
    let host = listener.local_addr()?.to_string();
    let v = Arc::new(View {
        token: token.clone(),
        frame_gap: Duration::from_millis(1000 / u64::from(o.fps.clamp(1, 30))),
        quality: o.quality.clamp(10, 100),
        scale: o.scale.clamp(0.1, 2.0),
        interactive: o.interactive,
        host: host.clone(),
        input: Mutex::new(Injector::default()),
    });
    if grab(&v).await.is_none() {
        bail!("grim could not capture the agent desktop");
    }
    let app = Router::new()
        .route("/{t}/", get(page))
        .route("/{t}/frame.jpg", get(frame))
        .route("/{t}/stream.mjpg", get(stream))
        .route("/{t}/status", get(status))
        .route("/{t}/input", post(input))
        .with_state(v.clone());
    let url = format!("http://{host}/{token}/");
    let what = if o.interactive { "interactive: your mouse and keyboard control it" } else { "view only" };
    println!("Viewing the agent desktop ({what}) at\n  {url}\nCtrl-C to stop.");
    if o.open {
        // Opens on the host's own screen: this process runs in the host session.
        let opener = ["xdg-open", "gio", "firefox"].into_iter().find(|b| which(b));
        match opener {
            Some("gio") => {
                let _ = std::process::Command::new("gio").args(["open", &url]).spawn();
            }
            Some(b) => {
                let _ = std::process::Command::new(b).arg(&url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
            }
            None => println!("(no xdg-open: open the address yourself)"),
        }
    }
    // Not a graceful shutdown: an open browser keeps its stream open forever,
    // so Ctrl-C drops the server and every connection at once.
    tokio::select! {
        r = axum::serve(listener, app) => r?,
        _ = tokio::signal::ctrl_c() => println!("\nViewer stopped."),
    }
    // Never leave a mouse button stuck down in the agent desktop.
    let d = DesktopState::load();
    if d.running() {
        v.input.lock().await.release_all(&d).await;
    }
    Ok(())
}
