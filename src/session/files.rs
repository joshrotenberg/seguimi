//! Where session files are, the file for an id and the id for a file.
//!
//! | | Claude Code | Codex |
//! |---|---|---|
//! | Root | `~/.claude`, or `CLAUDE_CONFIG_DIR` | `~/.codex`, or `CODEX_HOME` |
//! | A session's file | `projects/<project>/<id>.jsonl` | `sessions/<year>/<month>/<day>/rollout-<time>-<id>.jsonl` |
//! | Compressed | never | `.jsonl.zst`, about a week after the last write |
//! | Archived | never | moved to `archived_sessions/` |

use std::env;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::session::Provider;

/// The directories each CLI keeps its session files in.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Roots {
    /// Claude Code: a directory for each project, with a file for each
    /// session.
    pub claude_projects: PathBuf,
    /// Codex: directories by year, month and day.
    pub codex_sessions: PathBuf,
    /// Codex: the threads it has archived, in one directory.
    pub codex_archived: PathBuf,
}

impl Roots {
    /// The CLI configuration directories, defaulting to .claude and .codex
    /// in the user's home.
    pub fn from_env() -> Self {
        let home = env::home_dir().unwrap_or_default();
        let root = |variable: &str, default: &str| {
            env::var_os(variable)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(default))
        };
        Self::new(
            &root("CLAUDE_CONFIG_DIR", ".claude"),
            &root("CODEX_HOME", ".codex"),
        )
    }

    /// The roots under a Claude Code configuration directory, a Codex home
    /// directory.
    pub fn new(claude_config: &Path, codex_home: &Path) -> Self {
        Roots {
            claude_projects: claude_config.join("projects"),
            codex_sessions: codex_home.join("sessions"),
            codex_archived: codex_home.join("archived_sessions"),
        }
    }
}

/// One session's file, as its name and place describe it. Nothing in the
/// file has been read.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionFile {
    /// Provider inferred from the file name.
    pub provider: Provider,
    /// Native session ID inferred from the file name.
    pub id: String,
    /// Path to the session record.
    pub path: PathBuf,
    /// The file is zstd-compressed. Codex does that to a session about a
    /// week after its last write.
    pub compressed: bool,
    /// Codex moved the thread to its archive.
    pub archived: bool,
}

/// `2026-11-28T15-57-33`, the time in a Codex file name.
const CODEX_TIME: &[u8] = b"dddd-dd-ddTdd-dd-dd";

/// The thread id in a Codex file name: what follows `rollout-<time>-`, up
/// to a `_`. After `thread/revert`, Codex writes the thread to a new file
/// named `rollout-<time>-<thread id>_<rollout id>`; the thread id stays.
fn codex_id(stem: &str) -> Option<&str> {
    let rest = stem.strip_prefix("rollout-")?.as_bytes();
    let time_is_right = rest.len() > CODEX_TIME.len()
        && CODEX_TIME
            .iter()
            .zip(rest)
            .all(|(shape, byte)| match shape {
                b'd' => byte.is_ascii_digit(),
                other => byte == other,
            })
        && rest[CODEX_TIME.len()] == b'-';
    if !time_is_right {
        return None;
    }
    // The time is ASCII, so the id starts on a character boundary.
    let rest = &stem["rollout-".len() + CODEX_TIME.len() + 1..];
    match rest.split_once('_') {
        Some((_, "")) => None,
        Some((thread, _)) => Some(thread),
        None => Some(rest),
    }
}

impl SessionFile {
    /// Use the identity supplied by a host alongside its transcript path.
    pub fn with_identity(
        provider: Provider,
        id: impl Into<String>,
        path: impl Into<PathBuf>,
    ) -> Self {
        let path = path.into();
        let compressed = provider == Provider::Codex
            && path.extension().is_some_and(|extension| extension == "zst");
        let archived = provider == Provider::Codex
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|directory| directory == "archived_sessions");
        Self {
            provider,
            id: id.into(),
            path,
            compressed,
            archived,
        }
    }

    /// Reads the provider and the id from a path. `None` when the name is
    /// not that of a session file.
    pub fn from_path(path: impl Into<PathBuf>) -> Option<Self> {
        let path = path.into();
        let name = path.file_name()?.to_str()?;
        let (stem, compressed) = match name.strip_suffix(".jsonl.zst") {
            Some(stem) => (stem, true),
            None => (name.strip_suffix(".jsonl")?, false),
        };
        let (provider, id) = if stem.starts_with("rollout-") {
            (Provider::Codex, codex_id(stem)?)
        } else if compressed {
            // Claude Code does not compress its files.
            return None;
        } else {
            (Provider::Claude, stem)
        };
        if id.is_empty() {
            return None;
        }
        Some(Self::with_identity(provider, id.to_owned(), path))
    }

    /// The time in a Codex file name, when the file was started. `None`
    /// for Claude Code.
    fn started(&self) -> Option<&str> {
        let name = self.path.file_name()?.to_str()?;
        (self.provider == Provider::Codex)
            .then(|| name.get("rollout-".len().."rollout-".len() + CODEX_TIME.len()))
            .flatten()
    }

    /// Whether this file, rather than `other` for the same session, is the
    /// one its provider writes: an active file before an archived one, the
    /// rollout started later (as after `thread/revert`) before an earlier
    /// one, and a plain copy before a compressed one. Equal files keep
    /// `other`.
    pub fn supersedes(&self, other: &SessionFile) -> bool {
        fn rank(file: &SessionFile) -> (bool, Option<&str>, bool) {
            (!file.archived, file.started(), !file.compressed)
        }
        rank(self) > rank(other)
    }

    /// Gives each line that starts at or after `start` bytes of records,
    /// first to last and without its line end, until `each` breaks. `start`
    /// counts bytes after decompressing the file. A line longer
    /// than `max` bytes is given as its first `max` bytes with `complete`
    /// false; the rest is read past, never held. One line is held at a time.
    /// Returns an error if the file cannot be read.
    pub fn lines_from(
        &self,
        start: u64,
        max: usize,
        mut each: impl FnMut(&[u8], bool) -> ControlFlow<()>,
    ) -> io::Result<()> {
        let source = fs::File::open(&self.path)?;
        let mut reader: Box<dyn BufRead> = if self.compressed {
            let mut decoder = BufReader::new(zstd::Decoder::new(source)?);
            io::copy(&mut (&mut decoder).take(start), &mut io::sink())?;
            Box::new(decoder)
        } else {
            let mut source = source;
            source.seek(SeekFrom::Start(start))?;
            Box::new(BufReader::new(source))
        };
        let mut give = |line: &[u8], complete: bool| {
            let line = if complete {
                line.strip_suffix(b"\r").unwrap_or(line)
            } else {
                line
            };
            each(line, complete)
        };
        let mut line = Vec::new();
        let mut complete = true;
        loop {
            let buffer = reader.fill_buf()?;
            if buffer.is_empty() {
                if !line.is_empty() || !complete {
                    let _ = give(&line, complete);
                }
                return Ok(());
            }
            let end = buffer.iter().position(|byte| *byte == b'\n');
            let piece = &buffer[..end.unwrap_or(buffer.len())];
            let room = max.saturating_sub(line.len());
            if piece.len() > room {
                line.extend_from_slice(&piece[..room]);
                complete = false;
            } else {
                line.extend_from_slice(piece);
            }
            let used = end.map_or(buffer.len(), |end| end + 1);
            reader.consume(used);
            if end.is_some() {
                if give(&line, complete).is_break() {
                    return Ok(());
                }
                line.clear();
                complete = true;
            }
        }
    }
}

/// The directories and the regular files in a directory, by name. A link
/// counts as what it leads to. A directory that is missing or cannot be read
/// holds nothing.
fn entries(directory: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut directories, mut files) = (Vec::new(), Vec::new());
    if let Ok(read) = fs::read_dir(directory) {
        for entry in read.flatten() {
            let kind = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => fs::metadata(entry.path()).map(|m| m.file_type()),
                kind => kind,
            };
            match kind {
                Ok(kind) if kind.is_dir() => directories.push(entry.path()),
                // Not a pipe or a socket: opening one could wait forever.
                Ok(kind) if kind.is_file() => files.push(entry.path()),
                _ => {}
            }
        }
    }
    directories.sort();
    files.sort();
    (directories, files)
}

fn collect(directory: &Path, provider: Provider, found: &mut Vec<SessionFile>) {
    let (_, files) = entries(directory);
    found.extend(
        files
            .into_iter()
            .filter_map(SessionFile::from_path)
            .filter(|file| file.provider == provider),
    );
}

/// Every session file under the roots: Claude Code's, then Codex's, then
/// Codex's archive, each in the order of their paths.
///
/// Claude Code keeps the files of subagents one level further down. They are
/// not sessions and are not listed.
pub fn all(roots: &Roots) -> Vec<SessionFile> {
    let mut found = Vec::new();
    for project in entries(&roots.claude_projects).0 {
        collect(&project, Provider::Claude, &mut found);
    }
    found.extend(codex(roots));
    found
}

/// Every Codex session file under the roots, active then archived, each in
/// the order of their paths. Claude Code's directories are not read.
pub fn codex(roots: &Roots) -> Vec<SessionFile> {
    let mut found = Vec::new();
    for day in codex_days(roots) {
        collect(&day, Provider::Codex, &mut found);
    }
    collect(&roots.codex_archived, Provider::Codex, &mut found);
    found
}

fn codex_days(roots: &Roots) -> impl Iterator<Item = PathBuf> {
    entries(&roots.codex_sessions)
        .0
        .into_iter()
        .flat_map(|year| {
            entries(&year)
                .0
                .into_iter()
                .flat_map(|month| entries(&month).0)
        })
}

/// No single session has this id: none starts with it, or more than one
/// does.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct NoSession {
    /// Full ID or prefix supplied to the lookup.
    pub id: String,
    /// The ids that start with it.
    pub matches: Vec<String>,
}

impl fmt::Display for NoSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.matches.len() {
            0 => write!(f, "No session starts with {}.", self.id),
            n => {
                const MAX_CANDIDATES: usize = 10;
                let candidates = &self.matches[..n.min(MAX_CANDIDATES)];
                write!(
                    f,
                    "{n} sessions start with {}. Candidates: {}",
                    self.id,
                    candidates.join(", ")
                )?;
                if n > MAX_CANDIDATES {
                    write!(f, " ({} more)", n - MAX_CANDIDATES)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for NoSession {}

/// The session with this id. A full id wins. Short of that, the start of an
/// id that only one session has.
///
/// One session can have several files: Codex writes the compressed copy
/// before it removes the plain one, and starts a new file for the thread
/// after `thread/revert`. The file that [supersedes](SessionFile::supersedes)
/// the others is the session's file.
/// Returns an error if the ID identifies no session or more than one session.
pub fn find(roots: &Roots, id: &str) -> Result<SessionFile, NoSession> {
    find_in(all(roots), id)
}

/// Resolve an id or unique prefix within one provider, including archived files.
pub fn find_by_provider(
    roots: &Roots,
    provider: Provider,
    id: &str,
) -> Result<SessionFile, NoSession> {
    find_in(
        all(roots)
            .into_iter()
            .filter(|file| file.provider == provider),
        id,
    )
}

/// Resolve an id or unique prefix among one provider's plain, active files.
pub fn find_active(roots: &Roots, provider: Provider, id: &str) -> Result<SessionFile, NoSession> {
    let mut files = Vec::new();
    match provider {
        Provider::Claude => {
            for project in entries(&roots.claude_projects).0 {
                collect(&project, provider, &mut files);
            }
        }
        Provider::Codex => {
            for day in codex_days(roots) {
                collect(&day, provider, &mut files);
            }
        }
    }
    find_in(files.into_iter().filter(|file| !file.compressed), id)
}

fn find_in(
    files: impl IntoIterator<Item = SessionFile>,
    id: &str,
) -> Result<SessionFile, NoSession> {
    let mut sessions: Vec<SessionFile> = Vec::new();
    for file in files.into_iter().filter(|file| file.id.starts_with(id)) {
        match sessions
            .iter_mut()
            .find(|known| known.provider == file.provider && known.id == file.id)
        {
            Some(known) if file.supersedes(known) => *known = file,
            Some(_) => {}
            None => sessions.push(file),
        }
    }
    let exact = sessions.iter().filter(|file| file.id == id).count();
    let mut matches: Vec<SessionFile> = sessions
        .into_iter()
        .filter(|file| match exact {
            0 => !id.is_empty() && file.id.starts_with(id),
            _ => file.id == id,
        })
        .collect();
    if matches.len() == 1 {
        return Ok(matches.remove(0));
    }
    Err(NoSession {
        id: id.to_owned(),
        matches: matches.into_iter().map(|file| file.id).collect(),
    })
}

/// Read the original working directory, falling back to recent Claude records.
pub fn session_cwd(file: &SessionFile, tail_limit: usize) -> io::Result<Option<PathBuf>> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    if !file.path.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular transcript",
        ));
    }
    let absolute = |cwd: &Value| {
        cwd.as_str()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let source = fs::File::open(&file.path)?;
    let reader: Box<dyn Read> = if file.compressed {
        Box::new(zstd::Decoder::new(source)?)
    } else {
        Box::new(source)
    };
    let mut reader = BufReader::new(reader.take(LIMIT + 1));
    let mut consumed = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = reader.read_until(b'\n', &mut line)?;
        consumed += size as u64;
        if size == 0 || consumed > LIMIT {
            break;
        }
        let record = serde_json::from_slice::<Value>(&line).ok();
        match file.provider {
            Provider::Codex => {
                return Ok(record
                    .filter(|record| record["type"] == "session_meta")
                    .and_then(|record| absolute(&record["payload"]["cwd"])));
            }
            Provider::Claude => {
                if let Some(cwd) = record.and_then(|record| absolute(&record["cwd"])) {
                    return Ok(Some(cwd));
                }
            }
        }
    }
    if file.provider == Provider::Codex {
        return Ok(None);
    }
    let (tail, _) = super::transcript_tail(file, tail_limit)?;
    Ok(tail.rsplit(|byte| *byte == b'\n').find_map(|line| {
        let record: Value = serde_json::from_slice(line).ok()?;
        absolute(&record["cwd"])
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::testdir::TestDir;

    const CLAUDE_ID: &str = "f9a6880b-48aa-4aa3-a81b-f6e7f07c8fb1";
    const CODEX_ID_1: &str = "01a22497-bb5c-75e3-848e-ac796bcf919b";
    const CODEX_ID_2: &str = "01a22498-08ef-7fe2-90db-a865a9d19863";
    const ARCHIVED_ID: &str = "019fab57-70f4-75d3-9afb-c904fc16e3de";

    /// One Claude Code session, two Codex sessions of the same minute, one
    /// of them compressed, and one archived Codex thread.
    fn machine() -> (TestDir, Roots) {
        let dir = TestDir::new();
        dir.write(
            &format!(".claude/projects/-work-app/{CLAUDE_ID}.jsonl"),
            b"{}\n",
        );
        dir.write(
            &format!(".claude/projects/-work-app/{CLAUDE_ID}/subagents/agent-a1.jsonl"),
            b"{}\n",
        );
        dir.write(".claude/projects/-work-app/notes.txt", b"not a session\n");
        dir.write(
            &format!(".codex/sessions/2026/11/28/rollout-2026-11-28T15-57-33-{CODEX_ID_1}.jsonl"),
            b"{}\n",
        );
        dir.write(
            &format!(
                ".codex/sessions/2026/11/28/rollout-2026-11-28T15-57-53-{CODEX_ID_2}.jsonl.zst"
            ),
            b"",
        );
        dir.write(
            &format!(
                ".codex/archived_sessions/rollout-2026-07-28T17-47-42-{ARCHIVED_ID}.jsonl.zst"
            ),
            b"",
        );
        let roots = Roots::new(&dir.path().join(".claude"), &dir.path().join(".codex"));
        (dir, roots)
    }

    #[test]
    fn a_claude_file_is_named_by_its_id() {
        let file = SessionFile::from_path(format!("/x/projects/-work/{CLAUDE_ID}.jsonl"))
            .expect("a session file");
        assert_eq!(file.provider, Provider::Claude);
        assert_eq!(file.id, CLAUDE_ID);
        assert!(!file.compressed);
        assert!(!file.archived);
    }

    #[test]
    fn a_codex_file_ends_in_its_id() {
        let file = SessionFile::from_path(format!(
            "/x/sessions/2026/11/28/rollout-2026-11-28T15-57-33-{CODEX_ID_1}.jsonl"
        ))
        .expect("a session file");
        assert_eq!(file.provider, Provider::Codex);
        assert_eq!(file.id, CODEX_ID_1);
        assert!(!file.compressed);
    }

    #[test]
    fn a_compressed_archived_codex_file_says_so() {
        let file = SessionFile::from_path(format!(
            "/x/archived_sessions/rollout-2026-07-28T17-47-42-{ARCHIVED_ID}.jsonl.zst"
        ))
        .expect("a session file");
        assert_eq!(file.id, ARCHIVED_ID);
        assert!(file.compressed);
        assert!(file.archived);
    }

    #[test]
    fn another_name_is_not_a_session_file() {
        for name in [
            "/x/notes.txt",
            "/x/.jsonl",
            "/x/rollout-.jsonl",
            // no time before the id
            "/x/rollout-01a22497-bb5c-75e3-848e-ac796bcf919b.jsonl",
            "/x/rollout-2026-11-28T15-57-33.jsonl",
            "/x/rollout-2026-11-28T15-57-33-.jsonl",
            "/x/rollout-2026-11-28 15-57-33-id.jsonl",
            // a rollout id with no thread id, or a thread id with no rollout id
            "/x/rollout-2026-11-28T15-57-33-_01a22497.jsonl",
            "/x/rollout-2026-11-28T15-57-33-01a22497_.jsonl",
            // Claude Code does not compress
            "/x/projects/-work/f9a6880b-48aa-4aa3-a81b-f6e7f07c8fb1.jsonl.zst",
        ] {
            assert_eq!(SessionFile::from_path(name), None, "{name}");
        }
    }

    #[test]
    fn only_a_codex_file_is_archived() {
        let claude = SessionFile::from_path(format!("/x/archived_sessions/{CLAUDE_ID}.jsonl"))
            .expect("a session file");
        assert!(!claude.archived);
    }

    #[test]
    fn a_session_with_two_files_is_one_session() {
        // Codex writes the compressed copy before it removes the plain one.
        let (dir, roots) = machine();
        dir.write(
            &format!(
                ".codex/sessions/2026/11/28/rollout-2026-11-28T15-57-33-{CODEX_ID_1}.jsonl.zst"
            ),
            b"",
        );
        dir.write(
            &format!(".codex/archived_sessions/rollout-2026-11-28T15-57-33-{CODEX_ID_1}.jsonl.zst"),
            b"",
        );
        for id in [CODEX_ID_1, "01a22497"] {
            let found = find(&roots, id).expect("one session");
            assert_eq!(found.id, CODEX_ID_1);
            assert!(!found.compressed, "{id}: the plain file is the session's");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_counts_as_what_it_leads_to_and_other_things_are_passed_over() {
        let (dir, roots) = machine();
        let project = dir.path().join(".claude/projects/-work-app");
        let linked = "0b1e2f3a-48aa-4aa3-a81b-f6e7f07c8fb1";
        std::os::unix::fs::symlink(
            project.join(format!("{CLAUDE_ID}.jsonl")),
            project.join(format!("{linked}.jsonl")),
        )
        .expect("a link");
        // A directory with a session file's name is not a file.
        std::fs::create_dir(project.join("1c2d3e4f-48aa-4aa3-a81b-f6e7f07c8fb1.jsonl"))
            .expect("a directory");
        let ids: Vec<String> = all(&roots)
            .into_iter()
            .filter(|file| file.provider == Provider::Claude)
            .map(|file| file.id)
            .collect();
        assert_eq!(ids, [linked, CLAUDE_ID]);
    }

    #[test]
    fn all_lists_sessions_and_not_subagents_or_other_files() {
        let (_dir, roots) = machine();
        let ids: Vec<String> = all(&roots).into_iter().map(|file| file.id).collect();
        assert_eq!(ids, [CLAUDE_ID, CODEX_ID_1, CODEX_ID_2, ARCHIVED_ID]);
    }

    #[test]
    fn codex_lists_only_codex_files() {
        let (_dir, roots) = machine();
        let ids: Vec<String> = codex(&roots).into_iter().map(|file| file.id).collect();
        assert_eq!(ids, [CODEX_ID_1, CODEX_ID_2, ARCHIVED_ID]);
    }

    #[test]
    fn lines_from_an_offset_read_the_same_in_plain_and_compressed_files() {
        let dir = TestDir::new();
        let text = "{\"a\":1}\n{\"b\":2}\r\n{\"c\":3}";
        let plain = SessionFile::from_path(dir.write(
            &format!("rollout-2026-11-28T15-57-33-{CODEX_ID_1}.jsonl"),
            text.as_bytes(),
        ))
        .expect("a session file");
        let compressed = SessionFile::from_path(dir.write(
            &format!("rollout-2026-11-28T15-57-33-{CODEX_ID_1}.jsonl.zst"),
            &zstd::encode_all(text.as_bytes(), 3).expect("compressed"),
        ))
        .expect("a session file");
        for file in [&plain, &compressed] {
            let read = |start| {
                let mut lines = Vec::new();
                file.lines_from(start, 64, |line, complete| {
                    assert!(complete);
                    lines.push(String::from_utf8_lossy(line).into_owned());
                    ControlFlow::Continue(())
                })
                .expect("read");
                lines
            };
            assert_eq!(read(0), ["{\"a\":1}", "{\"b\":2}", "{\"c\":3}"]);
            assert_eq!(read(8), ["{\"b\":2}", "{\"c\":3}"]);
            assert_eq!(read(text.len() as u64), Vec::<String>::new());
            assert_eq!(read(1000), Vec::<String>::new());
        }
        let missing = SessionFile::from_path(
            dir.path()
                .join(format!("rollout-2026-11-28T15-57-33-{CODEX_ID_2}.jsonl")),
        )
        .expect("a session file name");
        assert!(
            missing
                .lines_from(0, 64, |_, _| ControlFlow::Continue(()))
                .is_err()
        );
    }

    #[test]
    fn lines_over_the_cap_are_cut_and_reading_can_stop() {
        let dir = TestDir::new();
        let long = "x".repeat(100_000);
        let text = format!("short\n{long}\nafter\r\nlast\nunread\n");
        for (name, bytes) in [
            (
                "rollout-2026-11-28T15-57-33-id.jsonl",
                text.clone().into_bytes(),
            ),
            (
                "rollout-2026-11-28T15-57-33-id.jsonl.zst",
                zstd::encode_all(text.as_bytes(), 3).expect("compressed"),
            ),
        ] {
            let file = SessionFile::from_path(dir.write(name, &bytes)).expect("a session file");
            let mut lines = Vec::new();
            file.lines_from(0, 10, |line, complete| {
                lines.push((String::from_utf8_lossy(line).into_owned(), complete));
                if line == b"last" {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .expect("read");
            assert_eq!(
                lines,
                [
                    ("short".to_owned(), true),
                    ("x".repeat(10), false),
                    ("after".to_owned(), true),
                    ("last".to_owned(), true),
                ]
            );
        }
    }

    #[test]
    fn a_reverted_codex_thread_is_found_by_its_thread_id_in_its_newest_file() {
        let (dir, roots) = machine();
        let reverted = format!(
            ".codex/sessions/2026/11/29/rollout-2026-11-29T09-00-00-{CODEX_ID_1}_019fab57-0000-7000-8000-000000000001.jsonl"
        );
        let path = dir.write(&reverted, b"{}\n");
        let file = SessionFile::from_path(&path).expect("a session file");
        assert_eq!(file.id, CODEX_ID_1);
        assert!(!file.archived && !file.compressed);
        for id in [CODEX_ID_1, "01a22497"] {
            let found = find(&roots, id).expect("one session");
            assert_eq!(found.path, path, "{id}: the file Codex writes after revert");
            assert_eq!(
                find_active(&roots, Provider::Codex, id)
                    .expect("one session")
                    .path,
                path
            );
        }
        // An archived copy, even a later one, does not supersede the active file.
        dir.write(
            &format!(
                ".codex/archived_sessions/rollout-2026-11-30T09-00-00-{CODEX_ID_1}_019fab57-0000-7000-8000-000000000002.jsonl"
            ),
            b"{}\n",
        );
        assert_eq!(find(&roots, CODEX_ID_1).expect("one session").path, path);
    }

    #[test]
    fn missing_roots_hold_nothing() {
        let dir = TestDir::new();
        let roots = Roots::new(&dir.path().join("no-claude"), &dir.path().join("no-codex"));
        assert_eq!(all(&roots), []);
    }

    #[test]
    fn find_takes_a_full_id_or_a_start_only_one_session_has() {
        let (_dir, roots) = machine();
        assert_eq!(find(&roots, CLAUDE_ID).expect("found").id, CLAUDE_ID);
        assert_eq!(find(&roots, "f9a6").expect("found").id, CLAUDE_ID);
        assert_eq!(find(&roots, "01a22498").expect("found").id, CODEX_ID_2);
        assert!(find(&roots, "019fab57").expect("found").archived);
    }

    #[test]
    fn find_refuses_a_start_that_none_or_several_have() {
        let (_dir, roots) = machine();
        let none = find(&roots, "ffff").expect_err("no such session");
        assert_eq!(none.matches, Vec::<String>::new());
        assert_eq!(none.to_string(), "No session starts with ffff.");

        // Codex ids begin with the time: two sessions of one minute share it.
        let several = find(&roots, "01a2249").expect_err("two sessions");
        assert_eq!(several.matches, [CODEX_ID_1, CODEX_ID_2]);
        assert_eq!(
            several.to_string(),
            format!("2 sessions start with 01a2249. Candidates: {CODEX_ID_1}, {CODEX_ID_2}")
        );

        assert!(find(&roots, "").is_err());
    }
}
