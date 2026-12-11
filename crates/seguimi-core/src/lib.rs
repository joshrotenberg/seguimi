//! The parts of seguimi that the hook, worker, MCP server and CLI share.
//!
//! Every role is short-lived and keeps its state in one SQLite file, so [`db`]
//! is the base of the rest.
//!
//! Three files were moved from the previous build unchanged and are not
//! compiled yet: `reviewer.rs` and `reviewer/deny.rs` (the reviewer policy)
//! and `input/redact.rs` (redaction). The epics that need them wire them in.

pub mod db;
pub mod follower;
pub mod git;
pub mod ids;
pub mod process;
pub mod queue;
pub mod session;
pub mod workspace;
