use serde_json::json;
use tempfile::TempDir;

use super::*;

/// A journal with one follower that has an item and a review.
fn journal() -> (TempDir, PathBuf, Journal, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("journal.db");
    let journal = Journal::open(path.clone()).unwrap();
    let id = Uuid::new_v4();
    let follower = Follower {
        doc: Map::from_iter([("target".into(), json!({"provider": "claude", "id": "a"}))]),
        items: BTreeMap::from([(0, json!({"title": "one"}))]),
        last_review: Some(json!({"id": "r1", "started_at": 1})),
        added: Added::default(),
    };
    journal.create(id, &follower).unwrap();
    (root, path, journal, id)
}

fn paused(journal: &Journal, id: Uuid, blocking: bool) -> Result<Option<()>> {
    journal.update(id, blocking, |mut follower| {
        follower.doc.insert("paused".into(), true.into());
        Ok(Some((follower, ())))
    })
}

fn is_paused(journal: &Journal, id: Uuid) -> bool {
    let follower = journal.get(id).unwrap().unwrap();
    follower.doc.contains_key("paused")
}

fn count(journal: &Journal, table: &str) -> i64 {
    let query = format!("SELECT count(*) FROM {table}");
    journal
        .read(|transaction| Ok(transaction.query_row(&query, [], |row| row.get(0))?))
        .unwrap()
}

#[test]
fn an_error_names_the_path_that_cannot_be_written() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    fs::write(&file, "").unwrap();
    let directory = root.path().join("directory");
    fs::create_dir(&directory).unwrap();
    for (path, named) in [
        (file.join("journal.db"), &file),
        (directory.clone(), &directory),
    ] {
        let error = Journal::open(path).err().unwrap().to_string();
        let expected = format!("cannot write {}", named.display());
        assert!(error.starts_with(&expected), "{error}");
    }
}

#[test]
fn only_the_log_is_saved_without_waiting_for_the_disk() {
    let (_root, _path, journal, id) = journal();
    let synchronous = || {
        let query = "PRAGMA synchronous";
        let read =
            |connection: &mut Connection| Ok(connection.query_row(query, [], |row| row.get(0))?);
        journal.with::<i64>(WAIT, read).unwrap()
    };
    const NORMAL: i64 = 1;
    const FULL: i64 = 2;
    journal.add_io(1, "{}").unwrap().unwrap();
    assert_eq!(synchronous(), NORMAL);
    paused(&journal, id, true).unwrap().unwrap();
    assert_eq!(synchronous(), FULL);
}

#[test]
fn servers_starting_together_create_one_journal() {
    let root = tempfile::tempdir().unwrap();
    let open = || Journal::open(root.path().join("journal.db")).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(open);
        }
    });
    let current = open().with(WAIT, |connection| Ok(version(connection)?));
    assert_eq!(current.unwrap(), VERSION);
}

#[cfg(unix)]
#[test]
fn only_the_user_can_read_the_journal_files() {
    use std::os::unix::fs::PermissionsExt;
    let (root, _, _journal, _) = journal();
    let mut names = Vec::new();
    for entry in fs::read_dir(root.path()).unwrap() {
        let entry = entry.unwrap();
        let mode = entry.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        names.push(entry.file_name().into_string().unwrap());
    }
    names.sort();
    assert_eq!(names, ["journal.db", "journal.db-shm", "journal.db-wal"]);
}

#[test]
fn a_running_server_stops_writing_once_the_journal_is_newer() {
    let (_root, path, journal, id) = journal();
    Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", VERSION + 1)
        .unwrap();
    for journal in [journal, Journal::open(path).unwrap()] {
        let error = paused(&journal, id, true).unwrap_err().to_string();
        assert!(error.contains("Reload the session"), "{error}");
        assert!(!is_paused(&journal, id));
    }
}

#[test]
fn a_busy_journal_is_skipped_without_blocking_and_reported_with_it() {
    let (_root, path, journal, id) = journal();
    let mut other = Connection::open(path).unwrap();
    let _held = other
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert!(paused(&journal, id, false).unwrap().is_none());
    let error = paused(&journal, id, true).unwrap_err();
    let busy = error.downcast_ref::<io::Error>().unwrap();
    assert_eq!(busy.kind(), io::ErrorKind::WouldBlock);
    // Readers do not wait for the writer.
    assert!(!is_paused(&journal, id));
}

#[test]
fn each_review_is_kept_once() {
    let (_root, _, journal, id) = journal();
    // The first is the same review with other fields, as another build would
    // write it.
    for (review, rows) in [
        (json!({"id": "r1", "started_at": 1, "x": 2}), 1),
        (json!({"id": "r2", "started_at": 3}), 2),
    ] {
        let saved = review.clone();
        journal
            .update(id, true, |mut follower| {
                follower.last_review = Some(saved);
                Ok(Some((follower, ())))
            })
            .unwrap();
        assert_eq!(journal.get(id).unwrap().unwrap().last_review, Some(review));
        assert_eq!(count(&journal, "reviews"), rows);
    }
}

#[test]
fn the_latest_answers_outlast_old_attempts() {
    let (_root, _, journal, id) = journal();
    for at in 2..10 {
        // Every other attempt was cancelled.
        let answer = (at % 2 == 0).then(|| json!({"id": at, "completed_at": at}));
        journal
            .update(id, true, |mut follower| {
                follower.last_review = answer.or(follower.last_review);
                follower.added.review = Some(json!({"at": at}));
                Ok(Some((follower, ())))
            })
            .unwrap();
    }
    assert_eq!(count(&journal, "reviews"), 9);
    let last = journal.get(id).unwrap().unwrap().last_review.unwrap();
    assert_eq!(last["id"], 8);
    let keep = |before| journal.remove_history(id, before, 3, |_| Ok(None));
    keep(1).unwrap();
    assert_eq!(count(&journal, "reviews"), 9);
    keep(i64::MAX as u64).unwrap();
    assert_eq!(count(&journal, "reviews"), 3);
    let times = journal.reviews(id, 2).unwrap();
    assert_eq!(
        times,
        [6, 8].map(|at| json!({"id": at, "completed_at": at}))
    );
}

#[test]
fn a_removed_follower_keeps_its_history() {
    let (_root, _, journal, id) = journal();
    assert!(journal.exists(id).unwrap());
    journal.remove(id).unwrap();
    assert!(!journal.exists(id).unwrap());
    assert_eq!(count(&journal, "items"), 1);
    assert_eq!(count(&journal, "reviews"), 1);
}

#[test]
fn a_damaged_journal_is_kept_and_the_message_says_what_to_do() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("journal.db");
    let damaged = b"not a database, but long enough to hold a header".repeat(40);
    fs::write(&path, &damaged).unwrap();
    let error = Journal::open(path.clone()).err().unwrap().to_string();
    assert!(
        error.contains("move ") && error.contains("followers/imported/"),
        "{error}"
    );
    assert_eq!(fs::read(&path).unwrap(), damaged);
}

#[test]
fn a_server_empties_the_drive_cache_when_it_moves_the_log_into_the_database() {
    let (_root, _path, journal, _id) = journal();
    let query = "PRAGMA checkpoint_fullfsync";
    let full: i64 = journal
        .read(|transaction| Ok(transaction.query_row(query, [], |row| row.get(0))?))
        .unwrap();
    assert_eq!(full, 1);
}
