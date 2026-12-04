mod backoff;
mod changes;
mod config;
mod coverage;
mod delivery;
mod deny;
mod documents;
mod findings;
mod follower;
mod health;
mod hook;
mod journal;
mod log;
mod mcp;
mod plugin;
mod process;
mod prompt;
mod report;
mod reviewer;
mod runtime;
mod session;
mod skills;
mod state;
mod storage;
mod text;
mod turns;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

#[derive(Parser)]
#[command(
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("SEGUIMI_BUILD_LABEL"), ")"),
    about
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Handle one host hook payload from stdin.
    Hook {
        #[arg(long, value_enum)]
        provider: Option<hook::HostProvider>,
    },
    /// Serve the session tools over stdio.
    Mcp,
    /// Install, remove or inspect seguimi in Claude Code and Codex.
    #[command(subcommand)]
    Plugin(plugin::PluginCommand),
    /// Count what reviewers did and added to sessions.
    Report(report::ReportArgs),
    /// Read the bundled guides.
    #[command(subcommand)]
    Skills(skills::SkillsCommand),
}

fn guarded() -> bool {
    runtime::worker_depth() > 0 || runtime::ancestor().is_some()
}

fn main() -> ExitCode {
    let run = || match Cli::parse().command {
        Command::Hook { provider } => {
            if !guarded() {
                hook::run(provider);
            }
            Ok(())
        }
        Command::Mcp => serve(),
        Command::Plugin(command) => plugin::run(command),
        Command::Report(args) => report::run(&args),
        Command::Skills(command) => skills::run(command),
    };
    #[cfg(unix)]
    let result = reviewer::exec_registered_review().unwrap_or_else(run);
    #[cfg(not(unix))]
    let result = run();
    if let Err(error) = result {
        eprintln!("seguimi: {error}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn serve() -> Result<()> {
    // Keep the spawning thread alive for Linux parent-death signals.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(mcp::serve());
    runtime.shutdown_background();
    result
}
