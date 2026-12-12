//! The parts of seguimi that the hook, worker, MCP server and CLI share.
//!
//! Every role is short-lived and keeps its state in one SQLite file, so [`db`]
//! is the base of the rest.
//!
//! `reviewer/claude.rs` and `reviewer/deny.rs` are the Claude launch and the
//! deny-rule import of the previous build. They are not compiled until the
//! Claude reviewer is wired in.

pub mod config;
pub mod db;
pub mod delivery;
pub mod events;
pub mod failure;
pub mod focus;
pub mod follower;
pub mod git;
pub mod ids;
pub mod input;
pub mod items;
pub mod oneoff;
pub mod process;
pub mod prompt;
pub mod queue;
pub mod retention;
pub mod reviewer;
pub mod session;
pub mod text;
pub mod workspace;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
