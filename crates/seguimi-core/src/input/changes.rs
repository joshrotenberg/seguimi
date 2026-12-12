//! Changes in a Git workspace since a follower's checkpoint.

use std::{fs, path::Path};

use sha2::{Digest, Sha256};

use crate::git;

/// Files that are never shown to a reviewer, by name. The reviewer's own
/// rules keep it from reading them too.
const WITHHELD: [&str; 11] = [
    "**/.env",
    "**/.env.*",
    "**/.envrc",
    "**/*key*.pem",
    "**/*.key",
    "**/*.p12",
    "**/*.pfx",
    "**/*.kdbx",
    "**/id_rsa*",
    "**/id_ecdsa*",
    "**/id_ed25519*",
];

/// Whether a path is one of the files never shown, by its name: the same
/// files as [`WITHHELD`].
pub fn withheld_name(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == ".env"
        || name.starts_with(".env.")
        || name == ".envrc"
        || (name.contains("key") && name.ends_with(".pem"))
        || [".key", ".p12", ".pfx", ".kdbx"]
            .iter()
            .any(|end| name.ends_with(end))
        || ["id_rsa", "id_ecdsa", "id_ed25519"]
            .iter()
            .any(|start| name.starts_with(start))
}

const MAX_NEW_FILES: usize = 20;
const MAX_NEW_FILE_BYTES: u64 = 64 * 1024;
const MAX_WITHHELD_NAMES: usize = 20;

/// The path arguments that leave out, or select, the files that are not
/// shown. `private` are paths in the workspace that the reviewer may not read.
fn pathspec(private: &[String], select: bool) -> Vec<String> {
    let magic = if select { "" } else { "exclude," };
    let mut spec = vec!["--".to_owned()];
    if !select {
        spec.push(".".to_owned());
    }
    spec.extend(WITHHELD.map(|pattern| format!(":({magic}glob){pattern}")));
    spec.extend(
        private
            .iter()
            .map(|path| format!(":({magic}literal){path}")),
    );
    spec
}

fn run(root: &Path, args: &[&str], spec: &[String]) -> Option<Vec<u8>> {
    let args: Vec<&str> = args
        .iter()
        .copied()
        .chain(spec.iter().map(String::as_str))
        .collect();
    git::run(root, &args)
}

fn names(bytes: Option<Vec<u8>>) -> Vec<String> {
    bytes
        .unwrap_or_default()
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .filter_map(|name| String::from_utf8(name.to_vec()).ok())
        .collect()
}

fn untracked(root: &Path, spec: &[String]) -> Vec<String> {
    names(run(
        root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        spec,
    ))
}

/// Where a workspace stands: its commit, and a hash that changes when the
/// working tree does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub head: Option<String>,
    pub dirty_hash: String,
}

pub fn state(root: &Path) -> State {
    let head = git::head(root);
    let spec = pathspec(&[], false);
    let mut hash = Sha256::new();
    if head.is_some() {
        hash.update(
            run(
                root,
                &["diff", "--no-ext-diff", "--no-textconv", "HEAD"],
                &spec,
            )
            .unwrap_or_default(),
        );
    }
    for name in untracked(root, &spec) {
        // Content is not read here. Size and time change when it does.
        let (size, modified) = fs::metadata(root.join(&name))
            .map(|file| (file.len(), file.modified().ok()))
            .unwrap_or_default();
        hash.update(format!("\0{name}\0{size}\0{modified:?}"));
    }
    let dirty_hash = hash.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    State { head, dirty_hash }
}

fn commit(text: &str) -> bool {
    (7..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn text(bytes: Option<Vec<u8>>) -> String {
    String::from_utf8_lossy(&bytes.unwrap_or_default()).into_owned()
}

/// The diff of one file, or a new file's content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub name: String,
    pub text: String,
}

/// What changed in a workspace since a checkpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// The checkpoint is not in the history of `HEAD`, so the diff is taken
    /// from the commit that both share.
    pub branch_changed: bool,
    /// One line per commit since the checkpoint.
    pub commits: String,
    /// The files that changed, with their line counts.
    pub stat: String,
    pub files: Vec<FileChange>,
    /// Changed files that are named and not shown.
    pub withheld: Vec<String>,
}

/// Splits a diff into its files.
fn files(diff: &str) -> Vec<FileChange> {
    let mut files: Vec<FileChange> = Vec::new();
    for line in diff.split_inclusive('\n') {
        if let Some(header) = line.strip_prefix("diff --git ") {
            let name = header
                .trim_end()
                .rsplit_once(" b/")
                .map_or(header.trim_end(), |(_, name)| name);
            files.push(FileChange {
                name: name.to_owned(),
                text: String::new(),
            });
        }
        if let Some(file) = files.last_mut() {
            file.text.push_str(line);
        }
    }
    files
}

/// Commits after `checkpoint`, the diff from it to the working tree, and new
/// files. `None` when there is nothing to show.
pub fn since(root: &Path, checkpoint: Option<&str>, private: &[String]) -> Option<Changes> {
    let head = git::head(root);
    let spec = pathspec(private, false);
    let hidden = pathspec(private, true);
    let mut changes = Changes::default();
    // A checkpoint that is gone, after a rewrite of history, falls back to HEAD.
    let checkpoint = checkpoint
        .filter(|base| commit(base))
        .filter(|base| git::run(root, &["cat-file", "-e", &format!("{base}^{{commit}}")]).is_some())
        .map(str::to_owned);
    let base = match (checkpoint, &head) {
        (Some(base), Some(_))
            if git::run(root, &["merge-base", "--is-ancestor", &base, "HEAD"]).is_none() =>
        {
            changes.branch_changed = true;
            let shared = text(git::run(root, &["merge-base", &base, "HEAD"]));
            Some(shared.trim().to_owned())
                .filter(|shared| commit(shared))
                .or(head.clone())
        }
        (Some(base), _) => Some(base),
        (None, _) => head.clone(),
    };
    if let Some(base) = &base {
        range(
            root,
            &mut changes,
            base,
            None,
            head.as_deref(),
            &spec,
            &hidden,
        );
    }
    add_untracked(root, &mut changes, &spec, &hidden);
    finish(changes)
}

/// What a one-off review covers: the commits after `base` up to `tip`, or
/// with no tip the working tree against `base` and new files. `only`
/// narrows it to the files that match a glob.
pub fn scoped(
    root: &Path,
    base: &str,
    tip: Option<&str>,
    only: Option<&str>,
    private: &[String],
) -> Option<Changes> {
    let mut spec = pathspec(private, false);
    if let Some(glob) = only {
        // In place of ".", which selects everything.
        spec[1] = format!(":(glob){glob}");
    }
    let hidden = pathspec(private, true);
    let mut changes = Changes::default();
    let head = git::head(root);
    range(
        root,
        &mut changes,
        base,
        tip,
        head.as_deref(),
        &spec,
        &hidden,
    );
    if tip.is_none() {
        add_untracked(root, &mut changes, &spec, &hidden);
    }
    finish(changes)
}

/// The tracked files that match a glob, at most `limit`, and how many
/// there are.
pub fn matching(root: &Path, glob: &str, private: &[String], limit: usize) -> (Vec<String>, usize) {
    let mut spec = pathspec(private, false);
    spec[1] = format!(":(glob){glob}");
    let mut names = names(run(root, &["ls-files", "-z"], &spec));
    names.extend(untracked(root, &spec));
    let total = names.len();
    names.truncate(limit);
    (names, total)
}

/// Commits from `base` to `tip` (HEAD when none), and the diff from `base`
/// to `tip`, or to the working tree when there is no tip.
fn range(
    root: &Path,
    changes: &mut Changes,
    base: &str,
    tip: Option<&str>,
    head: Option<&str>,
    spec: &[String],
    hidden: &[String],
) {
    let end = tip.or(head);
    if end.is_some_and(|end| end != base) {
        let end = end.unwrap_or("HEAD");
        changes.commits = text(git::run(
            root,
            &[
                "log",
                "--oneline",
                "--no-decorate",
                "-n",
                "20",
                &format!("{base}..{end}"),
            ],
        ));
    }
    let ends: Vec<&str> = std::iter::once(base).chain(tip).collect();
    let with = |args: &[&str]| -> Vec<String> {
        args.iter()
            .copied()
            .chain(ends.iter().copied())
            .map(str::to_owned)
            .collect()
    };
    let args = with(&["diff", "--stat=120", "--no-ext-diff", "--no-textconv"]);
    changes.stat = text(run(
        root,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        spec,
    ));
    let args = with(&["diff", "--no-color", "--no-ext-diff", "--no-textconv"]);
    changes.files = files(&text(run(
        root,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        spec,
    )));
    let args = with(&["diff", "--name-only", "--no-ext-diff", "-z"]);
    changes.withheld = names(run(
        root,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        hidden,
    ));
}

fn add_untracked(root: &Path, changes: &mut Changes, spec: &[String], hidden: &[String]) {
    for (index, name) in untracked(root, spec).iter().enumerate() {
        let path = root.join(name);
        let content = (index < MAX_NEW_FILES)
            .then(|| fs::metadata(&path).ok())
            .flatten()
            .filter(|file| file.is_file() && file.len() <= MAX_NEW_FILE_BYTES)
            .and_then(|_| fs::read_to_string(&path).ok())
            .filter(|content| !content.contains('\0'));
        changes.files.push(FileChange {
            name: name.clone(),
            text: match content {
                Some(content) => format!("New file {name}:\n{content}\n"),
                None => format!("New file {name} (content not shown)\n"),
            },
        });
    }
    changes.withheld.extend(untracked(root, hidden));
    if changes.withheld.len() > MAX_WITHHELD_NAMES {
        let more = changes.withheld.len() - MAX_WITHHELD_NAMES;
        changes.withheld.truncate(MAX_WITHHELD_NAMES);
        changes.withheld.push(format!("and {more} more"));
    }
}

fn finish(changes: Changes) -> Option<Changes> {
    let empty =
        changes.commits.is_empty() && changes.files.is_empty() && changes.withheld.is_empty();
    (!empty).then_some(changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(root: &Path, args: &[&str]) {
        let mut all = vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ];
        all.extend(args);
        assert!(git::run(root, &all).is_some(), "git {args:?}");
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-q", "-m", "seed"]);
        dir
    }

    #[test]
    fn changes_are_split_by_file_and_withheld_files_are_only_named() {
        let dir = repo();
        let root = dir.path();
        let base = git::head(root).unwrap();
        assert_eq!(since(root, Some(&base), &[]), None);
        fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        fs::write(root.join("b.txt"), "new\n").unwrap();
        fs::write(root.join(".env"), "TOKEN=hunter2\n").unwrap();
        fs::create_dir(root.join("private")).unwrap();
        fs::write(root.join("private/notes"), "mine\n").unwrap();
        let changes = since(root, Some(&base), &["private".to_owned()]).unwrap();
        assert!(!changes.branch_changed);
        assert!(changes.stat.contains("a.txt"));
        let shown: Vec<&str> = changes
            .files
            .iter()
            .map(|file| file.name.as_str())
            .collect();
        assert_eq!(shown, ["a.txt", "b.txt"]);
        assert!(
            changes.files[0]
                .text
                .starts_with("diff --git a/a.txt b/a.txt\n")
        );
        assert!(changes.files[0].text.ends_with("+two\n"));
        assert_eq!(changes.files[1].text, "New file b.txt:\nnew\n\n");
        assert_eq!(changes.withheld, [".env", "private/notes"]);
        // A tracked withheld file that changes is named too.
        git(root, &["add", "-f", ".env"]);
        git(root, &["commit", "-q", "-m", "env"]);
        let changes = since(root, Some(&base), &[]).unwrap();
        assert!(changes.withheld.contains(&".env".to_owned()));
        assert!(
            changes
                .files
                .iter()
                .all(|file| !file.text.contains("hunter2"))
        );
        assert!(changes.commits.ends_with(" env\n"));
    }

    #[test]
    fn another_branch_is_compared_from_the_shared_commit() {
        let dir = repo();
        let root = dir.path();
        git(root, &["switch", "-q", "-c", "work"]);
        fs::write(root.join("work.txt"), "work\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "work"]);
        let checkpoint = git::head(root).unwrap();
        git(root, &["switch", "-q", "main"]);
        fs::write(root.join("main.txt"), "main\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "on main"]);
        let changes = since(root, Some(&checkpoint), &[]).unwrap();
        assert!(changes.branch_changed);
        // Only what main has since the shared commit, not the removal of
        // the other branch's file.
        let shown: Vec<&str> = changes
            .files
            .iter()
            .map(|file| file.name.as_str())
            .collect();
        assert_eq!(shown, ["main.txt"]);
        assert!(changes.commits.ends_with(" on main\n"));
    }
}
