//! Followers: one standing reviewer on one host session.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{focus, ids, session::Provider};

/// The focus a new auto follower starts with.
pub const GENERAL: &str = "general";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Follower {
    pub id: String,
    pub focus: String,
    /// The reviewer provider, with `opposite` resolved.
    pub reviewer: Provider,
}

impl Follower {
    /// The line a session gets when it is followed.
    pub fn line(&self) -> String {
        format!(
            "[seguimi] following: {} reviewer, {} focus. seguimi unfollow to stop.",
            self.reviewer.as_str(),
            self.focus
        )
    }
}

/// What a new follower starts from.
pub struct New<'a> {
    pub provider: Provider,
    pub session_id: &'a str,
    pub workspace_id: &'a str,
    /// `HEAD` at follow time. Reviews cover changes after it.
    pub checkpoint_commit: Option<&'a str>,
    /// The working tree at follow time, to tell whether it changed since.
    pub checkpoint_dirty_hash: &'a str,
    /// Transcript size at follow time. Reviews cover activity after it.
    pub transcript_offset: u64,
    /// A hash of the bytes before that offset.
    pub transcript_anchor: Option<&'a str>,
    /// `auto`, a preset or `custom`, as `focus::validate` returns it.
    pub focus: &'a str,
    pub focus_text: Option<&'a str>,
}

/// Creates a follower of the session, or makes a stopped or paused one
/// active again. Returns it and whether it was already active.
///
/// An `auto` follower is the session's one unpinned follower: it starts as
/// `general` and picks its preset again for every review. Any other focus
/// pins it, and an unpinned follower that has that focus now is pinned.
pub fn follow(conn: &Connection, new: &New<'_>, now: i64) -> rusqlite::Result<(Follower, bool)> {
    let auto = new.focus == focus::AUTO;
    let existing: Option<(String, String, String)> = if auto {
        conn.query_row(
            "SELECT id, state, focus FROM followers
             WHERE provider = ?1 AND session_id = ?2 AND focus_pinned = 0",
            params![new.provider.as_str(), new.session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
    } else {
        conn.query_row(
            "SELECT id, state, focus FROM followers
             WHERE provider = ?1 AND session_id = ?2 AND focus = ?3",
            params![new.provider.as_str(), new.session_id, new.focus],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
    }
    .optional()?;
    let follower = |id, focus| Follower {
        id,
        focus,
        reviewer: new.provider.opposite(),
    };
    if let Some((id, state, focus)) = existing {
        if !auto || new.focus_text.is_some() {
            conn.execute(
                "UPDATE followers SET focus_pinned = ?2, focus_text = coalesce(?3, focus_text)
                 WHERE id = ?1",
                params![id, !auto, new.focus_text],
            )?;
        }
        if state == "active" {
            return Ok((follower(id, focus), true));
        }
        conn.execute(
            "UPDATE followers SET state = 'active', paused_until = NULL, failures_in_row = 0,
               backoff_until = NULL, workspace_id = ?2,
               checkpoint_commit = ?3, checkpoint_dirty_hash = ?4, transcript_offset = ?5,
               transcript_anchor = ?7, updated_at = ?6
             WHERE id = ?1",
            params![
                id,
                new.workspace_id,
                new.checkpoint_commit,
                new.checkpoint_dirty_hash,
                new.transcript_offset as i64,
                now,
                new.transcript_anchor
            ],
        )?;
        crate::queue::resumed(conn, &id, now)?;
        return Ok((follower(id, focus), false));
    }
    // A new auto follower starts as general, unless a pinned one has that.
    let focus = if auto {
        let taken: Vec<String> = conn
            .prepare("SELECT focus FROM followers WHERE provider = ?1 AND session_id = ?2")?
            .query_map(params![new.provider.as_str(), new.session_id], |row| {
                row.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?;
        focus::Preset::ALL
            .into_iter()
            .map(focus::Preset::as_str)
            .find(|preset| !taken.iter().any(|focus| focus == preset))
            .unwrap_or(GENERAL)
            .to_owned()
    } else {
        new.focus.to_owned()
    };
    let id = ids::new_id();
    conn.execute(
        "INSERT INTO followers
           (id, provider, session_id, workspace_id, focus, focus_text, focus_pinned, reviewer,
            state, checkpoint_commit, checkpoint_dirty_hash, transcript_offset,
            transcript_anchor, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?11, ?12, 'opposite', 'active', ?6, ?7, ?8, ?10, ?9, ?9)",
        params![
            id,
            new.provider.as_str(),
            new.session_id,
            new.workspace_id,
            focus,
            new.checkpoint_commit,
            new.checkpoint_dirty_hash,
            new.transcript_offset as i64,
            now,
            new.transcript_anchor,
            new.focus_text,
            !auto,
        ],
    )?;
    Ok((follower(id, focus), false))
}

/// The longest pause, in minutes.
pub const MAX_PAUSE_MINUTES: i64 = 480;

/// Whether the session ever had a follower, in any state. A session that
/// was unfollowed keeps its stopped followers, so config does not follow it
/// again.
pub fn any(conn: &Connection, provider: Provider, session_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM followers WHERE provider = ?1 AND session_id = ?2)",
        params![provider.as_str(), session_id],
        |row| row.get(0),
    )
}

/// Makes followers whose pause has ended active again.
pub fn wake(conn: &Connection, now: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE followers SET state = 'active', paused_until = NULL, updated_at = ?1
         WHERE state = 'paused' AND paused_until IS NOT NULL AND paused_until <= ?1",
        [now],
    )
}

/// Stops the session's followers, of one focus or all. Their queued
/// requests are dropped. Returns how many stopped.
pub fn unfollow(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    focus: Option<&str>,
    now: i64,
) -> rusqlite::Result<usize> {
    let ids = select(conn, provider, session_id, focus, "state != 'stopped'")?;
    for id in &ids {
        conn.execute(
            "UPDATE followers SET state = 'stopped', paused_until = NULL, updated_at = ?2
             WHERE id = ?1",
            params![id, now],
        )?;
        conn.execute(
            "UPDATE requests SET state = 'skipped' WHERE follower_id = ?1 AND state = 'queued'",
            [id],
        )?;
    }
    Ok(ids.len())
}

/// Pauses the session's followers that are not stopped until `until`.
/// Queued requests wait for it. Returns how many paused.
pub fn pause(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    focus: Option<&str>,
    until: i64,
    now: i64,
) -> rusqlite::Result<usize> {
    let ids = select(conn, provider, session_id, focus, "state != 'stopped'")?;
    for id in &ids {
        conn.execute(
            "UPDATE followers SET state = 'paused', paused_until = ?2, updated_at = ?3
             WHERE id = ?1",
            params![id, until, now],
        )?;
        conn.execute(
            "UPDATE requests SET not_before = max(not_before, ?2)
             WHERE follower_id = ?1 AND state = 'queued' AND kind != 'now'",
            params![id, until],
        )?;
    }
    Ok(ids.len())
}

/// Makes the session's paused followers active, whatever paused them, and
/// clears their back-off. Returns how many resumed.
pub fn resume(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    focus: Option<&str>,
    now: i64,
) -> rusqlite::Result<usize> {
    let ids = select(conn, provider, session_id, focus, "state = 'paused'")?;
    for id in &ids {
        conn.execute(
            "UPDATE followers SET state = 'active', paused_until = NULL, failures_in_row = 0,
               backoff_until = NULL, updated_at = ?2
             WHERE id = ?1",
            params![id, now],
        )?;
        conn.execute(
            "UPDATE requests SET not_before = ?2 WHERE follower_id = ?1 AND state = 'queued'",
            params![id, now],
        )?;
    }
    Ok(ids.len())
}

fn select(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    focus: Option<&str>,
    state: &str,
) -> rusqlite::Result<Vec<String>> {
    conn.prepare(&format!(
        "SELECT id FROM followers
         WHERE provider = ?1 AND session_id = ?2 AND {state}
           AND (?3 IS NULL OR focus = ?3 OR (?3 = 'auto' AND focus_pinned = 0))
         ORDER BY created_at, id"
    ))?
    .query_map(params![provider.as_str(), session_id, focus], |row| {
        row.get(0)
    })?
    .collect()
}

/// The session's active followers, oldest first.
pub fn active(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
) -> rusqlite::Result<Vec<Follower>> {
    conn.prepare(
        "SELECT id, focus, reviewer FROM followers
         WHERE provider = ?1 AND session_id = ?2 AND state = 'active'
         ORDER BY created_at, id",
    )?
    .query_map(params![provider.as_str(), session_id], |row| {
        let reviewer: String = row.get(2)?;
        Ok(Follower {
            id: row.get(0)?,
            focus: row.get(1)?,
            reviewer: Provider::parse(&reviewer).unwrap_or(provider.opposite()),
        })
    })?
    .collect()
}
