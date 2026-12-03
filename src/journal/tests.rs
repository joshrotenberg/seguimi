use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::{session::Provider, state::Store};

/// The follower operations both stores must support in the same way.
trait Followers: Send + Sync {
    fn open(root: &Path) -> Self;
    fn create(&self, definition: &Definition) -> Result<()>;
    fn get(&self, id: Uuid) -> Result<Option<Definition>>;
    fn ids(&self) -> Result<Vec<Uuid>>;
    fn session_followers(&self, key: &SessionKey) -> Result<Vec<Uuid>>;
    fn update<T>(
        &self,
        id: Uuid,
        change: impl FnOnce(&mut Definition) -> Result<Option<T>>,
    ) -> Result<Option<T>>;
    fn remove(&self, id: Uuid) -> Result<()>;
}

impl Followers for Store {
    fn open(root: &Path) -> Self {
        Store::new(root.to_owned())
    }
    fn create(&self, definition: &Definition) -> Result<()> {
        self.create(definition).map(drop)
    }
    fn get(&self, id: Uuid) -> Result<Option<Definition>> {
        self.get(id)
    }
    fn ids(&self) -> Result<Vec<Uuid>> {
        self.ids()
    }
    fn session_followers(&self, key: &SessionKey) -> Result<Vec<Uuid>> {
        self.session_followers(key)
    }
    fn update<T>(
        &self,
        id: Uuid,
        change: impl FnOnce(&mut Definition) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.update(id, true, change)
    }
    fn remove(&self, id: Uuid) -> Result<()> {
        self.remove(id)
    }
}

impl Followers for Journal {
    fn open(root: &Path) -> Self {
        Journal::open(root.join("journal.db")).unwrap()
    }
    fn create(&self, definition: &Definition) -> Result<()> {
        self.create(definition)
    }
    fn get(&self, id: Uuid) -> Result<Option<Definition>> {
        self.get(id)
    }
    fn ids(&self) -> Result<Vec<Uuid>> {
        self.ids()
    }
    fn session_followers(&self, key: &SessionKey) -> Result<Vec<Uuid>> {
        self.session_followers(key)
    }
    fn update<T>(
        &self,
        id: Uuid,
        change: impl FnOnce(&mut Definition) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.update(id, true, change)
    }
    fn remove(&self, id: Uuid) -> Result<()> {
        self.remove(id)
    }
}

macro_rules! both_stores {
    ($($name:ident),+ $(,)?) => {
        mod files {
            $(#[test] fn $name() { super::$name::<crate::state::Store>(); })+
        }
        mod journal {
            $(#[test] fn $name() { super::$name::<crate::journal::Journal>(); })+
        }
    };
}

both_stores!(
    a_follower_reads_back_as_written,
    a_change_is_kept_only_when_it_returns_a_value,
    findings_can_be_added_changed_and_removed,
    followers_are_listed_by_id_and_by_target_session,
    a_removed_follower_is_gone_from_every_read,
    an_invalid_target_session_is_refused,
    concurrent_changes_are_not_lost,
);

fn key(id: &str) -> SessionKey {
    SessionKey {
        provider: Provider::Claude,
        id: id.into(),
    }
}

fn item(title: &str) -> Value {
    json!({
        "severity": "high", "title": title, "detail": "d", "evidence": "e", "fingerprint": title,
        "status": "new", "offered": false, "created_at": 1, "updated_at": 1,
        "review": null, "range": null, "pending_recheck": null,
    })
}

fn definition(session: &str, findings: &[&str]) -> Definition {
    let findings: Map<_, _> = findings
        .iter()
        .enumerate()
        .map(|(index, title)| (index.to_string(), item(title)))
        .collect();
    serde_json::from_value(json!({
        "id": Uuid::new_v4(),
        "owner": {"session": {"provider": "claude", "id": session}},
        "target": {"provider": "claude", "id": session, "transcript_path": "/t.jsonl", "cwd": "/w"},
        "settings": {},
        "reviewer": {"provider": "codex", "native_args": [], "ephemeral": true},
        "paused": false,
        "cursor": 0,
        "findings": findings,
        "last_review": {"started_at": 5000, "reason": "manual", "warnings": ["w"]},
    }))
    .unwrap()
}

fn document(definition: &Definition) -> Value {
    serde_json::to_value(definition).unwrap()
}

fn a_follower_reads_back_as_written<S: Followers>() {
    let root = tempfile::tempdir().unwrap();
    let store = S::open(root.path());
    let written = definition("a", &["one", "two"]);
    store.create(&written).unwrap();
    let read = store.get(written.id).unwrap().unwrap();
    assert_eq!(document(&read), document(&written));
    assert!(store.get(Uuid::new_v4()).unwrap().is_none());
}

fn a_change_is_kept_only_when_it_returns_a_value<S: Followers>() {
    let root = tempfile::tempdir().unwrap();
    let store = S::open(root.path());
    let written = definition("a", &[]);
    store.create(&written).unwrap();
    let dropped = store.update(written.id, |definition| {
        definition.paused = true;
        Ok(None::<()>)
    });
    assert!(dropped.unwrap().is_none());
    assert!(
        store
            .update(written.id, |_| -> Result<Option<()>> { Err("no".into()) })
            .is_err()
    );
    assert!(!store.get(written.id).unwrap().unwrap().paused);
    let kept = store.update(written.id, |definition| {
        definition.paused = true;
        Ok(Some(7))
    });
    assert_eq!(kept.unwrap(), Some(7));
    assert!(store.get(written.id).unwrap().unwrap().paused);
    assert!(
        store
            .update(Uuid::new_v4(), |_| Ok(Some(())))
            .unwrap()
            .is_none()
    );
}

fn findings_can_be_added_changed_and_removed<S: Followers>() {
    let root = tempfile::tempdir().unwrap();
    let store = S::open(root.path());
    let written = definition("a", &["one", "two"]);
    store.create(&written).unwrap();
    let mut expected = written;
    for step in 0..2 {
        let change = |definition: &mut Definition| {
            if step == 0 {
                definition.findings.get_mut(&1).unwrap().finding.title = "changed".into();
            } else {
                definition.findings.remove(&0);
                let record = serde_json::from_value(item("three")).unwrap();
                definition.findings.insert(5, record);
            }
        };
        change(&mut expected);
        store
            .update(expected.id, |definition| {
                change(definition);
                Ok(Some(()))
            })
            .unwrap();
        let read = store.get(expected.id).unwrap().unwrap();
        assert_eq!(document(&read), document(&expected));
    }
}

fn followers_are_listed_by_id_and_by_target_session<S: Followers>() {
    let root = tempfile::tempdir().unwrap();
    let store = S::open(root.path());
    let mut ids: Vec<_> = (0..4)
        .map(|_| {
            let definition = definition("a", &[]);
            store.create(&definition).unwrap();
            definition.id
        })
        .collect();
    ids.sort_unstable();
    assert_eq!(store.ids().unwrap(), ids);
    assert_eq!(store.session_followers(&key("a")).unwrap(), ids);
    store
        .update(ids[1], |definition| {
            definition.target.key = key("b");
            Ok(Some(()))
        })
        .unwrap();
    assert_eq!(store.ids().unwrap(), ids);
    assert_eq!(store.session_followers(&key("b")).unwrap(), [ids[1]]);
    assert_eq!(
        store.session_followers(&key("a")).unwrap(),
        [ids[0], ids[2], ids[3]]
    );
}

fn a_removed_follower_is_gone_from_every_read<S: Followers>() {
    let root = tempfile::tempdir().unwrap();
    let store = S::open(root.path());
    let definition = definition("a", &["one"]);
    store.create(&definition).unwrap();
    store.remove(definition.id).unwrap();
    assert!(store.get(definition.id).unwrap().is_none());
    assert!(store.ids().unwrap().is_empty());
    assert!(store.session_followers(&key("a")).unwrap().is_empty());
    assert!(
        store
            .update(definition.id, |_| Ok(Some(())))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.remove(definition.id).unwrap_err().to_string(),
        "unknown follower ID"
    );
}

fn an_invalid_target_session_is_refused<S: Followers>() {
    let root = tempfile::tempdir().unwrap();
    let store = S::open(root.path());
    let definition = definition("../a", &[]);
    assert_eq!(
        store.create(&definition).unwrap_err().to_string(),
        "invalid target session ID"
    );
    assert!(store.ids().unwrap().is_empty());
}

fn concurrent_changes_are_not_lost<S: Followers>() {
    let root = tempfile::tempdir().unwrap();
    let definition = definition("a", &[]);
    S::open(root.path()).create(&definition).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                // One handle per thread, as in separate servers.
                let store = S::open(root.path());
                for _ in 0..10 {
                    while let Err(error) = store.update(definition.id, |definition| {
                        definition.cursor += 1;
                        Ok(Some(()))
                    }) {
                        let busy = error.downcast_ref::<io::Error>().unwrap();
                        assert_eq!(busy.kind(), io::ErrorKind::WouldBlock);
                    }
                }
            });
        }
    });
    let store = S::open(root.path());
    assert_eq!(store.get(definition.id).unwrap().unwrap().cursor, 40);
}

fn journal() -> (TempDir, PathBuf, Journal) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("journal.db");
    let journal = Journal::open(path.clone()).unwrap();
    (root, path, journal)
}

fn set_version(path: &Path, version: i64) {
    let connection = Connection::open(path).unwrap();
    connection
        .pragma_update(None, "user_version", version)
        .unwrap();
}

#[test]
fn servers_starting_together_create_one_journal() {
    let root = tempfile::tempdir().unwrap();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| <Journal as Followers>::open(root.path()));
        }
    });
    let journal = <Journal as Followers>::open(root.path());
    let version = version(&journal.connection.lock().unwrap()).unwrap();
    assert_eq!(version, VERSION);
}

#[cfg(unix)]
#[test]
fn only_the_user_can_read_the_journal_files() {
    use std::os::unix::fs::PermissionsExt;
    let (root, _, journal) = journal();
    journal.create(&definition("a", &["one"])).unwrap();
    let mut names = Vec::new();
    for entry in fs::read_dir(root.path()).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(
            entry.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        names.push(entry.file_name().into_string().unwrap());
    }
    names.sort();
    assert_eq!(names, ["journal.db", "journal.db-shm", "journal.db-wal"]);
}

#[test]
fn a_running_server_stops_writing_once_the_journal_is_newer() {
    let (_root, path, journal) = journal();
    let definition = definition("a", &[]);
    journal.create(&definition).unwrap();
    set_version(&path, VERSION + 1);
    for journal in [journal, Journal::open(path).unwrap()] {
        let error = journal
            .update(definition.id, true, |definition| {
                definition.paused = true;
                Ok(Some(()))
            })
            .unwrap_err();
        assert!(error.to_string().contains("Reload the session"), "{error}");
        assert!(!journal.get(definition.id).unwrap().unwrap().paused);
    }
}

#[test]
fn a_busy_journal_is_skipped_without_blocking_and_reported_with_it() {
    let (_root, path, journal) = journal();
    let definition = definition("a", &[]);
    journal.create(&definition).unwrap();
    let mut other = Connection::open(path).unwrap();
    let _held = other
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let change = |definition: &mut Definition| {
        definition.paused = true;
        Ok(Some(()))
    };
    assert!(
        journal
            .update(definition.id, false, change)
            .unwrap()
            .is_none()
    );
    let error = journal.update(definition.id, true, change).unwrap_err();
    let busy = error.downcast_ref::<io::Error>().unwrap();
    assert_eq!(busy.kind(), io::ErrorKind::WouldBlock);
    // Readers do not wait for the writer.
    assert!(journal.exists(definition.id).unwrap());
}

#[test]
fn each_new_last_review_is_kept_as_history() {
    let (_root, _, journal) = journal();
    let definition = definition("a", &[]);
    journal.create(&definition).unwrap();
    for paused in [true, false] {
        journal
            .update(definition.id, true, |definition| {
                definition.paused = paused;
                Ok(Some(()))
            })
            .unwrap();
    }
    let count = || -> i64 {
        let connection = journal.connection.lock().unwrap();
        connection
            .query_row("SELECT count(*) FROM reviews", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(count(), 1);
    journal
        .update(definition.id, true, |definition| {
            definition.last_review.as_mut().unwrap().start.started_at = 9000;
            Ok(Some(()))
        })
        .unwrap();
    assert_eq!(count(), 2);
    let read = journal.get(definition.id).unwrap().unwrap();
    assert_eq!(read.last_review.unwrap().start.started_at, 9000);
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
