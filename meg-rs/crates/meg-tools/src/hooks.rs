//! Mechanical user-configurable lifecycle hooks (`PreToolUse`, `PostToolUse`, `Stop`).
//!
//! Loaded from `~/.meg/hooks.json` (user) and `<workspace>/.meg/hooks.json` (project).
//! Set `MEG_DISABLE_HOOKS=1` to bypass all hooks (e.g. untrusted repos or CI).
//!
//! Exit-code contract:
//! - `0`: Allow. If stdout is JSON with `permissionDecision == "deny"` or `decision == "block"`,
//!   blocks with its `reason` / `permissionDecisionReason`. Optional `additionalContext` is surfaced.
//! - `2`: Hard mechanical block / corrective feedback using stderr (or stdout fallback).
//! - Any other non-zero exit / timeout / spawn error: non-blocking warning (never deadlocks the agent).

use regex::Regex;
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_SECS: u64 = 15;
const MAX_TIMEOUT_SECS: u64 = 120;
const DEFAULT_MAX_STOP_BLOCKS: usize = 3;
const HARD_MAX_STOP_BLOCKS: usize = 8;
const MAX_STDIN_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_HOOK_CAPTURE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct HookEntry {
    /// Optional regex matching tool name (`PreToolUse` / `PostToolUse`). Omitted or empty matches all.
    pub matcher: Option<String>,
    /// Executable name (when `args` is non-empty) or shell command line (when `args` is empty).
    pub command: String,
    /// Optional argv list for direct shell-free execution (recommended on Windows).
    pub args: Vec<String>,
    /// Per-hook timeout in seconds (default 15, clamped 1..=120).
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct HooksFileConfig {
    pub pre_tool_use: Vec<HookEntry>,
    pub post_tool_use: Vec<HookEntry>,
    pub stop: Vec<HookEntry>,
    pub max_stop_blocks: Option<usize>,
}

fn parse_hook_entries(val: Option<&Value>) -> Vec<HookEntry> {
    let Some(items) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(command) = item.get("command").and_then(|v| v.as_str()) else {
            continue;
        };
        let matcher = item
            .get("matcher")
            .and_then(|v| v.as_str())
            .map(String::from);
        let args = item
            .get("args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let timeout_seconds = item.get("timeout_seconds").and_then(|v| v.as_u64());
        out.push(HookEntry {
            matcher,
            command: command.to_string(),
            args,
            timeout_seconds,
        });
    }
    out
}

fn parse_hooks_config(raw: &str) -> Option<HooksFileConfig> {
    let val: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    if !val.is_object() {
        return None;
    }
    Some(HooksFileConfig {
        pre_tool_use: parse_hook_entries(val.get("PreToolUse")),
        post_tool_use: parse_hook_entries(val.get("PostToolUse")),
        stop: parse_hook_entries(val.get("Stop")),
        max_stop_blocks: val
            .get("max_stop_blocks")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
    })
}

#[derive(Debug, Clone, Default)]
pub struct HookRegistry {
    pub pre_tool_use: Vec<HookEntry>,
    pub post_tool_use: Vec<HookEntry>,
    pub stop: Vec<HookEntry>,
    max_stop_blocks: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    Allow { additional_context: Option<String> },
    Block { reason: String },
}

#[derive(Debug, Clone)]
struct ExecCapture {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    cancelled: bool,
}

impl HookRegistry {
    /// Load and merge `~/.meg/hooks.json` and `<workspace>/.meg/hooks.json`.
    pub fn load(workspace: &Path) -> Self {
        let disabled = std::env::var("MEG_DISABLE_HOOKS")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
            .unwrap_or(false);
        Self::load_with_disabled(workspace, disabled)
    }

    pub fn load_with_disabled(workspace: &Path, disabled: bool) -> Self {
        if disabled {
            return Self::default();
        }
        let mut paths = Vec::new();
        if let Some(home) = user_home_dir() {
            paths.push(home.join(".meg").join("hooks.json"));
        }
        paths.push(workspace.join(".meg").join("hooks.json"));
        Self::load_from_paths(&paths)
    }

    pub fn load_from_paths(paths: &[PathBuf]) -> Self {
        let mut reg = Self {
            pre_tool_use: Vec::new(),
            post_tool_use: Vec::new(),
            stop: Vec::new(),
            max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
        };
        for p in paths {
            let Ok(raw) = std::fs::read_to_string(p) else {
                continue;
            };
            let Some(cfg) = parse_hooks_config(&raw) else {
                eprintln!("[meg] warning: invalid hooks JSON in {}", p.display());
                continue;
            };
            reg.pre_tool_use.extend(cfg.pre_tool_use);
            reg.post_tool_use.extend(cfg.post_tool_use);
            reg.stop.extend(cfg.stop);
            if let Some(cap) = cfg.max_stop_blocks {
                reg.max_stop_blocks = cap.clamp(1, HARD_MAX_STOP_BLOCKS);
            }
        }
        reg
    }

    pub fn max_stop_blocks(&self) -> usize {
        self.max_stop_blocks.clamp(1, HARD_MAX_STOP_BLOCKS)
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        (self.pre_tool_use.len(), self.post_tool_use.len(), self.stop.len())
    }

    pub fn is_empty(&self) -> bool {
        self.pre_tool_use.is_empty() && self.post_tool_use.is_empty() && self.stop.is_empty()
    }

    /// Execute matching `PreToolUse` hooks. First blocking hook aborts execution.
    pub fn run_pre_tool_use(
        &self,
        workspace: &Path,
        tool_name: &str,
        tool_input: &Value,
        cancel: &AtomicBool,
    ) -> HookOutcome {
        if self.pre_tool_use.is_empty() {
            return HookOutcome::Allow {
                additional_context: None,
            };
        }
        let payload = serde_json::json!({
            "hook_event_name": "PreToolUse",
            "workspace": workspace.display().to_string(),
            "tool_name": tool_name,
            "tool_input": tool_input,
        });
        let mut notes = Vec::new();
        for entry in &self.pre_tool_use {
            if !matcher_matches(entry.matcher.as_deref(), tool_name) {
                continue;
            }
            match run_single_hook(entry, workspace, &payload, cancel) {
                HookOutcome::Block { reason } => {
                    return HookOutcome::Block {
                        reason: format!("[PRE_TOOL_HOOK BLOCKED] {reason}"),
                    };
                }
                HookOutcome::Allow {
                    additional_context: Some(ctx),
                } => notes.push(ctx),
                HookOutcome::Allow {
                    additional_context: None,
                } => {}
            }
        }
        HookOutcome::Allow {
            additional_context: if notes.is_empty() {
                None
            } else {
                Some(notes.join("\n"))
            },
        }
    }

    /// Execute matching `PostToolUse` hooks. Returns optional corrective feedback/context to append.
    pub fn run_post_tool_use(
        &self,
        workspace: &Path,
        tool_name: &str,
        tool_input: &Value,
        tool_ok: bool,
        tool_output: &str,
        cancel: &AtomicBool,
    ) -> Option<String> {
        if self.post_tool_use.is_empty() {
            return None;
        }
        let clipped = clip_utf8(tool_output, MAX_STDIN_OUTPUT_BYTES);
        let payload = serde_json::json!({
            "hook_event_name": "PostToolUse",
            "workspace": workspace.display().to_string(),
            "tool_name": tool_name,
            "tool_input": tool_input,
            "tool_ok": tool_ok,
            "tool_output": clipped,
        });
        let mut feedback = Vec::new();
        for entry in &self.post_tool_use {
            if !matcher_matches(entry.matcher.as_deref(), tool_name) {
                continue;
            }
            match run_single_hook(entry, workspace, &payload, cancel) {
                HookOutcome::Block { reason } => {
                    feedback.push(format!("[POST_TOOL_HOOK FEEDBACK (exit 2)]\n{reason}"));
                }
                HookOutcome::Allow {
                    additional_context: Some(ctx),
                } => {
                    feedback.push(format!("[POST_TOOL_HOOK NOTE]\n{ctx}"));
                }
                HookOutcome::Allow {
                    additional_context: None,
                } => {}
            }
        }
        if feedback.is_empty() {
            None
        } else {
            Some(feedback.join("\n\n"))
        }
    }

    /// Execute `Stop` hooks before accepting completion.
    /// Passes `stop_hook_active: consecutive_blocks > 0` so hooks can avoid infinite loops,
    /// and enforces `self.max_stop_blocks()` as a hard outer bound.
    pub fn run_stop(
        &self,
        workspace: &Path,
        answer: &str,
        edited_files: &[String],
        consecutive_blocks: usize,
        cancel: &AtomicBool,
    ) -> Option<String> {
        if self.stop.is_empty() || consecutive_blocks >= self.max_stop_blocks() {
            return None;
        }
        let payload = serde_json::json!({
            "hook_event_name": "Stop",
            "workspace": workspace.display().to_string(),
            "stop_hook_active": consecutive_blocks > 0,
            "consecutive_blocks": consecutive_blocks,
            "max_stop_blocks": self.max_stop_blocks(),
            "answer": clip_utf8(answer, MAX_STDIN_OUTPUT_BYTES),
            "edited_files": edited_files,
        });
        for entry in &self.stop {
            if let HookOutcome::Block { reason } = run_single_hook(entry, workspace, &payload, cancel) {
                return Some(format!(
                    "[STOP_HOOK BLOCKED] {reason}\nFix the reported issue(s) before declaring completion."
                ));
            }
        }
        None
    }
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

fn matcher_matches(pattern: Option<&str>, tool_name: &str) -> bool {
    let Some(pat) = pattern.map(str::trim).filter(|s| !s.is_empty() && *s != "*") else {
        return true;
    };
    if pat == tool_name {
        return true;
    }
    Regex::new(pat)
        .map(|re| re.is_match(tool_name))
        .unwrap_or(false)
}

fn clip_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn run_single_hook(
    entry: &HookEntry,
    workspace: &Path,
    payload: &Value,
    cancel: &AtomicBool,
) -> HookOutcome {
    if cancel.load(Ordering::Relaxed) || entry.command.trim().is_empty() {
        return HookOutcome::Allow {
            additional_context: None,
        };
    }
    let timeout = Duration::from_secs(
        entry
            .timeout_seconds
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS),
    );
    let capture = match execute_hook_process(entry, workspace, payload, timeout, cancel) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[meg] warning: hook '{}' failed to launch: {err}", entry.command);
            return HookOutcome::Allow {
                additional_context: None,
            };
        }
    };
    if capture.cancelled || capture.timed_out {
        if capture.timed_out {
            eprintln!(
                "[meg] warning: hook '{}' timed out after {}s (non-blocking)",
                entry.command,
                timeout.as_secs()
            );
        }
        return HookOutcome::Allow {
            additional_context: None,
        };
    }
    match capture.exit_code {
        Some(2) => {
            let detail = if !capture.stderr.trim().is_empty() {
                capture.stderr.trim().to_string()
            } else if !capture.stdout.trim().is_empty() {
                capture.stdout.trim().to_string()
            } else {
                format!("hook '{}' exited with status 2", entry.command)
            };
            HookOutcome::Block { reason: detail }
        }
        Some(0) => parse_allow_or_json_decision(&capture.stdout),
        other => {
            let detail = capture.stderr.trim();
            if !detail.is_empty() {
                eprintln!(
                    "[meg] warning: hook '{}' exited with {:?} (non-blocking): {}",
                    entry.command, other, detail
                );
            }
            HookOutcome::Allow {
                additional_context: None,
            }
        }
    }
}

fn parse_allow_or_json_decision(stdout: &str) -> HookOutcome {
    let trimmed = stdout.trim();
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return HookOutcome::Allow {
            additional_context: None,
        };
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return HookOutcome::Allow {
            additional_context: None,
        };
    };
    let decision = val
        .get("decision")
        .and_then(|v| v.as_str())
        .or_else(|| {
            val.get("hookSpecificOutput")
                .and_then(|o| o.get("permissionDecision"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| val.get("permissionDecision").and_then(|v| v.as_str()))
        .unwrap_or("");
    if matches!(decision.to_ascii_lowercase().as_str(), "deny" | "block") {
        let reason = val
            .get("reason")
            .and_then(|v| v.as_str())
            .or_else(|| {
                val.get("hookSpecificOutput")
                    .and_then(|o| o.get("permissionDecisionReason"))
                    .and_then(|v| v.as_str())
            })
            .or_else(|| val.get("permissionDecisionReason").and_then(|v| v.as_str()))
            .unwrap_or("Blocked by hook JSON decision")
            .to_string();
        return HookOutcome::Block { reason };
    }
    let ctx = val
        .get("additionalContext")
        .and_then(|v| v.as_str())
        .or_else(|| {
            val.get("hookSpecificOutput")
                .and_then(|o| o.get("additionalContext"))
                .and_then(|v| v.as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    HookOutcome::Allow {
        additional_context: ctx,
    }
}

fn execute_hook_process(
    entry: &HookEntry,
    workspace: &Path,
    payload: &Value,
    timeout: Duration,
    cancel: &AtomicBool,
) -> std::io::Result<ExecCapture> {
    let mut cmd = if !entry.args.is_empty() {
        let mut c = Command::new(&entry.command);
        c.args(&entry.args);
        c
    } else {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut c = Command::new("cmd.exe");
            c.args(["/D", "/S", "/C"]);
            c.raw_arg(format!("\"{}\"", entry.command));
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = Command::new("sh");
            c.args(["-c", &entry.command]);
            c
        }
    };
    cmd.current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let policy = crate::sandbox::PermissionPolicy::default();
    crate::sandbox::scrub_command_env(&mut cmd, &policy);

    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let bytes = serde_json::to_vec(payload).unwrap_or_default();
        let _ = stdin.write_all(&bytes);
        let _ = stdin.flush();
    }

    let out_handle = child.stdout.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.by_ref().take(MAX_HOOK_CAPTURE_BYTES as u64).read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });
    let err_handle = child.stderr.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.by_ref().take(MAX_HOOK_CAPTURE_BYTES as u64).read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });

    let started = Instant::now();
    let mut timed_out = false;
    let mut cancelled = false;
    let exit_code = loop {
        match child.try_wait()? {
            Some(status) => break status.code(),
            None => {
                if cancel.load(Ordering::Relaxed) {
                    cancelled = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                if started.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };

    let stdout = out_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = err_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    Ok(ExecCapture {
        exit_code,
        stdout,
        stderr,
        timed_out,
        cancelled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ws(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("meg-hooks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join(".meg")).unwrap();
        p
    }

    fn shell_block_cmd(msg: &str) -> String {
        if cfg!(windows) {
            format!("echo {msg} 1>&2 & exit /b 2")
        } else {
            format!("echo '{msg}' >&2; exit 2")
        }
    }

    fn shell_warn_cmd() -> String {
        if cfg!(windows) {
            "echo transient 1>&2 & exit /b 1".into()
        } else {
            "echo 'transient' >&2; exit 1".into()
        }
    }

    #[test]
    fn pre_tool_exit_2_blocks_and_matcher_filters() {
        let ws = temp_ws("pre-block");
        let cfg = serde_json::json!({
            "PreToolUse": [{
                "matcher": "edit_file|write_file",
                "command": shell_block_cmd("denied_by_policy"),
                "timeout_seconds": 10
            }]
        });
        let path = ws.join(".meg").join("hooks.json");
        std::fs::write(&path, serde_json::to_string(&cfg).unwrap()).unwrap();
        let reg = HookRegistry::load_from_paths(&[path]);
        let cancel = AtomicBool::new(false);

        let read_out = reg.run_pre_tool_use(&ws, "read_file", &serde_json::json!({}), &cancel);
        assert_eq!(
            read_out,
            HookOutcome::Allow {
                additional_context: None
            }
        );

        let edit_out = reg.run_pre_tool_use(&ws, "edit_file", &serde_json::json!({"path":"a.rs"}), &cancel);
        match edit_out {
            HookOutcome::Block { reason } => {
                assert!(reason.contains("PRE_TOOL_HOOK BLOCKED"), "{reason}");
                assert!(reason.contains("denied_by_policy"), "{reason}");
            }
            other => panic!("expected block, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn exit_1_is_non_blocking_warning_and_disabled_bypasses_all() {
        let ws = temp_ws("warn-disabled");
        let cfg = serde_json::json!({
            "PreToolUse": [{
                "matcher": "bash",
                "command": shell_warn_cmd()
            }],
            "Stop": [{
                "command": shell_block_cmd("never_when_disabled")
            }]
        });
        let path = ws.join(".meg").join("hooks.json");
        std::fs::write(&path, serde_json::to_string(&cfg).unwrap()).unwrap();
        let cancel = AtomicBool::new(false);

        let reg = HookRegistry::load_from_paths(&[path]);
        assert_eq!(
            reg.run_pre_tool_use(&ws, "bash", &serde_json::json!({"command":"echo hi"}), &cancel),
            HookOutcome::Allow {
                additional_context: None
            }
        );

        let disabled = HookRegistry::load_with_disabled(&ws, true);
        assert!(disabled.is_empty());
        assert!(disabled.run_stop(&ws, "done", &[], 0, &cancel).is_none());
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn post_tool_exit_2_returns_feedback_and_stop_respects_block_cap() {
        let ws = temp_ws("post-stop");
        let cfg = serde_json::json!({
            "max_stop_blocks": 2,
            "PostToolUse": [{
                "matcher": "edit_file",
                "command": shell_block_cmd("lint_failed_line_42")
            }],
            "Stop": [{
                "command": shell_block_cmd("tests_still_red")
            }]
        });
        let path = ws.join(".meg").join("hooks.json");
        std::fs::write(&path, serde_json::to_string(&cfg).unwrap()).unwrap();
        let reg = HookRegistry::load_from_paths(&[path]);
        let cancel = AtomicBool::new(false);

        let fb = reg
            .run_post_tool_use(&ws, "edit_file", &serde_json::json!({}), true, "ok", &cancel)
            .expect("expected post-tool feedback");
        assert!(fb.contains("lint_failed_line_42"), "{fb}");

        let stop0 = reg.run_stop(&ws, "done", &[], 0, &cancel);
        assert!(stop0.as_deref().unwrap_or("").contains("tests_still_red"));
        let stop1 = reg.run_stop(&ws, "done", &[], 1, &cancel);
        assert!(stop1.as_deref().unwrap_or("").contains("tests_still_red"));
        let stop2 = reg.run_stop(&ws, "done", &[], 2, &cancel);
        assert!(stop2.is_none(), "Stop hook must obey max_stop_blocks cap");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn json_decision_parser_handles_deny_and_additional_context() {
        let deny = parse_allow_or_json_decision(
            r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"protected branch"}}"#,
        );
        assert_eq!(
            deny,
            HookOutcome::Block {
                reason: "protected branch".into()
            }
        );

        let note = parse_allow_or_json_decision(
            r#"{"additionalContext":"Run cargo fmt before committing"}"#,
        );
        assert_eq!(
            note,
            HookOutcome::Allow {
                additional_context: Some("Run cargo fmt before committing".into())
            }
        );
    }

    #[test]
    fn bom_prefixed_hooks_json_parses_cleanly() {
        let raw = "\u{feff}{\"PreToolUse\":[{\"matcher\":\"write_file\",\"command\":\"echo hi\"}]}";
        let cfg = parse_hooks_config(raw).expect("UTF-8 BOM hooks.json must parse");
        assert_eq!(cfg.pre_tool_use.len(), 1);
        assert_eq!(cfg.pre_tool_use[0].matcher.as_deref(), Some("write_file"));
    }

    #[test]
    fn quoted_shell_command_receives_stdin_and_blocks_with_exit_2() {
        let ws = temp_ws("quoted-shell");
        let py = if cfg!(windows) { "python" } else { "python3" };
        let cmd = format!(
            "{py} -c \"import json,sys; d=json.load(sys.stdin); p=str(d.get('tool_input',{{}}).get('path','')); sys.stderr.write('QUOTED_BLOCK') if 'locked.txt' in p else None; sys.exit(2 if 'locked.txt' in p else 0)\""
        );
        let cfg = serde_json::json!({
            "PreToolUse": [{
                "matcher": "write_file",
                "command": cmd,
                "timeout_seconds": 10
            }]
        });
        let path = ws.join(".meg").join("hooks.json");
        std::fs::write(&path, serde_json::to_string(&cfg).unwrap()).unwrap();
        let reg = HookRegistry::load_from_paths(&[path]);
        let cancel = AtomicBool::new(false);

        let blocked = reg.run_pre_tool_use(
            &ws,
            "write_file",
            &serde_json::json!({"path": "locked.txt"}),
            &cancel,
        );
        match blocked {
            HookOutcome::Block { reason } => assert!(reason.contains("QUOTED_BLOCK"), "{reason}"),
            other => panic!("expected block from quoted shell hook, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&ws);
    }
}
