//! Read local Claude Code and Codex transcripts.

mod events;
mod files;
mod follow;
mod provider;
pub mod redact;

use events::Counts;
pub use events::Event;
pub use files::{Roots, SessionFile, find, find_active, find_by_provider, session_cwd};
pub use follow::{
    Follow, first_prompt, first_record, replay_tail, replay_turn_tail, transcript_tail,
};
pub use provider::Provider;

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
            let dir = std::env::temp_dir()
                .join(format!("seguimi-session-test-{}-{n}", std::process::id()));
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
