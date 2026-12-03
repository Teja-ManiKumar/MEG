//! Outer Aegis Orchestrator (`meg orchestrate`):
//! Keeps the inner v0.3 worker lean while enforcing hard outer engineering rails:
//! - Goal -> validated Work Package DAG (`.meg/dag.json`)
//! - Crash-resumable checkpoints (`.meg/aegis_state.json`) & append-only EventLedger
//! - Worktree-isolated execution with fresh context per WP (zero context rot)
//! - Hard outer CI gates: SealedManifest tamper check, deliverables check, verify_cmd,
//!   HMAC receipt verification, and atomic commit/merge back to the base branch.

use anyhow::{bail, Context, Result};
use meg_tools::deliverable_guard::SealedManifest;
use meg_tools::ledger::{EventLedger, ReceiptMeta};
use meg_tools::worktree::WorktreeLease;
use meg_tui::WorkstationState;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cli::TuiOptions;
use crate::loop_cmd::mask_failure_fingerprint;
use crate::runner::{run_request_detailed, start_plane, write_meg_state, RunExtras};

const DEFAULT_DAG_REL: &str = ".meg/dag.json";
const DEFAULT_STATE_REL: &str = ".meg/aegis_state.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AegisDag {
    #[serde(default = "default_version")]
    pub(crate) version: u32,
    pub(crate) goal: String,
    #[serde(default)]
    pub(crate) global_verify_cmd: Option<String>,
    #[serde(default = "default_true")]
    pub(crate) use_worktrees: bool,
    pub(crate) work_packages: Vec<WorkPackage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WorkPackage {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) goal: String,
    #[serde(default)]
    pub(crate) depends_on: Vec<String>,
    #[serde(default)]
    pub(crate) deliverables: Vec<String>,
    #[serde(default)]
    pub(crate) verify_cmd: Option<String>,
    #[serde(default)]
    pub(crate) sealed_paths: Vec<String>,
    #[serde(default)]
    pub(crate) max_steps: Option<usize>,
    #[serde(default = "default_retries")]
    pub(crate) max_retries: usize,
    #[serde(default)]
    pub(crate) harness_mode: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WpStatus {
    Pending,
    Running,
    Verified,
    Failed,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WpRecord {
    pub(crate) id: String,
    pub(crate) status: WpStatus,
    pub(crate) attempts: usize,
    #[serde(default)]
    pub(crate) last_error: Option<String>,
    #[serde(default)]
    pub(crate) handoff_summary: Option<String>,
    #[serde(default)]
    pub(crate) commit_sha: Option<String>,
    #[serde(default)]
    pub(crate) receipt_verified: bool,
    #[serde(default)]
    pub(crate) updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AegisState {
    pub(crate) dag_path: String,
    pub(crate) goal: String,
    pub(crate) status: String,
    pub(crate) global_verify_passed: bool,
    pub(crate) packages: BTreeMap<String, WpRecord>,
    pub(crate) updated_at_ms: u64,
}

pub(crate) enum OrchestrateAction {
    Init {
        goal: String,
        out_path: PathBuf,
        template_only: bool,
    },
    Validate {
        dag_path: PathBuf,
    },
    Status {
        state_path: PathBuf,
    },
    Run {
        dag_path: PathBuf,
        no_worktree: bool,
        retry_failed: bool,
        fail_fast: bool,
    },
}

pub(crate) struct OrchestrateOptions {
    pub(crate) action: OrchestrateAction,
    pub(crate) base: TuiOptions,
}

fn default_version() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

fn default_retries() -> usize {
    2
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn is_valid_wp_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl AegisDag {
    /// Validates WP IDs, dependency existence, and acyclicity, returning deterministic topological order.
    pub(crate) fn validate_and_topo_order(&self) -> Result<Vec<String>> {
        anyhow::ensure!(!self.goal.trim().is_empty(), "DAG `goal` must be non-empty");
        anyhow::ensure!(
            !self.work_packages.is_empty(),
            "DAG must contain at least one work package"
        );

        let mut index_by_id: BTreeMap<&str, usize> = BTreeMap::new();
        for (idx, wp) in self.work_packages.iter().enumerate() {
            anyhow::ensure!(
                is_valid_wp_id(&wp.id),
                "Invalid work package id `{}` (must be 1..=64 ASCII alphanumeric, `-`, or `_`)",
                wp.id
            );
            anyhow::ensure!(
                !wp.goal.trim().is_empty(),
                "Work package `{}` must have a non-empty goal",
                wp.id
            );
            if index_by_id.insert(wp.id.as_str(), idx).is_some() {
                bail!("Duplicate work package id `{}`", wp.id);
            }
            if let Some(ref mode) = wp.harness_mode {
                anyhow::ensure!(
                    matches!(mode.as_str(), "guided" | "freehand"),
                    "Work package `{}` has invalid harness_mode `{mode}` (expected guided|freehand)",
                    wp.id
                );
            }
        }

        let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
        let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for wp in &self.work_packages {
            indegree.insert(wp.id.as_str(), 0);
            children.entry(wp.id.as_str()).or_default();
        }
        for wp in &self.work_packages {
            let mut seen_deps = BTreeSet::new();
            for dep in &wp.depends_on {
                anyhow::ensure!(
                    dep != &wp.id,
                    "Work package `{}` cannot depend on itself",
                    wp.id
                );
                anyhow::ensure!(
                    index_by_id.contains_key(dep.as_str()),
                    "Work package `{}` depends on unknown id `{dep}`",
                    wp.id
                );
                if seen_deps.insert(dep.as_str()) {
                    *indegree.get_mut(wp.id.as_str()).unwrap() += 1;
                    children.entry(dep.as_str()).or_default().push(wp.id.as_str());
                }
            }
        }

        let mut queue: VecDeque<&str> = indegree
            .iter()
            .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
            .collect();
        let mut order: Vec<String> = Vec::with_capacity(self.work_packages.len());
        while let Some(id) = queue.pop_front() {
            order.push(id.to_string());
            if let Some(nexts) = children.get(id) {
                for &child in nexts {
                    let deg = indegree.get_mut(child).unwrap();
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(child);
                    }
                }
            }
        }

        if order.len() != self.work_packages.len() {
            let stuck: Vec<&str> = indegree
                .iter()
                .filter_map(|(&id, &deg)| (deg > 0).then_some(id))
                .collect();
            bail!("Cycle detected in DAG involving work packages: {}", stuck.join(", "));
        }
        Ok(order)
    }

    pub(crate) fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read DAG file {}", path.display()))?;
        let dag: Self = serde_json::from_str(&raw)
            .with_context(|| format!("Invalid DAG JSON in {}", path.display()))?;
        dag.validate_and_topo_order()?;
        Ok(dag)
    }
}

impl AegisState {
    pub(crate) fn init_or_resume(
        dag: &AegisDag,
        dag_path: &Path,
        state_path: &Path,
        retry_failed: bool,
    ) -> Result<Self> {
        let mut state = if state_path.is_file() {
            let raw = std::fs::read_to_string(state_path)?;
            serde_json::from_str::<Self>(&raw).unwrap_or_else(|_| Self::fresh(dag, dag_path))
        } else {
            Self::fresh(dag, dag_path)
        };

        state.dag_path = dag_path.display().to_string();
        state.goal = dag.goal.clone();
        state.status = "running".to_string();
        state.updated_at_ms = now_ms();

        for wp in &dag.work_packages {
            let entry = state.packages.entry(wp.id.clone()).or_insert_with(|| WpRecord {
                id: wp.id.clone(),
                status: WpStatus::Pending,
                attempts: 0,
                last_error: None,
                handoff_summary: None,
                commit_sha: None,
                receipt_verified: false,
                updated_at_ms: now_ms(),
            });
            // Recover cleanly from interrupted runs.
            if entry.status == WpStatus::Running {
                entry.status = WpStatus::Pending;
                entry.last_error = Some("Recovered from interrupted prior run".into());
            } else if retry_failed && matches!(entry.status, WpStatus::Failed | WpStatus::Blocked) {
                entry.status = WpStatus::Pending;
                entry.last_error = None;
            }
        }
        Ok(state)
    }

    fn fresh(dag: &AegisDag, dag_path: &Path) -> Self {
        let mut packages = BTreeMap::new();
        for wp in &dag.work_packages {
            packages.insert(
                wp.id.clone(),
                WpRecord {
                    id: wp.id.clone(),
                    status: WpStatus::Pending,
                    attempts: 0,
                    last_error: None,
                    handoff_summary: None,
                    commit_sha: None,
                    receipt_verified: false,
                    updated_at_ms: now_ms(),
                },
            );
        }
        Self {
            dag_path: dag_path.display().to_string(),
            goal: dag.goal.clone(),
            status: "running".to_string(),
            global_verify_passed: false,
            packages,
            updated_at_ms: now_ms(),
        }
    }

    pub(crate) fn save_atomic(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Marks any pending WP whose prerequisite failed/blocked as `Blocked`.
    pub(crate) fn propagate_blocked(&mut self, dag: &AegisDag, topo: &[String]) {
        let by_id: BTreeMap<&str, &WorkPackage> =
            dag.work_packages.iter().map(|w| (w.id.as_str(), w)).collect();
        for id in topo {
            let Some(wp) = by_id.get(id.as_str()) else {
                continue;
            };
            let is_pending = self
                .packages
                .get(id)
                .is_some_and(|r| r.status == WpStatus::Pending);
            if !is_pending {
                continue;
            }
            let failed_dep = wp.depends_on.iter().find(|dep| {
                self.packages
                    .get(dep.as_str())
                    .is_some_and(|r| matches!(r.status, WpStatus::Failed | WpStatus::Blocked))
            });
            if let Some(dep_id) = failed_dep {
                if let Some(rec) = self.packages.get_mut(id) {
                    rec.status = WpStatus::Blocked;
                    rec.last_error = Some(format!("Blocked by failed prerequisite `{dep_id}`"));
                    rec.updated_at_ms = now_ms();
                }
            }
        }
    }

    /// Returns the next ready WP in topological order (all `depends_on` are `Verified`).
    pub(crate) fn next_ready_wp(&self, dag: &AegisDag, topo: &[String]) -> Option<String> {
        let by_id: BTreeMap<&str, &WorkPackage> =
            dag.work_packages.iter().map(|w| (w.id.as_str(), w)).collect();
        for id in topo {
            let Some(rec) = self.packages.get(id) else {
                continue;
            };
            if rec.status != WpStatus::Pending {
                continue;
            }
            let Some(wp) = by_id.get(id.as_str()) else {
                continue;
            };
            let deps_ready = wp.depends_on.iter().all(|dep| {
                self.packages
                    .get(dep)
                    .is_some_and(|r| r.status == WpStatus::Verified)
            });
            if deps_ready {
                return Some(id.clone());
            }
        }
        None
    }
}

pub(crate) fn parse_orchestrate_options(args: &[String]) -> Result<OrchestrateOptions> {
    let sub = args
        .get(2)
        .map(String::as_str)
        .context("meg orchestrate requires a subcommand: init | validate | run | status")?;

    let mut base = TuiOptions::default();
    let mut out_path = PathBuf::from(DEFAULT_DAG_REL);
    let mut template_only = false;
    let mut no_worktree = false;
    let mut retry_failed = false;
    let mut fail_fast = false;

    let mut i = 3;
    let mut positional: Vec<String> = Vec::new();
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                positional.extend(args[i + 1..].iter().cloned());
                break;
            }
            "--json" => {
                base.json_output = true;
                i += 1;
            }
            "--template" => {
                template_only = true;
                i += 1;
            }
            "--no-worktree" => {
                no_worktree = true;
                i += 1;
            }
            "--retry-failed" => {
                retry_failed = true;
                i += 1;
            }
            "--fail-fast" => {
                fail_fast = true;
                i += 1;
            }
            "--core-six" => {
                base.core_six = true;
                i += 1;
            }
            "--delegent" => {
                base.delegent = true;
                i += 1;
            }
            "-C" | "--cd" | "-m" | "--model" | "--pinned-model" | "--effort" | "--max-steps"
            | "--pair-mode" | "--executor-model" | "--reviewer-model" | "--subagent-model"
            | "--out" => {
                let flag = &args[i];
                let value = args
                    .get(i + 1)
                    .context(format!("{flag} requires a value"))?;
                anyhow::ensure!(!value.is_empty(), "{flag} requires a non-empty value");
                match flag.as_str() {
                    "-C" | "--cd" => base.cwd = Some(value.into()),
                    "-m" | "--model" => base.model = Some(value.clone()),
                    "--pinned-model" => {
                        base.pinned_model = Some(value.clone());
                        base.model = Some(value.clone());
                    }
                    "--effort" => {
                        anyhow::ensure!(
                            matches!(value.as_str(), "low" | "medium" | "high" | "max"),
                            "Effort must be low, medium, high or max"
                        );
                        base.effort = Some(value.clone());
                    }
                    "--max-steps" => {
                        let n: usize = value.parse().context("--max-steps requires integer 1..=200")?;
                        anyhow::ensure!((1..=200).contains(&n), "--max-steps must be 1..=200");
                        base.max_steps = Some(n);
                    }
                    "--pair-mode" => {
                        anyhow::ensure!(
                            matches!(value.as_str(), "devin_fusion" | "antigravity_orchestrator"),
                            "--pair-mode must be 'devin_fusion' or 'antigravity_orchestrator'"
                        );
                        base.pair_mode = Some(value.clone());
                    }
                    "--executor-model" => base.executor_model = Some(value.clone()),
                    "--reviewer-model" => base.reviewer_model = Some(value.clone()),
                    "--subagent-model" => base.subagent_model = Some(value.clone()),
                    "--out" => out_path = PathBuf::from(value),
                    _ => {}
                }
                i += 2;
            }
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }

    let action = match sub {
        "init" => {
            let goal = positional.join(" ").trim().to_string();
            anyhow::ensure!(!goal.is_empty(), "meg orchestrate init requires a <goal>");
            OrchestrateAction::Init {
                goal,
                out_path,
                template_only,
            }
        }
        "validate" => {
            let dag_path = positional
                .first()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_DAG_REL));
            OrchestrateAction::Validate { dag_path }
        }
        "status" => {
            let state_path = positional
                .first()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_REL));
            OrchestrateAction::Status { state_path }
        }
        "run" => {
            let dag_path = positional
                .first()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_DAG_REL));
            OrchestrateAction::Run {
                dag_path,
                no_worktree,
                retry_failed,
                fail_fast,
            }
        }
        other => bail!(
            "Unknown orchestrate subcommand `{other}` (expected: init | validate | run | status)"
        ),
    };

    Ok(OrchestrateOptions { action, base })
}

pub(crate) async fn run_orchestrate_command(
    workspace: &Path,
    options: &OrchestrateOptions,
) -> Result<()> {
    match &options.action {
        OrchestrateAction::Validate { dag_path } => {
            let resolved = resolve_rel(workspace, dag_path);
            let dag = AegisDag::load(&resolved)?;
            let topo = dag.validate_and_topo_order()?;
            if options.base.json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "dag_path": resolved.display().to_string(),
                        "work_packages": topo.len(),
                        "topological_order": topo,
                    }))?
                );
            } else {
                println!(
                    "DAG valid ({} work packages): {}",
                    topo.len(),
                    topo.join(" -> ")
                );
            }
            Ok(())
        }
        OrchestrateAction::Status { state_path } => {
            let resolved = resolve_rel(workspace, state_path);
            if !resolved.is_file() {
                bail!("No orchestrator state found at {}", resolved.display());
            }
            let raw = std::fs::read_to_string(&resolved)?;
            if options.base.json_output {
                println!("{raw}");
            } else {
                let st: AegisState = serde_json::from_str(&raw)?;
                println!("Aegis status: {} (global_verify={})", st.status, st.global_verify_passed);
                for rec in st.packages.values() {
                    println!(
                        "  - {:<20} {:<10} attempts={} receipt={} {}",
                        rec.id,
                        format!("{:?}", rec.status).to_lowercase(),
                        rec.attempts,
                        rec.receipt_verified,
                        rec.last_error.as_deref().unwrap_or("")
                    );
                }
            }
            Ok(())
        }
        OrchestrateAction::Init {
            goal,
            out_path,
            template_only,
        } => {
            let resolved = resolve_rel(workspace, out_path);
            let dag = if *template_only {
                AegisDag {
                    version: 1,
                    goal: goal.clone(),
                    global_verify_cmd: None,
                    use_worktrees: is_git_repo_with_head(workspace),
                    work_packages: vec![WorkPackage {
                        id: "wp-01".into(),
                        title: "Initial implementation".into(),
                        goal: goal.clone(),
                        depends_on: Vec::new(),
                        deliverables: Vec::new(),
                        verify_cmd: None,
                        sealed_paths: Vec::new(),
                        max_steps: Some(60),
                        max_retries: 2,
                        harness_mode: Some("guided".into()),
                    }],
                }
            } else {
                generate_dag_via_planner(workspace, goal, &options.base).await?
            };
            let topo = dag.validate_and_topo_order()?;
            if let Some(parent) = resolved.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&resolved, serde_json::to_vec_pretty(&dag)?)?;
            if options.base.json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "dag_path": resolved.display().to_string(),
                        "topological_order": topo,
                    }))?
                );
            } else {
                println!(
                    "Wrote validated DAG ({} WPs) to {}: {}",
                    topo.len(),
                    resolved.display(),
                    topo.join(" -> ")
                );
            }
            Ok(())
        }
        OrchestrateAction::Run {
            dag_path,
            no_worktree,
            retry_failed,
            fail_fast,
        } => {
            run_dag_execution(
                workspace,
                &resolve_rel(workspace, dag_path),
                *no_worktree,
                *retry_failed,
                *fail_fast,
                &options.base,
            )
            .await
        }
    }
}

fn resolve_rel(workspace: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    }
}

async fn generate_dag_via_planner(
    workspace: &Path,
    goal: &str,
    base: &TuiOptions,
) -> Result<AegisDag> {
    anyhow::ensure!(
        std::env::var("MEG_OFFLINE").as_deref() != Ok("1"),
        "MEG_OFFLINE=1: inference is disabled; use `--template` for an offline starter DAG"
    );
    let mut state = build_workstation_state(workspace, base)?;
    state.mode = meg_tui::Mode::Plan;
    let plane = maybe_start_plane()?;
    let planner_prompt = format!(
        "Inspect this repository (read-only) and decompose the following goal into a clean, verifiable Aegis Work-Package DAG.\n\
         Return ONLY a valid JSON object matching this exact schema (no prose outside JSON):\n\
         {{\n\
           \"version\": 1,\n\
           \"goal\": \"...\",\n\
           \"global_verify_cmd\": \"optional final CI command or null\",\n\
           \"use_worktrees\": true,\n\
           \"work_packages\": [\n\
             {{\n\
               \"id\": \"wp-01\",\n\
               \"title\": \"Short title\",\n\
               \"goal\": \"Concrete, self-contained specification for this WP\",\n\
               \"depends_on\": [],\n\
               \"deliverables\": [\"relative/path\"],\n\
               \"verify_cmd\": \"fast test command for this WP or null\",\n\
               \"sealed_paths\": [],\n\
               \"max_steps\": 60,\n\
               \"max_retries\": 2,\n\
               \"harness_mode\": \"guided\"\n\
             }}\n\
           ]\n\
         }}\n\
         Keep WPs cohesive (typically 2-6 WPs), acyclic, and grounded in real paths and commands in this repo.\n\
         GOAL: {goal}"
    );
    let (_outcomes, answer, _tel) = run_request_detailed(
        state.run_request(planner_prompt),
        None,
        plane,
        RunExtras {
            max_steps: Some(base.max_steps.unwrap_or(16).min(30)),
            verify_cmd: None,
            require_verify: false,
            pair_mode: None,
            executor_model: None,
            reviewer_model: None,
        },
    )
    .await?;
    let raw = answer.context("Goal planner returned no final DAG JSON")?;
    let json_text = extract_json_object(&raw)
        .context("Could not locate valid JSON object in goal planner response")?;
    let dag: AegisDag = serde_json::from_str(&json_text)
        .context("Goal planner output did not match AegisDag schema")?;
    dag.validate_and_topo_order()?;
    Ok(dag)
}

fn extract_json_object(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
        return Some(trimmed.to_string());
    }
    if let Some(start_fence) = trimmed.find("```") {
        let after = &trimmed[start_fence + 3..];
        let body = after
            .strip_prefix("json")
            .or_else(|| after.strip_prefix("JSON"))
            .unwrap_or(after);
        if let Some(end_fence) = body.find("```") {
            let candidate = body[..end_fence].trim();
            if serde_json::from_str::<serde_json::Value>(candidate).is_ok() {
                return Some(candidate.to_string());
            }
        }
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end > start {
        let candidate = &trimmed[start..=end];
        if serde_json::from_str::<serde_json::Value>(candidate).is_ok() {
            return Some(candidate.to_string());
        }
    }
    None
}

async fn run_dag_execution(
    workspace: &Path,
    dag_path: &Path,
    no_worktree: bool,
    retry_failed: bool,
    fail_fast: bool,
    base: &TuiOptions,
) -> Result<()> {
    anyhow::ensure!(
        std::env::var("MEG_OFFLINE").as_deref() != Ok("1"),
        "MEG_OFFLINE=1: inference is disabled; no provider was contacted"
    );
    let dag = AegisDag::load(dag_path)?;
    let topo = dag.validate_and_topo_order()?;
    let state_path = workspace.join(DEFAULT_STATE_REL);
    let mut aegis_state = AegisState::init_or_resume(&dag, dag_path, &state_path, retry_failed)?;
    aegis_state.save_atomic(&state_path)?;

    let mut ledger = EventLedger::open(workspace, "aegis-orchestrate")?;
    let _ = ledger.append(
        "aegis/start",
        serde_json::json!({
            "dag_path": dag_path.display().to_string(),
            "work_packages": topo.len(),
            "retry_failed": retry_failed,
        }),
    );

    if base.core_six {
        std::env::set_var("MEG_CORE_SIX", "1");
    }
    if base.delegent {
        std::env::set_var("MEG_DELEGENT", "1");
    }
    if let Some(spec) = &base.subagent_model {
        std::env::set_var("MEG_SUBAGENT_MODEL", spec);
    }

    let use_worktrees = dag.use_worktrees && !no_worktree && is_git_repo_with_head(workspace);
    let plane = maybe_start_plane()?;
    let wp_map: BTreeMap<&str, &WorkPackage> = dag
        .work_packages
        .iter()
        .map(|wp| (wp.id.as_str(), wp))
        .collect();

    let mut had_failure = false;
    loop {
        aegis_state.propagate_blocked(&dag, &topo);
        aegis_state.save_atomic(&state_path)?;

        let Some(wp_id) = aegis_state.next_ready_wp(&dag, &topo) else {
            break;
        };
        let wp = wp_map[wp_id.as_str()];
        if !base.json_output {
            eprintln!("[aegis] starting WP `{}` ? {}", wp.id, wp.title);
        }

        let parent_handoffs: Vec<String> = wp
            .depends_on
            .iter()
            .filter_map(|dep| {
                aegis_state.packages.get(dep).map(|rec| {
                    format!(
                        "- `{dep}` (commit {}): {}",
                        rec.commit_sha.as_deref().unwrap_or("in-place"),
                        rec.handoff_summary
                            .as_deref()
                            .unwrap_or("verified and merged")
                    )
                })
            })
            .collect();

        let max_attempts = wp.max_retries.min(10) + 1;
        let mut last_failure: Option<String> = None;
        let mut last_fp: Option<String> = None;
        let mut wp_verified = false;

        for attempt in 1..=max_attempts {
            if let Some(rec) = aegis_state.packages.get_mut(&wp.id) {
                rec.status = WpStatus::Running;
                rec.attempts = attempt;
                rec.updated_at_ms = now_ms();
            }
            aegis_state.save_atomic(&state_path)?;

            let mut lease_opt = if use_worktrees {
                let lease_id = format!("aegis-{}-a{}", wp.id, attempt);
                cleanup_stale_worktree_branch(workspace, &lease_id);
                Some(WorktreeLease::create(workspace, &lease_id)?)
            } else {
                None
            };
            let run_dir = lease_opt
                .as_ref()
                .map(|l| l.path.clone())
                .unwrap_or_else(|| workspace.to_path_buf());

            let sealed_refs: Vec<&str> = wp.sealed_paths.iter().map(String::as_str).collect();
            let sealed_custom = if sealed_refs.is_empty() {
                None
            } else {
                Some(SealedManifest::seal(&run_dir, &sealed_refs)?)
            };
            let sealed_default = SealedManifest::seal_protected_paths(&run_dir);

            let wp_goal = build_wp_prompt(wp, &parent_handoffs, last_failure.as_deref());
            let _mode_guard = wp
                .harness_mode
                .as_deref()
                .map(|m| ScopedEnvVar::set("MEG_HARNESS_MODE", m));

            let worker_state = build_workstation_state(&run_dir, base)?;
            let worker_res = run_request_detailed(
                worker_state.run_request(wp_goal),
                None,
                plane.clone(),
                RunExtras {
                    max_steps: wp.max_steps.or(base.max_steps),
                    verify_cmd: wp.verify_cmd.clone(),
                    require_verify: wp.verify_cmd.is_some(),
                    pair_mode: base.pair_mode.clone(),
                    executor_model: base.executor_model.clone(),
                    reviewer_model: base.reviewer_model.clone(),
                },
            )
            .await;

            // Evaluate hard outer gates independently of inner worker prose.
            let gate_outcome = evaluate_wp_outer_gates(
                &run_dir,
                wp,
                &worker_res,
                sealed_custom.as_ref(),
                &sealed_default,
            );

            match gate_outcome {
                Ok((handoff, receipt_ok)) => {
                    let merge_res = if let Some(ref mut lease) = lease_opt {
                        commit_and_merge_worktree(workspace, lease, wp)
                    } else {
                        Ok(None)
                    };
                    match merge_res {
                        Ok(commit_sha) => {
                            if let Some(rec) = aegis_state.packages.get_mut(&wp.id) {
                                rec.status = WpStatus::Verified;
                                rec.last_error = None;
                                rec.handoff_summary = Some(handoff);
                                rec.commit_sha = commit_sha.clone();
                                rec.receipt_verified = receipt_ok;
                                rec.updated_at_ms = now_ms();
                            }
                            aegis_state.save_atomic(&state_path)?;
                            let _ = ledger.append(
                                "aegis/wp_verified",
                                serde_json::json!({
                                    "wp_id": wp.id,
                                    "attempt": attempt,
                                    "commit_sha": commit_sha,
                                    "receipt_verified": receipt_ok,
                                }),
                            );
                            wp_verified = true;
                            break;
                        }
                        Err(merge_err) => {
                            if let Some(ref mut lease) = lease_opt {
                                force_cleanup_worktree(workspace, lease);
                            }
                            let msg = format!("Outer merge gate failed: {merge_err:#}");
                            last_failure = Some(msg);
                        }
                    }
                }
                Err(gate_err) => {
                    if let Some(ref mut lease) = lease_opt {
                        force_cleanup_worktree(workspace, lease);
                    }
                    let msg = format!("{gate_err:#}");
                    let fp = mask_failure_fingerprint(&msg);
                    let _ = ledger.append(
                        "aegis/wp_attempt_failed",
                        serde_json::json!({
                            "wp_id": wp.id,
                            "attempt": attempt,
                            "fingerprint": fp,
                            "error": truncate_tail(&msg, 1200),
                        }),
                    );
                    if last_fp.as_deref() == Some(fp.as_str()) {
                        last_failure = Some(format!(
                            "STALL: identical failure repeated across attempts ({fp}): {msg}"
                        ));
                        break;
                    }
                    last_fp = Some(fp);
                    last_failure = Some(msg);
                }
            }
        }

        if !wp_verified {
            had_failure = true;
            if let Some(rec) = aegis_state.packages.get_mut(&wp.id) {
                rec.status = WpStatus::Failed;
                rec.last_error = last_failure.clone();
                rec.updated_at_ms = now_ms();
            }
            aegis_state.save_atomic(&state_path)?;
            if fail_fast {
                break;
            }
        }
    }

    aegis_state.propagate_blocked(&dag, &topo);
    let all_verified = aegis_state
        .packages
        .values()
        .all(|r| r.status == WpStatus::Verified);

    let mut global_err: Option<String> = None;
    if all_verified {
        if let Some(ref cmd) = dag.global_verify_cmd {
            let (ok, out) = run_ci_gate_cmd(workspace, cmd);
            if ok {
                aegis_state.global_verify_passed = true;
                let meta = ReceiptMeta {
                    verify_cmd: Some(cmd.clone()),
                    reviewer_verdict: None,
                    edited_count: aegis_state.packages.len(),
                };
                let key = meg_tools::ledger::receipt_key_from_env();
                let _ = meg_tools::ledger::write_receipt_with_options(
                    workspace,
                    "aegis-global",
                    true,
                    &meta,
                    key.as_deref(),
                );
            } else {
                had_failure = true;
                global_err = Some(format!("Global CI command `{cmd}` failed:\n{out}"));
            }
        } else {
            aegis_state.global_verify_passed = true;
        }
    }

    let final_ok = all_verified && !had_failure && global_err.is_none();
    aegis_state.status = if final_ok {
        "green".to_string()
    } else {
        "failed".to_string()
    };
    aegis_state.updated_at_ms = now_ms();
    aegis_state.save_atomic(&state_path)?;

    let (canonical, code) = if final_ok {
        ("GREEN", crate::runner::EXIT_CODE_GREEN)
    } else {
        ("STALL", crate::runner::EXIT_CODE_STALL)
    };
    let _ = write_meg_state(
        workspace,
        canonical,
        code,
        serde_json::json!({
            "mode": "orchestrate",
            "dag_path": dag_path.display().to_string(),
            "state_path": state_path.display().to_string(),
            "verified": aegis_state.packages.values().filter(|r| r.status == WpStatus::Verified).count(),
            "total": aegis_state.packages.len(),
        }),
    );

    if base.json_output {
        println!("{}", serde_json::to_string_pretty(&aegis_state)?);
    } else {
        println!(
            "Aegis orchestration {}: {}/{} WPs verified (state: {})",
            aegis_state.status,
            aegis_state
                .packages
                .values()
                .filter(|r| r.status == WpStatus::Verified)
                .count(),
            aegis_state.packages.len(),
            state_path.display()
        );
    }

    if let Some(err) = global_err {
        bail!("RUN_STALLED: {err}");
    }
    if !final_ok {
        bail!("RUN_STALLED: one or more work packages failed; inspect .meg/aegis_state.json");
    }
    Ok(())
}

fn build_wp_prompt(
    wp: &WorkPackage,
    parent_handoffs: &[String],
    prior_failure: Option<&str>,
) -> String {
    let mut prompt = format!(
        "Work Package `{}` ? {}\n\nContract Goal:\n{}",
        wp.id, wp.title, wp.goal
    );
    if !wp.deliverables.is_empty() {
        prompt.push_str("\n\nRequired deliverables:\n");
        for d in &wp.deliverables {
            prompt.push_str(&format!("- {d}\n"));
        }
    }
    if let Some(ref cmd) = wp.verify_cmd {
        prompt.push_str(&format!("\nOuter CI gate (must exit 0): `{cmd}`\n"));
    }
    if !parent_handoffs.is_empty() {
        prompt.push_str("\nCompleted prerequisite handoffs:\n");
        prompt.push_str(&parent_handoffs.join("\n"));
        prompt.push('\n');
    }
    if let Some(err) = prior_failure {
        prompt.push_str(&format!(
            "\nPrevious attempt failed outer gate (fix root cause, do not repeat):\n{}\n",
            truncate_tail(err, 2500)
        ));
    }
    prompt
}

fn evaluate_wp_outer_gates(
    run_dir: &Path,
    wp: &WorkPackage,
    worker_res: &Result<(Vec<meg_core::TurnOutcome>, Option<String>, crate::runner::RunTelemetry)>,
    sealed_custom: Option<&SealedManifest>,
    sealed_default: &SealedManifest,
) -> Result<(String, bool)> {
    // 1. Tamper check FIRST (always restore tampered files before anything else).
    if let Some(sealed) = sealed_custom {
        if let Err(violations) = sealed.verify(run_dir) {
            let restored = sealed.restore_tampered(run_dir);
            bail!(
                "Sealed path tamper detected ({}); restored: {}",
                violations.join("; "),
                restored.join(", ")
            );
        }
    }
    if let Err(violations) = sealed_default.verify(run_dir) {
        let restored = sealed_default.restore_tampered(run_dir);
        bail!(
            "Protected path tamper detected ({}); restored: {}",
            violations.join("; "),
            restored.join(", ")
        );
    }

    // 2. Worker must have completed cleanly (not errored or exhausted steps without answer).
    let answer = match worker_res {
        Ok((_, Some(ans), _)) => ans.clone(),
        Ok((_, None, _)) => bail!("Worker exhausted step budget without completing WP `{}`", wp.id),
        Err(e) => bail!("Worker error on WP `{}`: {e:#}", wp.id),
    };

    // 3. Required deliverables must exist and be non-empty.
    for rel in &wp.deliverables {
        let full = run_dir.join(rel);
        let meta = std::fs::metadata(&full)
            .with_context(|| format!("Missing required deliverable `{rel}`"))?;
        anyhow::ensure!(
            meta.is_dir() || meta.len() > 0,
            "Required deliverable `{rel}` is empty"
        );
    }

    // 4. Independent outer CI verification command.
    if let Some(ref cmd) = wp.verify_cmd {
        let (ok, out) = run_ci_gate_cmd(run_dir, cmd);
        if !ok {
            bail!("Outer verify_cmd `{cmd}` failed:\n{out}");
        }
    }

    // 5. Sign and verify HMAC receipt inside the WP workspace.
    let meta = ReceiptMeta {
        verify_cmd: wp.verify_cmd.clone(),
        reviewer_verdict: None,
        edited_count: wp.deliverables.len(),
    };
    let key = meg_tools::ledger::receipt_key_from_env();
    meg_tools::ledger::write_receipt_with_options(
        run_dir,
        &format!("aegis-{}", wp.id),
        true,
        &meta,
        key.as_deref(),
    )?;
    meg_tools::ledger::verify_receipt_with_key(run_dir, key.as_deref())?;

    let handoff = answer
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("completed and verified")
        .chars()
        .take(240)
        .collect::<String>();
    Ok((handoff, true))
}

fn run_ci_gate_cmd(workspace: &Path, cmd: &str) -> (bool, String) {
    let timeout_secs = std::env::var("MEG_ORCHESTRATE_VERIFY_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(300)
        .clamp(10, 1800);
    match meg_tools::bash::run(
        workspace,
        &serde_json::json!({ "command": cmd, "timeout_seconds": timeout_secs }),
    ) {
        Ok(out) => (true, truncate_tail(&out, 3000)),
        Err(err) => (false, truncate_tail(&err.to_string(), 3000)),
    }
}

fn is_git_repo_with_head(workspace: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn run_git_checked(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "git {} failed: {}{}",
            args.join(" "),
            stderr.trim(),
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!(" | {}", stdout.trim())
            }
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn commit_and_merge_worktree(
    repo_root: &Path,
    lease: &mut WorktreeLease,
    wp: &WorkPackage,
) -> Result<Option<String>> {
    // Stage changes in the isolated worktree while excluding runtime `.meg/` state.
    run_git_checked(&lease.path, &["add", "-A"])?;
    let _ = Command::new("git")
        .arg("-C")
        .arg(&lease.path)
        .args(["reset", "-q", "HEAD", "--", ".meg"])
        .output();

    let status = run_git_checked(&lease.path, &["status", "--porcelain"])?;
    let has_staged = status
        .lines()
        .any(|l| !l.trim_start().starts_with("?? .meg"));
    if !has_staged {
        force_cleanup_worktree(repo_root, lease);
        return Ok(None);
    }

    let msg = format!("aegis({}): {}", wp.id, wp.title);
    run_git_checked(
        &lease.path,
        &[
            "-c",
            "user.name=MEG Aegis",
            "-c",
            "user.email=aegis@meg.local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            &msg,
        ],
    )?;
    let branch_sha = run_git_checked(&lease.path, &["rev-parse", "HEAD"])?;

    let merge_out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "-c",
            "user.name=MEG Aegis",
            "-c",
            "user.email=aegis@meg.local",
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--no-ff",
            "-m",
            &format!("Merge {}", lease.branch),
            &lease.branch,
        ])
        .output()?;
    if !merge_out.status.success() {
        let _ = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["merge", "--abort"])
            .output();
        let err = String::from_utf8_lossy(&merge_out.stderr);
        bail!("Merge conflict merging `{}`: {}", lease.branch, err.trim());
    }

    force_cleanup_worktree(repo_root, lease);
    Ok(Some(branch_sha))
}

fn force_cleanup_worktree(repo_root: &Path, lease: &mut WorktreeLease) {
    if lease.remove_if_clean().unwrap_or(false) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["branch", "-D", &lease.branch])
            .output();
        return;
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "remove", "--force", &lease.path.to_string_lossy()])
        .output();
    let _ = std::fs::remove_dir_all(&lease.path);
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "prune"])
        .output();
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["branch", "-D", &lease.branch])
        .output();
}

fn cleanup_stale_worktree_branch(repo_root: &Path, lease_id: &str) {
    let stale_path = meg_tools::worktree::worktrees_root().join(lease_id);
    if stale_path.exists() {
        let _ = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "remove", "--force", &stale_path.to_string_lossy()])
            .output();
        let _ = std::fs::remove_dir_all(&stale_path);
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "prune"])
        .output();
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["branch", "-D", &format!("meg/{lease_id}")])
        .output();
}

fn build_workstation_state(workspace: &Path, base: &TuiOptions) -> Result<WorkstationState> {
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
    let default_model = std::env::var("MEG_TUI_MODEL")
        .ok()
        .or_else(|| provider.as_ref().map(|p| p.default_model.clone()))
        .unwrap_or_default();
    let mut state = WorkstationState {
        cwd: meg_tui::friendly_path(workspace),
        providers: settings.profiles,
        provider,
        model: default_model,
        ..Default::default()
    };
    if let Some(m) = &base.model {
        state.select_model(m.clone());
    }
    if let Some(pinned) = &base.pinned_model {
        state.select_model(pinned.clone());
        anyhow::ensure!(
            state.model == *pinned,
            "PINNED_MODEL_VIOLATION: expected '{pinned}', resolved '{}'",
            state.model
        );
    }
    if let Some(effort) = &base.effort {
        state.select_effort(effort.clone());
    }
    Ok(state)
}

fn maybe_start_plane() -> Result<Option<std::sync::Arc<meg_core::services::ServicePlane>>> {
    if std::env::var("MEG_NO_PLANE").as_deref() == Ok("1")
        || std::env::var("MEG_PLANE_DISABLED").as_deref() == Ok("1")
    {
        Ok(None)
    } else {
        Ok(Some(start_plane()?))
    }
}

fn truncate_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

struct ScopedEnvVar {
    key: &'static str,
    prev: Option<String>,
}

impl ScopedEnvVar {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var(key).ok();
        std::env::set_var(key, val);
        Self { key, prev }
    }
}

impl Drop for ScopedEnvVar {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_wp(id: &str, deps: &[&str]) -> WorkPackage {
        WorkPackage {
            id: id.into(),
            title: format!("Title {id}"),
            goal: format!("Implement {id}"),
            depends_on: deps.iter().map(|s| (*s).into()).collect(),
            deliverables: Vec::new(),
            verify_cmd: None,
            sealed_paths: Vec::new(),
            max_steps: Some(20),
            max_retries: 1,
            harness_mode: None,
        }
    }

    #[test]
    fn dag_validator_accepts_diamond_graph_and_rejects_cycles_and_bad_ids() {
        let diamond = AegisDag {
            version: 1,
            goal: "Build system".into(),
            global_verify_cmd: None,
            use_worktrees: true,
            work_packages: vec![
                mk_wp("wp-core", &[]),
                mk_wp("wp-api", &["wp-core"]),
                mk_wp("wp-ui", &["wp-core"]),
                mk_wp("wp-e2e", &["wp-api", "wp-ui"]),
            ],
        };
        let topo = diamond.validate_and_topo_order().unwrap();
        assert_eq!(topo[0], "wp-core");
        assert_eq!(topo[3], "wp-e2e");

        let cycle = AegisDag {
            version: 1,
            goal: "Bad cycle".into(),
            global_verify_cmd: None,
            use_worktrees: false,
            work_packages: vec![mk_wp("wp-a", &["wp-b"]), mk_wp("wp-b", &["wp-a"])],
        };
        let err = cycle.validate_and_topo_order().unwrap_err().to_string();
        assert!(err.contains("Cycle detected"), "expected cycle error: {err}");

        let bad_id = AegisDag {
            version: 1,
            goal: "Bad id".into(),
            global_verify_cmd: None,
            use_worktrees: false,
            work_packages: vec![mk_wp("../escape", &[])],
        };
        assert!(bad_id.validate_and_topo_order().is_err());
    }

    #[test]
    fn dag_scheduler_resumes_from_checkpoint_and_blocks_downstream_on_failure() {
        let ws = std::env::temp_dir().join(format!("meg-aegis-sched-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        let dag_path = ws.join(".meg/dag.json");
        let state_path = ws.join(".meg/aegis_state.json");

        let dag = AegisDag {
            version: 1,
            goal: "Multi-branch build".into(),
            global_verify_cmd: None,
            use_worktrees: false,
            work_packages: vec![
                mk_wp("wp-a", &[]),
                mk_wp("wp-b", &["wp-a"]),
                mk_wp("wp-indep", &[]),
            ],
        };
        let topo = dag.validate_and_topo_order().unwrap();
        let mut st = AegisState::init_or_resume(&dag, &dag_path, &state_path, false).unwrap();
        st.packages.get_mut("wp-a").unwrap().status = WpStatus::Failed;
        st.packages.get_mut("wp-indep").unwrap().status = WpStatus::Running;
        st.save_atomic(&state_path).unwrap();

        // Resume: Running resets to Pending, Failed stays Failed, downstream wp-b becomes Blocked.
        let mut resumed = AegisState::init_or_resume(&dag, &dag_path, &state_path, false).unwrap();
        resumed.propagate_blocked(&dag, &topo);
        assert_eq!(resumed.packages["wp-b"].status, WpStatus::Blocked);
        assert_eq!(
            resumed.next_ready_wp(&dag, &topo).as_deref(),
            Some("wp-indep")
        );

        // With retry_failed=true, both Failed and Blocked reset cleanly to Pending.
        let retried = AegisState::init_or_resume(&dag, &dag_path, &state_path, true).unwrap();
        assert_eq!(retried.packages["wp-a"].status, WpStatus::Pending);
        assert_eq!(retried.packages["wp-b"].status, WpStatus::Pending);

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn aegis_cli_parses_init_validate_run_and_status() {
        let init_args: Vec<String> = [
            "meg", "orchestrate", "init", "--template", "--out", "custom.json", "--", "Build", "app",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let init_opts = parse_orchestrate_options(&init_args).unwrap();
        match init_opts.action {
            OrchestrateAction::Init { goal, out_path, template_only } => {
                assert_eq!(goal, "Build app");
                assert_eq!(out_path, PathBuf::from("custom.json"));
                assert!(template_only);
            }
            _ => panic!("expected Init"),
        }

        let run_args: Vec<String> = [
            "meg", "orchestrate", "run", "--no-worktree", "--retry-failed", "--fail-fast", "dag.json",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let run_opts = parse_orchestrate_options(&run_args).unwrap();
        match run_opts.action {
            OrchestrateAction::Run { dag_path, no_worktree, retry_failed, fail_fast } => {
                assert_eq!(dag_path, PathBuf::from("dag.json"));
                assert!(no_worktree && retry_failed && fail_fast);
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn aegis_git_worktree_merge_and_sealed_tamper_gate() {
        let repo = std::env::temp_dir().join(format!("meg-aegis-git-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&repo).unwrap();
        run_git_checked(&repo, &["init"]).unwrap();
        std::fs::write(repo.join("README.md"), "# base\n").unwrap();
        std::fs::write(repo.join("protected_test.txt"), "immutable\n").unwrap();
        run_git_checked(&repo, &["add", "-A"]).unwrap();
        run_git_checked(
            &repo,
            &[
                "-c", "user.name=Test",
                "-c", "user.email=test@local",
                "-c", "commit.gpgsign=false",
                "commit", "-m", "init",
            ],
        )
        .unwrap();

        // 1. Sealed tamper gate catches modification and restores file.
        let sealed = SealedManifest::seal(&repo, &["protected_test.txt"]).unwrap();
        std::fs::write(repo.join("protected_test.txt"), "hacked\n").unwrap();
        let wp = mk_wp("wp-seal", &[]);
        let dummy_ok = Ok((Vec::new(), Some("done".into()), crate::runner::RunTelemetry::default()));
        let err = evaluate_wp_outer_gates(
            &repo,
            &wp,
            &dummy_ok,
            Some(&sealed),
            &SealedManifest::seal_protected_paths(&repo),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Sealed path tamper detected"));
        assert_eq!(
            std::fs::read_to_string(repo.join("protected_test.txt")).unwrap(),
            "immutable\n"
        );

        // 2. Worktree-isolated edit commits and merges cleanly into base repo.
        let mut lease = WorktreeLease::create(&repo, &format!("aegis-t-{}", std::process::id())).unwrap();
        std::fs::write(lease.path.join("feature.txt"), "shipped from worktree\n").unwrap();
        let mut wp_merge = mk_wp("wp-merge", &[]);
        wp_merge.deliverables = vec!["feature.txt".into()];
        let sha = commit_and_merge_worktree(&repo, &mut lease, &wp_merge)
            .unwrap()
            .expect("expected merge commit sha");
        assert!(!sha.is_empty());
        assert_eq!(
            std::fs::read_to_string(repo.join("feature.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "shipped from worktree\n"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }
}
