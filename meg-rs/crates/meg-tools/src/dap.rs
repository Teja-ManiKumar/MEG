//! Native stdio Debug Adapter Protocol (DAP) client (`debug_inspect`).
//!
//! Launches an allowlisted local debug adapter (`debugpy`, `codelldb`, `lldb-dap`, `dlv`,
//! or a named profile in `.meg/dap.json`), sets breakpoints, runs until the target stops
//! or exits, and dumps stack frames, local variables, and optional watch expressions
//! without modifying workspace source files.
//!
//! Enforces Ring-0 workspace confinement, `.env*` airlock, ambient secret env stripping,
//! SAL secret scrubbing on all inspected values, 2 MiB frame caps, bounded timeouts,
//! cancellation, and guaranteed child process kill-on-drop.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_SECS: u64 = 15;
const MAX_TIMEOUT_SECS: u64 = 60;
const MAX_DAP_FRAME_BYTES: usize = 2 * 1024 * 1024;
const MAX_FRAMES_SHOWN: usize = 16;
const MAX_VARS_SHOWN: usize = 40;
const MAX_EVAL_EXPRS: usize = 8;
const MAX_OUTPUT_CHARS: usize = 8_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DapBreakpoint {
    pub file: PathBuf,
    pub line: u64,
    pub condition: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DapInspectConfig {
    pub adapter: AdapterSpec,
    pub program: PathBuf,
    pub program_args: Vec<String>,
    pub cwd: PathBuf,
    pub breakpoints: Vec<DapBreakpoint>,
    pub expressions: Vec<String>,
    pub timeout: Duration,
}

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command_on_path(bin: &str) -> bool {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return p.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    let exts: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    for dir in std::env::split_paths(&path_var) {
        for ext in exts {
            if dir.join(format!("{bin}{ext}")).is_file() {
                return true;
            }
        }
    }
    false
}

/// Load a named debug adapter override from `<workspace>/.meg/dap.json`.
/// Format: `{"my-adapter": ["cmd", "arg1", ...]}`.
pub fn load_workspace_adapter_override(workspace: &Path, key: &str) -> Option<AdapterSpec> {
    let cfg_path = workspace.join(".meg").join("dap.json");
    let raw = std::fs::read_to_string(&cfg_path).ok()?;
    let clean = raw.trim_start_matches('\u{feff}');
    let val: Value = serde_json::from_str(clean).ok()?;
    let entry = val.get(key)?;
    let arr = entry.as_array()?;
    let cmd = arr.first()?.as_str()?.trim();
    if cmd.is_empty() {
        return None;
    }
    let args = arr
        .iter()
        .skip(1)
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    Some(AdapterSpec {
        name: key.to_string(),
        command: cmd.to_string(),
        args,
    })
}

/// Resolve an allowlisted DAP adapter by name (`auto`, `debugpy`, `codelldb`, `lldb-dap`, `dlv`,
/// or a named profile in `.meg/dap.json`). Rejects arbitrary command strings passed in tool args.
pub fn resolve_adapter(workspace: &Path, adapter_name: &str, program: &Path) -> Result<AdapterSpec> {
    let key = adapter_name.trim();
    if !key.is_empty() && key != "auto" {
        if let Some(custom) = load_workspace_adapter_override(workspace, key) {
            return Ok(custom);
        }
    }

    let chosen = if key.is_empty() || key == "auto" {
        let ext = program
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if let Some(custom) = load_workspace_adapter_override(workspace, &ext) {
            return Ok(custom);
        }
        match ext.as_str() {
            "py" => "debugpy",
            "go" => "dlv",
            _ => "codelldb",
        }
    } else {
        key
    };

    match chosen {
        "debugpy" | "python" => {
            let py = if command_on_path("python3") {
                "python3"
            } else {
                "python"
            };
            Ok(AdapterSpec {
                name: "debugpy".to_string(),
                command: py.to_string(),
                args: vec!["-m".into(), "debugpy.adapter".into()],
            })
        }
        "codelldb" => Ok(AdapterSpec {
            name: "codelldb".to_string(),
            command: "codelldb".to_string(),
            args: Vec::new(),
        }),
        "lldb-dap" => Ok(AdapterSpec {
            name: "lldb-dap".to_string(),
            command: "lldb-dap".to_string(),
            args: Vec::new(),
        }),
        "dlv" | "delve" => Ok(AdapterSpec {
            name: "dlv".to_string(),
            command: "dlv".to_string(),
            args: vec!["dap".into()],
        }),
        other => bail!(
            "DAP_ADAPTER_BLOCKED: unknown adapter '{other}'. Allowed built-ins: auto, debugpy, codelldb, lldb-dap, dlv (or define a named profile in .meg/dap.json)"
        ),
    }
}

pub fn write_dap_message<W: Write>(writer: &mut W, payload: &Value) -> Result<()> {
    let body = serde_json::to_vec(payload)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

pub fn read_dap_message<R: BufRead>(reader: &mut R) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                let parsed: usize = v
                    .trim()
                    .parse()
                    .context("invalid DAP Content-Length header")?;
                if parsed > MAX_DAP_FRAME_BYTES {
                    bail!(
                        "DAP_FRAME_TOO_LARGE: Content-Length {parsed} exceeds {MAX_DAP_FRAME_BYTES}-byte cap"
                    );
                }
                content_length = Some(parsed);
            }
        }
    }

    let len = content_length.ok_or_else(|| anyhow::anyhow!("missing DAP Content-Length header"))?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let val: Value = serde_json::from_slice(&buf).context("invalid DAP JSON payload")?;
    Ok(Some(val))
}

struct DapClient<W: Write> {
    writer: W,
    rx: Receiver<Result<Value, String>>,
    next_seq: u64,
    pending_events: VecDeque<Value>,
    pending_responses: BTreeMap<u64, Value>,
}

impl<W: Write> DapClient<W> {
    fn new<R: Read + Send + 'static>(reader: R, writer: W) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut br = BufReader::new(reader);
            loop {
                match read_dap_message(&mut br) {
                    Ok(Some(msg)) => {
                        if tx.send(Ok(msg)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        let _ = tx.send(Err(err.to_string()));
                        break;
                    }
                }
            }
        });
        Self {
            writer,
            rx,
            next_seq: 1,
            pending_events: VecDeque::new(),
            pending_responses: BTreeMap::new(),
        }
    }

    fn send_request(&mut self, command: &str, arguments: Value) -> Result<u64> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let msg = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments
        });
        write_dap_message(&mut self.writer, &msg)?;
        Ok(seq)
    }

    fn poll_next(&mut self, deadline: Instant, cancel: Option<&AtomicBool>) -> Result<Value> {
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                bail!("debug_inspect cancelled");
            }
            let now = Instant::now();
            if now >= deadline {
                bail!("debug_inspect timed out waiting for debug adapter");
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            match self.rx.recv_timeout(slice) {
                Ok(Ok(msg)) => return Ok(msg),
                Ok(Err(e)) => bail!("DAP reader error: {e}"),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("debug adapter closed stdout unexpectedly")
                }
            }
        }
    }

    fn wait_for_response(
        &mut self,
        req_seq: u64,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        if let Some(resp) = self.pending_responses.remove(&req_seq) {
            return check_response(resp);
        }
        loop {
            let msg = self.poll_next(deadline, cancel)?;
            match msg.get("type").and_then(Value::as_str) {
                Some("response") => {
                    let rseq = msg.get("request_seq").and_then(Value::as_u64).unwrap_or(0);
                    if rseq == req_seq {
                        return check_response(msg);
                    }
                    self.pending_responses.insert(rseq, msg);
                }
                Some("event") => {
                    self.pending_events.push_back(msg);
                }
                _ => {}
            }
        }
    }

    fn wait_for_initialized_or_launch(
        &mut self,
        launch_seq: u64,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<()> {
        if let Some(pos) = self
            .pending_events
            .iter()
            .position(|e| e.get("event").and_then(Value::as_str) == Some("initialized"))
        {
            self.pending_events.remove(pos);
            return Ok(());
        }
        if let Some(resp) = self.pending_responses.remove(&launch_seq) {
            check_response(resp)?;
            return Ok(());
        }
        loop {
            let msg = self.poll_next(deadline, cancel)?;
            match msg.get("type").and_then(Value::as_str) {
                Some("event") => {
                    if msg.get("event").and_then(Value::as_str) == Some("initialized") {
                        return Ok(());
                    }
                    self.pending_events.push_back(msg);
                }
                Some("response") => {
                    let rseq = msg.get("request_seq").and_then(Value::as_u64).unwrap_or(0);
                    if rseq == launch_seq {
                        check_response(msg)?;
                        return Ok(());
                    }
                    self.pending_responses.insert(rseq, msg);
                }
                _ => {}
            }
        }
    }

    fn wait_for_stop_or_exit(
        &mut self,
        launch_seq: u64,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<(String, Value)> {
        if let Some(resp) = self.pending_responses.remove(&launch_seq) {
            check_response(resp)?;
        }
        while let Some(ev) = self.pending_events.pop_front() {
            let name = ev.get("event").and_then(Value::as_str).unwrap_or("");
            if matches!(name, "stopped" | "terminated" | "exited") {
                return Ok((name.to_string(), ev));
            }
        }
        loop {
            let msg = self.poll_next(deadline, cancel)?;
            match msg.get("type").and_then(Value::as_str) {
                Some("event") => {
                    let name = msg.get("event").and_then(Value::as_str).unwrap_or("");
                    if matches!(name, "stopped" | "terminated" | "exited") {
                        return Ok((name.to_string(), msg));
                    }
                }
                Some("response") => {
                    let rseq = msg.get("request_seq").and_then(Value::as_u64).unwrap_or(0);
                    if rseq == launch_seq {
                        check_response(msg)?;
                    } else {
                        self.pending_responses.insert(rseq, msg);
                    }
                }
                _ => {}
            }
        }
    }
}

fn check_response(resp: Value) -> Result<Value> {
    if resp.get("success").and_then(Value::as_bool).unwrap_or(false) {
        Ok(resp)
    } else {
        let cmd = resp
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let msg = resp
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("adapter rejected request");
        bail!("DAP '{cmd}' failed: {msg}")
    }
}

/// Execute a full DAP inspection sequence over any bidirectional stdio-compatible streams.
pub fn run_dap_session_over_io<R, W>(
    reader: R,
    writer: W,
    cfg: &DapInspectConfig,
    cancel: Option<&AtomicBool>,
) -> Result<String>
where
    R: Read + Send + 'static,
    W: Write,
{
    let deadline = Instant::now() + cfg.timeout;
    let mut client = DapClient::new(reader, writer);

    // 1. Initialize handshake
    let init_seq = client.send_request(
        "initialize",
        json!({
            "clientID": "meg",
            "clientName": "MEG Pure-Rust Harness",
            "adapterID": cfg.adapter.name,
            "pathFormat": "path",
            "linesStartAt1": true,
            "columnsStartAt1": true,
            "supportsVariableType": true
        }),
    )?;
    let init_resp = client.wait_for_response(init_seq, deadline, cancel)?;
    let supports_cfg_done = init_resp
        .pointer("/body/supportsConfigurationDoneRequest")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    // 2. Launch debuggee (do not block on launch response before initialized event)
    let launch_seq = client.send_request(
        "launch",
        json!({
            "program": cfg.program.to_string_lossy(),
            "args": cfg.program_args,
            "cwd": cfg.cwd.to_string_lossy(),
            "stopOnEntry": false,
            "console": "internalConsole"
        }),
    )?;
    client.wait_for_initialized_or_launch(launch_seq, deadline, cancel)?;

    // 3. Configure source breakpoints grouped by file
    let mut by_file: BTreeMap<PathBuf, Vec<&DapBreakpoint>> = BTreeMap::new();
    for bp in &cfg.breakpoints {
        by_file.entry(bp.file.clone()).or_default().push(bp);
    }
    let mut bp_summary = Vec::new();
    for (file, bps) in by_file {
        let bp_specs: Vec<Value> = bps
            .iter()
            .map(|b| {
                if let Some(ref cond) = b.condition {
                    json!({ "line": b.line, "condition": cond })
                } else {
                    json!({ "line": b.line })
                }
            })
            .collect();
        let bp_seq = client.send_request(
            "setBreakpoints",
            json!({
                "source": { "path": file.to_string_lossy() },
                "breakpoints": bp_specs
            }),
        )?;
        let bp_resp = client.wait_for_response(bp_seq, deadline, cancel)?;
        let verified_count = bp_resp
            .pointer("/body/breakpoints")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|b| b.get("verified").and_then(Value::as_bool).unwrap_or(false))
                    .count()
            })
            .unwrap_or(0);
        bp_summary.push(format!(
            "{} ({verified_count}/{} verified)",
            file.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("source"),
            bps.len()
        ));
    }

    // 4. configurationDone
    if supports_cfg_done {
        let done_seq = client.send_request("configurationDone", json!({}))?;
        let _ = client.wait_for_response(done_seq, deadline, cancel)?;
    }

    // 5. Wait for stopped / terminated / exited
    let (ev_name, ev_msg) = client.wait_for_stop_or_exit(launch_seq, deadline, cancel)?;
    let mut out = String::new();
    out.push_str(&format!(
        "DAP [{}] event={ev_name}\n",
        cfg.adapter.name
    ));
    if !bp_summary.is_empty() {
        out.push_str(&format!("Breakpoints: {}\n", bp_summary.join(", ")));
    }

    if ev_name != "stopped" {
        if let Some(code) = ev_msg.pointer("/body/exitCode").and_then(Value::as_i64) {
            out.push_str(&format!("Exit code: {code}\n"));
        }
        let _ = client.send_request("disconnect", json!({ "terminateDebuggee": true }));
        return Ok(finalize_report(&out));
    }

    let reason = ev_msg
        .pointer("/body/reason")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let description = ev_msg
        .pointer("/body/description")
        .and_then(Value::as_str)
        .unwrap_or("");
    out.push_str(&format!("Stop reason: {reason}"));
    if !description.is_empty() {
        out.push_str(&format!(" ({description})"));
    }
    out.push('\n');

    // 6. Determine threadId
    let thread_id = if let Some(tid) = ev_msg.pointer("/body/threadId").and_then(Value::as_i64) {
        tid
    } else {
        let th_seq = client.send_request("threads", json!({}))?;
        let th_resp = client.wait_for_response(th_seq, deadline, cancel)?;
        th_resp
            .pointer("/body/threads/0/id")
            .and_then(Value::as_i64)
            .unwrap_or(1)
    };

    // 7. Stack trace
    let st_seq = client.send_request(
        "stackTrace",
        json!({ "threadId": thread_id, "startFrame": 0, "levels": MAX_FRAMES_SHOWN }),
    )?;
    let st_resp = client.wait_for_response(st_seq, deadline, cancel)?;
    let frames = st_resp
        .pointer("/body/stackFrames")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    out.push_str(&format!("Stack ({} frame(s), thread {thread_id}):\n", frames.len()));
    for (idx, frame) in frames.iter().take(MAX_FRAMES_SHOWN).enumerate() {
        let fname = frame.get("name").and_then(Value::as_str).unwrap_or("?");
        let src = frame
            .pointer("/source/path")
            .or_else(|| frame.pointer("/source/name"))
            .and_then(Value::as_str)
            .unwrap_or("<unknown>");
        let line = frame.get("line").and_then(Value::as_u64).unwrap_or(0);
        out.push_str(&format!("  #{idx} {fname} at {src}:{line}\n"));
    }

    // 8. Top frame scopes + local variables
    if let Some(top_frame_id) = frames.first().and_then(|f| f.get("id")).and_then(Value::as_i64) {
        let sc_seq = client.send_request("scopes", json!({ "frameId": top_frame_id }))?;
        if let Ok(sc_resp) = client.wait_for_response(sc_seq, deadline, cancel) {
            let scopes = sc_resp
                .pointer("/body/scopes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut vars_printed = 0usize;
            for scope in scopes.iter().take(2) {
                let sname = scope.get("name").and_then(Value::as_str).unwrap_or("Locals");
                let vref = scope
                    .get("variablesReference")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if vref <= 0 || vars_printed >= MAX_VARS_SHOWN {
                    continue;
                }
                let v_seq = client.send_request(
                    "variables",
                    json!({
                        "variablesReference": vref,
                        "count": MAX_VARS_SHOWN - vars_printed
                    }),
                )?;
                if let Ok(v_resp) = client.wait_for_response(v_seq, deadline, cancel) {
                    let vars = v_resp
                        .pointer("/body/variables")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if !vars.is_empty() {
                        out.push_str(&format!("Scope [{sname}]:\n"));
                        for v in vars {
                            if vars_printed >= MAX_VARS_SHOWN {
                                break;
                            }
                            let k = v.get("name").and_then(Value::as_str).unwrap_or("?");
                            let val = v.get("value").and_then(Value::as_str).unwrap_or("");
                            let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
                            if ty.is_empty() {
                                out.push_str(&format!("  {k} = {val}\n"));
                            } else {
                                out.push_str(&format!("  {k}: {ty} = {val}\n"));
                            }
                            vars_printed += 1;
                        }
                    }
                }
            }
        }

        // 9. Optional watch expressions
        if !cfg.expressions.is_empty() {
            out.push_str("Evaluations:\n");
            for expr in cfg.expressions.iter().take(MAX_EVAL_EXPRS) {
                let ev_seq = client.send_request(
                    "evaluate",
                    json!({
                        "expression": expr,
                        "frameId": top_frame_id,
                        "context": "watch"
                    }),
                )?;
                match client.wait_for_response(ev_seq, deadline, cancel) {
                    Ok(resp) => {
                        let res = resp
                            .pointer("/body/result")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        out.push_str(&format!("  {expr} => {res}\n"));
                    }
                    Err(e) => {
                        out.push_str(&format!("  {expr} => <error: {e}>\n"));
                    }
                }
            }
        }
    }

    // 10. Clean disconnect
    let _ = client.send_request("disconnect", json!({ "terminateDebuggee": true }));
    Ok(finalize_report(&out))
}

fn finalize_report(raw: &str) -> String {
    let scrubbed = crate::security_guards::scrub_sal_observation(raw.trim_end());
    if scrubbed.chars().count() > MAX_OUTPUT_CHARS {
        let mut clipped: String = scrubbed.chars().take(MAX_OUTPUT_CHARS).collect();
        clipped.push_str("\n...[dap output truncated]");
        clipped
    } else {
        scrubbed
    }
}

fn parse_inspect_config(workspace: &Path, args: &Value) -> Result<DapInspectConfig> {
    let program_rel = args
        .get("program")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing 'program' path for debug_inspect"))?;
    let program = crate::fs_tools::resolve(workspace, program_rel)?;
    if crate::security_guards::is_blocked_env_path(&program) {
        bail!(
            "ENV_AIRLOCK_BLOCKED: refusing to launch airlocked path '{}'",
            program.display()
        );
    }

    let cwd = if let Some(cwd_rel) = args.get("cwd").and_then(Value::as_str) {
        crate::fs_tools::resolve(workspace, cwd_rel)?
    } else {
        workspace.to_path_buf()
    };

    let adapter_name = args
        .get("adapter")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let adapter = resolve_adapter(workspace, adapter_name, &program)?;

    let program_args: Vec<String> = args
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut breakpoints = Vec::new();
    if let Some(arr) = args.get("breakpoints").and_then(Value::as_array) {
        for bp in arr {
            let file_rel = bp
                .get("file")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("breakpoint missing 'file'"))?;
            let line = bp
                .get("line")
                .and_then(Value::as_u64)
                .filter(|&l| l >= 1)
                .ok_or_else(|| anyhow::anyhow!("breakpoint missing valid 1-based 'line'"))?;
            let full = crate::fs_tools::resolve(workspace, file_rel)?;
            if crate::security_guards::is_blocked_env_path(&full) {
                bail!(
                    "ENV_AIRLOCK_BLOCKED: refusing breakpoint on airlocked path '{}'",
                    full.display()
                );
            }
            let condition = bp
                .get("condition")
                .and_then(Value::as_str)
                .map(str::to_string);
            breakpoints.push(DapBreakpoint {
                file: full,
                line,
                condition,
            });
        }
    }

    let expressions: Vec<String> = args
        .get("evaluate")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .take(MAX_EVAL_EXPRS)
                .collect()
        })
        .unwrap_or_default();

    let timeout_secs = args
        .get("timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(1, MAX_TIMEOUT_SECS);

    Ok(DapInspectConfig {
        adapter,
        program,
        program_args,
        cwd,
        breakpoints,
        expressions,
        timeout: Duration::from_secs(timeout_secs),
    })
}

/// Inspect a program at breakpoints via a native stdio DAP adapter.
pub fn debug_inspect(workspace: &Path, args: &Value) -> Result<String> {
    debug_inspect_cancellable(workspace, args, None)
}

/// Cancellable variant of `debug_inspect`.
pub fn debug_inspect_cancellable(
    workspace: &Path,
    args: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        bail!("debug_inspect cancelled");
    }
    let cfg = parse_inspect_config(workspace, args)?;

    let mut cmd = Command::new(&cfg.adapter.command);
    cmd.args(&cfg.adapter.args)
        .current_dir(&cfg.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    // Strip ambient secret environment variables before spawning the debug adapter.
    for (k, _) in std::env::vars() {
        if crate::sandbox::is_secret_env_name(&k) {
            cmd.env_remove(&k);
        }
    }

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn DAP adapter '{}' ({}); install the adapter or configure .meg/dap.json",
            cfg.adapter.name, cfg.adapter.command
        )
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("DAP adapter stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("DAP adapter stdout unavailable"))?;
    let _guard = ChildGuard::new(child);

    run_dap_session_over_io(stdout, stdin, &cfg, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::mpsc::Sender;

    struct ChannelWriter {
        tx: Sender<Vec<u8>>,
    }

    impl Write for ChannelWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.tx
                .send(buf.to_vec())
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ChannelReader {
        rx: Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(chunk) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let avail = &self.buf[self.pos..];
            let n = avail.len().min(out.len());
            out[..n].copy_from_slice(&avail[..n]);
            self.pos += n;
            Ok(n)
        }
    }

    fn memory_pipe() -> (ChannelReader, ChannelWriter) {
        let (tx, rx) = mpsc::channel();
        (
            ChannelReader {
                rx,
                buf: Vec::new(),
                pos: 0,
            },
            ChannelWriter { tx },
        )
    }

    fn temp_ws(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "meg-dap-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn dap_protocol_session_inspects_breakpoint_stack_locals_eval_and_scrubs_secrets() {
        let (adapter_in, client_out) = memory_pipe();
        let (client_in, mut adapter_out) = memory_pipe();

        let server = std::thread::spawn(move || {
            let mut br = BufReader::new(adapter_in);
            let mut seq = 1u64;
            let mut launch_req_seq = None;
            while let Ok(Some(msg)) = read_dap_message(&mut br) {
                let cmd = msg.get("command").and_then(Value::as_str).unwrap_or("");
                let rseq = msg.get("seq").and_then(Value::as_u64).unwrap_or(0);
                match cmd {
                    "initialize" => {
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "response",
                                "request_seq": rseq,
                                "success": true,
                                "command": "initialize",
                                "body": { "supportsConfigurationDoneRequest": true }
                            }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "launch" => {
                        // Simulate debugpy/codelldb ordering: emit initialized first,
                        // and defer launch response until configurationDone arrives.
                        launch_req_seq = Some(rseq);
                        write_dap_message(
                            &mut adapter_out,
                            &json!({ "seq": seq, "type": "event", "event": "initialized" }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "setBreakpoints" => {
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "response",
                                "request_seq": rseq,
                                "success": true,
                                "command": "setBreakpoints",
                                "body": { "breakpoints": [{ "verified": true, "line": 42 }] }
                            }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "configurationDone" => {
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "response",
                                "request_seq": rseq,
                                "success": true,
                                "command": "configurationDone"
                            }),
                        )
                        .unwrap();
                        seq += 1;
                        if let Some(lseq) = launch_req_seq.take() {
                            write_dap_message(
                                &mut adapter_out,
                                &json!({
                                    "seq": seq,
                                    "type": "response",
                                    "request_seq": lseq,
                                    "success": true,
                                    "command": "launch"
                                }),
                            )
                            .unwrap();
                            seq += 1;
                        }
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "event",
                                "event": "stopped",
                                "body": { "reason": "breakpoint", "threadId": 7 }
                            }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "stackTrace" => {
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "response",
                                "request_seq": rseq,
                                "success": true,
                                "command": "stackTrace",
                                "body": {
                                    "stackFrames": [
                                        { "id": 100, "name": "compute_tax", "line": 42, "source": { "path": "app.py" } }
                                    ]
                                }
                            }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "scopes" => {
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "response",
                                "request_seq": rseq,
                                "success": true,
                                "command": "scopes",
                                "body": { "scopes": [{ "name": "Locals", "variablesReference": 200 }] }
                            }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "variables" => {
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "response",
                                "request_seq": rseq,
                                "success": true,
                                "command": "variables",
                                "body": {
                                    "variables": [
                                        { "name": "subtotal", "type": "int", "value": "1250" },
                                        { "name": "api_key", "type": "str", "value": "sk-ant-api03-1234567890abcdefghijklmnopqrstuvwxyz1234567890" }
                                    ]
                                }
                            }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "evaluate" => {
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "response",
                                "request_seq": rseq,
                                "success": true,
                                "command": "evaluate",
                                "body": { "result": "225" }
                            }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "disconnect" => break,
                    _ => {}
                }
            }
        });

        let cfg = DapInspectConfig {
            adapter: AdapterSpec {
                name: "mock-dap".into(),
                command: "mock".into(),
                args: Vec::new(),
            },
            program: PathBuf::from("app.py"),
            program_args: Vec::new(),
            cwd: PathBuf::from("."),
            breakpoints: vec![DapBreakpoint {
                file: PathBuf::from("app.py"),
                line: 42,
                condition: None,
            }],
            expressions: vec!["subtotal * 0.18".into()],
            timeout: Duration::from_secs(5),
        };

        let report = run_dap_session_over_io(client_in, client_out, &cfg, None).unwrap();
        server.join().unwrap();

        assert!(report.contains("event=stopped"), "{report}");
        assert!(report.contains("app.py (1/1 verified)"), "{report}");
        assert!(report.contains("#0 compute_tax at app.py:42"), "{report}");
        assert!(report.contains("subtotal: int = 1250"), "{report}");
        assert!(report.contains("subtotal * 0.18 => 225"), "{report}");
        assert!(
            !report.contains("sk-ant-api03-1234567890"),
            "secret leaked in DAP variable dump: {report}"
        );
    }

    #[test]
    fn dap_handles_clean_exit_without_hitting_breakpoint() {
        let (adapter_in, client_out) = memory_pipe();
        let (client_in, mut adapter_out) = memory_pipe();

        let server = std::thread::spawn(move || {
            let mut br = BufReader::new(adapter_in);
            let mut seq = 1u64;
            while let Ok(Some(msg)) = read_dap_message(&mut br) {
                let cmd = msg.get("command").and_then(Value::as_str).unwrap_or("");
                let rseq = msg.get("seq").and_then(Value::as_u64).unwrap_or(0);
                match cmd {
                    "initialize" => {
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "response",
                                "request_seq": rseq,
                                "success": true,
                                "command": "initialize",
                                "body": { "supportsConfigurationDoneRequest": false }
                            }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "launch" => {
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "response",
                                "request_seq": rseq,
                                "success": true,
                                "command": "launch"
                            }),
                        )
                        .unwrap();
                        seq += 1;
                        write_dap_message(
                            &mut adapter_out,
                            &json!({
                                "seq": seq,
                                "type": "event",
                                "event": "exited",
                                "body": { "exitCode": 0 }
                            }),
                        )
                        .unwrap();
                        seq += 1;
                    }
                    "disconnect" => break,
                    _ => {}
                }
            }
        });

        let cfg = DapInspectConfig {
            adapter: AdapterSpec {
                name: "mock-dap".into(),
                command: "mock".into(),
                args: Vec::new(),
            },
            program: PathBuf::from("ok.py"),
            program_args: Vec::new(),
            cwd: PathBuf::from("."),
            breakpoints: Vec::new(),
            expressions: Vec::new(),
            timeout: Duration::from_secs(5),
        };

        let report = run_dap_session_over_io(client_in, client_out, &cfg, None).unwrap();
        server.join().unwrap();
        assert!(report.contains("event=exited"), "{report}");
        assert!(report.contains("Exit code: 0"), "{report}");
    }

    #[test]
    fn adversarial_dap_enforces_airlock_escape_cancel_allowlist_and_frame_cap() {
        let ws = temp_ws("adv");
        std::fs::write(ws.join("main.py"), "x = 1\n").unwrap();
        std::fs::write(ws.join(".env"), "SECRET=1\n").unwrap();

        let env_err = debug_inspect(&ws, &json!({ "program": ".env" }))
            .expect_err(".env program must be airlocked");
        assert!(env_err.to_string().contains("ENV_AIRLOCK_BLOCKED"), "{env_err}");

        let bp_env_err = debug_inspect(
            &ws,
            &json!({
                "program": "main.py",
                "breakpoints": [{ "file": ".env", "line": 1 }]
            }),
        )
        .expect_err(".env breakpoint must be airlocked");
        assert!(bp_env_err.to_string().contains("ENV_AIRLOCK_BLOCKED"), "{bp_env_err}");

        assert!(
            debug_inspect(&ws, &json!({ "program": "../outside.py" })).is_err(),
            "parent traversal must be rejected"
        );

        let inject_err = debug_inspect(
            &ws,
            &json!({ "program": "main.py", "adapter": "sh -c id" }),
        )
        .expect_err("arbitrary adapter command must be rejected");
        assert!(inject_err.to_string().contains("DAP_ADAPTER_BLOCKED"), "{inject_err}");

        let cancelled = AtomicBool::new(true);
        let cancel_err =
            debug_inspect_cancellable(&ws, &json!({ "program": "main.py" }), Some(&cancelled))
                .expect_err("cancelled call must abort immediately");
        assert!(cancel_err.to_string().contains("cancelled"), "{cancel_err}");

        let giant_header = b"Content-Length: 99999999\r\n\r\n{}";
        let mut cursor = BufReader::new(&giant_header[..]);
        let frame_err = read_dap_message(&mut cursor)
            .expect_err("oversized DAP frame header must be rejected");
        assert!(frame_err.to_string().contains("DAP_FRAME_TOO_LARGE"), "{frame_err}");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn dap_workspace_override_and_auto_resolution() {
        let ws = temp_ws("cfg");
        std::fs::create_dir_all(ws.join(".meg")).unwrap();
        std::fs::write(
            ws.join(".meg/dap.json"),
            r#"{"custom-py": ["python3", "-m", "debugpy.adapter"]}"#,
        )
        .unwrap();

        let custom = resolve_adapter(&ws, "custom-py", Path::new("app.py")).unwrap();
        assert_eq!(custom.name, "custom-py");
        assert_eq!(custom.command, "python3");

        let auto_py = resolve_adapter(&ws, "auto", Path::new("app.py")).unwrap();
        assert_eq!(auto_py.name, "debugpy");

        let auto_go = resolve_adapter(&ws, "auto", Path::new("main.go")).unwrap();
        assert_eq!(auto_go.name, "dlv");

        let auto_rs = resolve_adapter(&ws, "auto", Path::new("bin")).unwrap();
        assert_eq!(auto_rs.name, "codelldb");

        let _ = std::fs::remove_dir_all(&ws);
    }
}
