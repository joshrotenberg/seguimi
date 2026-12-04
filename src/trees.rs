//! Changes in other working trees, for a session whose directory is in none.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::time::{Instant, timeout_at};

use crate::{
    changes::{Captured, DIFF_LIMIT, capture_commits, capture_diff},
    config::home_dir,
    deny::DeniedFiles,
    storage::CommitMark,
    text::{bounded_redaction, shortened},
};

const MAX_TREES: usize = 3;
const TIMEOUT: Duration = Duration::from_secs(2);

/// Directories with credentials, in the home directory. A session also edits its
/// own files there, which must not put the rest into a prompt.
const PRIVATE: [&str; 10] = [
    ".aws", ".azure", ".cargo", ".claude", ".codex", ".config", ".docker", ".gnupg", ".kube",
    ".ssh",
];

/// The working trees that the session edited files in, the latest first.
pub struct Trees {
    captured: Vec<(PathBuf, DeniedFiles)>,
    left_out: Vec<PathBuf>,
    private: Vec<PathBuf>,
    failed: Vec<PathBuf>,
}

/// Why the prompt does not have all changes.
pub struct Missing {
    pub reason: String,
    /// Whether there are changes that the reviewer did not get.
    pub changes: bool,
}

impl Trees {
    /// `None` when `cwd` is in a working tree itself.
    pub fn new(
        cwd: &Path,
        edited: &[PathBuf],
        denied: impl Fn(&Path) -> DeniedFiles,
    ) -> Option<Self> {
        if cwd.canonicalize().is_ok_and(|cwd| top(&cwd).is_some()) {
            return None;
        }
        let mut trees = Vec::new();
        for file in edited.iter().rev() {
            // Without its directory, a file can look like part of the tree around
            // a worktree that was removed.
            let file = file.canonicalize().ok().or_else(|| {
                let directory = file.parent()?.canonicalize().ok()?;
                Some(directory.join(file.file_name()?))
            });
            if let Some(top) = file.as_deref().and_then(Path::parent).and_then(top)
                && !trees.iter().any(|tree| tree == top)
            {
                trees.push(top.to_owned());
            }
        }
        let (private, mut trees): (Vec<PathBuf>, Vec<_>) =
            trees.into_iter().partition(|tree| has_credentials(tree));
        let left_out = trees.split_off(trees.len().min(MAX_TREES));
        let captured = trees.into_iter().map(|tree| {
            let denied = denied(&tree);
            (tree, denied)
        });
        Some(Self {
            captured: captured.collect(),
            left_out,
            private,
            failed: Vec::new(),
        })
    }

    pub async fn diff(&mut self, state: &Path) -> Option<Captured> {
        let deadline = Instant::now() + TIMEOUT;
        let limit = DIFF_LIMIT / self.captured.len().max(1);
        let mut all: Option<Captured> = None;
        for (tree, denied) in std::mem::take(&mut self.captured) {
            let heading = heading(&tree);
            let capture = capture_diff(&tree, &denied, state, limit - heading.len());
            let Ok(Some(diff)) = timeout_at(deadline, capture).await else {
                self.failed.push(tree);
                continue;
            };
            add(all.get_or_insert_default(), &heading, diff);
            self.captured.push((tree, denied));
        }
        all
    }

    pub async fn commits(
        &mut self,
        mark: &CommitMark,
        limit: usize,
    ) -> (Option<CommitMark>, Option<Captured>) {
        let deadline = Instant::now() + TIMEOUT;
        let limit = limit / self.captured.len().max(1);
        let mut next_mark = None;
        let mut all: Option<Captured> = None;
        for (tree, denied) in &self.captured {
            let heading = heading(tree);
            let limit = limit.saturating_sub(heading.len());
            let capture = capture_commits(tree, mark, limit, denied);
            let Ok((next, commits)) = timeout_at(deadline, capture).await else {
                self.failed.push(tree.clone());
                continue;
            };
            // The first one has the earliest time, which the other trees go by.
            next_mark = next_mark.or(next);
            if let Some(commits) = commits {
                add(all.get_or_insert_default(), &heading, commits);
            }
        }
        (next_mark.filter(|_| self.failed.is_empty()), all)
    }

    pub fn missing(&self) -> Option<Missing> {
        let mut reasons = Vec::new();
        if !self.left_out.is_empty() {
            reasons.push(format!(
                "The changes in {} were left out, because a review covers at most {MAX_TREES} working trees.",
                names(&self.left_out)
            ));
        }
        if !self.failed.is_empty() {
            reasons.push(format!(
                "The changes in {} could not be captured, because Git failed or took too long.",
                names(&self.failed)
            ));
        }
        let changes = !reasons.is_empty();
        if !self.private.is_empty() {
            reasons.push(format!(
                "The changes in {} were left out, because it also has private files.",
                names(&self.private)
            ));
        }
        if reasons.is_empty() && self.captured.is_empty() {
            reasons.push("There is no diff, because neither the session's directory nor a file that it edited since the last review is in a Git working tree.".into());
        }
        (!reasons.is_empty()).then(|| Missing {
            reason: reasons.join(" "),
            changes,
        })
    }
}

/// The top of the working tree that `directory` is in.
fn top(directory: &Path) -> Option<&Path> {
    directory
        .ancestors()
        .find(|directory| directory.join(".git").exists())
}

fn has_credentials(tree: &Path) -> bool {
    let home = PRIVATE.map(|name| Some(std::env::home_dir()?.join(name)));
    let moved = [
        home_dir("CLAUDE_CONFIG_DIR", ".claude"),
        home_dir("CODEX_HOME", ".codex"),
    ];
    let mut private = home.into_iter().chain(moved).flatten();
    private.any(|path| path.canonicalize().unwrap_or(path).starts_with(tree))
}

fn heading(tree: &Path) -> String {
    let tree = bounded_redaction(&tree.to_string_lossy(), 1024);
    format!("\nWorking tree {tree}\n")
}

fn add(all: &mut Captured, heading: &str, (text, cut): Captured) {
    if !text.is_empty() {
        all.0.push_str(heading);
        all.0.push_str(&text);
    }
    all.1 |= cut;
}

fn names(trees: &[PathBuf]) -> String {
    let names: Vec<_> = trees.iter().map(|tree| tree.to_string_lossy()).collect();
    shortened(&names.join(", "), 1024)
}
