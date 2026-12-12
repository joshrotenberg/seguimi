//! Drives real Claude Code sessions in tmux against a build of seguimi, one
//! scenario at a time, with scratch seguimi state. Epic 3.1.

use std::{path::PathBuf, process::ExitCode};

use clap::Parser;

mod db;
mod events;
mod run;
mod scenario;
mod screen;
mod tmux;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(version, about)]
enum Cli {
    /// Run a scenario against a real Claude Code session.
    Run(run::Args),
    /// List the scenarios.
    Scenarios,
    /// Append a hook payload from stdin to a file. The hooks of a run use it.
    Record { file: PathBuf },
}

fn main() -> ExitCode {
    let result = match Cli::parse() {
        Cli::Run(args) => run::main(&args),
        Cli::Scenarios => {
            for scenario in scenario::ALL {
                println!(
                    "{}  {} step(s)  {}",
                    scenario.name,
                    scenario.steps.len(),
                    scenario.about
                );
            }
            Ok(true)
        }
        Cli::Record { file } => events::record(&file).map(|()| true),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(error) => {
            eprintln!("seguimi-harness: {error}");
            ExitCode::FAILURE
        }
    }
}
