//! Persistent workspace goal specification (`.meg/GOAL.md`) and autonomous
//! supervisor state machine (`.meg/goal-state.json`).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const GOAL_RUN_TRIGGER_PREFIX: &str = "__MEG_GOAL_SUPERVISOR_RUN__";
pub const DEFAULT_MAX_ROUNDS: usize = 8;
pub const MAX_ALLOWED_ROUNDS: usize = 50;
pub const DEFAULT_MAX_REJECTIONS: usize = 3;
pub const MAX_ALLOWED_REJECTIONS: usize = 8;
pub const MAX_CONSECUTIVE_STALLS: usize = 3;
pub const MAX_CONSECUTIVE_NO_PROGRESS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Paused,
    Completed,
    Blocked,
    Impossible,
    BudgetExhausted,
}

impl GoalStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Impossible => "impossible",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "paused" => Self::Paused,
            "completed" | "done" | "met" => Self::Completed,
            "blocked" | "stalled" => Self::Blocked,
            "impossible" => Self::Impossible,
            "budget_exhausted" | "budget" => Self::BudgetExhausted,
            _ => Self::Active,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalSpec {
    pub status: GoalStatus,
    pub check_cmd: Option<String>,
    pub max_rounds: usize,
    pub max_rejections: usize,
    pub objective: String,
}

impl GoalSpec {
    pub fn new(objective: String) -> Self {
        Self {
            status: GoalStatus::Active,
            check_cmd: None,
            max_rounds: DEFAULT_MAX_ROUNDS,
            max_rejections: DEFAULT_MAX_REJECTIONS,
            objective: objective.trim().to_string(),
        }
    }

    pub fn path(workspace: &Path) -> PathBuf {
        workspace.join(".meg").join("GOAL.md")
    }

    pub fn load(workspace: &Path) -> Result<Option<Self>> {
        let p = Self::path(workspace);
        if !p.is_file() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&p)
            .with_context(|| format!("Failed to read {}", p.display()))?;
        Ok(Some(Self::parse(&raw)))
    }

    pub fn parse(raw: &str) -> Self {
        let mut status = GoalStatus::Active;
        let mut check_cmd = None;
        let mut max_rounds = DEFAULT_MAX_ROUNDS;
        let mut max_rejections = DEFAULT_MAX_REJECTIONS;
        let mut body_lines = Vec::new();
        let mut in_body = false;

        for line in raw.trim_start_matches('\u{feff}').lines() {
            let trimmed = line.trim();
            if !in_body {
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("# Goal") {
                    continue;
                }
                if let Some(val) = strip_header_ci(trimmed, "status:") {
                    status = GoalStatus::parse(val);
                    continue;
                }
                if let Some(val) = strip_header_ci(trimmed, "check:") {
                    let c = val.trim();
                    if !c.is_empty() && !c.eq_ignore_ascii_case("none") {
                        check_cmd = Some(c.to_string());
                    }
                    continue;
                }
                if let Some(val) = strip_header_ci(trimmed, "max-rounds:") {
                    if let Ok(n) = val.trim().parse::<usize>() {
                        max_rounds = n.clamp(1, MAX_ALLOWED_ROUNDS);
                    }
                    continue;
                }
                if let Some(val) = strip_header_ci(trimmed, "max-rejections:") {
                    if let Ok(n) = val.trim().parse::<usize>() {
                        max_rejections = n.clamp(1, MAX_ALLOWED_REJECTIONS);
                    }
                    continue;
                }
                in_body = true;
            }
            body_lines.push(line);
        }

        Self {
            status,
            check_cmd,
            max_rounds,
            max_rejections,
            objective: body_lines.join("\n").trim().to_string(),
        }
    }

    pub fn render_markdown(&self) -> String {
        let mut out = String::from("# Goal\n\n");
        out.push_str(&format!("Status: {}\n", self.status.as_str()));
        if let Some(cmd) = &self.check_cmd {
            if !cmd.trim().is_empty() {
                out.push_str(&format!("Check: {}\n", cmd.trim()));
            }
        }
        out.push_str(&format!("Max-Rounds: {}\n", self.max_rounds.clamp(1, MAX_ALLOWED_ROUNDS)));
        out.push_str(&format!(
            "Max-Rejections: {}\n",
            self.max_rejections.clamp(1, MAX_ALLOWED_REJECTIONS)
        ));
        out.push('\n');
        out.push_str(self.objective.trim());
        out.push('\n');
        out
    }

    pub fn save(&self, workspace: &Path) -> Result<PathBuf> {
        let dir = workspace.join(".meg");
        std::fs::create_dir_all(&dir)?;
        let p = dir.join("GOAL.md");
        std::fs::write(&p, self.render_markdown())?;
        Ok(p)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalRoundRecord {
    pub round: usize,
    pub verdict: String,
    pub reason: String,
    pub failure_fingerprint: Option<String>,
    pub tool_calls: usize,
    pub summary: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GoalState {
    pub rounds_used: usize,
    pub consecutive_rejections: usize,
    pub consecutive_stalls: usize,
    pub consecutive_no_progress: usize,
    pub last_failure_fingerprint: Option<String>,
    pub last_verdict: Option<String>,
    pub last_reason: Option<String>,
    pub tried: Vec<GoalRoundRecord>,
}

#[derive(Debug, Clone, Copy)]
pub struct GoalRoundFailure<'a> {
    pub round: usize,
    pub verdict: &'a str,
    pub reason: &'a str,
    pub failure_text: &'a str,
    pub tool_calls: usize,
    pub summary: &'a str,
    pub counts_as_rejection: bool,
}

impl GoalState {
    pub fn path(workspace: &Path) -> PathBuf {
        workspace.join(".meg").join("goal-state.json")
    }

    pub fn load(workspace: &Path) -> Self {
        let p = Self::path(workspace);
        std::fs::read_to_string(&p)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(raw.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, workspace: &Path) -> Result<()> {
        let dir = workspace.join(".meg");
        std::fs::create_dir_all(&dir)?;
        let p = dir.join("goal-state.json");
        let tmp = dir.join("goal-state.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, &p).or_else(|_| {
            let _ = std::fs::remove_file(&p);
            std::fs::rename(&tmp, &p)
        })?;
        Ok(())
    }

    pub fn reset_audit_counters(&mut self) {
        self.consecutive_rejections = 0;
        self.consecutive_stalls = 0;
        self.consecutive_no_progress = 0;
        self.last_failure_fingerprint = None;
    }

    pub fn record_failure(&mut self, fail: GoalRoundFailure<'_>) -> Option<String> {
        let fp = fingerprint_failure(fail.failure_text);
        if self.last_failure_fingerprint.as_deref() == Some(fp.as_str()) {
            self.consecutive_stalls += 1;
        } else {
            self.consecutive_stalls = 1;
            self.last_failure_fingerprint = Some(fp.clone());
        }
        if fail.counts_as_rejection {
            self.consecutive_rejections += 1;
        }
        if fail.tool_calls == 0 {
            self.consecutive_no_progress += 1;
        } else {
            self.consecutive_no_progress = 0;
        }
        self.rounds_used = fail.round;
        self.last_verdict = Some(fail.verdict.to_string());
        self.last_reason = Some(clip_chars(fail.reason, 400));
        self.tried.push(GoalRoundRecord {
            round: fail.round,
            verdict: fail.verdict.to_string(),
            reason: clip_chars(fail.reason, 240),
            failure_fingerprint: Some(fp.clone()),
            tool_calls: fail.tool_calls,
            summary: clip_chars(fail.summary, 240),
        });
        if self.tried.len() > 20 {
            let drop_n = self.tried.len() - 20;
            self.tried.drain(0..drop_n);
        }
        Some(fp)
    }

    pub fn record_terminal(&mut self, round: usize, verdict: &str, reason: &str, tool_calls: usize, summary: &str) {
        self.rounds_used = round;
        self.last_verdict = Some(verdict.to_string());
        self.last_reason = Some(clip_chars(reason, 400));
        self.tried.push(GoalRoundRecord {
            round,
            verdict: verdict.to_string(),
            reason: clip_chars(reason, 240),
            failure_fingerprint: None,
            tool_calls,
            summary: clip_chars(summary, 240),
        });
        if self.tried.len() > 20 {
            let drop_n = self.tried.len() - 20;
            self.tried.drain(0..drop_n);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalVerdict {
    Met { reason: String },
    NotYetMet { reason: String },
    Impossible { reason: String },
}

/// Strict parser for the cold-context 3-verdict evaluator.
/// Fail-closed: malformed or ambiguous responses default to `NotYetMet`.
pub fn parse_goal_verdict(raw: &str) -> GoalVerdict {
    let trimmed = raw.trim();
    let json_val = serde_json::from_str::<serde_json::Value>(trimmed).ok().or_else(|| {
        trimmed
            .find('{')
            .and_then(|s| trimmed.rfind('}').map(|e| &trimmed[s..=e]))
            .and_then(|slice| serde_json::from_str::<serde_json::Value>(slice).ok())
    });
    if let Some(val) = json_val {
        let verdict = val
            .get("verdict")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_uppercase())
            .unwrap_or_default();
        let reason = val
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or(trimmed)
            .trim()
            .to_string();
        return match verdict.as_str() {
            "MET" | "PASS" | "DONE" | "COMPLETE" => GoalVerdict::Met { reason },
            "IMPOSSIBLE" | "UNSATISFIABLE" => GoalVerdict::Impossible { reason },
            _ => GoalVerdict::NotYetMet { reason },
        };
    }
    for line in trimmed.lines() {
        let up = line.trim().to_ascii_uppercase();
        if up == "VERDICT: MET" || up == "MET" {
            return GoalVerdict::Met {
                reason: trimmed.to_string(),
            };
        }
        if up == "VERDICT: IMPOSSIBLE" || up == "IMPOSSIBLE" {
            return GoalVerdict::Impossible {
                reason: trimmed.to_string(),
            };
        }
    }
    GoalVerdict::NotYetMet {
        reason: if trimmed.is_empty() {
            "Evaluator returned empty verdict".into()
        } else {
            clip_chars(trimmed, 300)
        },
    }
}

/// Parse `/goal set <objective> [--check "<cmd>"] [--max-rounds <n>] [--max-rejections <n>]`.
pub fn parse_goal_set_args(raw: &str) -> Result<GoalSpec> {
    let tokens = shell_split_simple(raw);
    anyhow::ensure!(!tokens.is_empty(), "Usage: /goal set <description> [--check \"<cmd>\"] [--max-rounds <n>]");
    let mut objective_parts = Vec::new();
    let mut check_cmd = None;
    let mut max_rounds = DEFAULT_MAX_ROUNDS;
    let mut max_rejections = DEFAULT_MAX_REJECTIONS;
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "--check" => {
                i += 1;
                let cmd = tokens
                    .get(i)
                    .context("Missing command after --check")?
                    .trim()
                    .to_string();
                anyhow::ensure!(!cmd.is_empty(), "--check command cannot be empty");
                check_cmd = Some(cmd);
            }
            "--max-rounds" => {
                i += 1;
                let n: usize = tokens
                    .get(i)
                    .context("Missing number after --max-rounds")?
                    .parse()
                    .context("--max-rounds must be a positive integer")?;
                max_rounds = n.clamp(1, MAX_ALLOWED_ROUNDS);
            }
            "--max-rejections" => {
                i += 1;
                let n: usize = tokens
                    .get(i)
                    .context("Missing number after --max-rejections")?
                    .parse()
                    .context("--max-rejections must be a positive integer")?;
                max_rejections = n.clamp(1, MAX_ALLOWED_REJECTIONS);
            }
            other => objective_parts.push(other.to_string()),
        }
        i += 1;
    }
    let objective = objective_parts.join(" ").trim().to_string();
    anyhow::ensure!(!objective.is_empty(), "Goal description cannot be empty");
    Ok(GoalSpec {
        status: GoalStatus::Active,
        check_cmd,
        max_rounds,
        max_rejections,
        objective,
    })
}

pub fn make_goal_supervisor_trigger(spec: &GoalSpec) -> String {
    format!("{GOAL_RUN_TRIGGER_PREFIX}\n{}", spec.objective.trim())
}

pub fn is_goal_supervisor_trigger(goal: &str) -> bool {
    goal.starts_with(GOAL_RUN_TRIGGER_PREFIX)
}

/// Detect fatal provider/config errors that should pause the goal immediately
/// instead of burning retries.
pub fn is_unrecoverable_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("401")
        || low.contains("403")
        || low.contains("invalid api key")
        || low.contains("unauthorized")
        || low.contains("insufficient_quota")
        || low.contains("insufficient credits")
        || low.contains("billing")
        || low.contains("quota exceeded")
        || low.contains("model not found")
        || low.contains("no model selected")
        || low.contains("context_length_exceeded")
        || low.contains("maximum context length")
        || low.contains("run cancelled")
}

/// Compute a 16-hex-char FNV-1a fingerprint over the last 20 lines after masking
/// digits and path separators so repeated identical failures collapse cleanly.
pub fn fingerprint_failure(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let tail = if lines.len() > 20 {
        &lines[lines.len() - 20..]
    } else {
        &lines[..]
    };
    let mut hash: u64 = 0xcbf29ce484222325;
    for line in tail {
        let mut prev_digit = false;
        for ch in line.trim().chars() {
            let norm = if ch.is_ascii_digit() {
                if prev_digit {
                    continue;
                }
                prev_digit = true;
                '#'
            } else {
                prev_digit = false;
                if ch == '\\' {
                    '/'
                } else {
                    ch.to_ascii_lowercase()
                }
            };
            let mut buf = [0u8; 4];
            for b in norm.encode_utf8(&mut buf).as_bytes() {
                hash ^= u64::from(*b);
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
        hash ^= b'\n' as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Build the per-round worker prompt containing the immutable objective,
/// deterministic check command (if any), latest feedback, and dead ends tried so far.
pub fn build_round_prompt(
    spec: &GoalSpec,
    state: &GoalState,
    round: usize,
    latest_feedback: Option<&str>,
) -> String {
    let mut out = format!(
        "Standing Workspace Goal (Round {round}/{}):\n{}\n\n\
         Rules:\n\
         - Pursue the full objective honestly; never shrink scope or edit protected tests to fake completion.\n\
         - Verify your changes with real commands and concrete evidence before finishing.\n\
         - End your final response with a concise 1-line summary of what you changed and verified.",
        spec.max_rounds,
        spec.objective.trim()
    );
    if let Some(cmd) = &spec.check_cmd {
        out.push_str(&format!(
            "\n\nAuthoritative verification check (must exit 0): `{cmd}`"
        ));
    }
    if !state.tried.is_empty() {
        out.push_str("\n\nPrevious rounds (do NOT repeat dead ends):");
        for rec in state.tried.iter().rev().take(5).rev() {
            out.push_str(&format!(
                "\n- Round {} [{}]: {} (tried: {})",
                rec.round, rec.verdict, rec.reason, rec.summary
            ));
        }
    }
    if let Some(fb) = latest_feedback.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!(
            "\n\nLatest verification feedback to fix right now:\n{fb}"
        ));
    }
    out
}

fn strip_header_ci<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    if line.len() >= prefix.len() && line[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&line[prefix.len()..])
    } else {
        None
    }
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push_str("...");
    out
}

fn shell_split_simple(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(&next) = chars.peek() {
                    if next == '"' || next == '\\' {
                        cur.push(chars.next().unwrap());
                    } else {
                        cur.push(c);
                    }
                } else {
                    cur.push(c);
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_spec_round_trips_markdown_headers_and_objective() {
        let spec = parse_goal_set_args(
            r#"Fix auth refresh bug --check "cargo test auth" --max-rounds 6 --max-rejections 2"#,
        )
        .unwrap();
        assert_eq!(spec.objective, "Fix auth refresh bug");
        assert_eq!(spec.check_cmd.as_deref(), Some("cargo test auth"));
        assert_eq!(spec.max_rounds, 6);
        assert_eq!(spec.max_rejections, 2);

        let rendered = spec.render_markdown();
        let parsed = GoalSpec::parse(&rendered);
        assert_eq!(parsed, spec);
    }

    #[test]
    fn parse_goal_verdict_supports_three_states_and_fails_closed() {
        assert_eq!(
            parse_goal_verdict(r#"{"verdict":"MET","reason":"all tests pass"}"#),
            GoalVerdict::Met {
                reason: "all tests pass".into()
            }
        );
        assert_eq!(
            parse_goal_verdict(r#"{"verdict":"IMPOSSIBLE","reason":"missing prod DB credentials"}"#),
            GoalVerdict::Impossible {
                reason: "missing prod DB credentials".into()
            }
        );
        assert!(matches!(
            parse_goal_verdict("Looks pretty good overall!"),
            GoalVerdict::NotYetMet { .. }
        ));
    }

    #[test]
    fn failure_fingerprint_normalizes_digits_and_tracks_stalls() {
        let a = fingerprint_failure("Error on line 42 at C:\\repo\\foo.rs: expected 1 got 2");
        let b = fingerprint_failure("Error on line 99 at C:/repo/foo.rs: expected 8 got 9");
        assert_eq!(a, b);

        let mut st = GoalState::default();
        st.record_failure(GoalRoundFailure { round: 1, verdict: "NOT_YET_MET", reason: "failed", failure_text: "line 10 err", tool_calls: 1, summary: "try 1", counts_as_rejection: true });
        assert_eq!(st.consecutive_stalls, 1);
        st.record_failure(GoalRoundFailure { round: 2, verdict: "NOT_YET_MET", reason: "failed", failure_text: "line 25 err", tool_calls: 1, summary: "try 2", counts_as_rejection: true });
        assert_eq!(st.consecutive_stalls, 2);
        st.record_failure(GoalRoundFailure { round: 3, verdict: "NOT_YET_MET", reason: "failed", failure_text: "line 88 err", tool_calls: 0, summary: "try 3", counts_as_rejection: true });
        assert_eq!(st.consecutive_stalls, 3);
        assert_eq!(st.consecutive_no_progress, 1);
    }
}
