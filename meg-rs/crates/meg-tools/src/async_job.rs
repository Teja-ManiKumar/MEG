//! Opt-in ComputeWise-style async background job runner & watcher (`MEG_ASYNC_JOB=1`).
//! Enforces compound-bash guards, permission policies, secret-env scrubbing, process-group
//! tree kill on stop, bounded 64 KiB tail scanning, and regex/port/exit waits.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_TAIL_SCAN_BYTES: u64 = 64 * 1024;
const MAX_ACTIVE_JOBS: usize = 16;

struct ManagedJob {
    child: Child,
    pid: u32,
    log_path: PathBuf,
    started: Instant,
    exit_code: Option<i32>,
}

#[derive(Default)]
pub struct AsyncJobManager {
    next_id: AtomicUsize,
    jobs: Mutex<HashMap<String, ManagedJob>>,
}

impl AsyncJobManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn execute(
        &self,
        workspace: &Path,
        args: &Value,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<String> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("start")
            .trim()
            .to_ascii_lowercase();
        match action.as_str() {
            "start" => self.start_job(workspace, args),
            "wait" => self.wait_job(args, cancel),
            "status" => self.status_job(args),
            "stop" => self.stop_job(args),
            other => bail!("run_job: unsupported action `{other}` (expected start|wait|status|stop)"),
        }
    }

    fn start_job(&self, workspace: &Path, args: &Value) -> Result<String> {
        let cmd_str = args
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("run_job(start) requires non-empty `command`")?;

        // Enforce the exact same Ring-0 compound command & permission gates as `bash`.
        crate::security_guards::validate_compound_bash(cmd_str)?;
        let policy = crate::sandbox::PermissionPolicy::load(workspace);
        policy.enforce_command(cmd_str)?;

        {
            let mut map = self.jobs.lock().unwrap();
            let mut active = 0usize;
            for j in map.values_mut() {
                if j.exit_code.is_none() {
                    if let Ok(Some(st)) = j.child.try_wait() {
                        j.exit_code = Some(st.code().unwrap_or(-1));
                    }
                }
                if j.exit_code.is_none() {
                    active += 1;
                }
            }
            if active >= MAX_ACTIVE_JOBS {
                bail!("run_job: max concurrent jobs ({MAX_ACTIVE_JOBS}) reached; stop an old job first");
            }
        }

        let id_num = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let job_id = format!("job-{id_num}");
        let log_path = std::env::temp_dir().join(format!(
            "meg-async-{}-{}.log",
            std::process::id(),
            job_id
        ));
        let log_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
            .with_context(|| format!("failed to create job log {}", log_path.display()))?;
        let err_file = log_file.try_clone()?;

        let use_ps = args.get("shell").and_then(Value::as_str) == Some("powershell");
        let mut cmd = crate::bash::build_sandboxed_command(workspace, cmd_str, use_ps, &policy)?;
        crate::sandbox::scrub_command_env(&mut cmd, &policy);
        crate::sandbox::apply_network_policy_env(&mut cmd, &policy);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(err_file))
            .env("PYTHONUNBUFFERED", "1")
            .env("DEBIAN_FRONTEND", "noninteractive")
            .env("GIT_TERMINAL_PROMPT", "0");

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Put the background job in its own process group so `kill_tree` kills all descendants cleanly.
            cmd.process_group(0);
        }

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn async job: {cmd_str}"))?;
        let pid = child.id();
        self.jobs.lock().unwrap().insert(
            job_id.clone(),
            ManagedJob {
                child,
                pid,
                log_path: log_path.clone(),
                started: Instant::now(),
                exit_code: None,
            },
        );
        Ok(json!({
            "job_id": job_id,
            "pid": pid,
            "log_path": log_path.to_string_lossy(),
            "status": "running"
        })
        .to_string())
    }

    fn wait_job(&self, args: &Value, cancel: Option<&Arc<AtomicBool>>) -> Result<String> {
        let job_id = args
            .get("job_id")
            .and_then(Value::as_str)
            .context("run_job(wait) requires `job_id`")?;
        let timeout_secs = args
            .get("timeout_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .clamp(1, crate::bash::max_timeout_secs());
        let until_pattern = args
            .get("until_pattern")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let compiled_re = until_pattern
            .as_deref()
            .and_then(|p| regex::Regex::new(p).ok());
        let until_port = args
            .get("until_port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok());

        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                bail!("Run cancelled");
            }
            let (log_path, exited, elapsed_s) = {
                let mut map = self.jobs.lock().unwrap();
                let job = map
                    .get_mut(job_id)
                    .with_context(|| format!("unknown job_id `{job_id}`"))?;
                if job.exit_code.is_none() {
                    if let Some(status) = job.child.try_wait()? {
                        job.exit_code = Some(status.code().unwrap_or(-1));
                    }
                }
                (job.log_path.clone(), job.exit_code, job.started.elapsed().as_secs())
            };

            let scan_window = read_log_tail_bytes(&log_path, MAX_TAIL_SCAN_BYTES);
            let display_tail = tail_chars(&scan_window, 4000);
            if let Some(code) = exited {
                return Ok(format!(
                    "job_id={job_id} status=exited exit_code={code} elapsed={elapsed_s}s\n--- log tail ---\n{display_tail}"
                ));
            }
            if let Some(ref pat) = until_pattern {
                let matched = compiled_re
                    .as_ref()
                    .map(|re| re.is_match(&scan_window))
                    .unwrap_or_else(|| scan_window.contains(pat.as_str()));
                if matched {
                    return Ok(format!(
                        "job_id={job_id} status=pattern_matched pattern={pat:?} elapsed={elapsed_s}s\n--- log tail ---\n{display_tail}"
                    ));
                }
            }
            if let Some(port) = until_port {
                let addr: SocketAddr = ([127, 0, 0, 1], port).into();
                if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
                    return Ok(format!(
                        "job_id={job_id} status=port_ready port={port} elapsed={elapsed_s}s\n--- log tail ---\n{display_tail}"
                    ));
                }
            }
            if Instant::now() >= deadline {
                return Ok(format!(
                    "job_id={job_id} status=timeout_waiting elapsed={elapsed_s}s\n--- log tail ---\n{display_tail}"
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn status_job(&self, args: &Value) -> Result<String> {
        let job_id = args
            .get("job_id")
            .and_then(Value::as_str)
            .context("run_job(status) requires `job_id`")?;
        let mut map = self.jobs.lock().unwrap();
        let job = map
            .get_mut(job_id)
            .with_context(|| format!("unknown job_id `{job_id}`"))?;
        if job.exit_code.is_none() {
            if let Some(status) = job.child.try_wait()? {
                job.exit_code = Some(status.code().unwrap_or(-1));
            }
        }
        let elapsed_s = job.started.elapsed().as_secs();
        let tail = tail_chars(&read_log_tail_bytes(&job.log_path, MAX_TAIL_SCAN_BYTES), 4000);
        let state = match job.exit_code {
            Some(code) => format!("exited({code})"),
            None => "running".to_string(),
        };
        Ok(format!(
            "job_id={job_id} status={state} elapsed={elapsed_s}s\n--- log tail ---\n{tail}"
        ))
    }

    fn stop_job(&self, args: &Value) -> Result<String> {
        let job_id = args
            .get("job_id")
            .and_then(Value::as_str)
            .context("run_job(stop) requires `job_id`")?;
        let mut map = self.jobs.lock().unwrap();
        let job = map
            .get_mut(job_id)
            .with_context(|| format!("unknown job_id `{job_id}`"))?;
        if job.exit_code.is_none() {
            crate::bash::kill_tree(job.pid);
            let _ = job.child.kill();
            if let Ok(status) = job.child.wait() {
                job.exit_code = Some(status.code().unwrap_or(-1));
            }
        }
        let tail = tail_chars(&read_log_tail_bytes(&job.log_path, MAX_TAIL_SCAN_BYTES), 4000);
        Ok(format!(
            "job_id={job_id} status=stopped exit_code={:?}\n--- log tail ---\n{tail}",
            job.exit_code
        ))
    }
}

fn read_log_tail_bytes(path: &Path, max_bytes: u64) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let Ok(meta) = f.metadata() else {
        return String::new();
    };
    let len = meta.len();
    if len > max_bytes {
        let _ = f.seek(SeekFrom::Start(len - max_bytes));
    }
    let mut buf = Vec::with_capacity(len.min(max_bytes) as usize);
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn tail_chars(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn async_job_starts_waits_for_regex_and_strips_secret_env() {
        let mgr = AsyncJobManager::new();
        let ws = std::env::temp_dir();
        std::env::set_var("MEG_TEST_ASYNC_SECRET_KEY", "super_secret_should_strip");

        let cmd = if cfg!(windows) {
            "echo READY_42 & echo KEY=%MEG_TEST_ASYNC_SECRET_KEY%"
        } else {
            "echo READY_42; echo KEY=$MEG_TEST_ASYNC_SECRET_KEY"
        };
        let started = mgr
            .execute(&ws, &json!({"action": "start", "command": cmd}), None)
            .unwrap();
        let v: Value = serde_json::from_str(&started).unwrap();
        let job_id = v["job_id"].as_str().unwrap();

        let waited = mgr
            .execute(
                &ws,
                &json!({"action": "wait", "job_id": job_id, "until_pattern": "READY_\\d+", "timeout_seconds": 10}),
                None,
            )
            .unwrap();
        assert!(
            waited.contains("READY_42") && (waited.contains("pattern_matched") || waited.contains("exited")),
            "unexpected wait output: {waited}"
        );
        assert!(
            !waited.contains("super_secret_should_strip"),
            "secret env must be scrubbed from async jobs: {waited}"
        );
        std::env::remove_var("MEG_TEST_ASYNC_SECRET_KEY");
    }

    #[test]
    fn async_job_blocks_denied_command_via_security_guard() {
        let mgr = AsyncJobManager::new();
        let ws = std::env::temp_dir();
        let err = mgr
            .execute(
                &ws,
                &json!({"action": "start", "command": "rm -rf /"}),
                None,
            )
            .unwrap_err();
        assert!(!err.to_string().is_empty());
    }
}
