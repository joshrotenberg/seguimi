//! Host sessions, as hooks report them.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use crate::process::Identity;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "claude" => Some(Provider::Claude),
            "codex" => Some(Provider::Codex),
            _ => None,
        }
    }

    pub fn opposite(self) -> Self {
        match self {
            Provider::Claude => Provider::Codex,
            Provider::Codex => Provider::Claude,
        }
    }
}

/// A native session ID is used in file names and command lines, so only a
/// plain token is accepted.
pub fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// What one hook payload says about its session.
pub struct Seen<'a> {
    pub provider: Provider,
    pub session_id: &'a str,
    pub transcript_path: &'a Path,
    pub cwd: &'a Path,
    /// The host process, when the hook could find it.
    pub host: Option<Identity>,
    /// True for `SessionStart`, which also clears an earlier end.
    pub start: bool,
}

/// Inserts the session or updates its paths and last-seen time.
pub fn upsert(conn: &Connection, seen: &Seen<'_>, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO sessions
           (provider, session_id, transcript_path, cwd, host_pid, host_start, started_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
         ON CONFLICT (provider, session_id) DO UPDATE SET
           transcript_path = excluded.transcript_path,
           cwd = excluded.cwd,
           host_pid = coalesce(excluded.host_pid, host_pid),
           host_start = coalesce(excluded.host_start, host_start),
           started_at = CASE WHEN ?8 THEN excluded.started_at ELSE started_at END,
           ended_at = CASE WHEN ?8 THEN NULL ELSE ended_at END,
           last_seen_at = excluded.last_seen_at",
        params![
            seen.provider.as_str(),
            seen.session_id,
            seen.transcript_path.to_string_lossy(),
            seen.cwd.to_string_lossy(),
            seen.host.map(|host| host.pid),
            seen.host.map(|host| host.start as i64),
            now,
            seen.start,
        ],
    )?;
    Ok(())
}

/// Marks a session that runs without a person.
pub fn mark_headless(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE sessions SET headless = 1 WHERE provider = ?1 AND session_id = ?2",
        params![provider.as_str(), session_id],
    )?;
    Ok(())
}

/// Counts one tool call of the session since its last review.
/// seguimi's own calls count only toward telling a turn that did nothing
/// else. Returns the session's tool calls since its last review.
pub fn count_tool_call(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    own: bool,
) -> rusqlite::Result<i64> {
    conn.query_row(
        "UPDATE sessions SET
           tool_calls_since_review = tool_calls_since_review + (1 - ?3),
           turn_tool_calls = turn_tool_calls + (1 - ?3),
           turn_own_calls = turn_own_calls + ?3
         WHERE provider = ?1 AND session_id = ?2
         RETURNING tool_calls_since_review",
        params![provider.as_str(), session_id, own],
        |row| row.get(0),
    )
}

/// Starts a turn with a user prompt: its counts begin at zero, and the
/// prompt is counted.
pub fn start_turn(conn: &Connection, provider: Provider, session_id: &str) -> rusqlite::Result<()> {
    reset_turn(conn, provider, session_id, 1)
}

/// Sets the counts of the turn to zero and adds `prompts` to the prompts of
/// the session.
fn reset_turn(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    prompts: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE sessions SET turn_tool_calls = 0, turn_own_calls = 0, prompts = prompts + ?3
         WHERE provider = ?1 AND session_id = ?2",
        params![provider.as_str(), session_id, prompts],
    )?;
    Ok(())
}

/// Ends a turn. Returns false for a turn whose only tool calls were
/// seguimi's own, such as closing items, which needs no review.
pub fn end_turn(conn: &Connection, provider: Provider, session_id: &str) -> rusqlite::Result<bool> {
    let (work, own): (i64, i64) = conn.query_row(
        "SELECT turn_tool_calls, turn_own_calls FROM sessions
         WHERE provider = ?1 AND session_id = ?2",
        params![provider.as_str(), session_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    // A stop is not a prompt: reminders count user turns.
    reset_turn(conn, provider, session_id, 0)?;
    Ok(work > 0 || own == 0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub provider: Provider,
    pub session_id: String,
    pub transcript_path: PathBuf,
    pub cwd: PathBuf,
}

const COLUMNS: &str = "provider, session_id, transcript_path, cwd";

fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let provider: String = row.get(0)?;
    Ok(Session {
        provider: Provider::parse(&provider).unwrap_or(Provider::Claude),
        session_id: row.get(1)?,
        transcript_path: PathBuf::from(row.get::<_, String>(2)?),
        cwd: PathBuf::from(row.get::<_, String>(3)?),
    })
}

pub fn find(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
) -> rusqlite::Result<Option<Session>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM sessions WHERE provider = ?1 AND session_id = ?2"),
        params![provider.as_str(), session_id],
        read,
    )
    .optional()
}

/// The session that most recently started under one of these processes and
/// has not ended.
pub fn find_by_host(
    conn: &Connection,
    hosts: impl IntoIterator<Item = Identity>,
) -> rusqlite::Result<Option<Session>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS}, started_at FROM sessions
         WHERE host_pid = ?1 AND host_start = ?2 AND ended_at IS NULL
         ORDER BY started_at DESC LIMIT 1"
    ))?;
    let mut latest: Option<(i64, Session)> = None;
    for host in hosts {
        let found = statement
            .query_row(params![host.pid, host.start as i64], |row| {
                Ok((row.get::<_, i64>(4)?, read(row)?))
            })
            .optional()?;
        if let Some(found) = found
            && latest.as_ref().is_none_or(|(at, _)| found.0 > *at)
        {
            latest = Some(found);
        }
    }
    Ok(latest.map(|(_, session)| session))
}
