//! What changed in the working directory, as text for a review prompt.

use std::{
    ffi::OsStr,
    fs::OpenOptions,
    io::Read,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{io::AsyncReadExt, process::Command, time::Instant};

use crate::{
    deny::DeniedFiles,
    session::redact,
    storage::{self, CommitMark},
    text::{self, bounded_redaction},
};

pub const DIFF_LIMIT: usize = 32 * 1024;
const REFLOG_LIMIT: usize = 256 * 1024;

/// Text for the prompt, and whether part of it was left out.
pub type Captured = (String, bool);

async fn working_tree(cwd: &Path, deadline: Instant) -> Option<PathBuf> {
    git_output(cwd, &["rev-parse", "--show-toplevel"], 4096, deadline)
        .await
        .filter(|(_, truncated)| !truncated)
        .and_then(|(bytes, _)| String::from_utf8(bytes).ok())
        .map(|root| PathBuf::from(root.trim_end_matches('\n')))
        .filter(|root| root.is_absolute())
}

/// The real path of a directory. A network drive that does not answer must not hold
/// up the server.
async fn directory_at(path: &Path, deadline: Instant) -> Option<PathBuf> {
    let path = path.to_owned();
    let lookup = move || path.canonicalize().ok().filter(|path| path.is_dir());
    let lookup = tokio::task::spawn_blocking(lookup);
    tokio::time::timeout_at(deadline, lookup).await.ok()?.ok()?
}

/// The directory to review for a session that is in `named`. Subdirectories of
/// a working tree are reviewed with it. `None` leaves things as they are.
///
/// A session that goes back from `latest`, a working tree, to where it started
/// without Git is still reviewed in that tree. Claude Code can put it back there
/// at any time. The result says whether that is the case.
pub async fn review_directory(
    started_in: &Path,
    current: &Path,
    latest: &Path,
    named: &Path,
) -> Option<(PathBuf, bool)> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let to = directory_at(named, deadline).await?;
    let tree = working_tree(&to, deadline).await;
    let went_back = tree.is_none()
        && directory_at(started_in, deadline)
            .await
            .is_some_and(|from| to.starts_with(from));
    let mut directory = named;
    if went_back
        && directory_at(latest, deadline).await.is_some()
        && working_tree(latest, deadline).await.is_some()
    {
        return Some((latest.to_owned(), true));
    }
    for (candidate, plain) in [(current, false), (started_in, true)] {
        // Without Git, only the first directory keeps its subdirectories.
        if (plain || tree.is_some())
            && let Some(from) = directory_at(candidate, deadline).await
            && to.starts_with(&from)
            && (to == from || working_tree(&from, deadline).await == tree)
        {
            directory = candidate;
            break;
        }
    }
    // A lookup that ran out of time looks like a directory without Git.
    (Instant::now() < deadline).then(|| (directory.to_owned(), false))
}

/// The files whose contents stay out of the prompt.
#[derive(Clone, Default)]
struct Withheld {
    denied: DeniedFiles,
    /// The working tree, when there are rules to check.
    root: Option<PathBuf>,
}

impl Withheld {
    async fn new(cwd: &Path, denied: &DeniedFiles) -> Self {
        // With a deadline of its own, because a failure withholds everything.
        let root = if denied.is_empty() {
            None
        } else {
            working_tree(cwd, Instant::now() + Duration::from_secs(2)).await
        };
        Self {
            denied: denied.clone(),
            root,
        }
    }

    /// `path` is relative to the working tree, as Git prints it.
    fn contains(&self, path: &str) -> bool {
        // Git ends a name that has spaces with a tab and quotes one that has
        // control characters, quotes or backslashes.
        let path = path.trim_end_matches('\t');
        private_name(file_name(path.trim_matches('"')))
            || !self.denied.is_empty()
                && (path.starts_with('"')
                    || self
                        .root
                        .as_deref()
                        .is_none_or(|root| self.denied.contains(&root.join(path))))
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub async fn capture_diff(cwd: &Path, denied: &DeniedFiles, state: &Path) -> Option<Captured> {
    const UNTRACKED_LIMIT: usize = 8 * 1024;
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = git_output(
        cwd,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        UNTRACKED_LIMIT,
        deadline,
    )
    .await;
    let paths = status
        .as_ref()
        .map_or_else(Vec::new, |(bytes, _)| untracked_paths(bytes));
    // Git lists untracked paths last, so a long status can end before them.
    let status_truncated = status.as_ref().is_some_and(|(_, truncated)| *truncated);
    let untracked = !paths.is_empty() || status_truncated;
    let tracked_limit = if !untracked {
        DIFF_LIMIT
    } else {
        DIFF_LIMIT - UNTRACKED_LIMIT
    };
    let tracked = git_output(
        cwd,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--find-copies",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--ignore-submodules=all",
            "HEAD",
            "--",
        ],
        4 * 1024 * 1024,
        deadline,
    )
    .await;
    if tracked.is_none() && status.is_none() {
        return None;
    }
    let withheld = Withheld::new(cwd, denied).await;
    let (mut text, mut cut) = Captured::default();
    if let Some((bytes, truncated)) = tracked {
        (text, cut) = if truncated {
            ("[tracked diff exceeded the capture limit]".into(), true)
        } else {
            redact_working_tree_diff(bytes, tracked_limit, withheld.clone()).await?
        };
    }
    if untracked {
        let root = working_tree(cwd, deadline).await;
        let state = state.canonicalize().ok();
        let untracked = tokio::task::spawn_blocking(move || {
            let root = root.as_deref();
            let state = state.as_deref();
            describe_untracked(
                root,
                state,
                &paths,
                UNTRACKED_LIMIT,
                status_truncated,
                &withheld,
            )
        })
        .await
        .ok()?;
        text.push_str(&untracked.0);
        cut |= untracked.1;
    }
    Some((text, cut))
}

async fn redact_working_tree_diff(
    bytes: Vec<u8>,
    limit: usize,
    withheld: Withheld,
) -> Option<Captured> {
    tokio::task::spawn_blocking(move || {
        tracked_diff(&String::from_utf8_lossy(&bytes), limit, &withheld)
    })
    .await
    .ok()
}

fn reflog_fields(line: &str) -> Option<(&str, u64, &str)> {
    let (id, rest) = line.split_once(' ')?;
    let (selector, subject) = rest.split_once(' ')?;
    let (_, date) = selector.split_once("@{")?;
    Some((id, date.strip_suffix('}')?.parse().ok()?, subject))
}

/// The commits made in this worktree since `mark`, oldest first. The reflog
/// also records checkouts, pulls and rebases, which bring in work the session
/// did not write and are left out. Commits undone by a reset are kept: after a
/// squash merge the session's own commits look the same.
fn commits_since<'a>(reflog: &'a str, mark: &CommitMark) -> Vec<&'a str> {
    // Identical entries are ambiguous. Use the newest match.
    let position = mark.reflog_entry.and_then(|saved| {
        reflog
            .lines()
            .position(|line| storage::content_hash(line.as_bytes()) == saved)
    });
    let mut commits = Vec::new();
    let mut amended = false;
    for (index, line) in reflog.lines().enumerate() {
        if position == Some(index) {
            break;
        }
        let Some((id, at, subject)) = reflog_fields(line) else {
            continue;
        };
        if position.is_none()
            && (at < mark.at
                || (at == mark.at
                    && (mark.reflog_entry.is_some()
                        || mark.commit.as_deref().is_none_or(|commit| commit == id))))
        {
            break;
        }
        if !["commit", "cherry-pick", "revert", "am:"]
            .iter()
            .any(|action| subject.starts_with(action))
        {
            amended = false;
            continue;
        }
        // An amend replaces the commit before it.
        if !std::mem::replace(&mut amended, subject.starts_with("commit (amend)")) {
            commits.push(id);
        }
    }
    commits.reverse();
    commits
}

pub async fn capture_commits(
    cwd: &Path,
    mark: &CommitMark,
    limit: usize,
    denied: &DeniedFiles,
) -> (Option<CommitMark>, Option<Captured>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let args = [
        "log",
        "-g",
        "--no-show-signature",
        "-n",
        "500",
        "--date=unix",
        "--format=%H %gd %gs",
        "HEAD",
        "--",
    ];
    let reflog = git_output(cwd, &args, REFLOG_LIMIT, deadline).await;
    let missing = matches!(&reflog, Some((bytes, false)) if bytes.is_empty());
    let (bytes, truncated) = reflog.unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let text = if truncated {
        text.rsplit_once('\n').map_or("", |(complete, _)| complete)
    } else {
        &text
    };
    let first = text.lines().next().unwrap_or_default();
    let Some((head, _, _)) = reflog_fields(first) else {
        let head = git_output(
            cwd,
            &["rev-parse", "--verify", "HEAD"],
            128,
            Instant::now() + Duration::from_secs(2),
        )
        .await;
        let note = if missing {
            "[committed changes unavailable: no HEAD reflog]"
        } else {
            "[list of new commits could not be read]"
        };
        let head_exists = head.is_some_and(|(bytes, truncated)| {
            !truncated
                && bytes.strip_suffix(b"\n").is_some_and(|id| {
                    matches!(id.len(), 40 | 64) && id.iter().all(u8::is_ascii_hexdigit)
                })
        });
        return (None, head_exists.then(|| (note.into(), !missing)));
    };

    let next_mark = CommitMark {
        at: storage::now_ms() / 1000,
        commit: Some(head.to_owned()),
        reflog_entry: Some(storage::content_hash(first.as_bytes())),
    };
    let commits = commits_since(text, mark);
    let shown = committed_diff(cwd, &commits, limit, deadline, denied).await;
    (Some(next_mark), shown)
}

async fn committed_diff(
    cwd: &Path,
    commits: &[&str],
    limit: usize,
    deadline: Instant,
    denied: &DeniedFiles,
) -> Option<Captured> {
    const MAX_COMMITS: usize = 50;
    if commits.is_empty() {
        return None;
    }
    let omitted = commits.len().saturating_sub(MAX_COMMITS);
    let mut args = vec![
        "show",
        "--no-show-signature",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--find-copies",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        // Without these a merge shows only a renamed file's new name.
        "--cc",
        "--combined-all-paths",
        "--ignore-submodules=all",
        "--format=%x00%H%x00commit %h %s",
    ];
    args.extend_from_slice(&commits[omitted..]);
    // With a path, Git leaves out commits that change nothing.
    args.extend(["--", ":(top)"]);
    let unreadable = "[committed diff could not be read]";
    let withheld = Withheld::new(cwd, denied).await;
    if !denied.is_empty() && withheld.root.is_none() {
        return Some((unreadable.to_owned(), true));
    }
    let note = match git_output(cwd, &args, 4 * 1024 * 1024, deadline).await {
        Some((bytes, false)) if bytes.is_empty() => return None,
        Some((bytes, false)) => {
            let withheld = withheld.clone();
            if let Ok(diff) = tokio::task::spawn_blocking(move || {
                format_committed_diff(&bytes, omitted, limit, None, &withheld)
            })
            .await
            {
                return diff;
            }
            unreadable
        }
        Some((_, true)) => "[committed diff exceeded the capture limit]",
        None => unreadable,
    };
    args.insert(1, "--name-status");
    let names = git_output(
        cwd,
        &args,
        REFLOG_LIMIT,
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .filter(|(_, truncated)| !truncated)
    .map_or_else(Vec::new, |(bytes, _)| bytes);
    format_committed_diff(&names, omitted, limit, Some(note), &withheld)
}

fn format_committed_diff(
    bytes: &[u8],
    omitted: usize,
    limit: usize,
    note: Option<&str>,
    withheld: &Withheld,
) -> Option<Captured> {
    let shown = String::from_utf8_lossy(bytes);
    let mut commits: Vec<(&str, &str, String)> = Vec::new();
    for line in shown.split_inclusive('\n') {
        if let Some((id, subject)) = line
            .strip_prefix('\0')
            .and_then(|line| line.split_once('\0'))
            && let Some(short) = id.get(..12)
        {
            commits.push((short, subject, String::new()));
        } else if let Some((_, _, changes)) = commits.last_mut() {
            changes.push_str(line);
        }
    }
    let mut ids = Vec::new();
    let mut diff = String::with_capacity(shown.len());
    for (id, subject, changes) in &commits {
        let (changes, private) = if note.is_some() {
            (String::new(), only_withheld_names(changes, withheld))
        } else {
            withhold_files(changes, withheld)
        };
        if !private {
            ids.push(*id);
            diff.push_str(subject);
            diff.push_str(&changes);
        }
    }
    if ids.is_empty() {
        return note
            .filter(|_| commits.is_empty())
            .map(|note| (note.to_owned(), true));
    }
    let mut heading = format!("{}\n", ids.join(" "));
    if omitted > 0 {
        heading.push_str(&format!("[{omitted} earlier commits omitted]\n"));
    }
    let limit = limit.saturating_sub(heading.len());
    let (text, cut) = if let Some(note) = note {
        (note.to_owned(), true)
    } else if limit < 256 {
        let omitted = "[committed diff omitted, snapshot limit reached]";
        (omitted.to_owned(), true)
    } else {
        cut_to_size(&diff, limit)
    };
    heading.push_str(&text);
    Some((heading, cut || omitted > 0))
}

/// Marks a file that reviewers do not get to see.
const WITHHELD: &str = "[contents withheld]";

/// Keeps only the first line of each file section whose old or new name is
/// withheld, and says whether that was every section. A Git pathspec would show
/// a renamed private file as a new one.
fn withhold_files(diff: &str, files: &Withheld) -> (String, bool) {
    let mut output = String::with_capacity(diff.len());
    let mut section = String::new();
    let mut withheld = false;
    let mut shown = false;
    let mut finish = |section: &mut String| {
        let private = section
            .lines()
            .take_while(|line| !line.starts_with("@@"))
            .filter_map(changed_path)
            .any(|path| files.contains(path));
        if private {
            withheld = true;
            output.push_str(section.lines().next().unwrap_or_default());
            output.push_str(&format!("\n{WITHHELD}\n"));
        } else {
            shown |= section.starts_with("diff --");
            output.push_str(section);
        }
        section.clear();
    };
    for line in diff.split_inclusive('\n') {
        if line.starts_with("diff --") {
            finish(&mut section);
        }
        section.push_str(line);
    }
    finish(&mut section);
    (output, withheld && !shown)
}

/// The path in a header line of a diff.
fn changed_path(line: &str) -> Option<&str> {
    if let Some(names) = line.strip_prefix("diff --git ") {
        // The only names for a binary file or a new mode. They are the same then.
        if names.starts_with('"') {
            return Some(names);
        }
        let half = names.len() / 2;
        return match (names.get(..half), names.get(half + 1..)) {
            (Some(old), Some(new)) if old.get(2..) == new.get(2..) => old.get(2..),
            _ => Some(names),
        };
    }
    if let Some(path) = ["--- ", "+++ "]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))
    {
        return ["a/", "b/"]
            .iter()
            .find_map(|side| path.strip_prefix(side))
            .or(Some(path).filter(|path| *path != "/dev/null"));
    }
    [
        "diff --cc ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
    ]
    .iter()
    .find_map(|prefix| line.strip_prefix(prefix))
}

/// The same check for the output of `--name-status`.
fn only_withheld_names(changes: &str, withheld: &Withheld) -> bool {
    let mut files = changes.lines().filter(|line| !line.is_empty()).peekable();
    files.peek().is_some()
        && files.all(|line| line.split('\t').skip(1).any(|path| withheld.contains(path)))
}

fn tracked_diff(diff: &str, limit: usize, withheld: &Withheld) -> Captured {
    cut_to_size(&withhold_files(diff, withheld).0, limit)
}

fn cut_to_size(diff: &str, limit: usize) -> Captured {
    let redacted = redact::redact_str(diff);
    if redacted.len() <= limit {
        return (redacted.into_owned(), false);
    }
    let marker = "\n[tracked diff truncated]";
    let kept = text::head(&redacted, limit - marker.len());
    (format!("{kept}{marker}"), true)
}

fn untracked_paths(status: &[u8]) -> Vec<Vec<u8>> {
    let mut paths = Vec::new();
    let mut records = status.split_inclusive(|byte| *byte == 0);
    while let Some(record) = records.next() {
        if let Some(path) = record
            .strip_prefix(b"?? ")
            .and_then(|path| path.strip_suffix(b"\0"))
        {
            paths.push(path.to_vec());
        } else if record
            .get(..2)
            .is_some_and(|flags| flags.iter().any(|flag| matches!(flag, b'R' | b'C')))
        {
            records.next();
        }
    }
    paths
}

fn describe_untracked(
    root: Option<&Path>,
    state: Option<&Path>,
    paths: &[Vec<u8>],
    limit: usize,
    truncated: bool,
    withheld: &Withheld,
) -> Captured {
    const PATHS_CUT: &str = "[untracked paths truncated]\n";
    const CONTENTS_CUT: &str = "\n[untracked file contents truncated]\n";
    let paths_limit = limit - CONTENTS_CUT.len();
    let root = root.and_then(|root| root.canonicalize().ok());
    let mut output = String::from("\n\nUntracked paths\n");
    let mut contents = String::new();
    let mut truncated = truncated;
    let mut large = false;
    for path in paths {
        let mut label = format!(
            "{:?}",
            bounded_redaction(&String::from_utf8_lossy(path), 1024)
        );
        let mut path = std::str::from_utf8(path).ok();
        if path.is_some_and(|path| withheld.contains(path)) {
            label.push_str(&format!(" {WITHHELD}"));
            path = None;
        }
        let file = root.as_deref().zip(path);
        if file.is_some_and(|(root, path)| too_large(&root.join(path))) {
            label.push_str(" [contents left out]");
            large = true;
        }
        if output.len() + label.len() + 1 > paths_limit {
            truncated = true;
            break;
        }
        output.push_str(&label);
        output.push('\n');
        if contents.len() < limit
            && let Some(text) =
                file.and_then(|(root, path)| untracked_file(root, state, Path::new(path)))
        {
            contents.push_str(&format!("\nUntracked file {label}\n{text}\n"));
        }
    }
    if truncated {
        output.truncate(text::head(&output, paths_limit - PATHS_CUT.len()).len());
        output.push_str(PATHS_CUT);
    }
    let room = limit - output.len();
    let contents_cut = contents.len() > room;
    if contents_cut {
        output.push_str(text::head(&contents, room - CONTENTS_CUT.len()));
        output.push_str(CONTENTS_CUT);
    } else {
        output.push_str(&contents);
    }
    (output, truncated || contents_cut || large)
}

const MAX_UNTRACKED_FILE: u64 = 4096;

fn too_large(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|file| file.is_file() && file.len() > MAX_UNTRACKED_FILE)
}

/// File names whose contents are withheld, as globs matched without regard to
/// ASCII case.
const PRIVATE_NAMES: [&str; 17] = [
    ".env",
    ".env.*",
    ".envrc",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "*.kdbx",
    "id_rsa*",
    "id_ecdsa*",
    "id_ed25519*",
    ".netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    "credentials",
    "credentials.*",
];

/// Templates and source files are reviewed like other files, so `.env.example`
/// and `credentials.rs` are not private.
const TEMPLATES: [&str; 4] = ["dist", "example", "sample", "template"];
const SOURCES: [&str; 35] = [
    "c", "cc", "cjs", "clj", "cpp", "cs", "cts", "erl", "ex", "exs", "fs", "go", "h", "hpp", "hs",
    "java", "js", "jsx", "kt", "lua", "m", "mjs", "ml", "mts", "php", "py", "rb", "rs", "scala",
    "svelte", "swift", "ts", "tsx", "vue", "zig",
];

pub fn private_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let extension = name.rsplit('.').next().unwrap_or_default();
    let credentials = name.starts_with("credentials.");
    if (credentials || name.starts_with(".env.")) && TEMPLATES.contains(&extension)
        || credentials && SOURCES.contains(&extension)
    {
        return false;
    }
    PRIVATE_NAMES.iter().any(|pattern| {
        if let Some(suffix) = pattern.strip_prefix('*') {
            name.ends_with(suffix)
        } else if let Some(prefix) = pattern.strip_suffix('*') {
            name.starts_with(prefix)
        } else {
            name == *pattern
        }
    })
}

/// Files in the state directory are never opened. Closing the journal's files
/// drops the locks that this process has on them.
fn untracked_file(root: &Path, state: Option<&Path>, relative: &Path) -> Option<String> {
    if !relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let path = root.join(relative);
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_UNTRACKED_FILE {
        return None;
    }
    let actual = path.canonicalize().ok()?;
    if !actual.starts_with(root) || state.is_some_and(|state| actual.starts_with(state)) {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_UNTRACKED_FILE + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_UNTRACKED_FILE || bytes.contains(&0) {
        return None;
    }
    Some(bounded_redaction(
        std::str::from_utf8(&bytes).ok()?,
        MAX_UNTRACKED_FILE as usize,
    ))
}

async fn git_output(
    cwd: &Path,
    args: &[&str],
    limit: usize,
    deadline: Instant,
) -> Option<(Vec<u8>, bool)> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut git = Command::new("git");
    git.args(["--no-pager", "-c", "core.fsmonitor=false"])
        .args(["-c", "core.quotePath=false", "-c", "diff.relative=false"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_EXTERNAL_DIFF",
    ] {
        git.env_remove(OsStr::new(key));
    }
    let mut child = git.spawn().ok()?;
    let mut output = child.stdout.take()?.take(limit as u64 + 1);
    let mut bytes = Vec::new();
    let read = tokio::time::timeout_at(deadline, async {
        output.read_to_end(&mut bytes).await?;
        if bytes.len() > limit {
            return Ok::<_, std::io::Error>(true);
        }
        Ok(child.wait().await?.success())
    })
    .await;
    drop(output);
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
    }
    if !matches!(read, Ok(Ok(true))) {
        return None;
    }
    let truncated = bytes.len() > limit;
    bytes.truncate(limit);
    Some((bytes, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_is_redacted_before_it_is_cut_to_size() {
        let first = "x".repeat(DIFF_LIMIT - 40);
        let diff = format!(
            "{first}\n-----BEGIN PGP PRIVATE KEY BLOCK-----\nSYNTHETIC\n{}\n-----END PGP PRIVATE KEY BLOCK-----\nvisible end",
            "z".repeat(DIFF_LIMIT)
        );
        let (captured, _) = tracked_diff(&diff, DIFF_LIMIT, &Withheld::default());
        assert!(captured.contains("[redacted:private_key]"));
        assert!(captured.ends_with("visible end"));
        assert!(!captured.contains("SYNTHETIC"));
        assert!(captured.len() <= DIFF_LIMIT);
    }

    #[test]
    fn untracked_files_of_the_state_directory_are_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        let mut paths = vec!["notes".to_owned()];
        paths.extend(["", "-wal", "-shm"].map(|end| format!("state/journal.db{end}")));
        for path in &paths {
            std::fs::write(root.join(path), "readable").unwrap();
        }
        let read = |path: &String| untracked_file(&root, Some(&state), Path::new(path));
        let text: Vec<_> = paths.iter().map(read).collect();
        assert_eq!(text, [Some("readable".to_owned()), None, None, None]);
    }

    #[test]
    fn a_withheld_file_does_not_count_as_shortened() {
        let private = format!(
            "diff --git a/.env b/.env\n--- a/.env\n+++ b/.env\n@@ -1 +1 @@\n{}",
            "+SYNTHETIC\n".repeat(DIFF_LIMIT)
        );
        let ordinary = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n+visible\n";
        let (captured, cut) = tracked_diff(
            &format!("{private}{ordinary}"),
            DIFF_LIMIT,
            &Withheld::default(),
        );
        assert!(!cut);
        assert_eq!(
            captured,
            format!("diff --git a/.env b/.env\n[contents withheld]\n{ordinary}")
        );

        // A cut after the withheld section keeps its contents out too.
        let long = format!("{private}{ordinary}{}", "+more\n".repeat(DIFF_LIMIT));
        let (captured, cut) = tracked_diff(&long, DIFF_LIMIT, &Withheld::default());
        assert!(cut);
        assert!(captured.contains("[contents withheld]"));
        assert!(!captured.contains("SYNTHETIC"));
    }

    #[test]
    fn templates_and_source_files_are_not_private() {
        for name in [
            ".env",
            ".env.local",
            ".ENV.production",
            "credentials",
            "credentials.json",
            "credentials.yml.enc",
            "credentials.unknown",
            "id_rsa.example",
        ] {
            assert!(private_name(name), "{name}");
        }
        for name in [
            ".env.example",
            ".env.local.sample",
            "credentials.json.template",
            "credentials.rs",
            "credentials.test.ts",
            "environment.rs",
        ] {
            assert!(!private_name(name), "{name}");
        }
    }

    #[test]
    fn working_tree_diff_redaction_waits_for_a_blocking_worker() {
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let (started, running) = tokio::sync::oneshot::channel();
                let (release, blocked) = tokio::sync::oneshot::channel();
                let worker = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    blocked.blocking_recv().unwrap();
                });
                running.await.unwrap();

                let mut diff = std::pin::pin!(redact_working_tree_diff(
                    b"+https://user:synthetic-secret@example.com".to_vec(),
                    DIFF_LIMIT,
                    Withheld::default()
                ));
                let first_poll =
                    std::future::poll_fn(|cx| std::task::Poll::Ready(diff.as_mut().poll(cx))).await;
                release.send(()).unwrap();
                assert!(first_poll.is_pending());
                assert!(!diff.await.unwrap().0.contains("synthetic-secret"));
                worker.await.unwrap();
            });
    }

    #[test]
    fn only_commits_made_here_since_the_mark_count() {
        let reflog = "\
i HEAD@{33} am: patch
h HEAD@{32} revert: old change
g HEAD@{31} commit (merge): resolved conflicts
f HEAD@{30} commit (amend): three again
e HEAD@{29} commit: three
d HEAD@{28} checkout: moving from main to older
c HEAD@{27} pull: Fast-forward
b HEAD@{20} cherry-pick: two
a HEAD@{20} commit: seen in the same second
9 HEAD@{10} commit: old";
        let legacy = serde_json::from_str(r#"{"at":20,"commit":"a"}"#).unwrap();
        assert_eq!(commits_since(reflog, &legacy), ["b", "f", "g", "h", "i"]);
        let missing = serde_json::from_str(r#"{"at":20,"commit":"missing"}"#).unwrap();
        assert_eq!(
            commits_since(reflog, &missing),
            ["a", "b", "f", "g", "h", "i"]
        );
    }

    #[test]
    fn lost_reflog_entry_uses_the_date_boundary() {
        let reflog = "\
e HEAD@{25} commit: new
d HEAD@{20} commit: ambiguous
c HEAD@{19} commit: before capture";
        let mark = CommitMark {
            at: 20,
            commit: Some("b".into()),
            reflog_entry: Some(1),
        };
        assert_eq!(commits_since(reflog, &mark), ["e"]);
    }
}
