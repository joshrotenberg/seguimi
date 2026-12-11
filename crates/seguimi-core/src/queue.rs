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
             WHERE provider = ?1 AND session_id = ?2 AND state = 'active' AND trigger_stop = 1",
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
    fn the_worker_lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let held = try_worker_lock(dir.path()).unwrap().unwrap();
        assert!(try_worker_lock(dir.path()).unwrap().is_none());
        drop(held);
        assert!(try_worker_lock(dir.path()).unwrap().is_some());
    }
}
