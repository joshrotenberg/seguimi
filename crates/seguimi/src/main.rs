//! The seguimi binary: the host hook, the worker and the commands.

mod controls;
mod doctor;
mod follow;
mod hook;
mod items;
mod log;
mod mcp;
mod oneoff;
mod plugin;
mod stats;
mod status;
mod worker;

use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use seguimi_core::{db, session::Provider};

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

#[derive(Clone, Copy, ValueEnum)]
enum Host {
    Claude,
    Codex,
}

impl From<Host> for Provider {
    fn from(host: Host) -> Self {
        match host {
            Host::Claude => Provider::Claude,
            Host::Codex => Provider::Codex,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Handle one host hook payload from stdin.
    Hook {
        #[arg(long, value_enum)]
        provider: Host,
    },
    /// Run queued reviews until the queue stays empty.
    Worker(worker::Args),
    /// Add a reviewer to the session this command runs in.
    Follow(follow::Args),
    /// Stop the reviewers of the session this command runs in.
    Unfollow(controls::Target),
    /// Pause the reviewers of the session this command runs in.
    Pause(controls::PauseArgs),
    /// Resume paused reviewers of the session this command runs in.
    Resume(controls::Target),
    /// Run one review of the session this command runs in, outside any
    /// follower.
    ReviewNow(oneoff::Args),
    /// List review items of this repository.
    Items(items::ListArgs),
    /// Show one review item.
    Item(items::ItemArgs),
    /// Close a review item with a reason.
    Close(items::CloseArgs),
    /// Show an item only on the branch it was raised on, or on every branch.
    Scope(items::ScopeArgs),
    /// Add a tag to an item, or remove it.
    Tag(items::TagArgs),
    /// List points closed as wrong, which reviewers may not raise again.
    Suppressions(items::SuppressionsArgs),
    /// Let a suppressed point be raised again. Not from inside a session.
    Unsuppress(items::UnsuppressArgs),
    /// Show what happened: follows, reviews, items raised and closed.
    Log(log::Args),
    /// Show followers, the worker, the queue and the review budget.
    Status(status::Args),
    /// Count reviews and what became of their items, per focus and reviewer.
    Stats(stats::Args),
    /// Check what seguimi needs on this machine: the CLIs, sign-in, the
    /// sandbox, the database and the host plugins.
    Doctor(doctor::Args),
    /// Serve the session tools over stdio.
    Mcp,
    /// Set seguimi up on this machine.
    #[command(subcommand)]
    Plugin(plugin::PluginCommand),
}

/// Whether this process runs inside a reviewer.
fn in_reviewer() -> bool {
    std::env::var("SEGUIMI_REVIEWER_DEPTH")
        .is_ok_and(|depth| depth.parse::<u32>().is_ok_and(|depth| depth > 0))
}

fn state_dir() -> Result<std::path::PathBuf> {
    db::state_dir().ok_or_else(|| "no state directory: set HOME or SEGUIMI_STATE_DIR".into())
}

/// Opens the database for a command. Inside Codex's shell sandbox SQLite
/// cannot open it, and the command says what works instead.
fn open_db(state_dir: &std::path::Path) -> Result<db::Db> {
    db::Db::open(&state_dir.join(db::FILE_NAME), db::Access::Cli).map_err(|error| {
        let sandboxed = std::env::var_os("CODEX_SANDBOX").is_some_and(|value| !value.is_empty());
        match error {
            db::Error::Missing(_) | db::Error::Version { .. } => error.into(),
            _ if sandboxed => "the database cannot be opened from Codex's shell sandbox. \
                 Use the seguimi MCP tools instead: items, item, close, follow."
                .into(),
            _ => error.into(),
        }
    })
}

fn main() -> ExitCode {
    // A reviewer launch is not a command: it records itself and becomes the
    // provider CLI.
    #[cfg(unix)]
    if let Some(Err(error)) = seguimi_core::reviewer::exec_registered_review() {
        eprintln!("seguimi: {error}");
        return ExitCode::FAILURE;
    }
    let result = match Cli::parse().command {
        Command::Hook { provider } => {
            hook::run(provider.into());
            Ok(())
        }
        Command::Worker(args) => worker::run(&args),
        Command::Follow(args) => follow::run(&args),
        Command::Unfollow(target) => controls::run_unfollow(&target),
        Command::Pause(args) => controls::run_pause(&args),
        Command::Resume(target) => controls::run_resume(&target),
        Command::ReviewNow(args) => oneoff::run(&args),
        Command::Items(args) => items::run_list(&args),
        Command::Item(args) => items::run_item(&args),
        Command::Close(args) => items::run_close(&args),
        Command::Scope(args) => items::run_scope(&args),
        Command::Tag(args) => items::run_tag(&args),
        Command::Suppressions(args) => items::run_suppressions(&args),
        Command::Unsuppress(args) => items::run_unsuppress(&args),
        Command::Log(args) => log::run(&args),
        Command::Status(args) => status::run(&args),
        Command::Stats(args) => stats::run(&args),
        Command::Doctor(args) => doctor::run(&args),
        Command::Mcp => mcp::run(),
        Command::Plugin(command) => plugin::run(&command),
    };
    if let Err(error) = result {
        eprintln!("seguimi: {error}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
