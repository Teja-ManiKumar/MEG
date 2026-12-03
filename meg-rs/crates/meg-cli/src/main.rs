//! meg ? the native Rust coding harness binary.
//!
//! Entrypoints:
//! - Bare invocation (`meg`) or `meg tui`: opens the interactive Workstation TUI.
//! - `meg run "<goal>"`: runs the agent loop headless.
//! - `meg loop --check "<cmd>" "<goal>"`: runs the outer verification retry loop.
//! - `meg -h` / `meg --help`: displays CLI usage.

mod attach;
mod bridge;
mod cli;
mod engine;
mod loop_cmd;
mod orchestrate;
mod runner;
mod serve;
mod tui_launch;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod native_integration;

use anyhow::Result;
use crate::bridge::run_ui_bridge;
use crate::cli::{CliCommand, parse_cli_args, parse_loop_options, parse_run_options, print_usage};
use crate::loop_cmd::run_loop_headless;
use crate::orchestrate::{parse_orchestrate_options, run_orchestrate_command};
use crate::runner::{run_goal_headless, run_worker};
use crate::attach::{parse_attach_options, run_attach};
use crate::serve::run_serve;
use crate::tui_launch::launch_tui;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let workspace = std::env::current_dir()?;

    match parse_cli_args(&args) {
        CliCommand::Worker => run_worker().await,
        CliCommand::Tui => {
            launch_tui(&workspace)?;
            Ok(())
        }
        CliCommand::Run { goal } => {
            let (_, options) = parse_run_options(&args)?;
            let workspace = options
                .cwd
                .as_deref()
                .unwrap_or(&workspace)
                .canonicalize()?;
            anyhow::ensure!(workspace.is_dir(), "Workspace must be a directory");
            if let Err(err) = run_goal_headless(&workspace, &goal, &options).await {
                return exit_with_terminal_code(err);
            }
            Ok(())
        }
        CliCommand::Loop => {
            let options = parse_loop_options(&args)?;
            let workspace = options
                .base
                .cwd
                .as_deref()
                .unwrap_or(&workspace)
                .canonicalize()?;
            anyhow::ensure!(workspace.is_dir(), "Workspace must be a directory");
            if let Err(err) = run_loop_headless(&workspace, &options).await {
                return exit_with_terminal_code(err);
            }
            Ok(())
        }
        CliCommand::UiBridge => {
            let mut ws = workspace;
            if let Some(dir) = args.iter().position(|a| a == "-C" || a == "--cd").and_then(|pos| args.get(pos + 1)) {
                ws = std::path::PathBuf::from(dir).canonicalize()?;
            }
            anyhow::ensure!(ws.is_dir(), "Workspace must be a directory");
            run_ui_bridge(&ws).await?;
            Ok(())
        }
        CliCommand::Serve => {
            let mut ws = workspace;
            if let Some(dir) = args.iter().position(|a| a == "-C" || a == "--cd").and_then(|pos| args.get(pos + 1)) {
                ws = std::path::PathBuf::from(dir).canonicalize()?;
            }
            anyhow::ensure!(ws.is_dir(), "Workspace must be a directory");
            let port: u16 = if let Some(p_str) = args.iter().position(|a| a == "--port" || a == "-p").and_then(|pos| args.get(pos + 1)) {
                p_str.parse::<u16>().map_err(|_| anyhow::anyhow!("Invalid --port '{p_str}'"))?
            } else {
                0
            };
            run_serve(&ws, port).await?;
            Ok(())
        }
        CliCommand::Attach => {
            let opts = parse_attach_options(&args)?;
            run_attach(&opts).await?;
            Ok(())
        }
        CliCommand::Orchestrate => {
            let options = parse_orchestrate_options(&args)?;
            let ws = options
                .base
                .cwd
                .as_deref()
                .unwrap_or(&workspace)
                .canonicalize()?;
            anyhow::ensure!(ws.is_dir(), "Workspace must be a directory");
            if let Err(err) = run_orchestrate_command(&ws, &options).await {
                return exit_with_terminal_code(err);
            }
            Ok(())
        }
        CliCommand::Help => {
            print_usage();
            Ok(())
        }
        CliCommand::Version => {
            println!("MEG {} (meg-tui)", meg_tui::APP_VERSION);
            Ok(())
        }
        CliCommand::Unknown(cmd) => {
            eprintln!("Unknown command: {cmd}\n");
            print_usage();
            std::process::exit(1);
        }
    }
}

fn exit_with_terminal_code(err: anyhow::Error) -> Result<()> {
    let msg = format!("{err:#}");
    let code = if msg.starts_with("RUN_BUDGET_EXHAUSTED:") || msg.starts_with("LOOP_BUDGET_EXHAUSTED:") {
        Some(crate::runner::EXIT_CODE_BUDGET)
    } else if msg.starts_with("RUN_STALLED:") || msg.starts_with("LOOP_STALLED:") {
        Some(crate::runner::EXIT_CODE_STALL)
    } else if msg.starts_with("CHECK_CANNOT_FAIL:") {
        Some(crate::runner::EXIT_CODE_CHECK_CANNOT_FAIL)
    } else {
        None
    };
    if let Some(exit_code) = code {
        eprintln!("Error: {msg}");
        std::process::exit(exit_code);
    }
    Err(err)
}
