//! One-off reviews: a single review outside any follower, asked for by a
//! session. Its request has no follower and carries what it covers.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{ids, queue::Kind};

/// The reviewers a one-off may ask for. It is one review, so never
/// `alternate`.
pub const REVIEWERS: [&str; 3] = ["opposite", "claude", "codex"];
/// The longest `path:` glob.
pub const MAX_GLOB_CHARS: usize = 200;
/// The most seconds a caller may wait.
pub const MAX_WAIT_S: u64 = 3600;

/// What a one-off review covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Since the session's latest follower checkpoint, or since the session
    /// started.
    SinceLast,
    /// The files that match a glob, relative to the workspace root.
    Path(String),
    /// The commits after the first and up to the second.
    Commits(String, String),
    /// The working tree against HEAD.
    Diff,
    /// The session's transcript, without Git changes.
    Transcript,
}

impl Scope {
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        match text {
            "" | "since_last" => return Ok(Self::SinceLast),
            "diff" => return Ok(Self::Diff),
            "transcript" => return Ok(Self::Transcript),
            _ => {}
        }
        if let Some(glob) = text.strip_prefix("path:") {
            let glob = glob.trim();
            if glob.is_empty()
                || glob.chars().count() > MAX_GLOB_CHARS
                || glob.starts_with('/')
                || glob.contains('\0')
                || glob.split('/').any(|part| part == "..")
            {
                return Err(format!(
                    "path: takes a glob inside the workspace, at most {MAX_GLOB_CHARS} characters"
                ));
            }
            return Ok(Self::Path(glob.to_owned()));
        }
        if let Some(range) = text.strip_prefix("commits:") {
            let (from, to) = range
                .split_once("..")
                .filter(|(from, to)| revision(from) && revision(to))
                .ok_or("commits: takes two revisions, as commits:<a>..<b>")?;
            return Ok(Self::Commits(from.to_owned(), to.to_owned()));
        }
        Err(format!(
            "unknown scope {text}: use since_last, path:<glob>, commits:<a>..<b>, diff or transcript"
        ))
    }

    pub fn as_string(&self) -> String {
        match self {
            Self::SinceLast => "since_last".to_owned(),
            Self::Path(glob) => format!("path:{glob}"),
            Self::Commits(from, to) => format!("commits:{from}..{to}"),
            Self::Diff => "diff".to_owned(),
            Self::Transcript => "transcript".to_owned(),
        }
    }

    /// The scope as the review header names it.
    pub fn describe(&self) -> String {
        match self {
            Self::SinceLast => "what the session did since its last review".to_owned(),
            Self::Path(glob) => format!("the files matching {glob}"),
            Self::Commits(from, to) => format!("the commits {}..{}", short(from), short(to)),
            Self::Diff => "the working tree against HEAD".to_owned(),
            Self::Transcript => "the session's transcript".to_owned(),
        }
    }
}

/// A revision name Git may get as an argument: no option, no spaces.
fn revision(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 100
        && !text.starts_with('-')
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/~^@{}-".contains(c))
}

fn short(revision: &str) -> &str {
    if revision.len() == 40 && revision.chars().all(|c| c.is_ascii_hexdigit()) {
        &revision[..12]
    } else {
        revision
    }
}

/// What a one-off request carries, in `requests.oneoff_json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Oneoff {
    pub provider: String,
    pub session_id: String,
    pub workspace_id: String,
    /// A preset or `custom`; `None` picks one from what the scope covers.
    pub focus: Option<String>,
    pub focus_text: Option<String>,
    pub scope: String,
    /// `opposite`, `claude` or `codex`.
    pub reviewer: String,
}

/// Queues a one-off review. Returns the request's ID.
pub fn enqueue(conn: &Connection, oneoff: &Oneoff, now: i64) -> rusqlite::Result<String> {
    let id = ids::new_id();
    conn.execute(
        "INSERT INTO requests (id, follower_id, kind, oneoff_json, not_before, state, created_at)
         VALUES (?1, NULL, ?2, ?3, ?4, 'queued', ?4)",
        params![
            id,
            Kind::Now.as_str(),
            serde_json::to_string(oneoff).unwrap_or_default(),
            now
        ],
    )?;
    Ok(id)
}

/// Where a request stands: its state and, once it ran, its review.
pub fn status(
    conn: &Connection,
    request_id: &str,
) -> rusqlite::Result<Option<(String, Option<String>)>> {
    conn.query_row(
        "SELECT state, review_id FROM requests WHERE id = ?1",
        [request_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_parse_and_print_back() {
        for text in [
            "since_last",
            "path:src/**",
            "commits:main..HEAD",
            "commits:a1b2c3^..HEAD~2",
            "diff",
            "transcript",
        ] {
            assert_eq!(Scope::parse(text).unwrap().as_string(), text);
        }
        assert_eq!(Scope::parse("").unwrap(), Scope::SinceLast);
        for bad in [
            "path:",
            "path:/etc/*",
            "path:../x",
            "commits:main",
            "commits:--output=x..HEAD",
            "commits:a b..c",
            "all",
        ] {
            assert!(Scope::parse(bad).is_err(), "{bad}");
        }
    }
}
