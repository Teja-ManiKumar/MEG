//! bash tool — Prompt-1 Task 1.2 (F3 fix): explicit `timeout_seconds`
//! (default 60, max 600), detached process group, forced non-interactive
//! env (DEBIAN_FRONTEND/GIT_TERMINAL_PROMPT/GIT_EDITOR/PAGER/PYTHONUNBUFFERED),
//! full-tree kill on timeout, and the 8,000-char output cap (head 3,500 +
//! tail 3,500).

use anyhow::{bail, Result};
use serde_json::Value;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_OUTPUT: usize = 8_000;

fn max_output_bytes() -> usize {
    static CACHED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        std::env::var("MEG_BASH_MAX_OUTPUT")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&v| v >= 4_000)
            .unwrap_or(MAX_OUTPUT)
    })
}

fn output_half_bytes() -> usize {
    max_output_bytes() * 45 / 100
}

fn headless_env(cmd: &mut Command) {
    // Forced non-interactive environment — no apt prompts, no git editors,
    // no pagers, unbuffered python. These are the F3 killers.
    cmd.env("DEBIAN_FRONTEND", "noninteractive");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_EDITOR", "true");
    cmd.env("PAGER", "cat");
    cmd.env("PYTHONUNBUFFERED", "1");
    cmd.env("TERM", "dumb");
}

#[cfg(windows)]
fn spawn_detached(cmd: &mut Command) -> Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    // CREATE_NEW_PROCESS_GROUP (0x200) + CREATE_NO_WINDOW (0x08000000):
    // the child gets its own group so taskkill /T can take the whole tree.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    Ok(cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?)
}

#[cfg(unix)]
fn spawn_detached(cmd: &mut Command) -> Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    extern "C" {
        fn setsid() -> i32;
    }
    unsafe {
        cmd.pre_exec(|| {
            setsid();
            Ok(())
        });
    }
    Ok(cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?)
}

#[cfg(windows)]
pub(crate) fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(unix)]
pub(crate) fn kill_tree(pid: u32) {
    // Guard against pid 0 (caller's process group) and pid 1 (container init / kill(-1) broadcast).
    if pid <= 1 {
        return;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if let Ok(pgid) = i32::try_from(pid) {
        unsafe {
            let _ = kill(-pgid, 9);
        }
    }
}

struct PipeBuffer {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    total: usize,
}

impl PipeBuffer {
    fn format(&self) -> String {
        let mut out = String::from_utf8_lossy(&self.head).into_owned();
        let hidden = self.total.saturating_sub(self.head.len() + self.tail.len());
        if hidden > 0 {
            out.push_str(&format!("\n...[truncated {hidden} bytes]...\n"));
        }
        out.push_str(&String::from_utf8_lossy(
            &self.tail.iter().copied().collect::<Vec<_>>(),
        ));
        out
    }
}

struct PipeCapture {
    buf: std::sync::Arc<std::sync::Mutex<PipeBuffer>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl PipeCapture {
    fn spawn<R: Read + Send + 'static>(mut reader: R) -> Self {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(PipeBuffer {
            head: Vec::new(),
            tail: std::collections::VecDeque::new(),
            total: 0,
        }));
        let buf_bg = std::sync::Arc::clone(&buf);
        let (tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = buf_bg.lock() {
                    for &byte in &chunk[..n] {
                        guard.total += 1;
                        if guard.head.len() < output_half_bytes() {
                            guard.head.push(byte);
                        } else {
                            guard.tail.push_back(byte);
                            if guard.tail.len() > output_half_bytes() {
                                guard.tail.pop_front();
                            }
                        }
                    }
                }
            }
            let _ = tx.send(());
        });
        Self { buf, done }
    }

    fn finish(self, grace: Duration) -> String {
        let _ = self.done.recv_timeout(grace);
        self.buf
            .lock()
            .map(|guard| guard.format())
            .unwrap_or_default()
    }
}

#[cfg(windows)]
struct ProcessJob(windows_sys::Win32::Foundation::HANDLE);
#[cfg(windows)]
impl ProcessJob {
    fn create(mode: crate::sandbox::SandboxMode) -> Result<Self> {
        use windows_sys::Win32::System::JobObjects::*;
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let job = Self(handle);
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            let mut flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
            let job_cfg = crate::sandbox::windows_job_limits(mode);
            if let Some(cfg) = job_cfg {
                flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_JOB_MEMORY;
                limits.BasicLimitInformation.ActiveProcessLimit = cfg.max_active_processes;
                limits.JobMemoryLimit = cfg.max_job_memory_bytes;
            }
            limits.BasicLimitInformation.LimitFlags = flags;
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                std::mem::size_of_val(&limits) as u32,
            ) == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            if let Some(cfg) = job_cfg {
                if cfg.apply_ui_limits {
                    crate::sandbox::apply_windows_job_ui_restrictions(handle)?;
                }
            }
            Ok(job)
        }
    }

    fn attach(child: &std::process::Child, mode: crate::sandbox::SandboxMode) -> Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        let job = Self::create(mode)?;
        unsafe {
            if AssignProcessToJobObject(job.0, child.as_raw_handle() as _) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(job)
    }
}
#[cfg(windows)]
impl Drop for ProcessJob {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}


pub(crate) fn build_sandboxed_command(
    workspace: &Path,
    cmd_line: &str,
    use_powershell: bool,
    policy: &crate::sandbox::PermissionPolicy,
) -> Result<Command> {
    if cfg!(windows) {
        if !use_powershell && uses_posix_heredoc(cmd_line) {
            if let Some(git_bash) = find_git_bash() {
                let normalized = normalize_windows_cd_for_git_bash(cmd_line);
                let mut c = Command::new(git_bash);
                c.arg("-c").arg(&normalized).current_dir(workspace);
                return Ok(c);
            }
        }
        let effective_ps =
            use_powershell || cmd_line.contains('\n') || cmd_line.contains('\r');
        if effective_ps {
            let translated = translate_posix_for_powershell51(cmd_line);
            let encoded = encode_powershell_command(&translated);
            let mut c = Command::new("powershell.exe");
            c.args([
                "-NoProfile",
                "-NonInteractive",
                "-OutputFormat",
                "Text",
                "-EncodedCommand",
                &encoded,
            ])
            .current_dir(workspace);
            return Ok(c);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut c = Command::new("cmd");
            c.arg("/S")
                .arg("/C")
                .raw_arg(format!("\"{cmd_line}\""))
                .current_dir(workspace);
            return Ok(c);
        }
        #[cfg(not(windows))]
        {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(cmd_line).current_dir(workspace);
            return Ok(c);
        }
    }

    if let Some(wrapped) = crate::sandbox::maybe_wrap_unix_command(workspace, cmd_line, policy)? {
        return Ok(wrapped);
    }

    let mut c = Command::new("sh");
    c.arg("-c").arg(cmd_line).current_dir(workspace);
    Ok(c)
}
pub fn max_timeout_secs() -> u64 {
    std::env::var("MEG_BASH_MAX_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|n| n.clamp(60, 3600))
        .unwrap_or(1800)
}

pub fn run(workspace: &Path, args: &Value) -> Result<String> {
    run_cancellable(workspace, args, &std::sync::atomic::AtomicBool::new(false))
}

pub fn run_cancellable(
    workspace: &Path,
    args: &Value,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<String> {
    use std::sync::atomic::Ordering;
    if cancel.load(Ordering::SeqCst) {
        bail!("Run cancelled");
    }
    let cmd_line = args
        .get("command")
        .or_else(|| args.get("cmd"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing 'command'"))?;
    crate::security_guards::validate_compound_bash(cmd_line)?;
    let policy = crate::sandbox::PermissionPolicy::load(workspace);
    policy.enforce_command(cmd_line)?;
    let allowed_repo = std::env::var("MEG_ALLOWED_GH_REPO").ok();
    if let Err(msg) =
        crate::deliverable_guard::check_gh_privacy_and_publish(cmd_line, allowed_repo.as_deref())
    {
        bail!("{msg}");
    }
    let timeout_secs = args
        .get("timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(60)
        .clamp(1, max_timeout_secs());
    let explicit_ps = args.get("shell").and_then(Value::as_str) == Some("powershell");
    let use_ps = explicit_ps
        || (cfg!(windows) && cmd_line.trim_start().starts_with("export "));
    #[cfg(windows)]
    if policy.sandbox == crate::sandbox::SandboxMode::Strict {
        let job = ProcessJob::create(policy.sandbox)?;
        let strict_ps = use_ps || cmd_line.contains('\n') || cmd_line.contains('\r');
        let effective_cmd = if strict_ps {
            translate_posix_for_powershell51(cmd_line)
        } else {
            cmd_line.to_string()
        };
        let res = crate::sandbox::run_windows_strict_process(
            workspace,
            &effective_cmd,
            strict_ps,
            &policy,
            timeout_secs,
            cancel,
            job.0,
        )?;
        drop(job);
        let clean_stderr = strip_clixml_stderr(&res.stderr);
        let mut body = if clean_stderr.is_empty() {
            res.stdout
        } else {
            format!("{}\n[stderr]\n{}", res.stdout, clean_stderr)
        };
        let max_out = max_output_bytes();
        if body.len() > max_out {
            let half = max_out * 45 / 100;
            let start = body.floor_char_boundary(half);
            let end = body.ceil_char_boundary(body.len().saturating_sub(half));
            body = format!(
                "{}\n...[truncated {} bytes]...\n{}",
                &body[..start],
                end.saturating_sub(start),
                &body[end..]
            );
        }
        body = crate::security_guards::scrub_sal_observation(&body);
        if let Some(reason) = res.interrupted {
            if body.trim().is_empty() {
                bail!("{reason}");
            }
            bail!("{reason}\n{body}");
        }
        let formatted = format!("[exit {}]\n{body}", res.exit_code);
        if res.exit_code != 0 {
            bail!("{formatted}");
        }
        return Ok(formatted);
    }
    let mut cmd = build_sandboxed_command(workspace, cmd_line, use_ps, &policy)?;
    cmd.env("PYTHONDONTWRITEBYTECODE", "1");
    headless_env(&mut cmd);
    crate::sandbox::scrub_command_env(&mut cmd, &policy);
    crate::sandbox::apply_network_policy_env(&mut cmd, &policy);
    let mut child = spawn_detached(&mut cmd)?;
    let pid = child.id();
    #[cfg(windows)]
    let job = match ProcessJob::attach(&child, policy.sandbox) {
        Ok(job) => Some(job),
        Err(error) => {
            if child.try_wait()?.is_none() {
                kill_tree(pid);
                let _ = child.wait();
                return Err(error);
            }
            None
        }
    };
    // Drain pipes while the process is running; waiting first deadlocks when
    // output fills a Windows pipe buffer. Readers retain bounded head/tail data.
    let stdout = child.stdout.take().map(PipeCapture::spawn);
    let stderr = child.stderr.take().map(PipeCapture::spawn);
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut interrupted = None;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
            interrupted = Some(if cancel.load(Ordering::SeqCst) {
                "Run cancelled".to_string()
            } else {
                format!("command timed out after {timeout_secs}s")
            });
            kill_tree(pid);
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    #[cfg(windows)]
    drop(job); // Also closes any surviving descendant's inherited pipe handles.
    let drain_grace = if interrupted.is_some() {
        Duration::from_secs(2)
    } else {
        Duration::from_millis(500)
    };
    let stdout = stdout.map(|c| c.finish(drain_grace)).unwrap_or_default();
    let stderr_raw = stderr.map(|c| c.finish(drain_grace)).unwrap_or_default();
    let stderr = strip_clixml_stderr(&stderr_raw);
    let mut body = if stderr.is_empty() {
        stdout
    } else {
        format!("{stdout}\n[stderr]\n{stderr}")
    };
    let max_out = max_output_bytes();
    if body.len() > max_out {
        let half = max_out * 45 / 100;
        let start = body.floor_char_boundary(half);
        let end = body.ceil_char_boundary(body.len().saturating_sub(half));
        body = format!(
            "{}\n...[truncated {} bytes]...\n{}",
            &body[..start],
            end - start,
            &body[end..]
        );
    }
    body = crate::security_guards::scrub_sal_observation(&body);
    if let Some(reason) = interrupted {
        bail!("{reason}; process tree killed.\n{body}");
    }
    if !status.success() {
        bail!("exit code: {}\n{body}", status.code().unwrap_or(-1));
    }
    if body.trim().is_empty() {
        Ok("exit code: 0 (completed cleanly with no output)".to_string())
    } else {
        Ok(format!("exit code: 0\n{body}"))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn tempdir() -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("meg-bash-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn simple_command_captures_output() {
        let ws = tempdir();
        let script = "echo hello-meg";
        let out = run(&ws, &json!({"command": script, "timeout_seconds": 10})).unwrap();
        assert!(out.contains("hello-meg"), "{out}");
        assert!(out.contains("exit code: 0"));
    }

    #[test]
    fn multiline_command_executes_all_lines_and_propagates_exit_code() {
        let ws = tempdir();
        let out = run(
            &ws,
            &json!({"command": "cd .\necho SECOND_LINE_RAN", "timeout_seconds": 15}),
        )
        .unwrap();
        assert!(out.contains("SECOND_LINE_RAN"), "second line dropped: {out}");
        assert!(!out.contains("#< CLIXML"), "unexpected CLIXML noise: {out}");

        let err = run(
            &ws,
            &json!({"command": "echo LINE1\nexit 1", "timeout_seconds": 15}),
        );
        assert!(err.is_err(), "expected non-zero exit from line 2, got: {err:?}");
    }

    #[test]
    fn encode_powershell_command_produces_valid_base64() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"abc"), "YWJj");
        let enc = encode_powershell_command("echo hi");
        assert!(!enc.is_empty());
        assert_eq!(enc.len() % 4, 0);
        assert!(enc.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='));
    }

    #[test]
    fn strip_clixml_extracts_plain_errors_and_drops_progress_noise() {
        let progress_only = "#< CLIXML\n<Objs Version=\"1.1.0.1\"><Obj S=\"progress\"><AV>Preparing</AV></Obj></Objs>";
        assert_eq!(strip_clixml_stderr(progress_only), "");

        let with_err = "#< CLIXML\n<Objs><S S=\"Error\">Bad &lt;op&gt;_x000D__x000A_</S><S S=\"Error\">Line 2</S></Objs>";
        assert_eq!(strip_clixml_stderr(with_err), "Bad <op>\nLine 2");

        assert_eq!(strip_clixml_stderr("plain stderr"), "plain stderr");
    }

    #[test]
    fn normalize_windows_cd_preserves_heredoc_body() {
        let cmd = "cd C:\\Users\\dev\\ws\npython - << 'EOF'\nprint(r'C:\\keep\\me')\nEOF";
        let norm = normalize_windows_cd_for_git_bash(cmd);
        assert!(norm.starts_with("cd \"C:/Users/dev/ws\"\n"), "{norm}");
        assert!(norm.contains("print(r'C:\\keep\\me')"), "{norm}");
    }

    #[test]
    fn heredoc_command_runs_without_clixml_noise() {
        let ws = tempdir();
        let cmd = "cd .\ncat << 'EOF'\nHEREDOC_LINE_OK\nEOF";
        let out = run(&ws, &json!({"command": cmd, "timeout_seconds": 15})).unwrap();
        assert!(out.contains("HEREDOC_LINE_OK"), "heredoc failed: {out}");
        assert!(!out.contains("#< CLIXML"), "CLIXML leaked: {out}");
    }

    #[test]
    fn powershell51_translator_handles_multiline_quoted_and_chains() {
        let cmd = "cd C:\\ws && python -c \"\nprint('a && b')\n\"\necho DONE";
        let ps = translate_posix_for_powershell51(cmd);
        assert!(
            ps.contains("cd C:\\ws; if ($?) { python -c \"\nprint('a && b')\n\" }\necho DONE"),
            "unexpected translation: {ps}"
        );

        let quoted_only = "python -c \"print('x && y')\"";
        let ps_quoted = translate_posix_for_powershell51(quoted_only);
        assert!(!ps_quoted.contains("if ($?)"), "split inside quotes: {ps_quoted}");
    }

    #[cfg(windows)]
    #[test]
    fn multiline_and_chain_with_quoted_newlines_executes_cleanly() {
        let ws = tempdir();
        let cmd = "cd . && Write-Output \"FIRST_LINE\nSECOND_LINE\"";
        let out = run(&ws, &json!({"command": cmd, "timeout_seconds": 15})).unwrap();
        assert!(out.contains("FIRST_LINE"), "missing first line: {out}");
        assert!(out.contains("SECOND_LINE"), "missing second line: {out}");
        assert!(!out.contains("Missing closing"), "brace error: {out}");
    }

    #[test]
    fn timeout_kills_and_reports() {
        let ws = tempdir();
        let script = if cfg!(windows) {
            "ping -n 30 127.0.0.1"
        } else {
            "sleep 30"
        };
        let started = std::time::Instant::now();
        let err = run(&ws, &json!({"command": script, "timeout_seconds": 2}));
        assert!(err.is_err(), "expected timeout error");
        assert!(
            started.elapsed().as_secs() < 10,
            "kill must be prompt, not 30s"
        );
        assert!(err.unwrap_err().to_string().contains("timed out"));
    }

    #[test]
    fn output_capped_at_8000() {
        let ws = tempdir();
        let script = if cfg!(windows) {
            "for /L %i in (1,1,2000) do @echo line %i abcdefghijklmnop"
        } else {
            "seq 1 2000 | awk '{printf \"line %d abcdefghijklmnop\\n\", $1}'"
        };
        let out = run(&ws, &json!({"command": script, "timeout_seconds": 60})).unwrap();
        assert!(out.len() <= 8_500, "output was {} chars", out.len());
        assert!(out.contains("truncated"));
    }

    #[test]
    fn explicit_cancellation_kills_owned_shell_promptly() {
        let ws = tempdir();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let started = Instant::now();
        let worker = std::thread::spawn(move || {
            run_cancellable(
                &ws,
                &json!({"command":if cfg!(windows){"ping -n 30 127.0.0.1"}else{"sleep 30"},"timeout_seconds":30}),
                &worker_cancel,
            )
        });
        std::thread::sleep(Duration::from_millis(150));
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(worker
            .join()
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("cancelled"));
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}

/// Translate common POSIX idioms (`export K=V`, `rm -rf`, `&&`) into Windows
/// PowerShell 5.1-safe syntax with explicit UTF-8 output encoding.
fn split_top_level_statements(input: &str) -> Vec<String> {
    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < chars.len() {
        let (idx, ch) = chars[i];
        if in_double && (ch == '\\' || ch == '`') && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\n' if !in_single && !in_double => {
                out.push(input[start..idx].trim_end_matches('\r').to_string());
                start = idx + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start <= input.len() {
        out.push(input[start..].trim_end_matches('\r').to_string());
    }
    out
}

fn split_top_level_and(stmt: &str) -> Option<Vec<String>> {
    let chars: Vec<(usize, char)> = stmt.char_indices().collect();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < chars.len() {
        let (idx, ch) = chars[i];
        if in_double && (ch == '\\' || ch == '`') && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ' ' if !in_single && !in_double && stmt[idx..].starts_with(" && ") => {
                parts.push(stmt[start..idx].to_string());
                start = idx + 4;
                i += 4;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    if in_single || in_double {
        return None;
    }
    parts.push(stmt[start..].to_string());
    Some(parts)
}

fn translate_ps_segment(raw: &str) -> String {
    let mut seg = raw.to_string();
    let trimmed = seg.trim_start();
    if let Some(rest) = trimmed.strip_prefix("export ") {
        if let Some((k, v)) = rest.split_once('=') {
            let indent = &seg[..seg.len() - trimmed.len()];
            seg = format!("{indent}$env:{} = {}", k.trim(), v.trim());
        }
    }
    let trimmed = seg.trim_start();
    if let Some(rest) = trimmed.strip_prefix("rm -rf ") {
        let indent = &seg[..seg.len() - trimmed.len()];
        seg = format!("{indent}Remove-Item -Recurse -Force {rest}");
    }
    seg
}

pub fn translate_posix_for_powershell51(command: &str) -> String {
    let translated_stmts: Vec<String> = split_top_level_statements(command.trim())
        .into_iter()
        .map(|stmt| match split_top_level_and(&stmt) {
            Some(parts) if parts.len() > 1 => {
                let mut iter = parts.into_iter().map(|p| translate_ps_segment(&p));
                let mut chained = iter.next().unwrap_or_default();
                for p in iter {
                    chained.push_str(&format!("; if ($?) {{ {p} }}"));
                }
                chained
            }
            _ => translate_ps_segment(&stmt),
        })
        .collect();
    let out = translated_stmts.join("\n");
    format!("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; {out}")
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Wrap a PowerShell script with UTF-8 output, suppressed CLIXML progress noise,
/// and strict exit-code propagation, encoded as UTF-16LE Base64 for `-EncodedCommand`.
pub(crate) fn encode_powershell_command(script: &str) -> String {
    let mut wrapped = String::from("$ProgressPreference = 'SilentlyContinue'\n");
    if !script.contains("[Console]::OutputEncoding") {
        wrapped.push_str("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n");
    }
    wrapped.push_str(script);
    wrapped.push_str(
        "\nif ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) { exit $LASTEXITCODE }\nif (-not $?) { exit 1 }\n",
    );
    let utf16_bytes: Vec<u8> = wrapped
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    base64_encode(&utf16_bytes)
}

fn uses_posix_heredoc(cmd: &str) -> bool {
    (cmd.contains('\n') || cmd.contains('\r')) && cmd.contains("<<")
}

fn find_git_bash() -> Option<std::path::PathBuf> {
    for cand in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
    ] {
        let p = std::path::PathBuf::from(cand);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn normalize_win_path_token(tok: &str) -> String {
    let unquoted = tok.trim_matches('"').trim_matches('\'');
    let bytes = unquoted.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let fwd = unquoted.replace('\\', "/");
        format!("\"{fwd}\"")
    } else {
        tok.to_string()
    }
}

/// Convert `cd C:\path\to\dir` lines outside heredoc bodies to quoted forward-slash
/// paths so Git Bash preserves drive paths without altering heredoc contents.
fn normalize_windows_cd_for_git_bash(cmd: &str) -> String {
    let mut in_heredoc_end: Option<String> = None;
    let mut out = Vec::new();
    for raw_line in cmd.lines() {
        if let Some(ref end_tok) = in_heredoc_end {
            out.push(raw_line.to_string());
            if raw_line.trim() == end_tok {
                in_heredoc_end = None;
            }
            continue;
        }
        if let Some(idx) = raw_line.find("<<") {
            let after = raw_line[idx + 2..].trim_start_matches('-').trim_start();
            let tok = after
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c| c == '\'' || c == '"')
                .to_string();
            if !tok.is_empty() {
                in_heredoc_end = Some(tok);
            }
        }
        let trimmed = raw_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("cd ") {
            let indent = &raw_line[..raw_line.len() - trimmed.len()];
            if let Some((path_part, tail)) = rest.split_once(" && ") {
                let norm = normalize_win_path_token(path_part.trim());
                out.push(format!("{indent}cd {norm} && {tail}"));
            } else if let Some((path_part, tail)) = rest.split_once(';') {
                let norm = normalize_win_path_token(path_part.trim());
                out.push(format!("{indent}cd {norm};{tail}"));
            } else {
                let norm = normalize_win_path_token(rest.trim());
                out.push(format!("{indent}cd {norm}"));
            }
        } else {
            out.push(raw_line.to_string());
        }
    }
    out.join("\n")
}

/// Decode PowerShell 5.1 `#< CLIXML` stderr envelopes into plain text, suppressing
/// progress-only XML noise.
pub(crate) fn strip_clixml_stderr(stderr: &str) -> String {
    let trimmed = stderr.trim_start();
    if !trimmed.starts_with("#< CLIXML") {
        return stderr.to_string();
    }
    let mut errors = Vec::new();
    let mut rest = trimmed;
    while let Some(start) = rest.find("<S S=\"Error\">") {
        let after = &rest[start + "<S S=\"Error\">".len()..];
        let Some(end) = after.find("</S>") else {
            break;
        };
        let chunk = after[..end]
            .replace("_x000D__x000A_", "\n")
            .replace("_x000A_", "\n")
            .replace("_x000D_", "")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&");
        errors.push(chunk);
        rest = &after[end + "</S>".len()..];
    }
    if errors.is_empty() {
        String::new()
    } else {
        errors.join("").trim().to_string()
    }
}

/// Cap `make -j` parallelism to `max(1, RAM_GB / 2)` so builds never OOM.
pub fn cap_make_jobs(ram_gb: u64) -> u64 {
    (ram_gb / 2).max(1)
}

/// Build cross-OS sandbox argv (`bubblewrap --unshare-all --unshare-net` on Linux,
/// `sandbox-exec` Seatbelt on macOS).
pub fn sandbox_command_preview(os: &str, workspace: &Path, inner_cmd: &str) -> Vec<String> {
    let ws = workspace.to_string_lossy().to_string();
    match os {
        "linux" => vec![
            "bwrap".into(),
            "--unshare-all".into(),
            "--unshare-net".into(),
            "--bind".into(),
            ws.clone(),
            ws,
            "--".into(),
            "sh".into(),
            "-lc".into(),
            inner_cmd.into(),
        ],
        "macos" => vec![
            "sandbox-exec".into(),
            "-p".into(),
            format!("(version 1)(deny default)(allow file-read* file-write* (subpath \"{ws}\"))"),
            "sh".into(),
            "-lc".into(),
            inner_cmd.into(),
        ],
        _ => vec!["powershell".into(), "-NoProfile".into(), "-Command".into(), translate_posix_for_powershell51(inner_cmd)],
    }
}

/// Wrap a background daemon command with detached stdio FDs so pipes never hang.
pub fn detach_daemon_command(cmd: &str, log_path: &str) -> String {
    format!("{cmd} </dev/null >{log_path} 2>&1 &")
}

#[cfg(test)]
mod p1_08_tests {
    use super::*;

    #[test]
    fn powershell51_translator_and_ram_cap_and_sandbox_preview() {
        let ps = translate_posix_for_powershell51("export FOO=bar && rm -rf tmp_dir");
        assert!(ps.contains("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8"));
        assert!(ps.contains("$env:FOO = bar"));
        assert!(ps.contains("Remove-Item -Recurse -Force tmp_dir"));
        assert!(ps.contains("if ($?)"));

        assert_eq!(cap_make_jobs(1), 1);
        assert_eq!(cap_make_jobs(8), 4);
        assert_eq!(cap_make_jobs(32), 16);

        let linux = sandbox_command_preview("linux", Path::new("/ws"), "echo hi");
        assert!(linux.contains(&"--unshare-all".to_string()));
        assert!(linux.contains(&"--unshare-net".to_string()));
        let mac = sandbox_command_preview("macos", Path::new("/ws"), "echo hi");
        assert_eq!(mac[0], "sandbox-exec");

        let detached = detach_daemon_command("python server.py", "/tmp/daemon.log");
        assert!(detached.contains("</dev/null >/tmp/daemon.log 2>&1 &"));
    }

    #[test]
    fn live_bash_strips_secret_env_and_enforces_permissions() {
        let ws = std::env::temp_dir().join(format!("meg-bash-sandbox-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join(".meg")).unwrap();
        std::fs::write(
            ws.join(".meg").join("permissions.json"),
            r#"{
                "deny": ["*forbidden_op*"],
                "ask": ["*needs_approval*"],
                "env_allow": ["MEG_TEST_ALLOW_SECRET_KEY"]
            }"#,
        )
        .unwrap();

        std::env::set_var("MEG_TEST_STRIP_SECRET_KEY", "SHOULD_NOT_LEAK_777");
        std::env::set_var("MEG_TEST_ALLOW_SECRET_KEY", "ALLOWED_VAL_888");

        let probe_cmd = if cfg!(windows) {
            "if defined MEG_TEST_STRIP_SECRET_KEY (echo STRIP=LEAKED) else (echo STRIP=CLEAN) && if defined MEG_TEST_ALLOW_SECRET_KEY (echo ALLOW=PRESENT) else (echo ALLOW=MISSING)"
        } else {
            "[ -n \"$MEG_TEST_STRIP_SECRET_KEY\" ] && echo STRIP=LEAKED || echo STRIP=CLEAN; [ -n \"$MEG_TEST_ALLOW_SECRET_KEY\" ] && echo ALLOW=PRESENT || echo ALLOW=MISSING"
        };

        let out = run(&ws, &serde_json::json!({ "command": probe_cmd })).unwrap();
        std::env::remove_var("MEG_TEST_STRIP_SECRET_KEY");
        std::env::remove_var("MEG_TEST_ALLOW_SECRET_KEY");

        assert!(out.contains("STRIP=CLEAN"), "secret env var leaked into child shell: {out}");
        assert!(out.contains("ALLOW=PRESENT"), "env_allow var was unexpectedly stripped: {out}");

        let denied = run(&ws, &serde_json::json!({ "command": "echo forbidden_op" }))
            .expect_err("deny rule must block command");
        assert!(denied.to_string().contains("PERMISSION_DENIED"), "{denied}");

        let asked = run(&ws, &serde_json::json!({ "command": "echo needs_approval" }))
            .expect_err("ask rule must fail closed without MEG_APPROVE_ASK=1");
        assert!(asked.to_string().contains("PERMISSION_ASK_REQUIRED"), "{asked}");

        #[cfg(windows)]
        crate::sandbox::delete_windows_appcontainer_profile(&ws);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn live_bash_strict_sandbox_enforces_job_limits_and_network_sinkhole() {
        let ws = std::env::temp_dir().join(format!("meg-bash-strict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join(".meg")).unwrap();
        std::fs::write(
            ws.join(".meg").join("permissions.json"),
            r#"{"sandbox": "strict", "network": false}"#,
        )
        .unwrap();

        let cmd = if cfg!(windows) {
            "echo PROXY=%HTTP_PROXY%"
        } else {
            "echo PROXY=$HTTP_PROXY"
        };
        let out = run(&ws, &serde_json::json!({"command": cmd})).unwrap();
        assert!(
            out.contains("PROXY=http://127.0.0.1:9"),
            "expected network-off sinkhole proxy under strict sandbox, got: {out}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }
}
