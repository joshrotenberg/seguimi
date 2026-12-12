//! The review queue: hooks insert requests, one worker claims them.

use std::{
    fs::{self, File, TryLockError},
    io,
    path::Path,
    process::{Command, Stdio},
};

use rusqlite::{Connection, OptionalExtension, params};

use crate::{ids, session::Provider};

/// Why a review was asked for. A later kind is stronger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Tools,
    Stop,
    Now,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Tools => "tools",
            Kind::Stop => "stop",
            Kind::Now => "now",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "tools" => Some(Kind::Tools),
            "stop" => Some(Kind::Stop),
            "now" => Some(Kind::Now),
            _ => None,
        }
    }
}

/// Queues a review for a follower. A follower has at most one queued request:
/// a second one only raises the kind of the first. Returns true when a row
/// was inserted.
///
/// Call it inside a write transaction, so two hooks cannot both insert.
pub fn enqueue(
    conn: &Connection,
    follower_id: &str,
    kind: Kind,
    not_before: i64,
    now: i64,
) -> rusqlite::Result<bool> {
    let queued: Option<(String, String)> = conn
        .query_row(
            "SELECT id, kind FROM requests WHERE follower_id = ?1 AND state = 'queued'",
            [follower_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((id, existing)) = queued {
        if Kind::parse(&existing).is_none_or(|existing| kind > existing) {
            conn.execute(
                "UPDATE requests SET kind = ?2 WHERE id = ?1",
                params![id, kind.as_str()],
            )?;
        }
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO requests (id, follower_id, kind, not_before, state, created_at)
         VALUES (?1, ?2, ?3, ?4, 'queued', ?5)",
        params![ids::new_id(), follower_id, kind.as_str(), not_before, now],
    )?;
    Ok(true)
}

/// Queues a turn-end review for each active follower of the session that
/// reviews at turn end. Returns how many followers now have a queued request.
pub fn enqueue_stop(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    now: i64,
) -> rusqlite::Result<usize> {
    let followers: Vec<(String, i64)> = conn
        .prepare(
            "SELECT id, stagger_ms FROM followers
             WHERE provider = ?1 AND session_id = ?2 AND trigger_stop = 1
               AND (state = 'active' OR (state = 'paused' AND paused_until IS NOT NULL))",
        )?
        .query_map(params![provider.as_str(), session_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, stagger_ms) in &followers {
        enqueue(conn, id, Kind::Stop, now + stagger_ms, now)?;
    }
    Ok(followers.len())
}

/// Queues a mid-turn review for each active follower of the session whose
/// `trigger_tools` the count has reached, unless it is slowed down: it has
/// as many wrong closes in a row as `slowdown_after` gives for its workspace.
/// Returns how many followers have one queued.
pub fn enqueue_tools(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    tool_calls: i64,
    now: i64,
    slowdown_after: &dyn Fn(&str) -> i64,
) -> rusqlite::Result<usize> {
    let followers: Vec<(String, String, i64)> = conn
        .prepare(
            "SELECT id, workspace_id, wrong_streak FROM followers
             WHERE provider = ?1 AND session_id = ?2 AND state = 'active'
               AND trigger_tools IS NOT NULL AND ?3 >= trigger_tools",
        )?
        .query_map(params![provider.as_str(), session_id, tool_calls], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let followers: Vec<String> = followers
        .into_iter()
        .filter(|(_, workspace, streak)| *streak < slowdown_after(workspace))
        .map(|(id, _, _)| id)
        .collect();
    for id in &followers {
        enqueue(conn, id, Kind::Tools, now, now)?;
    }
    Ok(followers.len())
}

/// Reviews that may start in any 60 minutes, by default. Skipped ones do not
/// count.
pub const GLOBAL_REVIEWS_PER_HOUR: i64 = 30;
/// Reviews that may start in any 60 minutes for followers of one workspace,
/// by default.
pub const WORKSPACE_REVIEWS_PER_HOUR: i64 = 12;

/// The caps that apply to the followers of one workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// Over all workspaces.
    pub global: i64,
    pub workspace: i64,
    /// Wrong closes in a row after which a follower slows down.
    pub slowdown_after: i64,
    /// The least time between reviews of a slowed follower.
    pub slowdown_gap_ms: i64,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            global: GLOBAL_REVIEWS_PER_HOUR,
            workspace: WORKSPACE_REVIEWS_PER_HOUR,
            slowdown_after: 3,
            slowdown_gap_ms: 20 * 60 * 1000,
        }
    }
}
impl From<&crate::config::Settings> for Caps {
    fn from(settings: &crate::config::Settings) -> Self {
        Self {
            global: settings.global_reviews_per_hour,
            workspace: settings.workspace_reviews_per_hour,
            slowdown_after: settings.slowdown_after_wrong,
            slowdown_gap_ms: settings.slowdown_min_gap_min * 60 * 1000,
        }
    }
}

const HOUR_MS: i64 = 60 * 60 * 1000;
/// `not_before` of a request whose follower waits for someone to resume it.
pub const UNTIL_RESUMED: i64 = i64::MAX;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claimed {
    pub id: String,
    /// `None` for a one-off review.
    pub follower_id: Option<String>,
    pub kind: Kind,
    /// What a one-off review covers, as `requests.oneoff_json`.
    pub oneoff: Option<String>,
}

pub fn recover(conn: &Connection, worker_pid: u32) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE requests SET state = 'queued', claimed_by = NULL, claimed_at = NULL
         WHERE state = 'running' AND claimed_by IS NOT ?1",
        [worker_pid],
    )
}

/// When reviews started in the last hour leave room for one more: `now`, or
/// when the oldest of them leaves the window. Skipped reviews do not count.
fn room_at(
    conn: &Connection,
    workspace: Option<&str>,
    cap: i64,
    now: i64,
) -> rusqlite::Result<i64> {
    let started: Vec<i64> = conn
        .prepare(
            "SELECT r.started_at FROM reviews r
             LEFT JOIN followers f ON f.id = r.follower_id
             WHERE r.started_at > ?1 AND r.outcome != 'skipped'
               AND (?2 IS NULL OR f.workspace_id = ?2)
             ORDER BY r.started_at DESC",
        )?
        .query_map(params![now - HOUR_MS, workspace], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // The cap-th newest review is the one that has to leave first.
    Ok(match started.get(cap.max(1) as usize - 1) {
        Some(at) => at + HOUR_MS,
        None => now,
    })
}

/// Reviews that may still start in this hour under `cap`: over all
/// workspaces, or for the followers of one.
pub fn budget_left(
    conn: &Connection,
    workspace: Option<&str>,
    cap: i64,
    now: i64,
) -> rusqlite::Result<i64> {
    let started: i64 = conn.query_row(
        "SELECT count(*) FROM reviews r LEFT JOIN followers f ON f.id = r.follower_id
         WHERE r.started_at > ?1 AND r.outcome != 'skipped'
           AND (?2 IS NULL OR f.workspace_id = ?2)",
        params![now - HOUR_MS, workspace],
        |row| row.get(0),
    )?;
    Ok((cap - started).max(0))
}

/// When the follower's next review after a turn may start, and the gate that
/// holds it until then. [`UNTIL_RESUMED`] when it waits to be resumed.
pub fn next_eligible(
    conn: &Connection,
    follower_id: &str,
    now: i64,
    caps: &dyn Fn(&str) -> Caps,
) -> rusqlite::Result<(i64, &'static str)> {
    due_at(conn, follower_id, Kind::Stop, now, caps)
}

/// When the gates let this request run: now, or a later time, with the gate
/// that holds it. A follower that waits to be resumed never lets it.
fn due_at(
    conn: &Connection,
    follower_id: &str,
    kind: Kind,
    now: i64,
    caps: &dyn Fn(&str) -> Caps,
) -> rusqlite::Result<(i64, &'static str)> {
    let (state, paused_until, backoff_until, workspace, wrong_streak): (
        String,
        Option<i64>,
        Option<i64>,
        String,
        i64,
    ) = conn.query_row(
        "SELECT state, paused_until, backoff_until, workspace_id, wrong_streak
         FROM followers WHERE id = ?1",
        [follower_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    let caps = caps(&workspace);
    let global = room_at(conn, None, caps.global, now)?;
    // A review that someone asked for waits only for the global cap.
    if kind == Kind::Now {
        return Ok((global, "budget"));
    }
    if state == "paused" && paused_until.is_none() {
        return Ok((UNTIL_RESUMED, "paused"));
    }
    let workspace = room_at(conn, Some(&workspace), caps.workspace, now)?;
    // A slowed follower waits the gap after its last review.
    let slowed = if wrong_streak >= caps.slowdown_after {
        let last: Option<i64> = conn.query_row(
            "SELECT max(started_at) FROM reviews WHERE follower_id = ?1 AND outcome != 'skipped'",
            [follower_id],
            |row| row.get(0),
        )?;
        last.map_or(now, |last| last + caps.slowdown_gap_ms)
    } else {
        now
    };
    Ok([
        (global, "budget"),
        (workspace, "budget"),
        (paused_until.unwrap_or(now), "paused"),
        (backoff_until.unwrap_or(now), "backoff"),
        (slowed, "slowdown"),
    ]
    .into_iter()
    .max_by_key(|(at, _)| *at)
    .unwrap_or((now, "budget")))
}

/// Takes the strongest due request that its gates let run. A request that a
/// gate holds back waits in the queue until the gate opens: it is never
/// dropped, and later triggers of its follower join it.
pub fn claim(conn: &Connection, worker_pid: u32, now: i64) -> rusqlite::Result<Option<Claimed>> {
    claim_with(conn, worker_pid, now, &|_| Caps::default())
}

/// [`claim`] with the caps of each workspace, by its ID.
pub fn claim_with(
    conn: &Connection,
    worker_pid: u32,
    now: i64,
    caps: &dyn Fn(&str) -> Caps,
) -> rusqlite::Result<Option<Claimed>> {
    crate::follower::wake(conn, now)?;
    // A follower that was stopped or removed has nothing to review.
    conn.execute(
        "UPDATE requests SET state = 'skipped'
         WHERE state = 'queued' AND follower_id IS NOT NULL AND follower_id NOT IN
           (SELECT id FROM followers WHERE state IN ('active', 'paused'))",
        [],
    )?;
    // A one-off waits only for the global cap, and comes first.
    let oneoff: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT id, oneoff_json FROM requests
             WHERE state = 'queued' AND follower_id IS NULL AND not_before <= ?1
             ORDER BY created_at, id LIMIT 1",
            [now],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((id, oneoff)) = oneoff {
        let at = room_at(conn, None, caps("").global, now)?;
        if at > now {
            conn.execute(
                "UPDATE requests SET not_before = ?2, held = 'budget' WHERE id = ?1",
                params![id, at],
            )?;
        } else {
            conn.execute(
                "UPDATE requests SET state = 'running', claimed_by = ?2, claimed_at = ?3 WHERE id = ?1",
                params![id, worker_pid, now],
            )?;
            return Ok(Some(Claimed {
                id,
                follower_id: None,
                kind: Kind::Now,
                oneoff,
            }));
        }
    }
    let due: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT r.id, r.follower_id, r.kind FROM requests r
             JOIN followers f ON f.id = r.follower_id
             WHERE r.state = 'queued' AND r.not_before <= ?1
               -- One review at a time per host session, over all its followers.
               AND NOT EXISTS (
                 SELECT 1 FROM requests running JOIN followers other ON other.id = running.follower_id
                 WHERE running.state = 'running' AND other.provider = f.provider
                   AND other.session_id = f.session_id)
             ORDER BY CASE r.kind WHEN 'now' THEN 0 WHEN 'stop' THEN 1 ELSE 2 END, r.created_at, r.id",
        )?
        .query_map([now], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, follower_id, kind) in due {
        let kind = Kind::parse(&kind).unwrap_or(Kind::Stop);
        let (at, held) = due_at(conn, &follower_id, kind, now, caps)?;
        if at > now {
            conn.execute(
                "UPDATE requests SET not_before = ?2, held = ?3 WHERE id = ?1",
                params![id, at, held],
            )?;
            continue;
        }
        conn.execute(
            "UPDATE requests SET state = 'running', claimed_by = ?2, claimed_at = ?3 WHERE id = ?1",
            params![id, worker_pid, now],
        )?;
        return Ok(Some(Claimed {
            id,
            follower_id: Some(follower_id),
            kind,
            oneoff: None,
        }));
    }
    Ok(None)
}

/// Lets the queued requests of a follower that was resumed run again.
pub fn resumed(conn: &Connection, follower_id: &str, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE requests SET not_before = ?2
         WHERE follower_id = ?1 AND state = 'queued' AND not_before = ?3",
        params![follower_id, now, UNTIL_RESUMED],
    )?;
    Ok(())
}

pub fn next_due(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT min(not_before) FROM requests WHERE state = 'queued' AND not_before < ?1",
        [UNTIL_RESUMED],
        |row| row.get(0),
    )
}

/// Ends a request as `done`, `failed` or `skipped`.
pub fn finish(conn: &Connection, id: &str, state: &str, review_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE requests SET state = ?2, review_id = ?3 WHERE id = ?1",
        params![id, state, review_id],
    )?;
    Ok(())
}

/// Returns a running request to the queue, when its worker is told to stop.
pub fn release(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE requests SET state = 'queued', claimed_by = NULL, claimed_at = NULL
         WHERE id = ?1 AND state = 'running'",
        [id],
    )?;
    Ok(())
}

const LOCK_FILE: &str = "worker.lock";

/// The lock that makes the worker the only one. Dropping it releases it.
pub struct WorkerLock(#[allow(dead_code)] File);

/// Takes the worker lock without waiting. `None` when a worker holds it.
pub fn try_worker_lock(state_dir: &Path) -> io::Result<Option<WorkerLock>> {
    fs::create_dir_all(state_dir)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state_dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(WorkerLock(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Starts `program worker` detached when no worker holds the lock. Returns
/// true when one was started.
///
/// The lock is only probed here. The worker takes it itself, and one that
/// loses that race exits.
pub fn spawn_worker_if_idle(state_dir: &Path, program: &Path) -> io::Result<bool> {
    if try_worker_lock(state_dir)?.is_none() {
        return Ok(false);
    }
    let mut command = Command::new(program);
    command
        .arg("worker")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no memory. A new
        // session keeps the worker alive when the host and its terminal go.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    command.spawn()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Access, Db};

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("seguimi.db"), Access::Full).unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO workspaces (id, kind, key, created_at) VALUES ('w', 'git', '/r/.git', 1);
                 INSERT INTO followers (id, provider, session_id, workspace_id, focus, reviewer,
                   state, stagger_ms, created_at, updated_at)
                 VALUES ('f', 'claude', 's', 'w', 'general', 'opposite', 'active', 500, 1, 1);",
            )
            .unwrap();
        (dir, db)
    }

    fn requests(conn: &Connection) -> Vec<(String, String, i64)> {
        conn.prepare("SELECT kind, state, not_before FROM requests ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn a_second_request_only_raises_the_kind() {
        let (_dir, db) = db();
        let conn = db.conn();
        assert!(enqueue(conn, "f", Kind::Stop, 10, 10).unwrap());
        assert!(!enqueue(conn, "f", Kind::Tools, 20, 20).unwrap());
        assert_eq!(requests(conn), [("stop".into(), "queued".into(), 10)]);
        assert!(!enqueue(conn, "f", Kind::Now, 30, 30).unwrap());
        assert_eq!(requests(conn), [("now".into(), "queued".into(), 10)]);
    }

    #[test]
    fn a_running_request_allows_one_queued_behind_it() {
        let (_dir, db) = db();
        let conn = db.conn();
        enqueue(conn, "f", Kind::Stop, 10, 10).unwrap();
        conn.execute("UPDATE requests SET state = 'running'", [])
            .unwrap();
        assert!(enqueue(conn, "f", Kind::Stop, 20, 20).unwrap());
        assert!(!enqueue(conn, "f", Kind::Stop, 30, 30).unwrap());
        assert_eq!(requests(conn).len(), 2);
    }

    #[test]
    fn stop_queues_for_active_followers_with_their_stagger() {
        let (_dir, db) = db();
        let conn = db.conn();
        assert_eq!(enqueue_stop(conn, Provider::Claude, "s", 100).unwrap(), 1);
        assert_eq!(requests(conn), [("stop".into(), "queued".into(), 600)]);
        assert_eq!(
            enqueue_stop(conn, Provider::Claude, "other", 100).unwrap(),
            0
        );
        conn.execute("UPDATE followers SET state = 'stopped'", [])
            .unwrap();
        assert_eq!(enqueue_stop(conn, Provider::Claude, "s", 200).unwrap(), 0);
    }

    #[test]
    fn claim_takes_the_strongest_due_request_once() {
        let (_dir, db) = db();
        let conn = db.conn();
        conn.execute_batch(
            "INSERT INTO followers (id, provider, session_id, workspace_id, focus, reviewer,
               state, created_at, updated_at)
             VALUES ('g', 'claude', 't', 'w', 'general', 'opposite', 'active', 1, 1),
                    ('h', 'claude', 'u', 'w', 'general', 'opposite', 'stopped', 1, 1);",
        )
        .unwrap();
        enqueue(conn, "f", Kind::Stop, 10, 10).unwrap();
        enqueue(conn, "g", Kind::Now, 20, 20).unwrap();
        enqueue(conn, "h", Kind::Now, 5, 5).unwrap();
        assert_eq!(claim(conn, 7, 9).unwrap(), None);
        assert_eq!(next_due(conn).unwrap(), Some(10));
        let first = claim(conn, 7, 30).unwrap().unwrap();
        assert_eq!(
            (first.follower_id.as_deref(), first.kind),
            (Some("g"), Kind::Now)
        );
        let second = claim(conn, 7, 30).unwrap().unwrap();
        assert_eq!(second.follower_id.as_deref(), Some("f"));
        assert_eq!(claim(conn, 7, 30).unwrap(), None);
        assert_eq!(next_due(conn).unwrap(), None);
        // The stopped follower's request was skipped, not run.
        let skipped: String = conn
            .query_row(
                "SELECT state FROM requests WHERE follower_id = 'h'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(skipped, "skipped");

        // Another worker finds both running and puts them back.
        assert_eq!(recover(conn, 7).unwrap(), 0);
        assert_eq!(recover(conn, 8).unwrap(), 2);
        release(conn, &first.id).unwrap();
        finish(conn, &second.id, "done", "r1").unwrap();
        assert_eq!(claim(conn, 8, 30).unwrap().unwrap().id, first.id);
    }

    #[test]
    fn the_hourly_cap_defers_and_never_drops() {
        let (_dir, db) = db();
        let conn = db.conn();
        let now = 10 * HOUR_MS;
        for index in 0..GLOBAL_REVIEWS_PER_HOUR {
            conn.execute(
                "INSERT INTO reviews (id, request_id, reviewer_provider, fresh, focus, scope_json,
                   outcome, started_at)
                 VALUES (?1, 'q', 'codex', 1, 'general', '{}', 'empty', ?2)",
                params![format!("r{index}"), now - 1000 + index],
            )
            .unwrap();
        }
        enqueue(conn, "f", Kind::Stop, now, now).unwrap();
        assert_eq!(claim(conn, 7, now).unwrap(), None);
        assert_eq!(next_due(conn).unwrap(), Some(now - 1000 + HOUR_MS));
        // Skipped reviews do not count.
        conn.execute("UPDATE reviews SET outcome = 'skipped' WHERE id = 'r0'", [])
            .unwrap();
        assert!(claim(conn, 7, now + HOUR_MS).unwrap().is_some());
    }

    fn reviews_at(conn: &Connection, follower: &str, times: impl IntoIterator<Item = i64>) {
        for at in times {
            conn.execute(
                "INSERT INTO reviews (id, request_id, follower_id, reviewer_provider, fresh, focus,
                   scope_json, outcome, started_at)
                 VALUES (?1, 'q', ?2, 'codex', 1, 'general', '{}', 'empty', ?3)",
                params![crate::ids::new_id(), follower, at],
            )
            .unwrap();
        }
    }

    #[test]
    fn the_workspace_budget_defers_its_followers_only() {
        let (_dir, db) = db();
        let conn = db.conn();
        conn.execute_batch(
            "INSERT INTO workspaces (id, kind, key, created_at) VALUES ('v', 'git', '/v/.git', 1);
             INSERT INTO followers (id, provider, session_id, workspace_id, focus, reviewer,
               state, created_at, updated_at)
             VALUES ('g', 'claude', 't', 'v', 'general', 'opposite', 'active', 1, 1);",
        )
        .unwrap();
        let now = 10 * HOUR_MS;
        // Twelve reviews of this workspace in the last hour, the oldest at now - 50 min.
        reviews_at(
            conn,
            "f",
            (0..WORKSPACE_REVIEWS_PER_HOUR).map(|n| now - 50 * 60_000 + n * 1000),
        );
        enqueue(conn, "f", Kind::Stop, now, now).unwrap();
        enqueue(conn, "g", Kind::Stop, now, now).unwrap();
        // The other workspace runs; this one waits for the oldest to leave.
        assert_eq!(
            claim(conn, 7, now).unwrap().unwrap().follower_id.as_deref(),
            Some("g")
        );
        assert_eq!(claim(conn, 7, now).unwrap(), None);
        let due = now + 10 * 60_000;
        let waiting: (String, i64) = conn
            .query_row(
                "SELECT state, not_before FROM requests WHERE follower_id = 'f'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(waiting, ("queued".into(), due));
        // A later trigger joins the waiting request.
        assert!(!enqueue(conn, "f", Kind::Tools, now + 1, now + 1).unwrap());
        assert_eq!(claim(conn, 7, due - 1).unwrap(), None);
        let claimed = claim(conn, 7, due).unwrap().unwrap();
        assert_eq!(claimed.follower_id.as_deref(), Some("f"));
        finish(conn, &claimed.id, "done", "r").unwrap();
        // A review someone asked for does not wait for the workspace budget.
        reviews_at(conn, "f", [due]);
        enqueue(conn, "f", Kind::Now, due, due).unwrap();
        assert_eq!(claim(conn, 7, due).unwrap().unwrap().kind, Kind::Now);
    }

    #[test]
    fn one_review_at_a_time_per_session() {
        let (_dir, db) = db();
        let conn = db.conn();
        // A second follower of the same session.
        conn.execute_batch(
            "INSERT INTO followers (id, provider, session_id, workspace_id, focus, reviewer,
               state, created_at, updated_at)
             SELECT 'h', provider, session_id, workspace_id, 'writing', 'opposite', 'active', 1, 1
             FROM followers WHERE id = 'f';",
        )
        .unwrap();
        let now = 10 * HOUR_MS;
        enqueue(conn, "f", Kind::Stop, now, now).unwrap();
        enqueue(conn, "h", Kind::Stop, now, now).unwrap();
        let first = claim(conn, 7, now).unwrap().unwrap();
        assert_eq!(claim(conn, 7, now).unwrap(), None);
        finish(conn, &first.id, "done", "r").unwrap();
        let second = claim(conn, 7, now).unwrap().unwrap();
        assert_ne!(first.follower_id, second.follower_id);
    }

    #[test]
    fn back_off_and_a_timed_pause_hold_automatic_requests() {
        let (_dir, db) = db();
        let conn = db.conn();
        let now = 10 * HOUR_MS;
        conn.execute("UPDATE followers SET backoff_until = ?1", [now + 300_000])
            .unwrap();
        enqueue(conn, "f", Kind::Stop, now, now).unwrap();
        assert_eq!(claim(conn, 7, now).unwrap(), None);
        assert_eq!(requests(conn)[0].2, now + 300_000);
        assert_eq!(claim(conn, 7, now + 299_999).unwrap(), None);
        let claimed = claim(conn, 7, now + 300_000).unwrap().unwrap();
        finish(conn, &claimed.id, "done", "r").unwrap();
        // A review someone asked for ignores back-off.
        conn.execute("UPDATE followers SET backoff_until = ?1", [now + HOUR_MS])
            .unwrap();
        enqueue(conn, "f", Kind::Now, now, now).unwrap();
        let claimed = claim(conn, 7, now).unwrap().unwrap();
        finish(conn, &claimed.id, "done", "r").unwrap();

        // A pause with an end holds until then; the request is kept.
        conn.execute(
            "UPDATE followers SET backoff_until = NULL, state = 'paused', paused_until = ?1",
            [now + 1000],
        )
        .unwrap();
        assert_eq!(enqueue_stop(conn, Provider::Claude, "s", now).unwrap(), 1);
        assert_eq!(claim(conn, 7, now + 500).unwrap(), None);
        assert!(claim(conn, 7, now + 1000).unwrap().is_some());
    }

    #[test]
    fn a_follower_paused_until_resumed_keeps_its_request_waiting() {
        let (_dir, db) = db();
        let conn = db.conn();
        let now = 10 * HOUR_MS;
        enqueue(conn, "f", Kind::Stop, now, now).unwrap();
        conn.execute(
            "UPDATE followers SET state = 'paused', paused_until = NULL",
            [],
        )
        .unwrap();
        // New turns do not queue more, and the waiting one is not run.
        assert_eq!(enqueue_stop(conn, Provider::Claude, "s", now).unwrap(), 0);
        assert_eq!(claim(conn, 7, now).unwrap(), None);
        assert_eq!(
            requests(conn),
            [("stop".into(), "queued".into(), UNTIL_RESUMED)]
        );
        // The worker does not wait for it.
        assert_eq!(next_due(conn).unwrap(), None);
        conn.execute("UPDATE followers SET state = 'active'", [])
            .unwrap();
        resumed(conn, "f", now + 5).unwrap();
        assert_eq!(next_due(conn).unwrap(), Some(now + 5));
        assert!(claim(conn, 7, now + 5).unwrap().is_some());
    }

    #[test]
    fn a_slowed_follower_skips_tool_triggers_and_waits_the_gap() {
        let (_dir, db) = db();
        let conn = db.conn();
        conn.execute("UPDATE followers SET trigger_tools = 2, stagger_ms = 0", [])
            .unwrap();
        let three = |_: &str| 3;
        assert_eq!(
            enqueue_tools(conn, Provider::Claude, "s", 2, 10, &three).unwrap(),
            1
        );
        conn.execute("DELETE FROM requests", []).unwrap();
        conn.execute("UPDATE followers SET wrong_streak = 3", [])
            .unwrap();
        assert_eq!(
            enqueue_tools(conn, Provider::Claude, "s", 5, 10, &three).unwrap(),
            0
        );
        assert_eq!(requests(conn), []);

        // A turn end waits 20 minutes after the last review.
        let minute = 60 * 1000;
        reviews_at(conn, "f", [1_000]);
        enqueue_stop(conn, Provider::Claude, "s", 2_000).unwrap();
        assert_eq!(claim(conn, 7, 2_000).unwrap(), None);
        assert_eq!(
            requests(conn),
            [("stop".into(), "queued".into(), 1_000 + 20 * minute)]
        );
        assert!(claim(conn, 7, 1_000 + 20 * minute).unwrap().is_some());

        // Below the count, the gap does not apply.
        conn.execute("DELETE FROM requests", []).unwrap();
        conn.execute("UPDATE followers SET wrong_streak = 2", [])
            .unwrap();
        enqueue_stop(conn, Provider::Claude, "s", 3_000).unwrap();
        assert!(claim(conn, 7, 3_000).unwrap().is_some());
    }

    #[test]
    fn the_worker_lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let held = try_worker_lock(dir.path()).unwrap().unwrap();
        assert!(try_worker_lock(dir.path()).unwrap().is_none());
        drop(held);
        // A child that another test forked at that moment holds a copy of the
        // descriptor until it starts its program.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while try_worker_lock(dir.path()).unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}
