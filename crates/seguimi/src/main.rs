//! The seguimi binary. Commands arrive with the epics that need them.
//!
//! `plugin.rs` next to this file is the plugin installer of the previous
//! build, moved here unchanged. It is not compiled until it is wired in.

use clap::{CommandFactory, Parser};

#[derive(Parser)]
#[command(
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("SEGUIMI_BUILD_LABEL"), ")"),
    about
)]
struct Cli {}

fn main() -> std::io::Result<()> {
    Cli::parse();
    Cli::command().print_help()
}
