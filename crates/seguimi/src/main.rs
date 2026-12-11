//! The seguimi binary: the host hook, the worker and the commands.
//!
//! `plugin.rs` next to this file is the plugin installer of the previous
//! build, moved here unchanged. It is not compiled until it is wired in.

mod follow;
mod hook;
mod items;
mod mcp;
mod worker;

use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use seguimi_core::{
    db::{self, Access, Db},
    session::Provider,
};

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
    /// List review items of this repository.
    Items(items::ListArgs),
    /// Show one review item.
    Item(items::ItemArgs),
    /// Close a review item with a reason.
    Close(items::CloseArgs),
    /// Serve the session tools over stdio.
    Mcp,
    /// Set seguimi up on this machine.
    #[command(subcommand)]
    Plugin(Plugin),
}

#[derive(Subcommand)]
enum Plugin {
    /// Create or migrate the database.
    Install,
}

fn state_dir() -> Result<std::path::PathBuf> {
    db::state_dir().ok_or_else(|| "no state directory: set HOME or SEGUIMI_STATE_DIR".into())
}

fn install() -> Result<()> {
    let path = state_dir()?.join(db::FILE_NAME);
    Db::open(&path, Access::Full)?;
    println!("database ready at {}", path.display());
    Ok(())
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
        Command::Items(args) => items::run_list(&args),
        Command::Item(args) => items::run_item(&args),
        Command::Close(args) => items::run_close(&args),
        Command::Mcp => mcp::run(),
        Command::Plugin(Plugin::Install) => install(),
    };
    if let Err(error) = result {
        eprintln!("seguimi: {error}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
