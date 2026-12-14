use anyhow::Context;
use anyhow::Result;
use meg_core::shim_client::ShimClient;
use meg_tools::ToolRegistry;
use meg_tui::RunnerMsg;
use meg_tui::WorkstationState;
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use crate::cli::TuiOptions;
use crate::engine::{ShimEngine, build_tool_specs, extract_finish_deliverables};

pub(crate) async fn run_request(
    request: meg_tui::RunRequest,
    tx: Option<Sender<RunnerMsg>>,
) -> Result<(Vec<meg_core::TurnOutcome>, Option<String>)> {
    run_request_with_plane(request, tx, None).await
}


#[derive(Default, Clone)]
pub(crate) struct RunExtras {
    pub(crate) max_steps: Option<usize>,
    pub(crate) verify_cmd: Option<String>,
    pub(crate) require_verify: bool,
    pub(crate) pair_mode: Option<String>,
    pub(crate) executor_model: Option<String>,
    pub(crate) reviewer_model: Option<String>,
}


#[derive(Default, Debug, Clone)]
pub(crate) struct RunTelemetry {
    pub(crate) planner_turns: usize,
    pub(crate) executor_turns: usize,
    pub(crate) reviewer_verdict: Option<String>,
}


pub(crate) struct ColdReviewRequest<'a> {
    pub(crate) provider: &'a Option<meg_core::providers::ProviderProfile>,
    pub(crate) base_url: &'a str,
    pub(crate) reviewer_model: &'a str,
    pub(crate) workspace: &'a std::path::Path,
    pub(crate) goal: &'a str,
    pub(crate) edited_files: &'a [std::path::PathBuf],
    pub(crate) final_answer: &'a str,
    pub(crate) verify_summary: Option<&'a str>,
    pub(crate) cancel: &'a meg_core::CancellationToken,
}


pub(crate) async fn run_request_with_plane(
    request: meg_tui::RunRequest,
    tx: Option<Sender<RunnerMsg>>,
    plane: Option<Arc<meg_core::services::ServicePlane>>,
) -> Result<(Vec<meg_core::TurnOutcome>, Option<String>)> {
    run_request_with_options(request, tx, plane, RunExtras::default()).await
}


pub(crate) async fn run_request_with_options(
    request: meg_tui::RunRequest,
    tx: Option<Sender<RunnerMsg>>,
    plane: Option<Arc<meg_core::services::ServicePlane>>,
    extras: RunExtras,
) -> Result<(Vec<meg_core::TurnOutcome>, Option<String>)> {
    if meg_core::goal::is_goal_supervisor_trigger(&request.goal) {
        return run_goal_supervisor(request, tx, plane, extras).await;
    }
    let (outcomes, answer, _telemetry) = run_request_detailed(request, tx, plane, extras).await?;
    Ok((outcomes, answer))
}
pub(crate) async fn run_goal_supervisor(
    request: meg_tui::RunRequest,
    tx: Option<Sender<RunnerMsg>>,
    plane: Option<Arc<meg_core::services::ServicePlane>>,
    extras: RunExtras,
) -> Result<(Vec<meg_core::TurnOutcome>, Option<String>)> {
    use anyhow::Context as _;
    use meg_core::goal::{
        self, GoalRoundFailure, GoalSpec, GoalState, GoalStatus, GoalVerdict,
        MAX_CONSECUTIVE_NO_PROGRESS, MAX_CONSECUTIVE_STALLS,
    };

    let emit_line = |msg: String| {
        if let Some(t) = &tx {
            let _ = t.send(RunnerMsg::Line(msg));
        }
    };

    let mut spec = GoalSpec::load(&request.workspace)?
        .context("No .meg/GOAL.md found; create one with /goal set <description>")?;
    anyhow::ensure!(
        spec.status != GoalStatus::Paused,
        "Goal is paused; run /goal resume first"
    );
    anyhow::ensure!(
        !spec.objective.trim().is_empty(),
        "Goal objective in .meg/GOAL.md is empty"
    );
    spec.status = GoalStatus::Active;
    spec.save(&request.workspace)?;

    let mut state = GoalState::load(&request.workspace);
    let mut all_outcomes = Vec::new();
    let mut latest_feedback: Option<String> = None;

    // Pre-round deterministic check: if a Check: command exists and fails before Round 1,
    // feed the exact failure immediately so Round 1 doesn't waste turns rediscovering it.
    if let Some(cmd) = spec.check_cmd.clone() {
        let ws = request.workspace.clone();
        let cancel = request.cancel.clone();
        let pre = tokio::task::spawn_blocking(move || {
            meg_tools::bash::run_cancellable(
                &ws,
                &serde_json::json!({ "command": cmd, "timeout_seconds": 30 }),
                &cancel.0,
            )
        })
        .await?;
        if let Err(err) = pre {
            latest_feedback = Some(format!("Initial check failed before Round 1:\n{err}"));
        }
    }

    let start_round = state.rounds_used + 1;
    let end_round = spec.max_rounds;
    if start_round > end_round {
        spec.status = GoalStatus::BudgetExhausted;
        spec.save(&request.workspace)?;
        return Ok((
            all_outcomes,
            Some(format!(
                "Goal budget already spent ({}/{} rounds). Increase with /goal budget <n> or run /goal resume.",
                state.rounds_used, spec.max_rounds
            )),
        ));
    }

    emit_line(format!(
        "[goal] Starting autonomous verified loop (max {} rounds{})",
        spec.max_rounds,
        spec.check_cmd
            .as_deref()
            .map(|c| format!(", check: `{c}`"))
            .unwrap_or_default()
    ));

    for round in start_round..=end_round {
        if request.cancel.is_cancelled() {
            spec.status = GoalStatus::Paused;
            let _ = spec.save(&request.workspace);
            let _ = state.save(&request.workspace);
            return Ok((
                all_outcomes,
                Some(format!("Goal paused on cancellation at round {round}/{end_round}.")),
            ));
        }

        emit_line(format!("[goal] Round {round}/{end_round}..."));
        let round_prompt = goal::build_round_prompt(
            &spec,
            &state,
            round,
            latest_feedback.as_deref(),
        );
        let mut round_req = request.clone();
        round_req.goal = round_prompt;
        round_req.history = Vec::new(); // Fresh context per round; disk state carries memory.
        round_req.mode = meg_tui::Mode::Build;

        let mut round_extras = extras.clone();
        // Let the supervisor own check verification & cold-judge retries cleanly.
        round_extras.verify_cmd = None;
        round_extras.require_verify = false;
        round_extras.reviewer_model = None;
        if round_extras.max_steps.is_none() {
            round_extras.max_steps = Some(24);
        }

        let worker_res = run_request_detailed(
            round_req,
            tx.clone(),
            plane.clone(),
            round_extras,
        )
        .await;

        let (outcomes, answer_opt) = match worker_res {
            Ok((o, a, _tel)) => (o, a),
            Err(err) => {
                let err_str = err.to_string();
                if goal::is_unrecoverable_error(&err_str) {
                    spec.status = GoalStatus::Paused;
                    state.record_terminal(round, "PAUSED", &err_str, 0, "unrecoverable error");
                    let _ = spec.save(&request.workspace);
                    let _ = state.save(&request.workspace);
                    return Ok((
                        all_outcomes,
                        Some(format!(
                            "Goal paused after unrecoverable error in round {round}: {err_str}"
                        )),
                    ));
                }
                state.record_failure(GoalRoundFailure { round, verdict: "ERROR", reason: &err_str, failure_text: &err_str, tool_calls: 0, summary: "round errored", counts_as_rejection: true });
                let _ = state.save(&request.workspace);
                latest_feedback = Some(format!("Previous round errored:\n{err_str}"));
                if state.consecutive_stalls >= MAX_CONSECUTIVE_STALLS
                    || state.consecutive_rejections >= spec.max_rejections
                {
                    spec.status = GoalStatus::Blocked;
                    let _ = spec.save(&request.workspace);
                    return Ok((
                        all_outcomes,
                        Some(format!(
                            "Goal blocked after repeated round errors (round {round}/{end_round}): {err_str}"
                        )),
                    ));
                }
                continue;
            }
        };

        let tool_calls = outcomes
            .iter()
            .filter(|t| !matches!(t.action, meg_core::Action::Final { .. }))
            .count();
        let answer_text = answer_opt.unwrap_or_default();
        let summary_line = answer_text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("completed round")
            .trim()
            .to_string();
        all_outcomes.extend(outcomes);

        // 1. Deterministic Check: command (zero extra LLM cost, authoritative ground truth).
        let mut check_passed_summary: Option<String> = None;
        if let Some(cmd) = spec.check_cmd.clone() {
            let ws = request.workspace.clone();
            let cancel = request.cancel.clone();
            let check_res = tokio::task::spawn_blocking(move || {
                meg_tools::bash::run_cancellable(
                    &ws,
                    &serde_json::json!({ "command": cmd, "timeout_seconds": 30 }),
                    &cancel.0,
                )
            })
            .await?;
            match check_res {
                Ok(out) => {
                    check_passed_summary = Some(format!(
                        "Check `{}` exited 0: {}",
                        spec.check_cmd.as_deref().unwrap_or(""),
                        out.lines().take(5).collect::<Vec<_>>().join(" | ")
                    ));
                }
                Err(err) => {
                    let err_txt = err.to_string();
                    let check_reason = format!(
                        "Check failed: {}",
                        err_txt.lines().next().unwrap_or("non-zero exit")
                    );
                    state.record_failure(GoalRoundFailure {
                        round,
                        verdict: "NOT_YET_MET",
                        reason: &check_reason,
                        failure_text: &err_txt,
                        tool_calls,
                        summary: &summary_line,
                        counts_as_rejection: false,
                    });
                    let _ = state.save(&request.workspace);
                    emit_line(format!(
                        "[goal] Round {round}/{end_round}: Check failed (stalls {}/{})",
                        state.consecutive_stalls, MAX_CONSECUTIVE_STALLS
                    ));
                    if state.consecutive_stalls >= MAX_CONSECUTIVE_STALLS {
                        spec.status = GoalStatus::Blocked;
                        let _ = spec.save(&request.workspace);
                        return Ok((
                            all_outcomes,
                            Some(format!(
                                "Goal stalled after {} identical check failures (round {round}/{end_round}).\nLast check error:\n{err_txt}",
                                state.consecutive_stalls
                            )),
                        ));
                    }
                    if state.consecutive_no_progress >= MAX_CONSECUTIVE_NO_PROGRESS {
                        spec.status = GoalStatus::Blocked;
                        let _ = spec.save(&request.workspace);
                        return Ok((
                            all_outcomes,
                            Some(format!(
                                "Goal blocked: no tool actions for {} consecutive rounds while check still fails.\nLast check error:\n{err_txt}",
                                state.consecutive_no_progress
                            )),
                        ));
                    }
                    latest_feedback = Some(format!("Deterministic check failed:\n{err_txt}"));
                    continue;
                }
            }
        }

        // 2. If a deterministic Check: passed and no separate reviewer model is configured, accept MET.
        let verdict = if let Some(ref check_ok) = check_passed_summary {
            if request.reviewer_model.is_none() && extras.reviewer_model.is_none() {
                GoalVerdict::Met {
                    reason: check_ok.clone(),
                }
            } else {
                evaluate_goal_cold(
                    &request,
                    extras.reviewer_model.as_deref(),
                    &spec,
                    &answer_text,
                    Some(check_ok.as_str()),
                )
                .await?
            }
        } else {
            evaluate_goal_cold(
                &request,
                extras.reviewer_model.as_deref(),
                &spec,
                &answer_text,
                None,
            )
            .await?
        };

        match verdict {
            GoalVerdict::Met { reason } => {
                spec.status = GoalStatus::Completed;
                state.record_terminal(round, "MET", &reason, tool_calls, &summary_line);
                let _ = spec.save(&request.workspace);
                let _ = state.save(&request.workspace);
                emit_line(format!("[goal] MET in round {round}/{end_round}: {reason}"));
                return Ok((
                    all_outcomes,
                    Some(format!(
                        "Goal achieved in round {round}/{end_round}.\nVerified: {reason}\n\n{answer_text}"
                    )),
                ));
            }
            GoalVerdict::Impossible { reason } => {
                spec.status = GoalStatus::Impossible;
                state.record_terminal(round, "IMPOSSIBLE", &reason, tool_calls, &summary_line);
                let _ = spec.save(&request.workspace);
                let _ = state.save(&request.workspace);
                emit_line(format!("[goal] IMPOSSIBLE at round {round}/{end_round}: {reason}"));
                return Ok((
                    all_outcomes,
                    Some(format!(
                        "Goal stopped (IMPOSSIBLE) at round {round}/{end_round}: {reason}"
                    )),
                ));
            }
            GoalVerdict::NotYetMet { reason } => {
                state.record_failure(GoalRoundFailure {
                    round,
                    verdict: "NOT_YET_MET",
                    reason: &reason,
                    failure_text: &reason,
                    tool_calls,
                    summary: &summary_line,
                    counts_as_rejection: true,
                });
                let _ = state.save(&request.workspace);
                emit_line(format!(
                    "[goal] Round {round}/{end_round}: Not yet met (rejections {}/{}): {}",
                    state.consecutive_rejections, spec.max_rejections, reason
                ));
                if state.consecutive_rejections >= spec.max_rejections {
                    spec.status = GoalStatus::Blocked;
                    let _ = spec.save(&request.workspace);
                    return Ok((
                        all_outcomes,
                        Some(format!(
                            "Goal paused/blocked after {} consecutive evaluator rejections (round {round}/{end_round}).\nLast feedback: {reason}",
                            state.consecutive_rejections
                        )),
                    ));
                }
                if state.consecutive_stalls >= MAX_CONSECUTIVE_STALLS {
                    spec.status = GoalStatus::Blocked;
                    let _ = spec.save(&request.workspace);
                    return Ok((
                        all_outcomes,
                        Some(format!(
                            "Goal stalled after {} identical rejections (round {round}/{end_round}): {reason}",
                            state.consecutive_stalls
                        )),
                    ));
                }
                if state.consecutive_no_progress >= MAX_CONSECUTIVE_NO_PROGRESS {
                    spec.status = GoalStatus::Blocked;
                    let _ = spec.save(&request.workspace);
                    return Ok((
                        all_outcomes,
                        Some(format!(
                            "Goal blocked after {} consecutive no-progress rounds: {reason}",
                            state.consecutive_no_progress
                        )),
                    ));
                }
                latest_feedback = Some(format!("Cold evaluator verdict (NOT_YET_MET): {reason}"));
            }
        }
    }

    spec.status = GoalStatus::BudgetExhausted;
    let _ = spec.save(&request.workspace);
    let _ = state.save(&request.workspace);
    Ok((
        all_outcomes,
        Some(format!(
            "Goal paused: {}-round budget exhausted. Last status: {}",
            spec.max_rounds,
            state
                .last_reason
                .as_deref()
                .unwrap_or("objective not yet verified")
        )),
    ))
}

async fn evaluate_goal_cold(
    request: &meg_tui::RunRequest,
    extras_reviewer: Option<&str>,
    spec: &meg_core::goal::GoalSpec,
    worker_answer: &str,
    check_summary: Option<&str>,
) -> Result<meg_core::goal::GoalVerdict> {
    let judge_model = extras_reviewer
        .or(request.reviewer_model.as_deref())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(request.model.as_str());
    let (mut judge_shim, _) = build_role_shim(judge_model, request.provider.as_ref(), &request.base_url)?;
    judge_shim.tools = Vec::new();
    let diff_ctx = build_l3_review_context(&request.workspace, &[], check_summary);
    let messages = vec![
        meg_core::ChatMessage {
            role: "system".into(),
            content: "You are a strict, cold-context goal completion judge. You have ZERO builder history. \
                      Decide whether EVERY requirement of the standing GOAL is proven satisfied by the live evidence, diff, and worker report. \
                      Return ONLY JSON: {\"verdict\":\"MET\"|\"NOT_YET_MET\"|\"IMPOSSIBLE\",\"reason\":\"concise evidence-backed reason\"}. \
                      Use IMPOSSIBLE only if an external missing credential, missing tool, or contradictory constraint makes the goal impossible to achieve here.".into(),
        },
        meg_core::ChatMessage {
            role: "user".into(),
            content: format!(
                "STANDING GOAL:\n{}\n\nLATEST WORKER REPORT:\n{}\n\nLIVE WORKSPACE EVIDENCE:\n{}",
                spec.objective, worker_answer, diff_ctx
            ),
        },
    ];
    let mut ignore_cb = |_| {};
    let reply = judge_shim
        .chat_stream_cancellable(&messages, Some(&request.cancel), &mut ignore_cb)
        .await?;
    Ok(meg_core::goal::parse_goal_verdict(&reply))
}



fn build_role_shim(
    model_spec: &str,
    default_provider: Option<&meg_core::providers::ProviderProfile>,
    fallback_base_url: &str,
) -> Result<(ShimClient, Option<meg_core::providers::ProviderProfile>)> {
    let target = meg_core::providers::resolve_role_target_global(model_spec, default_provider)?;
    let mut client = if let Some(profile) = &target.provider {
        ShimClient::with_profile(profile)?
    } else {
        ShimClient::with(fallback_base_url.to_string(), target.model.clone())
    };
    client.model = target.model;
    Ok((client, target.provider))
}

fn run_git_capture(workspace: &std::path::Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        let head: String = text.chars().take(max_chars).collect();
        format!("{head}\n...[truncated {count} -> {max_chars} chars]")
    }
}

/// Build diff-aware review context (git status + unified git diff + untracked/non-git snapshots + verification evidence).
pub(crate) fn build_l3_review_context(
    workspace: &std::path::Path,
    edited_files: &[std::path::PathBuf],
    verify_summary: Option<&str>,
) -> String {
    const MAX_DIFF_CHARS: usize = 24_000;
    const MAX_STATUS_CHARS: usize = 4_000;
    const MAX_FALLBACK_FILES: usize = 24;
    const MAX_FILE_PREVIEW_CHARS: usize = 4_000;

    let mut sections = Vec::new();
    let mut covered_by_git_diff = std::collections::HashSet::new();

    if let Some(status) = run_git_capture(workspace, &["status", "--short"]) {
        sections.push(format!(
            "=== GIT STATUS ===\n{}",
            truncate_chars(&status, MAX_STATUS_CHARS)
        ));
    }

    let git_diff = run_git_capture(workspace, &["diff", "--no-color", "--unified=3", "HEAD"])
        .or_else(|| run_git_capture(workspace, &["diff", "--no-color", "--unified=3"]));
    if let Some(diff) = git_diff {
        for line in diff.lines() {
            if let Some(rest) = line.strip_prefix("+++ b/") {
                covered_by_git_diff.insert(rest.trim().to_string());
            }
        }
        sections.push(format!(
            "=== GIT DIFF ===\n{}",
            truncate_chars(&diff, MAX_DIFF_CHARS)
        ));
    }

    let mut fallback_files = String::new();
    let mut included = 0usize;
    let mut omitted = 0usize;
    for path in edited_files {
        let rel = path
            .strip_prefix(workspace)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if covered_by_git_diff.contains(&rel) {
            continue;
        }
        if included >= MAX_FALLBACK_FILES {
            omitted += 1;
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            let preview = truncate_chars(&text, MAX_FILE_PREVIEW_CHARS);
            let label = if covered_by_git_diff.is_empty() {
                "FILE"
            } else {
                "NEW/UNTRACKED FILE"
            };
            fallback_files.push_str(&format!("--- {label}: {rel} ---\n{preview}\n\n"));
            included += 1;
        }
    }
    if omitted > 0 {
        fallback_files.push_str(&format!(
            "[Note: {omitted} additional modified files omitted due to review budget]\n"
        ));
    }
    if !fallback_files.is_empty() {
        sections.push(format!("=== WORKSPACE FILE SNAPSHOTS ===\n{fallback_files}"));
    }

    if let Some(vs) = verify_summary.map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!(
            "=== VERIFICATION EVIDENCE ===\n{}",
            truncate_chars(vs, 4_000)
        ));
    } else {
        sections.push("=== VERIFICATION EVIDENCE ===\n(no verification command recorded)".into());
    }

    if sections.is_empty() {
        "(no source files modified)\n".into()
    } else {
        sections.join("\n\n")
    }
}

pub(crate) async fn run_cold_l3_reviewer(req: ColdReviewRequest<'_>) -> Result<String> {
    let (mut rev_shim, _) = build_role_shim(req.reviewer_model, req.provider.as_ref(), req.base_url)?;
    rev_shim.tools = Vec::new(); // Strictly read-only, tool-less fresh context.

    let diff_context = build_l3_review_context(req.workspace, req.edited_files, req.verify_summary);

    let messages = vec![
        meg_core::ChatMessage {
            role: "system".into(),
            content: "You are a cold, independent L3 code reviewer. You have ZERO builder history. Your default answer is REJECT unless the diff and verification evidence clearly satisfy the goal without bugs, stubs, regressions, or missing coverage. If critical diff context was truncated or verification evidence is missing for risky changes, REJECT and state what is missing. Respond ONLY with JSON: {\"verdict\":\"PASS\"|\"REJECT\",\"reason\":\"...\"}.".into(),
        },
        meg_core::ChatMessage {
            role: "user".into(),
            content: format!(
                "GOAL: {}\n\nCLAIMED COMPLETION: {}\n\n{}",
                req.goal, req.final_answer, diff_context
            ),
        },
    ];
    let mut ignore_cb = |_| {};
    let reply = rev_shim
        .chat_stream_cancellable(&messages, Some(req.cancel), &mut ignore_cb)
        .await?;
    let (verdict, reason) = parse_l3_reviewer_verdict(&reply);
    if verdict != "PASS" {
        anyhow::bail!("L3_REVIEWER_REJECTED ({}): {reason}", req.reviewer_model);
    }
    Ok("PASS".into())
}


pub(crate) fn parse_l3_reviewer_verdict(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    let verdict_val = serde_json::from_str::<serde_json::Value>(trimmed).ok().or_else(|| {
        trimmed
            .find('{')
            .and_then(|s| trimmed.rfind('}').map(|e| &trimmed[s..=e]))
            .and_then(|slice| serde_json::from_str::<serde_json::Value>(slice).ok())
    });
    if let Some(val) = verdict_val {
        let v = val
            .get("verdict")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_uppercase())
            .unwrap_or_else(|| "REJECT".into());
        let reason = val
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or(trimmed)
            .to_string();
        return (if v == "PASS" { "PASS".into() } else { "REJECT".into() }, reason);
    }
    // Strict plain-text fallback: accept only an explicit standalone PASS or VERDICT: PASS line.
    let explicit_pass = trimmed.eq_ignore_ascii_case("PASS")
        || trimmed.lines().any(|line| {
            let up = line.trim().to_ascii_uppercase();
            up == "VERDICT: PASS" || up == "VERDICT:PASS"
        });
    if explicit_pass {
        ("PASS".into(), trimmed.to_string())
    } else {
        ("REJECT".into(), trimmed.to_string())
    }
}


pub(crate) async fn run_request_detailed(
    request: meg_tui::RunRequest,
    tx: Option<Sender<RunnerMsg>>,
    plane: Option<Arc<meg_core::services::ServicePlane>>,
    extras: RunExtras,
) -> Result<(Vec<meg_core::TurnOutcome>, Option<String>, RunTelemetry)> {
    anyhow::ensure!(
        !request.model.trim().is_empty(),
        "No model selected. Connect a provider and choose /model first."
    );
    let (role_ui_cfg, _) = meg_tui::UserUiConfig::load(Some(&request.workspace));
    let mut role_models = serde_json::Map::new();
    if let Some(m) = role_ui_cfg.roles.researcher.as_ref().filter(|s| !s.trim().is_empty()) {
        role_models.insert("researcher".into(), serde_json::Value::String(m.clone()));
    }
    if let Some(m) = role_ui_cfg.roles.planner.as_ref().filter(|s| !s.trim().is_empty()) {
        role_models.insert("planner".into(), serde_json::Value::String(m.clone()));
    }
    if let Some(m) = request
        .reviewer_model
        .as_ref()
        .or(role_ui_cfg.roles.reviewer.as_ref())
        .filter(|s| !s.trim().is_empty())
    {
        role_models.insert("reviewer".into(), serde_json::Value::String(m.clone()));
    }
    let worker = serde_json::json!({
        "provider": request.provider,
        "model": request.model,
        "base_url": request.base_url,
        "effort": request.effort,
        "handoff_id": uuid::Uuid::new_v4().to_string(),
        "role_models": role_models,
    });
    let (mut shim, effective_provider) = build_role_shim(
        &request.model,
        request.provider.as_ref(),
        &request.base_url,
    )?;
    shim.reasoning_effort = if effective_provider.as_ref().is_none_or(|p| p.send_effort) {
        Some(if request.effort == "max" {
            "xhigh".into()
        } else {
            request.effort
        })
    } else {
        None
    };
    let mut catalog = serde_json::json!({});
    if let Some(plane) = &plane {
        let p = plane.clone();
        let workspace = request.workspace.clone();
        let cancel = request.cancel.clone();
        match tokio::task::spawn_blocking(move || {
            p.call(
                "runtime.catalog",
                serde_json::json!({"workspace":workspace}),
                &cancel,
            )
        })
        .await?
        {
            Ok(value) => {
                catalog = value["catalog"].clone();
            }
            Err(err) => {
                if request.cancel.is_cancelled() {
                    anyhow::bail!("Run cancelled");
                }
                let msg = format!(
                    "Control-plane catalog unavailable ({err}); continuing with native tools."
                );
                if let Some(tx) = &tx {
                    let _ = tx.send(RunnerMsg::Line(msg));
                } else {
                    eprintln!("[meg] warning: {msg}");
                }
            }
        }
    }
    // Catalog discovery belongs to the UI service. Configured endpoints can run
    // without a /models route and without downloading the catalog every turn.
    if effective_provider.is_none() {
        let models = tokio::select! {result=shim.models()=>result,_=request.cancel.cancelled()=>anyhow::bail!("Run cancelled")};
        if let Some(tx) = &tx {
            let _ = tx.send(RunnerMsg::Online(models.is_ok()));
            if let Ok(models) = models {
                let _ = tx.send(RunnerMsg::ModelList(models));
            }
        }
    }
    let freehand_mode = std::env::var("MEG_HARNESS_MODE")
        .map(|v| v.trim().eq_ignore_ascii_case("freehand"))
        .unwrap_or(false);
    let context_api = std::env::var("MEG_CONTEXT_API").as_deref() == Ok("1");
    let strict_core_six = std::env::var("MEG_CORE_SIX").as_deref() == Ok("1");
    let registry = Arc::new(if freehand_mode {
        ToolRegistry::with_freehand_cancellable(&request.workspace, request.cancel.0.clone())
    } else if strict_core_six {
        ToolRegistry::with_core_six_cancellable(&request.workspace, request.cancel.0.clone())
    } else {
        ToolRegistry::with_cancellation(&request.workspace, request.cancel.0.clone())
    });
    let interactive_chat = tx.is_some();
    let casual_chat = interactive_chat
        && meg_core::is_conversational_prompt(&request.goal)
        && request.attachments.is_empty();
    shim.tools = if casual_chat {
        Vec::new()
    } else {
        let mut specs = build_tool_specs(&registry, request.mode, &catalog, plane.is_some());
        if !interactive_chat {
            specs.retain(|s| s.name != "todo");
        }
        specs
    };
    let executor_shim = if let Some(exec_model) = &extras.executor_model {
        let (mut es, exec_profile) = build_role_shim(
            exec_model,
            request.provider.as_ref(),
            &request.base_url,
        )?;
        es.reasoning_effort = if exec_profile.as_ref().is_none_or(|p| p.send_effort) {
            shim.reasoning_effort.clone()
        } else {
            None
        };
        es.tools = shim.tools.clone();
        Some(es)
    } else {
        None
    };
    let max_steps = extras.max_steps.unwrap_or_else(default_max_steps);
    let targets = extract_finish_deliverables(&request.workspace, &request.goal, request.mode);
    let mut deliverable_guard =
        meg_tools::deliverable_guard::DeliverableGuard::from_goal(&request.workspace, &request.goal);
    deliverable_guard.target_paths = targets.iter().cloned().collect();
    let timeout_budget_secs = std::env::var("MEG_TIMEOUT_BUDGET_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v >= 60)
        .unwrap_or(1800);
    let max_transcript_chars = std::env::var("MEG_MAX_TRANSCRIPT_CHARS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v >= 16_000)
        .unwrap_or(140_000);
    let finish_hook = if freehand_mode || targets.is_empty() {
        None
    } else {
        Some(meg_core::finish_hook::FinishHookConfig {
            timeout_budget_secs,
            max_turns: max_steps as u64,
            simulated_elapsed_secs: None,
            target_deliverables: targets,
        })
    };
    let hooks = Arc::new(meg_tools::hooks::HookRegistry::load(&request.workspace));
    let max_verify_withholds = if hooks.stop.is_empty() {
        1u32
    } else {
        (1 + hooks.max_stop_blocks()) as u32
    };
    let loop_config = meg_core::LoopConfig {
        max_steps,
        workspace: Some(request.workspace.clone()),
        max_transcript_chars,
        finish_hook,
        native_tools: !shim.tools.is_empty(),
        user_attachments: request.attachments.clone(),
        timeout_budget_secs: Some(timeout_budget_secs),
        freehand_mode,
        context_api,
        interactive_chat,
        max_verify_withholds,
        ..meg_core::LoopConfig::default()
    };
    let receipt_workspace = request.workspace.clone();
    let receipt_mode = request.mode;
    let reviewer_provider = request.provider.clone();
    let reviewer_base_url = request.base_url.clone();
    let reviewer_cancel = request.cancel.clone();
    let planner_turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let executor_turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let consecutive_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sealed_manifest = Arc::new(
        meg_tools::deliverable_guard::SealedManifest::seal_protected_paths(&request.workspace),
    );
    let read_only_lock = Arc::new(meg_tools::deliverable_guard::ReadOnlyLock::new());
    if read_only_lock.check_stop_phrase(&request.goal) {
        anyhow::bail!("RING0_READ_ONLY_LOCK: stop phrase received; execution halted before any mutation");
    }
    let mut aepn_sup = meg_core::finish_hook::AepnSupervisor::new(max_steps as u32);
    aepn_sup.lock_contract();
    let aepn = Arc::new(std::sync::Mutex::new(aepn_sup));
    let edited_files = Arc::new(std::sync::Mutex::new(Vec::<std::path::PathBuf>::new()));
    let stub_baselines = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<std::path::PathBuf, Option<String>>::new()));
    let verify_passed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let engine = ShimEngine {
        plane,
        catalog,
        worker,
        shim,
        registry,
        tx,
        workspace: request.workspace,
        cancel: request.cancel,
        mode: request.mode,
        casual_chat,
        hooks,
        frozen_system_suffix: std::sync::OnceLock::new(),
        injected_rules: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        builtin_verify_withholds: std::sync::atomic::AtomicUsize::new(0),
        stop_hook_blocks: std::sync::atomic::AtomicUsize::new(0),
        next_tool: std::sync::atomic::AtomicUsize::new(1),
        guard: Arc::new(std::sync::Mutex::new(deliverable_guard)),
        read_only_lock,
        sealed: sealed_manifest.clone(),
        aepn: aepn.clone(),
        edited_files: edited_files.clone(),
        stub_baselines: stub_baselines.clone(),
        verify_cmd: extras.verify_cmd.clone(),
        require_verify: extras.require_verify,
        verify_passed: verify_passed.clone(),
        executor_shim,
        pair_mode: extras.pair_mode.clone(),
        turn_counter: std::sync::atomic::AtomicUsize::new(0),
        planner_turns: planner_turns.clone(),
        executor_turns: executor_turns.clone(),
        consecutive_failures,
    };
    let result = meg_core::run_loop_with_config(
        &engine,
        &request.goal,
        &request.history,
        &loop_config,
    )
    .await?;
    anyhow::ensure!(
        result.1.is_some(),
        "Turn budget exhausted after {max_steps} steps; no final answer was produced"
    );
    if !sealed_manifest.is_empty() {
        if let Err(tampered) = sealed_manifest.verify(&receipt_workspace) {
            let _ = sealed_manifest.restore_tampered(&receipt_workspace);
            anyhow::bail!(
                "SEALED_MANIFEST_VIOLATION: protected file(s) modified during run (restored): {}",
                tampered.join("; ")
            );
        }
    }
    // Hard post-loop check: never sign a green receipt if stubs remain or --verify-cmd still fails.
    if receipt_mode != meg_tui::Mode::Plan {
        let edited_snapshot = edited_files.lock().unwrap().clone();
        let stub_mode = crate::engine::anti_stub_mode();
        if stub_mode != "off" {
            let baselines_snapshot = stub_baselines.lock().unwrap().clone();
            let final_stubs = crate::engine::collect_anti_stub_delta_findings(&baselines_snapshot);
            if !final_stubs.is_empty() {
                if stub_mode == "observe" {
                    eprintln!(
                        "[meg] anti_stub observe at finish (non-blocking): {}",
                        final_stubs.join(" | ")
                    );
                } else {
                    anyhow::bail!(
                        "ANTI_STUB_VIOLATION: unresolved stub/false-zero code remained at finish: {}",
                        final_stubs.join(" | ")
                    );
                }
            }
        }
        if let Some(cmd) = &extras.verify_cmd {
            if !verify_passed.load(std::sync::atomic::Ordering::SeqCst) {
                let ws_v = receipt_workspace.clone();
                let cmd_v = cmd.clone();
                let final_check = tokio::task::spawn_blocking(move || {
                    meg_tools::bash::run(
                        &ws_v,
                        &serde_json::json!({ "command": cmd_v, "timeout_seconds": 30 }),
                    )
                })
                .await?;
                if let Err(err) = final_check {
                    anyhow::bail!("VERIFY_CMD_FAILED: external verification `{cmd}` did not pass: {err}");
                }
            }
        } else if extras.require_verify && !edited_snapshot.is_empty() && aepn.lock().unwrap().p_tests_green == 0 {
            anyhow::bail!(
                "AEPN_VERIFICATION_REQUIRED: code was edited without passing verification after the last edit"
            );
        }
    }
    let mut reviewer_verdict_out: Option<String> = None;
    if receipt_mode != meg_tui::Mode::Plan {
        let mutated = !edited_files.lock().unwrap().is_empty() || result.0.iter().any(|t| match &t.action {
            meg_core::Action::Tool { tool, .. } => {
                matches!(tool.as_str(), "write_file" | "edit_file")
            }
            meg_core::Action::Batch { calls, .. } => calls
                .iter()
                .any(|(tool, _)| matches!(tool.as_str(), "write_file" | "edit_file")),
            _ => false,
        });
        if mutated {
            let edited_now = edited_files.lock().unwrap().clone();
            let aepn_tests_green = aepn.lock().unwrap().p_tests_green;
            let real_checks_passed = extras.verify_cmd.is_some() || aepn_tests_green > 0;
            let verify_summary = match (&extras.verify_cmd, aepn_tests_green) {
                (Some(cmd), _) => format!("external verify_cmd passed: {cmd}"),
                (None, n) if n > 0 => format!("in-loop verification commands passed: {n}"),
                _ => "no verification command ran".to_string(),
            };
            // Cold cross-model L3 reviewer runs before signing .meg/receipt.json
            if let Some(rev_model) = &extras.reviewer_model {
                let verdict = run_cold_l3_reviewer(ColdReviewRequest {
                    provider: &reviewer_provider,
                    base_url: &reviewer_base_url,
                    reviewer_model: rev_model,
                    workspace: &receipt_workspace,
                    goal: &request.goal,
                    edited_files: &edited_now,
                    final_answer: result.1.as_deref().unwrap_or(""),
                    verify_summary: Some(&verify_summary),
                    cancel: &reviewer_cancel,
                })
                .await?;
                let _ = aepn.lock().unwrap().record_critic_approved();
                reviewer_verdict_out = Some(verdict);
            }
            let receipt_meta = meg_tools::ledger::ReceiptMeta {
                verify_cmd: extras.verify_cmd.clone(),
                reviewer_verdict: reviewer_verdict_out.clone(),
                edited_count: edited_now.len(),
            };
            let receipt_key = meg_tools::ledger::receipt_key_from_env();
            meg_tools::ledger::write_receipt_with_options(
                &receipt_workspace,
                "meg-run",
                real_checks_passed,
                &receipt_meta,
                receipt_key.as_deref(),
            )?;
        }
    }
    let telemetry = RunTelemetry {
        planner_turns: planner_turns.load(std::sync::atomic::Ordering::SeqCst),
        executor_turns: executor_turns.load(std::sync::atomic::Ordering::SeqCst),
        reviewer_verdict: reviewer_verdict_out,
    };
    Ok((result.0, result.1, telemetry))
}


pub(crate) fn default_max_steps() -> usize {
    std::env::var("MEG_MAX_STEPS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 200))
        .unwrap_or(40)
}


pub(crate) fn start_plane() -> Result<Arc<meg_core::services::ServicePlane>> {
    Ok(meg_core::services::ServicePlane::native())
}

pub(crate) async fn run_worker() -> Result<()> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= 1024 * 1024, "Worker request is too large");
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    let state = WorkstationState {
        cwd: value["workspace"]
            .as_str()
            .context("Worker needs a workspace")?
            .into(),
        model: value["model"].as_str().unwrap_or_default().into(),
        provider: serde_json::from_value(value["provider"].clone())?,
        mode: meg_tui::Mode::Plan,
        effort: value["effort"].as_str().unwrap_or("medium").into(),
        ..Default::default()
    };
    let mut request = state.run_request(
        value["goal"]
            .as_str()
            .context("Worker needs a goal")?
            .into(),
    );
    if let Some(url) = value["base_url"].as_str() {
        request.base_url = url.into();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let result = run_request(request, Some(tx)).await;
    let mut usage = meg_tui::session::Usage::default();
    for event in rx.try_iter() {
        match event {
            RunnerMsg::StreamStart => usage.requests += 1,
            RunnerMsg::Usage {
                input,
                output,
                cached,
            } => {
                usage.input_tokens += input;
                usage.output_tokens += output;
                usage.cached_tokens += cached;
                usage.reported_requests += 1;
            }
            _ => {}
        }
    }
    let output = match result {
        Ok((_, Some(answer))) => serde_json::json!({"answer":answer,"usage":usage}),
        Ok(_) => serde_json::json!({"error":"Worker produced no final answer"}),
        Err(error) => serde_json::json!({"error":error.to_string()}),
    };
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}


pub(crate) fn detect_git_branch(workspace: &Path) -> String {
    std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}


pub(crate) fn meg_tui_clock() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{:02}:{:02} UTC", (secs / 3600) % 24, (secs / 60) % 60)
}


/// Executes a goal with the workspace's saved local/cloud connection settings.
pub(crate) async fn run_goal_headless(workspace: &Path, goal: &str, options: &TuiOptions) -> Result<()> {
    if !options.json_output {
        println!("MEG (rust) \u{2502} goal: {goal}\n");
    }
    anyhow::ensure!(
        std::env::var("MEG_OFFLINE").as_deref() != Ok("1"),
        "MEG_OFFLINE=1: inference is disabled; no provider was contacted"
    );
    let store = meg_core::providers::ProviderStore::global();
    let settings = store.load()?;
    let provider = if std::env::var_os("MEG_TUI_BASE_URL").is_some() {
        Some(meg_core::providers::ProviderProfile::environment())
    } else {
        settings
            .profiles
            .iter()
            .find(|p| p.id == settings.active)
            .cloned()
    };
    let model = std::env::var("MEG_TUI_MODEL")
        .ok()
        .or_else(|| provider.as_ref().map(|p| p.default_model.clone()))
        .unwrap_or_default();
    let mut state = WorkstationState {
        cwd: meg_tui::friendly_path(workspace),
        providers: settings.profiles,
        provider,
        model,
        ..Default::default()
    };
    if std::env::var_os("MEG_TUI_BASE_URL").is_none()
        && workspace.join(".meg/tui/preferences.json").is_file()
    {
        meg_tui::session::SessionStore::open(workspace)?.restore_preferences(&mut state)?;
    }
    if let Ok(model) = std::env::var("MEG_TUI_MODEL") {
        if !model.trim().is_empty() {
            state.select_model(model);
        }
    }
    if let Some(model) = &options.model {
        state.select_model(model.clone());
    }
    if let Some(effort) = &options.effort {
        state.select_effort(effort.clone());
    }
    if let Some(pinned) = &options.pinned_model {
        state.select_model(pinned.clone());
        anyhow::ensure!(
            state.model == *pinned,
            "PINNED_MODEL_VIOLATION: expected '{pinned}', resolved '{}'",
            state.model
        );
    }
    if options.core_six {
        std::env::set_var("MEG_CORE_SIX", "1");
    }
    if options.delegent {
        std::env::set_var("MEG_DELEGENT", "1");
    }
    if let Some(spec) = &options.subagent_model {
        std::env::set_var("MEG_SUBAGENT_MODEL", spec);
    }
    let plane = if std::env::var("MEG_NO_PLANE").as_deref() == Ok("1")
        || std::env::var("MEG_PLANE_DISABLED").as_deref() == Ok("1")
    {
        None
    } else {
        Some(start_plane()?)
    };
    let (outcomes, final_answer, telemetry) = run_request_detailed(
        state.run_request(goal.into()),
        None,
        plane,
        RunExtras {
            max_steps: options.max_steps,
            verify_cmd: options.verify_cmd.clone(),
            require_verify: options.require_verify
                || std::env::var("MEG_REQUIRE_VERIFY").as_deref() == Ok("1"),
            pair_mode: options.pair_mode.clone(),
            executor_model: options.executor_model.clone(),
            reviewer_model: options.reviewer_model.clone(),
        },
    )
    .await?;
    let (terminal_status, exit_code) =
        classify_run_terminal_state(&outcomes, final_answer.as_deref());
    let receipt_path = workspace.join(".meg").join("receipt.json");
    let state_path = write_meg_state(
        workspace,
        terminal_status,
        exit_code,
        serde_json::json!({
            "mode": "run",
            "goal": goal,
            "model": state.model,
            "pinned_model": options.pinned_model,
            "delegent": options.delegent,
            "subagent_model": options.subagent_model,
            "turns": outcomes.len(),
            "planner_turns": telemetry.planner_turns,
            "executor_turns": telemetry.executor_turns,
            "reviewer_verdict": telemetry.reviewer_verdict,
            "receipt_path": if receipt_path.is_file() { Some(receipt_path.display().to_string()) } else { None },
        }),
    )?;

    if options.json_output {
        let receipt_json: Option<serde_json::Value> = if receipt_path.is_file() {
            std::fs::read_to_string(&receipt_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
        } else {
            None
        };
        let payload = serde_json::json!({
            "ok": final_answer.is_some(),
            "status": terminal_status,
            "exit_code": exit_code,
            "state_path": state_path.display().to_string(),
            "goal": goal,
            "model": state.model,
            "pinned_model": options.pinned_model,
            "pair_mode": options.pair_mode,
            "executor_model": options.executor_model,
            "reviewer_model": options.reviewer_model,
            "delegent": options.delegent,
            "subagent_model": options.subagent_model,
            "planner_turns": telemetry.planner_turns,
            "executor_turns": telemetry.executor_turns,
            "reviewer_verdict": telemetry.reviewer_verdict,
            "turns": outcomes.len(),
            "receipt_path": if receipt_path.is_file() { Some(receipt_path.display().to_string()) } else { None },
            "receipt": receipt_json,
            "final_answer": final_answer,
        });
        println!("{}", serde_json::to_string(&payload)?);
        if final_answer.is_none() {
            if terminal_status == "STALL" {
                anyhow::bail!("RUN_STALLED: repeated identical turns without a final answer");
            }
            anyhow::bail!("RUN_BUDGET_EXHAUSTED: Budget exhausted without a final answer");
        }
        return Ok(());
    }
    for (i, o) in outcomes.iter().enumerate() {
        match &o.action {
            meg_core::Action::Tool { tool, .. } => {
                println!(
                    "[{i}] {tool} -> {:.120}",
                    o.observation.as_deref().unwrap_or("")
                );
            }
            meg_core::Action::Batch { calls, .. } => {
                println!("[{i}] batch of {} calls", calls.len());
            }
            meg_core::Action::Final { answer, .. } => {
                println!("[{i}] final: {:.120}", answer);
            }
            meg_core::Action::Unknown(_) => println!("[{i}] unparseable turn"),
        }
    }
    match final_answer {
        Some(answer) => println!("\nFINAL: {answer}"),
        None if terminal_status == "STALL" => {
            anyhow::bail!("RUN_STALLED: repeated identical turns without a final answer")
        }
        None => anyhow::bail!("RUN_BUDGET_EXHAUSTED: Budget exhausted without a final answer"),
    }
    Ok(())
}

pub(crate) const EXIT_CODE_GREEN: i32 = 0;
pub(crate) const EXIT_CODE_BUDGET: i32 = 2;
pub(crate) const EXIT_CODE_STALL: i32 = 3;
pub(crate) const EXIT_CODE_CHECK_CANNOT_FAIL: i32 = 4;

pub(crate) fn classify_terminal_signatures(sigs: &[String], has_final: bool) -> (&'static str, i32) {
    if has_final {
        return ("GREEN", EXIT_CODE_GREEN);
    }
    if sigs.len() >= 3 {
        let tail = &sigs[sigs.len() - 3..];
        if tail[0] == tail[1] && tail[1] == tail[2] {
            return ("STALL", EXIT_CODE_STALL);
        }
    }
    ("BUDGET", EXIT_CODE_BUDGET)
}

pub(crate) fn classify_run_terminal_state(
    outcomes: &[meg_core::TurnOutcome],
    final_answer: Option<&str>,
) -> (&'static str, i32) {
    let sigs: Vec<String> = outcomes
        .iter()
        .map(|o| match &o.action {
            meg_core::Action::Tool { tool, .. } => format!(
                "tool:{tool}:{}",
                crate::loop_cmd::mask_failure_fingerprint(o.observation.as_deref().unwrap_or(""))
            ),
            meg_core::Action::Batch { calls, .. } => format!(
                "batch:{}:{}",
                calls.len(),
                crate::loop_cmd::mask_failure_fingerprint(o.observation.as_deref().unwrap_or(""))
            ),
            meg_core::Action::Final { .. } => "final".to_string(),
            meg_core::Action::Unknown(_) => "unknown".to_string(),
        })
        .collect();
    classify_terminal_signatures(&sigs, final_answer.is_some())
}

pub(crate) fn write_meg_state(
    workspace: &std::path::Path,
    status: &str,
    exit_code: i32,
    details: serde_json::Value,
) -> Result<std::path::PathBuf> {
    let meg_dir = workspace.join(".meg");
    std::fs::create_dir_all(&meg_dir)?;
    let state_path = meg_dir.join("state.json");
    let updated_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut doc = serde_json::Map::new();
    doc.insert("schema_version".into(), serde_json::json!(1));
    doc.insert("status".into(), serde_json::json!(status));
    doc.insert("exit_code".into(), serde_json::json!(exit_code));
    doc.insert("updated_at_ms".into(), serde_json::json!(updated_at_ms));
    if let Some(obj) = details.as_object() {
        for (k, v) in obj {
            doc.insert(k.clone(), v.clone());
        }
    }
    let bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(doc))?;
    let tmp = meg_dir.join(format!("state.json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, &bytes)?;
    if std::fs::rename(&tmp, &state_path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(&state_path, &bytes)?;
    }
    Ok(state_path)
}

#[cfg(test)]
mod phase7a_tests {
    use super::*;

    #[test]
    fn phase7a_terminal_state_classifier_and_meg_state_json() {
        assert_eq!(classify_terminal_signatures(&[], true), ("GREEN", EXIT_CODE_GREEN));
        assert_eq!(
            classify_terminal_signatures(&["a".into(), "b".into(), "c".into()], false),
            ("BUDGET", EXIT_CODE_BUDGET)
        );
        assert_eq!(
            classify_terminal_signatures(&["a".into(), "x".into(), "x".into(), "x".into()], false),
            ("STALL", EXIT_CODE_STALL)
        );

        let ws = std::env::temp_dir().join(format!("meg-state-json-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let path = write_meg_state(
            &ws,
            "STALL",
            EXIT_CODE_STALL,
            serde_json::json!({"mode": "run", "turns": 5}),
        )
        .unwrap();
        assert_eq!(path, ws.join(".meg").join("state.json"));
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed["status"], "STALL");
        assert_eq!(parsed["exit_code"], 3);
        assert_eq!(parsed["turns"], 5);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn phase7a_cli_parses_delegent_and_subagent_model_flags() {
        let run_args: Vec<String> = [
            "meg",
            "run",
            "--delegent",
            "--subagent-model",
            "ollama:qwen2.5-coder:7b",
            "audit",
            "repo",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (goal, run_opts) = crate::cli::parse_run_options(&run_args).unwrap();
        assert_eq!(goal, "audit repo");
        assert!(run_opts.delegent);
        assert_eq!(run_opts.subagent_model.as_deref(), Some("ollama:qwen2.5-coder:7b"));

        let tui_args: Vec<String> = [
            "meg",
            "tui",
            "--delegent",
            "--ui",
            "pro",
            "--pair-mode",
            "devin_fusion",
            "--subagent-model",
            "lmstudio:qwen-7b",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let tui_opts = crate::cli::parse_tui_options(&tui_args).unwrap();
        assert!(tui_opts.delegent);
        assert_eq!(tui_opts.ui_mode.as_deref(), Some("pro"));
        assert_eq!(tui_opts.pair_mode.as_deref(), Some("devin_fusion"));
        assert_eq!(tui_opts.subagent_model.as_deref(), Some("lmstudio:qwen-7b"));
        assert!(tui_opts.resume.is_none());
    }
}

