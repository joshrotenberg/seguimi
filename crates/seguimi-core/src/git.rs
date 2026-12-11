//! The few Git questions seguimi asks. Each runs `git` in a directory and
//! reads its output.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Variables that would point Git at another repository than the directory.
const REDIRECTING_ENV: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
];

/// Runs Git in `dir`. `None` when Git is missing or exits with an error.
pub fn run(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    for name in REDIRECTING_ENV {
        command.env_remove(name);
    }
    let output = command.output().ok()?;
    output.status.success().then_some(output.stdout)
}

fn text(dir: &Path, args: &[&str]) -> Option<String> {
    let text = String::from_utf8(run(dir, args)?).ok()?;
    Some(text.trim_end_matches(['\n', '\r']).to_owned())
}

/// A work tree: the directory all its worktrees share, and its own root.
pub struct Repository {
    pub common_dir: PathBuf,
    pub root: PathBuf,
}

/// The repository that contains `dir`, if any.
pub fn repository(dir: &Path) -> Option<Repository> {
    let out = text(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-toplevel",
        ],
    )?;
    let (common_dir, root) = out.split_once('\n')?;
    Some(Repository {
        common_dir: PathBuf::from(common_dir),
        root: PathBuf::from(root),
    })
}

/// The commit `HEAD` points at. `None` on a branch with no commit.
pub fn head(dir: &Path) -> Option<String> {
    text(dir, &["rev-parse", "--verify", "-q", "HEAD^{commit}"])
}
