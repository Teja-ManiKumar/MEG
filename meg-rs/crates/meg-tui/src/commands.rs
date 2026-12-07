//! One command contract drives help, completion, validation and dispatch.
//! Local commands never fall through to model/tool execution.
use crate::{runtime::Controller, session::atomic_json, *};
use anyhow::{bail, Context, Result};

macro_rules! command_table {
    ($(($id:ident, $name:literal, $description:literal, $args:literal, $busy:literal)),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum CommandId { $($id),* }
        pub const COMMANDS: &[CommandSpec] = &[$(CommandSpec { id: CommandId::$id, name: $name, description: $description, accepts_args: $args, available_busy: $busy }),*];
        pub const ESSENTIAL_COMMANDS: &[(&str, &str)] = &[$(($name, $description)),*];
    }
}
pub struct CommandSpec {
    pub id: CommandId,
    pub name: &'static str,
    pub description: &'static str,
    pub accepts_args: bool,
    pub available_busy: bool,
}
command_table![
    (
        Help,
        "/help",
        "Commands and keyboard shortcuts",
        false,
        true
    ),
    (
        New,
        "/new",
        "Save this session and start a new conversation",
        false,
        false
    ),
    (
        Clear,
        "/clear",
        "Clear the visible transcript; keep conversation context",
        false,
        true
    ),
    (
        Sessions,
        "/sessions",
        "Browse saved sessions in this workspace",
        false,
        true
    ),
    (
        Resume,
        "/resume",
        "Resume the latest session or a session ID",
        true,
        false
    ),
    (
        Fork,
        "/fork",
        "Save a copy of this conversation as a new session",
        false,
        false
    ),
    (
        Export,
        "/export",
        "Export this conversation to a workspace file",
        true,
        true
    ),
    (
        Compact,
        "/compact",
        "Archive older context and keep recent messages",
        false,
        false
    ),
    (
        Copy,
        "/copy",
        "Copy the last assistant reply to the clipboard",
        false,
        true
    ),
    (
        Stats,
        "/stats",
        "Show provider-reported usage for this session",
        false,
        true
    ),
    (
        Model,
        "/model",
        "Choose a model from the endpoint's model roster",
        true,
        false
    ),
    (
        Effort,
        "/effort",
        "Set reasoning effort for the next request",
        true,
        false
    ),
    (
        Provider,
        "/provider",
        "Connect and manage local or cloud model providers",
        true,
        false
    ),
    (
        Skills,
        "/skills",
        "Browse and use installed workspace skills",
        true,
        false
    ),
    (
        Plugins,
        "/plugins",
        "Install, enable or remove local plugin packages",
        true,
        true
    ),
    (
        Tools,
        "/tools",
        "Inspect native and connected MCP tools",
        false,
        true
    ),
    (
        Config,
        "/config",
        "Inspect settings without revealing credentials",
        false,
        true
    ),
    (
        ContextInfo,
        "/context",
        "Inspect conversation and workspace context",
        false,
        true
    ),
    (
        Settings,
        "/settings",
        "Change connections, models, appearance and behavior",
        false,
        true
    ),
    (
        Init,
        "/init",
        "Ask MEG to create workspace guidance",
        true,
        false
    ),
    (
        Permissions,
        "/permissions",
        "Show or change Act / read-only Plan mode",
        true,
        false
    ),
    (
        Plan,
        "/plan",
        "Plan a task using read-only tools",
        true,
        false
    ),
    (Diff, "/diff", "Show the workspace Git diff", false, true),
    (
        Review,
        "/review",
        "Ask MEG to review workspace changes",
        true,
        false
    ),
    (
        Code,
        "/code",
        "Ask MEG to work on a coding task",
        true,
        false
    ),
    (
        Undo,
        "/undo",
        "Undo MEG's last recorded file mutation",
        false,
        false
    ),
    (
        Verify,
        "/verify",
        "Ask MEG to verify a task with evidence",
        true,
        false
    ),
    (
        Agent,
        "/agent",
        "Run a read-only planner, researcher or reviewer",
        true,
        true
    ),
    (
        Memory,
        "/memory",
        "Read, add or search workspace notes",
        true,
        true
    ),
    (
        Goal,
        "/goal",
        "Manage persistent workspace goal (.meg/GOAL.md): status|set|run|pause|resume|clear",
        true,
        true
    ),
    (
        Import,
        "/import",
        "Import rules & skills from .claude/.codex/.cursor/.agents/.pi/.opencode/.gemini",
        true,
        true
    ),
    (
        Todo,
        "/todo",
        "View, add, complete or clear task items",
        true,
        true
    ),
    (
        Status,
        "/status",
        "Session, workspace, model and run status",
        false,
        true
    ),
    (
        Doctor,
        "/doctor",
        "Inspect session storage and endpoint configuration",
        false,
        true
    ),
    (Theme, "/theme", "Preview or choose a theme", true, true),
    (
        Mcp,
        "/mcp",
        "Connect MCP servers and inspect their tools",
        true,
        true
    ),
    (
        Workspace,
        "/workspace",
        "Choose a workspace or open a directory",
        true,
        false
    ),
    (
        Stop,
        "/stop",
        "Cancel the active model request and shell process tree",
        false,
        true
    ),
    (
        Queue,
        "/queue",
        "Inspect, clear or run queued follow-up prompts",
        true,
        true
    ),
    (
        Ui,
        "/ui",
        "Switch /ui classic|pro, toggle cards, or reload ~/.meg/ui.json",
        true,
        true
    ),
    (
        Pair,
        "/pair",
        "Configure single-model (/pair off) or multi-model orchestration",
        true,
        false
    ),    (
        Roles,
        "/roles",
        "Assign models per role: planner, builder, reviewer, researcher",
        true,
        false
    ),    (
        Exit,
        "/exit",
        "Save the session, stop owned work and exit",
        false,
        true
    ),
];

pub fn lookup(name: &str) -> Option<&'static CommandSpec> {
    let canonical = match name {
        "/?" => "/help",
        "/quit" => "/exit",
        "/models" => "/model",
        "/connect" | "/login" => "/provider",
        "/skill" => "/skills",
        "/commands" => "/help",
        "/agents" => "/agent",
        "/themes" => "/theme",
        "/cancel" => "/stop",
        "/cd" => "/workspace",
        _ => name,
    };
    COMMANDS.iter().find(|c| c.name == canonical)
}

impl Controller {
    pub(crate) fn command(&mut self, text: &str) -> Result<Option<String>> {
        let (name, args) = text
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((text.trim(), ""));
        let args = args.trim();
        if let Some(skill) = name.strip_prefix("/skill:") {
            return self.command(&format!("/skills {skill} {args}"));
        }
        if lookup(name).is_none() {
            if let Some(command) = self.state.extensions["commands"]
                .as_array()
                .and_then(|items| {
                    items
                        .iter()
                        .find(|c| c["name"].as_str() == Some(name.trim_start_matches('/')))
                })
            {
                anyhow::ensure!(
                    !self.state.busy,
                    "Stop the active run before starting a plugin command"
                );
                let body = command["body"]
                    .as_str()
                    .context("Invalid plugin command")?
                    .replace("$ARGUMENTS", args);
                return Ok(Some(format!(
                    "User-selected plugin command {name}:\n{body}\nArguments: {args}"
                )));
            }
        }
        let spec = lookup(name).with_context(|| {
            format!("Unknown command '{name}'. Use /help. No model request was made.")
        })?;
        if self.state.busy && !spec.available_busy {
            bail!(
                "{} is unavailable during a run. Use /stop first.",
                spec.name
            );
        }
        if !args.is_empty() && !spec.accepts_args {
            bail!("{} does not accept arguments", spec.name);
        }
        use CommandId::*;
        match spec.id {
            New => { self.save()?; self.reset_session(); self.state.notice="New session.".into(); }
            Clear => { self.state.transcript.clear();self.state.transcript_scroll=0;self.state.notice="Transcript cleared; conversation context kept.".into(); }
            Sessions => self.open_sessions()?,
            Copy => { let reply=self.state.conversation.iter().rev().find(|m|m.role=="assistant").context("No assistant reply to copy")?;copy_clipboard(&reply.content)?;self.state.notice="Assistant reply copied.".into(); }
            Export => {
                let name=if args.is_empty(){format!(".meg/tui/exports/{}.txt",self.state.session_id)}else{args.to_string()};
                let path=meg_tools::fs_tools::resolve(std::path::Path::new(&self.state.cwd),&name)?;
                if let Some(parent)=path.parent(){std::fs::create_dir_all(parent)?;}
                std::fs::write(&path,self.state.transcript.join("\n\n"))?;self.system(format!("Exported session to {}",path.display()));
            }
            Compact => {
                if self.state.conversation.len()<=8{self.system("Context is already short; no compaction needed.");}
                else{
                    let store=self.store.as_ref().context("Persistent storage is required before compacting")?;
                    let archive=store.root.join(format!("context-{}.json",uuid::Uuid::new_v4()));
                    atomic_json(&archive,&self.state.conversation)?;
                    let older = self.state.conversation.len() - 8;
                    let summary = build_structured_compaction_summary(&self.state.conversation[..older], &archive);
                    let mut context = vec![meg_core::ChatMessage { role: "user".into(), content: summary }];
                    context.extend_from_slice(&self.state.conversation[older..]);
                    self.state.conversation = context;
                    self.system(format!("Archived {older} older messages into structured summary + latest 8 turns. Full archive: {}", archive.display()));
                }
            }
            Help => {
                self.system(COMMANDS.iter().map(|c| format!("{:<12} {}", c.name, c.description)).collect::<Vec<_>>().join("\n"));
                self.system("Enter send · Shift/Alt+Enter newline · Tab complete command · Ctrl+P commands\nEsc stop/close · Ctrl+C cancel/clear · Ctrl+D exit · Ctrl+T thinking · Wheel/PgUp/PgDn/Ctrl+Up/Down scroll\n@path attaches a workspace text file to the next message.");
            }
            Resume => {
                let store = self.store.as_ref().context("Session storage unavailable")?;
                let id = if args.is_empty() { store.list()?.into_iter().find(|r| r.id != self.state.session_id).context("No earlier saved session")?.id } else { args.into() };
                let record = store.load(&id)?; self.save()?; record.restore(&mut self.state);
                self.state.notice = format!("Resumed session {}", self.state.session_id);
            }
            Fork => { self.save()?; self.state.session_id = uuid::Uuid::new_v4().to_string(); self.save()?; self.system("Conversation forked; the original session is preserved."); }
            Stats => {
                let u = &self.state.usage;
                let text=if u.reported_requests==0 {format!("Model requests: {}\nThe provider has not reported token usage. No token or cost estimate is shown.",u.requests)}else{format!("Model requests: {} · Usage reported for {}\nInput: {} · Output: {} · Cached input: {}\nCounts cover only requests with provider usage fields. Provider pricing is unavailable.", u.requests,u.reported_requests,u.input_tokens,u.output_tokens,u.cached_tokens)};
                self.system(text);
            }
            Model => {
                if args.is_empty() { self.state.open_model_picker(); self.refresh_model_catalog()?; }
                else if args=="refresh"{self.refresh_model_catalog()?; self.state.open_model_picker();}
                else if let Some((provider,model))=args.split_once("::"){let profile=self.state.providers.iter().find(|p|p.id==provider||p.name.eq_ignore_ascii_case(provider)).context("Unknown provider; use /provider")?.clone();self.use_provider(profile)?;self.state.select_model(model.into());}
                else if self.state.available_models.iter().any(|m| m == args) { self.state.select_model(args.into()); self.state.notice = format!("Model: {args}"); }
                else if self.state.provider.is_some()&&!args.chars().any(char::is_whitespace){self.state.select_model(args.into());self.state.notice=format!("Model: {args} (manual selection)");}
                else { bail!("Model '{args}' is absent from the endpoint roster. Use /model to inspect available models."); }
            }
            Effort => {
                if args.is_empty() { self.state.open_effort_picker(); }
                else if matches!(args,"low"|"medium"|"high"|"max") { self.state.select_effort(args.into()); self.state.notice=format!("Reasoning effort: {args}"); }
                else { bail!("Effort must be low, medium, high or max"); }
            }
            Provider => {
                if args.is_empty() || args == "add" { self.open_provider(); }
                else if args=="add custom"{self.open_provider();self.state.provider_dialog.as_mut().unwrap().new_connection(meg_core::providers::ProviderKind::OpenAi);}
                else if let Some(preset)=args.strip_prefix("add "){self.open_provider();anyhow::ensure!(self.state.provider_dialog.as_mut().unwrap().new_preset(preset),"Unknown preset. Open /provider to search services, or use /provider add custom");}
                else if let Some(name)=args.strip_prefix("use "){let profile=self.state.providers.iter().find(|p|p.id==name||p.name.eq_ignore_ascii_case(name)).context("Unknown provider")?.clone();self.use_provider(profile)?;}
                else if args=="test"||args=="refresh"{let profile=self.state.provider.as_ref().context("Select a provider")?.clone();self.invoke_service("provider.models",serde_json::to_value(profile)?)?;}
                else{bail!("Usage: /provider [add [preset]|use <name>|test]");}
            }
            Skills=>{if args=="refresh"{self.invoke_service("runtime.catalog",serde_json::json!({}))?;}else if args.is_empty(){let items=self.state.extensions["skills"].as_array().cloned().unwrap_or_default();self.system(if items.is_empty(){"No skills loaded. Put SKILL.md in .meg/skills/<name>/, then /skills refresh.".into()}else{items.iter().map(|s|format!("{} — {}",s["name"].as_str().unwrap_or(""),s["description"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n")});}else{let(name,task)=args.split_once(char::is_whitespace).unwrap_or((args,""));let skill=self.state.extensions["skills"].as_array().and_then(|items|items.iter().find(|s|s["name"].as_str()==Some(name))).context("Unknown skill; use /skills or /skills refresh")?;if skill["ddipeSafe"].as_bool()==Some(false){let rules=skill["ddipeFindings"].as_array().map(|a|a.iter().filter_map(|v|v.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_else(||"supply-chain risk".into());bail!("DDIPE_BLOCKED: skill '{name}' failed supply-chain scan ({rules})");}return Ok(Some(format!("Use this user-selected skill within current tool permissions:\n{}\nTask: {}",skill["body"].as_str().unwrap_or(""),if task.is_empty(){"Apply the workflow to the current workspace"}else{task})));}}
            Plugins=>self.invoke_service("plugins.command",serde_json::json!({"command":args}))?,
            Tools=>{let tools=meg_tools::ToolRegistry::with_core_tools(std::path::Path::new(&self.state.cwd));let mut rows=tools.stubs.iter().map(|(name,description)|format!("{name}: {description}")).collect::<Vec<_>>();if self.state.extensions["skills"].is_array(){rows.push("read_skill: load an installed skill; delegate: read-only research/review".into());}for tool in self.state.extensions["tools"].as_array().into_iter().flatten(){rows.push(format!("{}: {}",tool["alias"].as_str().unwrap_or(""),tool["description"].as_str().unwrap_or("")));}self.system(rows.join("\n"));},
            Config=>{let profile=self.state.provider.as_ref();let (h_pre,h_post,h_stop)=meg_tools::hooks::HookRegistry::load(std::path::Path::new(&self.state.cwd)).counts();self.system(format!("Settings: {}\nProvider: {}\nEndpoint: {}\nModel: {}\nHooks: {h_pre} Pre / {h_post} Post / {h_stop} Stop (.meg/hooks.json)\nTheme: {} · Effort: {} · Mode: {}\nUse /provider, /model, /theme, /effort, /permissions, /skills, /mcp and /plugins.",self.state.provider_root.as_ref().map(|p|p.display().to_string()).unwrap_or_else(||"unavailable".into()),profile.map(|p|p.name.as_str()).unwrap_or("none"),profile.map(|p|p.base_url.as_str()).unwrap_or("none"),self.state.model,self.state.theme.name,self.state.effort,self.state.mode.label()));},
            Settings=>{
                let choices=[
                    ("Connections","Cloud providers, API keys and local endpoints","/provider"),
                    ("Models","Choose across connected services and local servers","/model"),
                    ("Theme","Appearance and contrast","/theme"),
                    ("Reasoning effort","Model reasoning preference","/effort"),
                    ("Plan mode","Read-only tools","/permissions readonly"),
                    ("Act mode","Workspace editing and shell tools","/permissions act"),
                    ("Workspace","Open or create a project folder","/workspace"),
                    ("Skills","Discover installed workflows","/skills"),
                    ("MCP servers","Inspect and manage tool connections","/mcp"),
                    ("Plugins","Inspect and manage local extensions","/plugins"),
                    ("Effective configuration","Inspect public settings and paths","/config"),
                    ("Keyboard and commands","Editing, navigation and command help","/help"),
                ];
                self.state.settings_picker=Some(PickerState::new("Settings".into(),choices.into_iter().map(|(label,detail,command)|PickerItem{label:label.into(),detail:detail.into(),meta:String::new(),value:command.into()}).collect()));
            },
            ContextInfo=>{let bytes=self.state.conversation.iter().map(|m|m.content.len()).sum::<usize>();let guidance=std::path::Path::new(&self.state.cwd).join("AGENTS.md");let guidance=guidance.metadata().ok().filter(|m|m.is_file()&&m.len()<=64*1024).map(|m|format!("AGENTS.md ({} bytes)",m.len())).unwrap_or_else(||"No readable workspace AGENTS.md within the 64 KiB limit".into());let skills=self.state.extensions["skills"].as_array().map(Vec::len).unwrap_or(0);self.system(format!("Conversation: {} messages · {bytes} UTF-8 bytes\nWorkspace: {}\nGuidance: {guidance}\nDiscovered skills: {skills}\nUse @path to attach a workspace text file. Provider context limits are not inferred.",self.state.conversation.len(),self.state.cwd));},
            Init=>{self.state.mode=Mode::Build;return Ok(Some(format!("Inspect this workspace and create or carefully improve AGENTS.md with accurate build, test, architecture and contribution guidance. Preserve existing project requirements and do not include credentials. Verify all commands you document. {args}")));},
            Permissions=>{match args{""=>{},"plan"|"readonly"=>self.state.mode=Mode::Plan,"act"|"build"=>self.state.mode=Mode::Build,_=>bail!("Usage: /permissions [readonly|act]")};self.system(format!("{} mode. Plan permits read-only native tools and annotated read-only MCP tools; Act permits workspace edits and shell commands.",self.state.mode.label()));},
            Plan => {
                self.state.mode = Mode::Plan;
                if args.is_empty() { self.system("Plan mode: native read tools, todo, skills, read-only delegates and read-only annotated MCP tools are available. /code switches to Act mode."); }
                else { return Ok(Some(format!("Produce a concrete implementation plan. Use read-only tools. Task: {args}"))); }
            }
            Diff => {
                let output = meg_tools::bash::run(std::path::Path::new(&self.state.cwd), &serde_json::json!({"command":"git --no-pager diff --no-ext-diff && git status --short", "timeout_seconds":10}))?;
                self.system(output);
            }
            Review | Verify | Code => {
                if spec.id == Code { self.state.mode = Mode::Build; }
                let instruction = match spec.id { Review => "Review the current workspace changes and report concrete findings with file locations.", Verify => "Verify the requested task using tests and observable evidence; report any failures.", _ => "Implement the requested coding task in the workspace and verify the changes." };
                if spec.id == Code && args.is_empty() { self.system("Act mode: file edits and shell tools are enabled. Enter a task to begin.");return Ok(None); }
                return Ok(Some(format!("{instruction}\n{args}")));
            }
            Undo => { let result = meg_tools::journal::undo(std::path::Path::new(&self.state.cwd))?; self.system(result); }
            Agent=>{if args.is_empty(){self.system(format!("Main agent: {}\n{}\nRun /agent <planner|researcher|reviewer> <task> for a real read-only worker.",if self.state.busy{"running"}else{"idle"},self.state.subagents.iter().map(|(n,s)|format!("{n}: {s}")).collect::<Vec<_>>().join("\n")));}else{let(role,task)=args.split_once(char::is_whitespace).context("Usage: /agent <planner|researcher|reviewer> <task>")?;let request=self.state.run_request(task.into());let role_model=match role.to_ascii_lowercase().as_str(){"researcher"=>self.state.ui_config.roles.researcher.clone(),"planner"=>self.state.ui_config.roles.planner.clone(),"reviewer"=>self.state.ui_config.roles.reviewer.clone().or_else(||self.state.reviewer_model.clone()),_=>None}.unwrap_or_else(||request.model.clone());self.invoke_service("agents.run",serde_json::json!({"role":role,"task":task,"worker":{"provider":request.provider,"model":role_model,"base_url":request.base_url,"effort":request.effort}}))?;}}
            Memory => {
                use meg_core::memory;
                let ws = std::path::Path::new(&self.state.cwd);
                let trimmed = args.trim();
                let (sub, rest) = trimmed
                    .split_once(char::is_whitespace)
                    .unwrap_or((trimmed, ""));
                match sub.to_ascii_lowercase().as_str() {
                    "" | "status" => {
                        let s = memory::summary(ws);
                        self.system(format!(
                            "Engineered Memory ({}):\n\
                             - Bucket 1 (Boot-frozen .meg/RULES.md): {}/{} chars\n\
                             - Bucket 2A (Lazy path rules .meg/rules/*.md): {} file(s) (0 boot tokens)\n\
                             - Bucket 2B (Facts .meg/memory/facts.json): {} fact(s)\n\
                             - Bucket 3 (Log .meg/memory/log.jsonl): {} entry(s)\n\n\
                             Commands: /memory rule <text> | /memory rules | /memory fact <k>=<v> | /memory facts | /memory forget <k> | /memory add <note> | /memory search <query>",
                            ws.join(".meg").display(),
                            s.boot_rules_chars,
                            s.boot_rules_cap,
                            s.scoped_rules_count,
                            s.facts_count,
                            s.log_count
                        ));
                    }
                    "rule" => {
                        let chars = memory::append_project_rule(ws, rest)?;
                        self.system(format!(
                            "Saved boot rule to .meg/RULES.md ({chars}/{} chars).",
                            memory::MAX_BOOT_RULES_CHARS
                        ));
                    }
                    "rules" => {
                        let body = std::fs::read_to_string(memory::rules_path(ws))
                            .unwrap_or_else(|_| "(no .meg/RULES.md yet)".into());
                        self.system(body.trim().to_string());
                    }
                    "fact" => {
                        let (k, v) = rest
                            .split_once('=')
                            .or_else(|| rest.split_once(char::is_whitespace))
                            .context("Usage: /memory fact <key>=<value>")?;
                        let updated = memory::set_fact(ws, k, v)?;
                        let verb = if updated { "Updated" } else { "Saved" };
                        self.system(format!("{verb} fact `{}` in .meg/memory/facts.json.", k.trim().to_ascii_lowercase()));
                    }
                    "facts" => {
                        let facts = memory::load_facts(ws);
                        if facts.is_empty() {
                            self.system("No facts stored (.meg/memory/facts.json). Use /memory fact <key>=<value>.");
                        } else {
                            let lines = facts
                                .into_iter()
                                .map(|(k, v)| format!("? {k} = {v}"))
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.system(lines);
                        }
                    }
                    "forget" => {
                        anyhow::ensure!(!rest.trim().is_empty(), "Usage: /memory forget <key>");
                        if memory::delete_fact(ws, rest)? {
                            self.system(format!("Removed fact `{}`.", rest.trim().to_ascii_lowercase()));
                        } else {
                            self.system(format!("Fact `{}` not found.", rest.trim().to_ascii_lowercase()));
                        }
                    }
                    "add" => {
                        memory::append_log(ws, rest)?;
                        self.system("Workspace note saved.");
                    }
                    "search" => {
                        let hits = memory::search_all(ws, rest);
                        if hits.is_empty() {
                            self.system("No matching memory entries.");
                        } else {
                            self.system(hits.into_iter().map(|h| format!("? {h}")).collect::<Vec<_>>().join("\n"));
                        }
                    }
                    _ => {
                        let hits = memory::search_all(ws, trimmed);
                        if hits.is_empty() {
                            self.system("No matching memory entries.");
                        } else {
                            self.system(hits.into_iter().map(|h| format!("? {h}")).collect::<Vec<_>>().join("\n"));
                        }
                    }
                }
            }
            Goal => {
                use anyhow::Context as _;
                use meg_core::goal::{GoalSpec, GoalState, GoalStatus};
                let ws = std::path::Path::new(&self.state.cwd);
                let meg_dir = ws.join(".meg");
                let goal_path = GoalSpec::path(ws);
                let state_path = GoalState::path(ws);
                let budget_path = meg_dir.join("goal-budget.md");
                let trimmed = args.trim();
                let (sub, rest) = trimmed
                    .split_once(char::is_whitespace)
                    .unwrap_or((trimmed, ""));
                let sub_lower = sub.to_ascii_lowercase();
                match sub_lower.as_str() {
                    "" | "status" => {
                        if let Some(spec) = GoalSpec::load(ws)? {
                            let st = GoalState::load(ws);
                            let check_line = spec
                                .check_cmd
                                .as_deref()
                                .unwrap_or("(none; cold-context judge)");
                            let last_line = match (&st.last_verdict, &st.last_reason) {
                                (Some(v), Some(r)) => format!("\nLast verdict: {v} - {r}"),
                                _ => String::new(),
                            };
                            self.system(format!(
                                "Goal ({}): {}\nStatus: {} | Rounds: {}/{} | Rejections: {}/{} | Stalls: {}/3\nCheck: {}{}\n\nCommands: /goal set <text> [--check \"<cmd>\"] [--max-rounds <n>] | /goal check <cmd|clear> | /goal budget <n> | /goal run | /goal pause | /goal resume | /goal clear",
                                goal_path.display(),
                                spec.objective,
                                spec.status.as_str(),
                                st.rounds_used,
                                spec.max_rounds,
                                st.consecutive_rejections,
                                spec.max_rejections,
                                st.consecutive_stalls,
                                check_line,
                                last_line
                            ));
                        } else {
                            self.system("No active goal (.meg/GOAL.md not found).\nUse /goal set <description> [--check \"<cmd>\"] [--max-rounds <n>], then /goal run.");
                        }
                    }
                    "clear" => {
                        let _ = std::fs::remove_file(&goal_path);
                        let _ = std::fs::remove_file(&state_path);
                        let _ = std::fs::remove_file(&budget_path);
                        self.state.notice = "Workspace goal cleared.".into();
                        self.system("Cleared .meg/GOAL.md and .meg/goal-state.json.");
                    }
                    "check" => {
                        let mut spec = GoalSpec::load(ws)?
                            .context("No .meg/GOAL.md found; use /goal set <text> first")?;
                        let cmd = rest.trim();
                        anyhow::ensure!(!cmd.is_empty(), "Usage: /goal check <command|clear>");
                        if cmd.eq_ignore_ascii_case("clear") || cmd.eq_ignore_ascii_case("none") {
                            spec.check_cmd = None;
                            spec.save(ws)?;
                            self.system("Cleared deterministic Check: command (will use cold-context judge).");
                        } else {
                            spec.check_cmd = Some(cmd.to_string());
                            spec.save(ws)?;
                            self.system(format!("Set deterministic Check: `{cmd}` in {}", goal_path.display()));
                        }
                    }
                    "budget" => {
                        let mut spec = GoalSpec::load(ws)?
                            .context("No .meg/GOAL.md found; use /goal set <text> first")?;
                        let n: usize = rest
                            .trim()
                            .parse()
                            .context("Usage: /goal budget <max_rounds>")?;
                        spec.max_rounds = n.clamp(1, meg_core::goal::MAX_ALLOWED_ROUNDS);
                        spec.save(ws)?;
                        self.system(format!("Updated Max-Rounds to {} in {}", spec.max_rounds, goal_path.display()));
                    }
                    "pause" | "resume" => {
                        let mut spec = GoalSpec::load(ws)?
                            .with_context(|| format!("No .meg/GOAL.md to {sub_lower}; use /goal set <text> first"))?;
                        spec.status = if sub_lower == "pause" {
                            GoalStatus::Paused
                        } else {
                            let mut st = GoalState::load(ws);
                            st.reset_audit_counters();
                            let _ = st.save(ws);
                            GoalStatus::Active
                        };
                        spec.save(ws)?;
                        let desired = spec.status.as_str();
                        self.state.notice = format!("Goal {desired}.");
                        self.system(format!("Updated {} -> Status: {desired}", goal_path.display()));
                    }
                    "run" => {
                        anyhow::ensure!(!self.state.busy, "Stop the active run before running /goal");
                        let spec = GoalSpec::load(ws)?
                            .context("No .meg/GOAL.md found; use /goal set <text> first")?;
                        anyhow::ensure!(
                            spec.status != GoalStatus::Paused,
                            "Goal is paused; run /goal resume first"
                        );
                        self.state.mode = Mode::Build;
                        return Ok(Some(meg_core::goal::make_goal_supervisor_trigger(&spec)));
                    }
                    "set" => {
                        let spec = meg_core::goal::parse_goal_set_args(rest)?;
                        spec.save(ws)?;
                        let _ = std::fs::remove_file(&state_path);
                        self.state.notice = "Workspace goal saved.".into();
                        self.system(format!(
                            "Saved goal to {} (max {} rounds{}).\nRun /goal run to start the verified loop, or /goal status to inspect.",
                            goal_path.display(),
                            spec.max_rounds,
                            spec.check_cmd
                                .as_deref()
                                .map(|c| format!(", check: `{c}`"))
                                .unwrap_or_default()
                        ));
                    }
                    _ => {
                        let spec = meg_core::goal::parse_goal_set_args(trimmed)?;
                        spec.save(ws)?;
                        let _ = std::fs::remove_file(&state_path);
                        self.state.notice = "Workspace goal saved.".into();
                        self.system(format!(
                            "Saved goal to {} (max {} rounds{}).\nRun /goal run to start the verified loop, or /goal status to inspect.",
                            goal_path.display(),
                            spec.max_rounds,
                            spec.check_cmd
                                .as_deref()
                                .map(|c| format!(", check: `{c}`"))
                                .unwrap_or_default()
                        ));
                    }
                }
            }
            Import => {
                let ws = std::path::Path::new(&self.state.cwd);
                let filter = args.trim();
                let filter_opt = if filter.is_empty() { None } else { Some(filter) };
                let rep = meg_core::memory::import_ecosystem(ws, filter_opt)?;
                let mut lines = vec![format!(
                    "Ecosystem import complete (read-only scan of {}):",
                    ws.display()
                )];
                lines.push(format!(
                    "- Imported: {} scoped rule(s), {} skill(s), {} doc(s) (skipped {} already present)",
                    rep.rules_imported, rep.skills_imported, rep.docs_imported, rep.skipped_existing
                ));
                if !rep.native_detected.is_empty() {
                    lines.push(format!(
                        "- Native guidance already active: {}",
                        rep.native_detected.join(", ")
                    ));
                }
                if !rep.mcp_detected.is_empty() {
                    lines.push(format!(
                        "- External MCP configs detected: {}",
                        rep.mcp_detected.join("; ")
                    ));
                }
                if !rep.details.is_empty() {
                    lines.push(String::new());
                    for d in rep.details.iter().take(20) {
                        lines.push(format!("  ? {d}"));
                    }
                }
                self.system(lines.join("\n"));
            }
            Todo => {
                if let Some(task) = args.strip_prefix("add ") { self.state.plan_steps.push((false,task.into())); }
                else if let Some(index) = args.strip_prefix("done ") { let index: usize=index.parse().context("Usage: /todo done <1-based index>")?; self.state.plan_steps.get_mut(index.checked_sub(1).context("Index starts at 1")?).context("Todo index out of range")?.0=true; }
                else if args == "clear" { self.state.plan_steps.clear(); }
                else if !args.is_empty() { bail!("Usage: /todo [add <task>|done <index>|clear]"); }
                self.system(if self.state.plan_steps.is_empty() { "No task items.".into() } else { self.state.plan_steps.iter().enumerate().map(|(i,(d,s))| format!("{}. [{}] {s}",i+1,if *d {"x"} else {" "})).collect::<Vec<_>>().join("\n") });
            }
            Status | Doctor => self.system(format!("Session: {}\nWorkspace: {}\nModel: {} · effort {} · mode {}\nRun: {} · Endpoint last checked: {}\nSession store: {}",self.state.session_id,self.state.cwd,self.state.model,self.state.effort,self.state.mode.label(),if self.state.busy {"running"} else {"idle"},if self.state.online {"reachable"} else {"offline"},self.store.as_ref().map(|s|s.root.display().to_string()).unwrap_or_else(||"unavailable".into()))),
            Theme => { if args.is_empty() { self.state.open_theme_picker(); } else { let pal = get_palette(args).context("Unknown theme; use /theme")?; self.state.theme = pal; self.state.ui_config.theme_name = Some(pal.name.to_string()); self.state.notice = format!("Theme: {}", pal.name); } }
            Mcp => {
                self.invoke_service("mcp.command",serde_json::json!({"command":args}))?;
            }
            Workspace => { if args.is_empty() { self.state.workspace_picker=Some(WorkspacePicker::open(self.state.cwd.clone().into())); } else { self.change_workspace(std::path::Path::new(args.trim_matches('"')))?; } }
            Stop => self.cancel(),
            Queue => {
                if args=="clear"{self.queue.clear();self.state.queued_count=0;self.state.notice="Follow-up queue cleared.".into();}
                else if args=="run"{anyhow::ensure!(!self.state.busy,"A run is already active");let(body,display)=self.queue.pop_front().context("Follow-up queue is empty")?;self.state.queued_count=self.queue.len();self.start_named(body,display)?;}
                else if args.is_empty(){self.system(if self.queue.is_empty(){"Follow-up queue is empty.".into()}else{self.queue.iter().enumerate().map(|(i,(_,display))|format!("{}. {display}",i+1)).collect::<Vec<_>>().join("\n")});}
                else{bail!("Usage: /queue [clear|run]");}
            }
            Ui => {
                let sub = args.trim().to_ascii_lowercase();
                if sub.is_empty() {
                    self.state.ui_mode_snapshot = Some(self.state.ui_mode);
                    let choices = [
                        ("Pro", "Modern layout with collapsible tool cards and right inspector", "pro"),
                        ("Classic", "Original MEG dashboard layout", "classic"),
                        ("Custom (ui.json)", "Create or load .meg/ui.json to customize colors & layout live", "custom"),
                        ("Toggle Sidebar", "Show or hide the right-side inspector panel", "sidebar"),
                        ("Toggle Tool Cards", "Switch compact vs expanded tool execution cards", "cards"),
                        ("Reload ui.json", "Hot-reload ~/.meg/ui.json or .meg/ui.json", "reload"),
                    ];
                    self.state.ui_picker = Some(PickerState::new(
                        "Switch UI (Live Preview)".into(),
                        choices
                            .into_iter()
                            .map(|(label, detail, value)| PickerItem {
                                label: label.into(),
                                detail: detail.into(),
                                meta: String::new(),
                                value: value.into(),
                            })
                            .collect(),
                    ));
                } else if sub == "custom" {
                    let ws_path = std::path::PathBuf::from(&self.state.cwd);
                    let cfg_path = ui_config::UserUiConfig::workspace_path(&ws_path);
                    let created = if !cfg_path.is_file() {
                        let mut starter = self.state.ui_config.clone();
                        starter.ui_mode = ui_config::UiMode::Pro;
                        if starter.colors.accent.is_none() {
                            starter.colors.accent = Some("#38BDF8".into());
                        }
                        if starter.colors.viewport_bg.is_none() {
                            starter.colors.viewport_bg = Some("#0F131C".into());
                        }
                        starter.save_to(&cfg_path)?;
                        true
                    } else {
                        false
                    };
                    let (cfg, _) = ui_config::UserUiConfig::load(Some(&ws_path));
                    self.state.ui_mode = cfg.ui_mode;
                    self.state.collapse_tool_cards = cfg.compact_tool_cards;
                    if let Some(tname) = &cfg.theme_name {
                        if let Some(p) = get_palette(tname) {
                            self.state.theme = p;
                        }
                    }
                    self.state.ui_config = cfg;
                    let verb = if created { "Created" } else { "Loaded" };
                    self.system(format!(
                        "{verb} custom UI config: {}\nEdit hex colors, ui_mode, show_sidebar, or roles in that file, then run /ui reload to see your changes live.",
                        cfg_path.display()
                    ));
                    self.state.notice = format!("Custom UI active ({})", cfg_path.display());
                } else if sub == "status" || sub == "config" {
                    let ws_path = std::path::PathBuf::from(&self.state.cwd);
                    let global_p = ui_config::UserUiConfig::global_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "~/.meg/ui.json".into());
                    self.system(format!(
                        "UI mode: {} | cards: {} | sidebar: {} | CSI-2026: {}\nCustom UI config paths:\n  workspace: {}\n  global   : {}",
                        self.state.ui_mode.label(),
                        if self.state.collapse_tool_cards { "compact" } else { "expanded" },
                        if self.state.ui_config.show_sidebar { "on" } else { "off" },
                        if self.state.ui_config.sync_csi_2026 { "on" } else { "off" },
                        ui_config::UserUiConfig::workspace_path(&ws_path).display(),
                        global_p
                    ));
                } else if let Some(mode) = ui_config::UiMode::parse(&sub) {
                    self.state.ui_mode = mode;
                    self.state.ui_config.ui_mode = mode;
                    self.state.notice = format!("UI mode: {}", mode.label());
                } else if sub == "cards" {
                    self.state.collapse_tool_cards = !self.state.collapse_tool_cards;
                    self.state.ui_config.compact_tool_cards = self.state.collapse_tool_cards;
                    self.state.notice = format!(
                        "Tool cards: {}",
                        if self.state.collapse_tool_cards { "compact" } else { "expanded" }
                    );
                } else if sub == "sidebar" {
                    self.state.ui_config.show_sidebar = !self.state.ui_config.show_sidebar;
                    self.state.notice = format!(
                        "Sidebar: {}",
                        if self.state.ui_config.show_sidebar { "on" } else { "off" }
                    );
                } else if sub == "reload" {
                    let ws_path = std::path::PathBuf::from(&self.state.cwd);
                    let (cfg, loaded_from) = ui_config::UserUiConfig::load(Some(&ws_path));
                    self.state.ui_mode = cfg.ui_mode;
                    self.state.collapse_tool_cards = cfg.compact_tool_cards;
                    if let Some(tname) = &cfg.theme_name {
                        if let Some(p) = get_palette(tname) {
                            self.state.theme = p;
                        }
                    }
                    self.state.pair_mode = cfg.pair_mode.clone();
                    self.state.executor_model = cfg.executor_model.clone();
                    self.state.reviewer_model = cfg.reviewer_model.clone();
                    self.state.ui_config = cfg;
                    self.state.notice = match loaded_from {
                        Some(p) => format!("Reloaded UI config from {}", p.display()),
                        None => "UI config reset to defaults (no ui.json found).".into(),
                    };
                } else {
                    bail!("Usage: /ui [classic|pro|custom|cards|sidebar|reload|config]");
                }
            }
            Pair => {
                let parts: Vec<&str> = args.split_whitespace().collect();
                if parts.is_empty() || parts[0].eq_ignore_ascii_case("status") {
                    self.system(format!(
                        "Orchestration: {} | planner: {} | executor: {} | L3 reviewer: {}",
                        self.state.pair_mode.as_deref().unwrap_or("single_model"),
                        self.state.model,
                        self.state.executor_model.as_deref().unwrap_or("(none)"),
                        self.state.reviewer_model.as_deref().unwrap_or("(none)"),
                    ));
                } else if matches!(parts[0].to_ascii_lowercase().as_str(), "off" | "single" | "none") {
                    self.state.pair_mode = None;
                    self.state.executor_model = None;
                    self.state.reviewer_model = None;
                    self.state.notice = "Orchestration: single-model mode.".into();
                } else if matches!(parts[0], "devin_fusion" | "antigravity_orchestrator") {
                    let exec = parts
                        .get(1)
                        .copied()
                        .context("Usage: /pair <devin_fusion|antigravity_orchestrator> <executor-model> [reviewer-model]")?;
                    let rev = parts.get(2).map(|s| (*s).to_string());
                    self.state.pair_mode = Some(parts[0].to_string());
                    self.state.executor_model = Some(exec.to_string());
                    self.state.reviewer_model = rev.clone();
                    self.state.notice = format!(
                        "Orchestration: {} (exec={exec}{})",
                        parts[0],
                        rev.map(|r| format!(", L3={r}")).unwrap_or_default()
                    );
                } else {
                    bail!("Usage: /pair [off|status|devin_fusion <exec> [rev]|antigravity_orchestrator <exec> [rev]]");
                }
            }            Roles => {
                let parts: Vec<&str> = args.split_whitespace().collect();
                if parts.is_empty() || parts[0].eq_ignore_ascii_case("status") {
                    let r = &self.state.ui_config.roles;
                    self.system(format!(
                        "Model Roles:\n  planner   : {}\n  builder   : {}\n  reviewer  : {}\n  researcher: {}",
                        r.planner.as_deref().unwrap_or(&self.state.model),
                        r.builder.as_deref().or(self.state.executor_model.as_deref()).unwrap_or("(same as planner)"),
                        r.reviewer.as_deref().or(self.state.reviewer_model.as_deref()).unwrap_or("(none)"),
                        r.researcher.as_deref().unwrap_or("(same as planner)"),
                    ));
                } else if matches!(parts[0].to_ascii_lowercase().as_str(), "clear" | "off" | "reset") {
                    self.state.ui_config.roles = ui_config::RoleModels::default();
                    self.state.pair_mode = None;
                    self.state.executor_model = None;
                    self.state.reviewer_model = None;
                    self.state.notice = "Roles cleared (single-model mode).".into();
                } else if parts.len() >= 2 {
                    let role = parts[0].to_ascii_lowercase();
                    let model_id = parts[1].to_string();
                    match role.as_str() {
                        "planner" => {
                            self.state.ui_config.roles.planner = Some(model_id.clone());
                            self.state.select_model(model_id.clone());
                            self.state.notice = format!("Role planner = {model_id}");
                        }
                        "builder" | "executor" => {
                            self.state.ui_config.roles.builder = Some(model_id.clone());
                            self.state.executor_model = Some(model_id.clone());
                            if self.state.pair_mode.is_none() {
                                self.state.pair_mode = Some("antigravity_orchestrator".into());
                            }
                            self.state.notice = format!("Role builder = {model_id}");
                        }
                        "reviewer" | "critic" => {
                            self.state.ui_config.roles.reviewer = Some(model_id.clone());
                            self.state.reviewer_model = Some(model_id.clone());
                            self.state.notice = format!("Role reviewer = {model_id}");
                        }
                        "researcher" => {
                            self.state.ui_config.roles.researcher = Some(model_id.clone());
                            self.state.notice = format!("Role researcher = {model_id}");
                        }
                        _ => bail!("Unknown role '{role}'. Use: planner, builder, reviewer, researcher, status, clear"),
                    }
                } else {
                    bail!("Usage: /roles [status|clear|planner <model>|builder <model>|reviewer <model>|researcher <model>]");
                }
            }            Exit => { self.cancel(); self.state.should_quit=true; }
        }
        self.save()?;
        Ok(None)
    }
}

fn copy_clipboard(text: &str) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    #[cfg(windows)]
    let mut command = {
        let mut c = Command::new("powershell.exe");
        c.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::InputEncoding = [System.Text.UTF8Encoding]::new(); Set-Clipboard -Value ([Console]::In.ReadToEnd())",
        ]);
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
        c
    };
    #[cfg(not(windows))]
    let mut command = Command::new("wl-copy");
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .context("Clipboard stdin unavailable")?
        .write_all(text.as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "Clipboard unavailable: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

fn build_structured_compaction_summary(
    older: &[meg_core::ChatMessage],
    archive_path: &std::path::Path,
) -> String {
    use std::collections::BTreeSet;
    let initial_goal = older
        .iter()
        .find(|m| m.role == "user")
        .map(|m| m.content.chars().take(400).collect::<String>())
        .unwrap_or_default();

    let mut files = BTreeSet::new();
    let mut errors = Vec::new();
    let mut decisions = Vec::new();

    for msg in older {
        for word in msg.content.split_whitespace() {
            let clean = word.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';' | ':'));
            if (clean.contains('/') || clean.contains('\\'))
                && clean.len() <= 120
                && !clean.starts_with("http")
                && clean.contains('.')
            {
                files.insert(clean.to_string());
                if files.len() >= 24 {
                    break;
                }
            }
        }
        for line in msg.content.lines() {
            let trimmed = line.trim();
            let low = trimmed.to_ascii_lowercase();
            if errors.len() < 8
                && (low.contains("error[") || low.contains("failed") || low.contains("panic") || low.contains("traceback"))
            {
                errors.push(trimmed.chars().take(180).collect::<String>());
            }
        }
        if msg.role == "assistant" && decisions.len() < 8 {
            let first_line = msg.content.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            if !first_line.is_empty() {
                decisions.push(first_line.trim().chars().take(180).collect::<String>());
            }
        }
    }

    let mut out = format!(
        "[Structured Context Compaction - {} older messages archived at {}]\n",
        older.len(),
        archive_path.display()
    );
    if !initial_goal.is_empty() {
        out.push_str(&format!("Initial Goal: {initial_goal}\n"));
    }
    if !files.is_empty() {
        out.push_str(&format!(
            "Referenced Files: {}\n",
            files.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !errors.is_empty() {
        out.push_str("Observed Errors/Failures:\n");
        for e in errors {
            out.push_str(&format!("- {e}\n"));
        }
    }
    if !decisions.is_empty() {
        out.push_str("Key Prior Steps:\n");
        for d in decisions {
            out.push_str(&format!("- {d}\n"));
        }
    }
    out.push_str("Restorable Archive: use read_file on the archived JSON path only if an omitted detail is needed.\n");
    out
}
