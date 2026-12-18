//! Terminal sessions: long-running and interactive processes (Desktop Commander style).

use crate::server::{err, ok_json, ok_text, Bifrost, ToolResult};
use parking_lot::Mutex;
use rmcp::{handler::server::wrapper::Parameters, schemars, tool, tool_router};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Notify;

const MAX_BUFFER: usize = 4 * 1024 * 1024;

pub struct Session {
    pub pid: u32,
    pub command: String,
    pub started: Instant,
    output: Mutex<String>,
    /// Bytes of `output` already returned to the caller.
    cursor: Mutex<usize>,
    /// Bytes dropped from the front of `output` (buffer cap).
    dropped: Mutex<usize>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    exit: Mutex<Option<String>>,
    notify: Notify,
}

#[derive(Default)]
pub struct ProcessTable {
    sessions: Mutex<BTreeMap<u32, Arc<Session>>>,
}

impl Session {
    fn push(&self, s: &str) {
        let mut out = self.output.lock();
        out.push_str(s);
        if out.len() > MAX_BUFFER {
            let mut cut = out.len() - MAX_BUFFER;
            while !out.is_char_boundary(cut) {
                cut += 1;
            }
            out.drain(..cut);
            *self.dropped.lock() += cut;
            let mut c = self.cursor.lock();
            *c = c.saturating_sub(cut);
        }
        drop(out);
        self.notify.notify_waiters();
    }

    pub fn exited(&self) -> Option<String> {
        self.exit.lock().clone()
    }

    /// Output not yet returned, marking it read.
    pub fn take_new(&self) -> String {
        let out = self.output.lock();
        let mut c = self.cursor.lock();
        let s = out[(*c).min(out.len())..].to_string();
        *c = out.len();
        s
    }

    /// Wait until the process exits, `timeout` passes, or output goes quiet
    /// for `idle` after something new arrived (or a prompt is showing).
    pub async fn wait_output(&self, timeout: Duration, idle: Duration) {
        let deadline = Instant::now() + timeout;
        let start_len = self.output.lock().len();
        loop {
            if self.exited().is_some() {
                // Let the readers drain the pipes.
                tokio::time::sleep(Duration::from_millis(50)).await;
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let grew = self.output.lock().len() != start_len;
            let wait = if grew { idle.min(deadline - now) } else { deadline - now };
            let notified = self.notify.notified();
            if tokio::time::timeout(wait, notified).await.is_err() && grew {
                return; // quiet for `idle` after new output
            }
            if grew && looks_like_prompt(&self.output.lock()) {
                tokio::time::sleep(Duration::from_millis(100)).await;
                return;
            }
        }
    }
}

fn looks_like_prompt(out: &str) -> bool {
    let tail: String = out.chars().rev().take(12).collect::<Vec<_>>().into_iter().rev().collect();
    let t = tail.trim_end_matches(' ');
    [">>>", "...", "$", "#", ">", "%", "?", ":"]
        .iter()
        .any(|p| t.ends_with(p))
        && out.ends_with(' ')
}

impl ProcessTable {
    pub fn get(&self, pid: u32) -> Option<Arc<Session>> {
        self.sessions.lock().get(&pid).cloned()
    }

    pub fn list(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().values().cloned().collect()
    }

    /// Spawn `cmd` (already configured with program/args/cwd/env) as a session.
    pub fn spawn(&self, mut cmd: Command, label: String) -> Result<Arc<Session>, String> {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.kill_on_drop(false);
        #[cfg(unix)]
        cmd.process_group(0); // own group, so force_terminate reaches children
        let mut child: Child = cmd.spawn().map_err(|e| format!("failed to start {label}: {e}"))?;
        let pid = child.id().ok_or("process exited immediately")?;
        let sess = Arc::new(Session {
            pid,
            command: label,
            started: Instant::now(),
            output: Mutex::new(String::new()),
            cursor: Mutex::new(0),
            dropped: Mutex::new(0),
            stdin: tokio::sync::Mutex::new(child.stdin.take()),
            exit: Mutex::new(None),
            notify: Notify::new(),
        });
        for stream in [
            child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
            child.stderr.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let s = sess.clone();
            tokio::spawn(async move {
                let mut stream = stream;
                let mut buf = vec![0u8; 8192];
                let mut pending: Vec<u8> = Vec::new();
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            pending.extend_from_slice(&buf[..n]);
                            // Emit only whole UTF-8 sequences.
                            let valid = match std::str::from_utf8(&pending) {
                                Ok(_) => pending.len(),
                                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                                Err(_) => pending.len(),
                            };
                            let chunk: Vec<u8> = pending.drain(..valid).collect();
                            s.push(&String::from_utf8_lossy(&chunk));
                        }
                    }
                }
                if !pending.is_empty() {
                    s.push(&String::from_utf8_lossy(&pending));
                }
            });
        }
        let s = sess.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            let msg = match status {
                Ok(st) => match st.code() {
                    Some(c) => format!("exited with code {c}"),
                    None => format!("terminated ({st})"),
                },
                Err(e) => format!("wait failed: {e}"),
            };
            *s.exit.lock() = Some(msg);
            s.notify.notify_waiters();
        });
        self.sessions.lock().insert(pid, sess.clone());
        // Forget finished sessions beyond the newest 50.
        let mut map = self.sessions.lock();
        let finished: Vec<u32> = map.iter().filter(|(_, s)| s.exited().is_some()).map(|(p, _)| *p).collect();
        if finished.len() > 50 {
            for p in &finished[..finished.len() - 50] {
                map.remove(p);
            }
        }
        Ok(sess)
    }

    pub fn terminate(&self, pid: u32) -> Result<(), String> {
        let sess = self.get(pid).ok_or_else(|| format!("No session with PID {pid}"))?;
        if sess.exited().is_some() {
            return Ok(());
        }
        #[cfg(unix)]
        unsafe {
            libc::kill(-(pid as i32), libc::SIGTERM);
        }
        let s = sess.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            if s.exited().is_none() {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(s.pid as i32), libc::SIGKILL);
                }
            }
        });
        Ok(())
    }

    pub fn terminate_all(&self) {
        for s in self.list() {
            if s.exited().is_none() {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(s.pid as i32), libc::SIGTERM);
                }
            }
        }
    }
}

pub fn report(sess: &Session, text: String) -> String {
    let status = match sess.exited() {
        Some(e) => format!("Process {} {}", sess.pid, e),
        None => format!("Process {} still running ({}s)", sess.pid, sess.started.elapsed().as_secs()),
    };
    if text.is_empty() {
        format!("{status}\n(no new output)")
    } else {
        format!("{status}\n{text}")
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StartProcessArgs {
    /// Shell command line to run.
    pub command: String,
    /// How long to wait for initial output, ms (default 10000). The process keeps running after.
    pub timeout_ms: Option<u64>,
    /// Shell to run it with (default from config).
    pub shell: Option<String>,
    /// Working directory.
    pub cwd: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadOutputArgs {
    pub pid: u32,
    /// Wait up to this long for new output, ms (default 5000).
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct InteractArgs {
    pub pid: u32,
    /// Text sent to the process's stdin; a newline is added unless no_newline.
    pub input: String,
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub no_newline: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PidArg {
    pub pid: u32,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListProcessesArgs {
    /// Only processes whose command contains this text.
    pub filter: Option<String>,
}

impl Bifrost {
    fn check_blocked(&self, command: &str) -> Result<(), String> {
        let blocked = self.cfg.read().commander.blocked_commands.clone();
        for stage in command.split(['|', ';', '&', '\n']) {
            let mut words = stage.split_whitespace().skip_while(|w| w.contains('=') || *w == "sudo" || *w == "env");
            if let Some(first) = words.next() {
                let name = first.rsplit('/').next().unwrap_or(first);
                if blocked.iter().any(|b| b == name) {
                    return Err(format!("'{name}' is in blocked_commands (see get_config)"));
                }
            }
        }
        Ok(())
    }
}

#[tool_router(router = process_router, vis = "pub")]
impl Bifrost {
    #[tool(description = "Start a shell command as a session and return its first output. Use for builds, servers, \
REPLs (python3 -i, node -i) and anything long: then read_process_output / interact_with_process with the PID.")]
    async fn start_process(&self, Parameters(a): Parameters<StartProcessArgs>) -> ToolResult {
        self.check_blocked(&a.command)?;
        let shell = a.shell.unwrap_or_else(|| self.cfg.read().commander.default_shell.clone());
        let mut cmd = Command::new(&shell);
        cmd.arg("-c").arg(&a.command);
        if let Some(cwd) = &a.cwd {
            cmd.current_dir(self.resolve_path(cwd)?);
        }
        cmd.env("TERM", "dumb").env("PAGER", "cat").env("GIT_PAGER", "cat").env("PYTHONUNBUFFERED", "1");
        let sess = self.procs.spawn(cmd, a.command.clone())?;
        sess.wait_output(Duration::from_millis(a.timeout_ms.unwrap_or(10_000)), Duration::from_millis(1500))
            .await;
        ok_text(report(&sess, sess.take_new()))
    }

    #[tool(description = "Read new output from a session started with start_process (waits up to timeout_ms).")]
    async fn read_process_output(&self, Parameters(a): Parameters<ReadOutputArgs>) -> ToolResult {
        let sess = self.procs.get(a.pid).ok_or_else(|| format!("No session with PID {}", a.pid))?;
        sess.wait_output(Duration::from_millis(a.timeout_ms.unwrap_or(5000)), Duration::from_millis(500)).await;
        ok_text(report(&sess, sess.take_new()))
    }

    #[tool(description = "Send input to a running session (e.g. a line of Python to a REPL) and return its response.")]
    async fn interact_with_process(&self, Parameters(a): Parameters<InteractArgs>) -> ToolResult {
        let sess = self.procs.get(a.pid).ok_or_else(|| format!("No session with PID {}", a.pid))?;
        if sess.exited().is_some() {
            return err(report(&sess, sess.take_new()));
        }
        sess.take_new(); // discard output that arrived before this input
        {
            let mut stdin = sess.stdin.lock().await;
            let w = stdin.as_mut().ok_or("stdin is closed")?;
            let mut data = a.input.clone();
            if !a.no_newline {
                data.push('\n');
            }
            w.write_all(data.as_bytes()).await.map_err(|e| e.to_string())?;
            w.flush().await.map_err(|e| e.to_string())?;
        }
        sess.wait_output(Duration::from_millis(a.timeout_ms.unwrap_or(8000)), Duration::from_millis(700)).await;
        ok_text(report(&sess, sess.take_new()))
    }

    #[tool(description = "Stop a session started with start_process (SIGTERM to its process group, SIGKILL after 3 s).")]
    async fn force_terminate(&self, Parameters(a): Parameters<PidArg>) -> ToolResult {
        self.procs.terminate(a.pid)?;
        ok_text(format!("Sent SIGTERM to session {}", a.pid))
    }

    #[tool(description = "List sessions started with start_process / krt_run, running and finished.")]
    async fn list_sessions(&self) -> ToolResult {
        let rows: Vec<_> = self
            .procs
            .list()
            .iter()
            .map(|s| {
                serde_json::json!({
                    "pid": s.pid,
                    "command": s.command,
                    "status": s.exited().unwrap_or_else(|| "running".into()),
                    "runtime_s": s.started.elapsed().as_secs(),
                })
            })
            .collect();
        ok_json(&rows)
    }

    #[tool(description = "List system processes (pid, user, cpu, mem, elapsed, command), busiest first.")]
    async fn list_processes(&self, Parameters(a): Parameters<ListProcessesArgs>) -> ToolResult {
        let out = Command::new("ps")
            .args(["-eo", "pid,ppid,user,%cpu,%mem,etime,args", "--sort=-%cpu"])
            .output()
            .await
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = text.lines();
        let header = lines.next().unwrap_or("").to_string();
        let rows: Vec<&str> = lines
            .filter(|l| a.filter.as_ref().is_none_or(|f| l.to_lowercase().contains(&f.to_lowercase())))
            .take(200)
            .collect();
        ok_text(format!("{header}\n{}", rows.join("\n")))
    }

    #[tool(description = "Send SIGTERM to any process by PID.")]
    async fn kill_process(&self, Parameters(a): Parameters<PidArg>) -> ToolResult {
        #[cfg(unix)]
        {
            let r = unsafe { libc::kill(a.pid as i32, libc::SIGTERM) };
            if r != 0 {
                return err(format!("kill {} failed: {}", a.pid, std::io::Error::last_os_error()));
            }
        }
        ok_text(format!("Sent SIGTERM to {}", a.pid))
    }
}
