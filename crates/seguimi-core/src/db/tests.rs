use std::{
    sync::{Arc, Barrier, mpsc},
    thread,
    time::{Duration, Instant},
};

use rusqlite::Connection;
use tempfile::TempDir;

use super::*;

const TABLES: [&str; 13] = [
    "deliveries",
    "events",
    "followers",
    "item_scopes",
    "items",
    "requests",
    "reviewer_sessions",
    "reviews",
    "sessions",
    "shadows",
    "status_lines",
    "suppressions",
    "workspaces",
];

const INSERT_WORKSPACE: &str =
    "INSERT INTO workspaces (id, kind, key, root, created_at) VALUES (?1, 'git', ?1, '/repo', 1)";

fn scratch() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state").join(FILE_NAME);
    (dir, path)
}

fn names(conn: &Connection, kind: &str) -> Vec<String> {
    conn.prepare(
        "SELECT name FROM sqlite_schema WHERE type = ?1 AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .unwrap()
    .query_map([kind], |row| row.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn set_version(path: &Path, version: i64) {
    Connection::open(path)
        .unwrap()
        .pragma_update(None, "user_version", version)
        .unwrap();
}

#[test]
fn full_access_creates_the_schema_from_nothing() {
    let (_dir, path) = scratch();
    let db = Db::open(&path, Access::Full).unwrap();
    let conn = db.conn();
    assert_eq!(user_version(conn).unwrap(), 1);
    assert_eq!(names(conn, "table"), TABLES);
    assert_eq!(
        names(conn, "index"),
        [
            "events_at",
            "items_open",
            "requests_queue",
            "status_lines_session",
            "suppressions_workspace"
        ]
    );
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}

#[test]
fn opening_again_keeps_the_data() {
    let (_dir, path) = scratch();
    let db = Db::open(&path, Access::Full).unwrap();
    db.conn().execute(INSERT_WORKSPACE, ["w1"]).unwrap();
    drop(db);
    for access in [Access::Full, Access::Hook] {
        let db = Db::open(&path, access).unwrap();
        let count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM workspaces", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(user_version(db.conn()).unwrap(), 1);
    }
}

#[test]
fn hook_access_does_not_create_the_file() {
    let (_dir, path) = scratch();
    for access in [Access::Hook, Access::Cli] {
        assert!(matches!(Db::open(&path, access), Err(Error::Missing(_))));
    }
    assert!(!path.exists());
    assert!(!path.parent().unwrap().exists());
}

#[test]
fn hook_access_does_not_migrate() {
    let (_dir, path) = scratch();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    set_version(&path, 0);
    for access in [Access::Hook, Access::Cli] {
        assert!(matches!(
            Db::open(&path, access),
            Err(Error::Version {
                found: 0,
                expected: 1
            })
        ));
    }
    assert!(names(&Connection::open(&path).unwrap(), "table").is_empty());
}

#[test]
fn a_newer_schema_is_refused_and_left_alone() {
    let (_dir, path) = scratch();
    drop(Db::open(&path, Access::Full).unwrap());
    set_version(&path, 2);
    for access in [Access::Full, Access::Hook] {
        assert!(matches!(
            Db::open(&path, access),
            Err(Error::Version {
                found: 2,
                expected: 1
            })
        ));
    }
    assert_eq!(user_version(&Connection::open(&path).unwrap()).unwrap(), 2);
}

#[test]
fn processes_that_start_together_migrate_once() {
    let (_dir, path) = scratch();
    let start = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let (path, start) = (path.clone(), Arc::clone(&start));
            thread::spawn(move || {
                start.wait();
                Db::open(&path, Access::Full).map(drop)
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap().unwrap();
    }
    let db = Db::open(&path, Access::Hook).unwrap();
    assert_eq!(names(db.conn(), "table"), TABLES);
}

#[test]
fn a_hook_gives_up_on_a_held_lock_after_its_short_timeout() {
    let (_dir, path) = scratch();
    drop(Db::open(&path, Access::Full).unwrap());
    let holder = Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();

    let hook = Db::open(&path, Access::Hook).unwrap();
    let started = Instant::now();
    let error = hook.conn().execute(INSERT_WORKSPACE, ["w1"]).unwrap_err();
    let waited = started.elapsed();
    assert!(Error::from(error).is_busy());
    assert!(waited >= Duration::from_millis(150), "waited {waited:?}");
    // Far below the 5 s that the worker waits.
    assert!(waited < Duration::from_secs(3), "waited {waited:?}");

    // Reads are not blocked by a writer in WAL mode.
    let count: i64 = hook
        .conn()
        .query_row("SELECT count(*) FROM workspaces", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn full_access_waits_for_a_lock_that_is_released() {
    let (_dir, path) = scratch();
    let db = Db::open(&path, Access::Full).unwrap();
    let (locked, is_locked) = mpsc::channel();
    let holder = {
        let path = path.clone();
        thread::spawn(move || {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked.send(()).unwrap();
            // Longer than the hook timeout, shorter than the worker's.
            thread::sleep(Duration::from_millis(500));
            conn.execute_batch("COMMIT").unwrap();
        })
    };
    is_locked.recv().unwrap();
    let started = Instant::now();
    db.conn().execute(INSERT_WORKSPACE, ["w1"]).unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300));
    holder.join().unwrap();
}

#[test]
fn the_schema_rejects_unknown_values_and_dangling_references() {
    let (_dir, path) = scratch();
    let db = Db::open(&path, Access::Full).unwrap();
    let conn = db.conn();
    let session = "INSERT INTO sessions \
        (provider, session_id, transcript_path, cwd, started_at, last_seen_at) \
        VALUES (?1, 's1', '/t.jsonl', '/repo', 1, 1)";
    assert!(conn.execute(session, ["gemini"]).is_err());
    conn.execute(session, ["claude"]).unwrap();

    let follower = "INSERT INTO followers \
        (id, provider, session_id, workspace_id, focus, reviewer, state, created_at, updated_at) \
        VALUES ('f1', 'claude', 's1', ?1, 'general', 'opposite', 'active', 1, 1)";
    assert!(conn.execute(follower, ["missing"]).is_err());
    conn.execute(INSERT_WORKSPACE, ["w1"]).unwrap();
    conn.execute(follower, ["w1"]).unwrap();
}

#[test]
fn state_directory_order() {
    let resolve = |vars: &[(&str, &str)], macos| {
        resolve_state_dir(
            |name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            },
            macos,
        )
    };
    let all = [
        ("SEGUIMI_STATE_DIR", "/scratch"),
        ("XDG_STATE_HOME", "/xdg"),
        ("HOME", "/home/u"),
    ];
    assert_eq!(resolve(&all, true), Some("/scratch".into()));
    assert_eq!(resolve(&all[1..], true), Some("/xdg/seguimi".into()));
    assert_eq!(
        resolve(&all[2..], true),
        Some("/home/u/Library/Application Support/seguimi".into())
    );
    assert_eq!(
        resolve(&all[2..], false),
        Some("/home/u/.local/state/seguimi".into())
    );
    // Relative and empty values are ignored.
    let relative = [
        ("SEGUIMI_STATE_DIR", "state"),
        ("XDG_STATE_HOME", ""),
        ("HOME", "/home/u"),
    ];
    assert_eq!(
        resolve(&relative, false),
        Some("/home/u/.local/state/seguimi".into())
    );
    assert_eq!(resolve(&[], false), None);
}
