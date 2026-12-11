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

/// The branch `HEAD` is on. `None` when detached.
pub fn branch(dir: &Path) -> Option<String> {
    text(dir, &["symbolic-ref", "--short", "-q", "HEAD"]).filter(|name| !name.is_empty())
}

/// The branch the repository's work goes back to: `origin`'s default, else
/// `main`, else `master`.
pub fn default_branch(dir: &Path) -> Option<String> {
    if let Some(remote) = text(
        dir,
        &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
    ) {
        return Some(remote);
    }
    ["main", "master"].into_iter().find_map(|name| {
        text(
            dir,
            &["rev-parse", "--verify", "-q", &format!("refs/heads/{name}")],
        )
        .map(|_| name.to_owned())
    })
}

/// The files that differ between the working tree and the merge base of
/// `HEAD` with the default branch, when `HEAD` is on another branch, relative
/// to the root of the work tree.
pub fn branch_files(dir: &Path) -> Option<std::collections::BTreeSet<String>> {
    // From the root, so that both lists are relative to it: ls-files names
    // paths relative to where it runs.
    let root = repository(dir)?.root;
    let dir = root.as_path();
    let branch = branch(dir)?;
    let default = default_branch(dir)?;
    if default == branch || default.ends_with(&format!("/{branch}")) {
        return None;
    }
    let base = text(dir, &["merge-base", &default, "HEAD"])?;
    let mut files: std::collections::BTreeSet<String> =
        text(dir, &["diff", "--name-only", "--no-ext-diff", &base])?
            .lines()
            .map(str::to_owned)
            .collect();
    files.extend(
        text(dir, &["ls-files", "--others", "--exclude-standard"])
            .unwrap_or_default()
            .lines()
            .map(str::to_owned),
    );
    Some(files)
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn branch_files_are_relative_to_the_root_from_any_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"]);
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "a\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "a"]);
        assert_eq!(branch(root).as_deref(), Some("main"));
        assert_eq!(default_branch(root).as_deref(), Some("main"));
        assert_eq!(branch_files(root), None);

        git(root, &["switch", "-q", "-c", "feature"]);
        fs::write(root.join("src/a.rs"), "b\n").unwrap();
        fs::write(root.join("src/new.rs"), "n\n").unwrap();
        let want: std::collections::BTreeSet<String> =
            ["src/a.rs".to_owned(), "src/new.rs".to_owned()].into();
        assert_eq!(branch_files(root), Some(want.clone()));
        assert_eq!(branch_files(&root.join("src")), Some(want));
    }
}
