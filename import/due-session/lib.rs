//! Read local Claude Code and Codex session files and inspect their state.
//!
//! Find and list sessions, inspect their last turns and holders, replay or
//! follow events, read turn history, and wait for an open turn to finish.
//!
//! ```no_run
//! use due_session::{Roots, Turn, find, turn_at_end};
//!
//! let roots = Roots::from_env();
//! let file = find(&roots, "019ac2f4")?; // a full id, or the start of one
//! match turn_at_end(&file)? {
//!     Some(Turn::Open) => println!("a turn is open"),
//!     Some(Turn::Closed) => println!("the last turn is over"),
//!     Some(_) => println!("the last turn is in another state"),
//!     None => println!("no turn yet"),
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Session file formats are derived from the records written by each provider.

#![warn(missing_docs)]

mod events;
mod files;
mod follow;
mod holder;
pub mod json;
mod last;
mod provider;
mod query_error;
pub mod redact;
mod status;
mod turn;
mod wait;

pub use events::record_timestamp_ns;
pub use events::{Counts, Event};
pub use files::{
    NoSession, Roots, SessionFile, all, codex, find, find_active, find_by_provider,
    find_new_codex_tui,
};
pub use follow::{
    Follow, Item, first_prompt, replay, replay_tail, replay_turn_tail, transcript_tail,
};
pub use holder::{
    Host, Live, Machine, Pilot, at_prompt, claude_live, codex_live, composer_line, pilots,
};
pub use last::{
    End as TurnEnd, From, Kind, Message, PastTurn, TurnStart, TurnStarts, last, messages,
};
pub use provider::{Provider, UnknownProvider};
pub use query_error::SessionError;
pub use status::{
    Driver, Holders, LIST_FIELDS, Origin, Query, Refusal, State, Status, Unread, session_cwd,
    sessions, status_of, status_of_checked,
};
pub use turn::{End, Turn, end_of, turn_at_end};
pub use wait::{Wait, Waited};

#[cfg(test)]
pub(crate) mod testdir {
    //! A directory for one test, removed when the test ends.

    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    pub struct TestDir(PathBuf);

    impl TestDir {
        pub fn new() -> Self {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("due-session-test-{}-{n}", std::process::id()));
            // A run that was interrupted can leave a directory behind, and
            // a process id comes round again.
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a test directory");
            TestDir(dir)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }

        /// Writes a file under the directory, with its parents, and returns
        /// its path.
        pub fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("parents");
            std::fs::write(&path, bytes).expect("a test file");
            path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
