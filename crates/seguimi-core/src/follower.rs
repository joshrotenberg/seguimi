//! Followers: one standing reviewer on one host session.

use rusqlite::{Connection, OptionalExtension, params};

use serde_json::json;

use crate::{
    events::{self, About},
    focus, ids,
    session::Provider,
};

/// The focus a new auto follower starts with.
pub const GENERAL: &str = "general";

/// Time between the reviews of a session's followers after one turn.
pub const STAGGER_MS: i64 = 20_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Follower {
    pub id: String,
    pub focus: String,
    /// `opposite`, `claude`, `codex` or `alternate`.
    pub reviewer: String,
    /// The host of the followed session.
    pub host: Provider,
    pub label: Option<String>,
    /// Whether the session's Stop hook blocks once while a finding is open.
    pub gate: bool,
}

impl Follower {
    /// Who reviews, in words.
    pub fn reviewers(&self) -> String {
        match self.reviewer.as_str() {
            "alternate" => "claude and codex reviewers taking turns".to_owned(),
            "claude" | "codex" => format!("{} reviewer", self.reviewer),
            _ => format!("{} reviewer", self.host.opposite().as_str()),
        }
    }

    /// The line a session gets when it is followed.
    pub fn line(&self) -> String {
        let label = self
            .label
            .as_deref()
            .map(|label| format!(" ({label})"))
            .unwrap_or_default();
        let gate = if self.gate { ", stop gate on" } else { "" };
        format!(
            "[seguimi] following{label}: {}, {} focus{gate}. seguimi unfollow to stop.",
            self.reviewers(),
            self.focus
        )
    }
}

/// The reviewer provider of one review. `alternate` takes the other provider
/// than the last review that ran, starting with the opposite of the host.
pub fn reviewer_for(setting: &str, host: Provider, last: Option<Provider>) -> Provider {
    match setting {
        "claude" => Provider::Claude,
        "codex" => Provider::Codex,
        "alternate" => last.map_or(host.opposite(), Provider::opposite),
        _ => host.opposite(),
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
    /// User prompts before the offset.
    pub transcript_turns: u32,
    /// `auto`, a preset or `custom`, as `focus::validate` returns it.
    pub focus: &'a str,
    pub focus_text: Option<&'a str>,
    /// One of `config::REVIEWERS`. `None` keeps an existing follower's and
    /// is `opposite` for a new one.
    pub reviewer: Option<&'a str>,
    pub label: Option<&'a str>,
    /// Tool calls that start a mid-turn review; `None` is off. Set on a new
    /// follower, and on an existing one when `trigger_set` is true.
    pub trigger_tools: Option<i64>,
    pub trigger_set: bool,
    /// The Stop gate. Set on a new follower, and on an existing one when
    /// `gate_set` is true.
    pub gate: bool,
    pub gate_set: bool,
}

/// Creates a follower of the session, or makes a stopped or paused one
/// active again. Returns it and whether it was already active.
///
/// An `auto` follower is the session's one unpinned follower: it starts as
/// `general` and picks its preset again for every review. Any other focus
/// pins it, and an unpinned follower that has that focus now is pinned.
pub fn follow(conn: &Connection, new: &New<'_>, now: i64) -> rusqlite::Result<(Follower, bool)> {
    let auto = new.focus == focus::AUTO;
    let existing: Option<String> = if auto {
        conn.query_row(
            "SELECT id FROM followers
             WHERE provider = ?1 AND session_id = ?2 AND focus_pinned = 0",
            params![new.provider.as_str(), new.session_id],
            |row| row.get(0),
        )
    } else {
        conn.query_row(
            "SELECT id FROM followers
             WHERE provider = ?1 AND session_id = ?2 AND focus = ?3",
            params![new.provider.as_str(), new.session_id, new.focus],
            |row| row.get(0),
        )
    }
    .optional()?;
    if let Some(id) = existing {
        conn.execute(
            "UPDATE followers SET focus_pinned = max(focus_pinned, ?2),
               focus_text = coalesce(?3, focus_text), reviewer = coalesce(?4, reviewer),
               label = coalesce(?5, label),
               trigger_tools = CASE WHEN ?7 THEN ?6 ELSE trigger_tools END,
               gate = CASE WHEN ?9 THEN ?8 ELSE gate END
             WHERE id = ?1",
            params![
                id,
                !auto,
                new.focus_text,
                new.reviewer,
                new.label,
                new.trigger_tools,
                new.trigger_set,
                new.gate,
                new.gate_set
            ],
        )?;
        let state: String =
            conn.query_row("SELECT state FROM followers WHERE id = ?1", [&id], |row| {
                row.get(0)
            })?;
        if state == "active" {
            return Ok((get(conn, &id)?, true));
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
        let follower = get(conn, &id)?;
        followed(conn, &follower, now)?;
        return Ok((follower, false));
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
    // Each further follower of the session reviews a little later.
    let others: i64 = conn.query_row(
        "SELECT count(*) FROM followers WHERE provider = ?1 AND session_id = ?2
           AND state != 'stopped'",
        params![new.provider.as_str(), new.session_id],
        |row| row.get(0),
    )?;
    let id = ids::new_id();
    conn.execute(
        "INSERT INTO followers
           (id, provider, session_id, workspace_id, focus, focus_text, focus_pinned, reviewer,
            state, checkpoint_commit, checkpoint_dirty_hash, transcript_offset,
            transcript_anchor, created_at, updated_at, label, stagger_ms, trigger_tools,
            transcript_turns, gate)
         VALUES (?1, ?2, ?3, ?4, ?5, ?11, ?12, ?13, 'active', ?6, ?7, ?8, ?10, ?9, ?9, ?14, ?15,
                 ?16, ?17, ?18)",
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
            new.reviewer.unwrap_or("opposite"),
            new.label,
            others * STAGGER_MS,
            new.trigger_tools,
            new.transcript_turns,
            new.gate,
        ],
    )?;
    let follower = get(conn, &id)?;
    followed(conn, &follower, now)?;
    Ok((follower, false))
}

fn followed(conn: &Connection, follower: &Follower, now: i64) -> rusqlite::Result<()> {
    events::record(
        conn,
        now,
        "followed",
        About::follower(&follower.id),
        json!({"focus": follower.focus, "reviewer": follower.reviewer, "gate": follower.gate}),
    )
}

fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Follower> {
    let host: String = row.get(3)?;
    Ok(Follower {
        id: row.get(0)?,
        focus: row.get(1)?,
        reviewer: row.get(2)?,
        host: Provider::parse(&host).unwrap_or(Provider::Claude),
        label: row.get(4)?,
        gate: row.get(5)?,
    })
}

const COLUMNS: &str = "id, focus, reviewer, provider, label, gate";

pub fn get(conn: &Connection, id: &str) -> rusqlite::Result<Follower> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM followers WHERE id = ?1"),
        [id],
        read,
    )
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
        // With no reviewer left to confirm them, the agent's claims stand.
        conn.execute(
            "UPDATE items SET state = 'closed', closed_at = ?2, claimed_at = NULL
             WHERE follower_id = ?1 AND state = 'claimed'",
            params![id, now],
        )?;
        events::record(
            conn,
            now,
            "unfollowed",
            About::follower(id),
            serde_json::Value::Null,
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
        events::record(
            conn,
            now,
            "paused",
            About::follower(id),
            json!({"minutes": (until - now) / 60_000}),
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
        events::record(
            conn,
            now,
            "resumed",
            About::follower(id),
            serde_json::Value::Null,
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
    conn.prepare(&format!(
        "SELECT {COLUMNS} FROM followers
         WHERE provider = ?1 AND session_id = ?2 AND state = 'active'
         ORDER BY created_at, id"
    ))?
    .query_map(params![provider.as_str(), session_id], read)?
    .collect()
}
