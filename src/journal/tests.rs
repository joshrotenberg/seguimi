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
    a_store_call_inside_a_change_reads_the_last_commit,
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
        "saved_session": {"native_id": "n", "provider": "codex", "cwd": "/w"},
        "activated_at": 1000,
        "transcript": {
            "position": 10,
            "file": {"size": 10, "modified_at": null, "device": 1, "inode": 2},
            "prefix_hash": u64::MAX,
            "first_record_hash": u64::MAX - 1,
        },
        "commit_mark": {"at": 1, "commit": "c", "reflog_entry": 2},
        "attempted_rechecks": [Uuid::new_v4()],
        "paused": false,
        "cursor": 1,
        "findings": findings,
        "next_finding": 7,
        "update_base": 3,
        "update_log": [0, 1, 0],
        "update_events": {"4": "reopened"},
        "last_review": {"id": Uuid::new_v4(), "started_at": 5000, "reason": "manual", "warnings": ["w"]},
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
    let definition = self::definition("a", &[]);
    store.create(&definition).unwrap();
    let error = store.update(definition.id, |definition| {
        definition.target.key = key("../a");
        Ok(Some(()))
    });
    assert_eq!(error.unwrap_err().to_string(), "invalid target session ID");
    assert_eq!(store.session_followers(&key("a")).unwrap(), [definition.id]);
}

fn a_store_call_inside_a_change_reads_the_last_commit<S: Followers>() {
    let root = tempfile::tempdir().unwrap();
    let store = S::open(root.path());
    let written = definition("a", &[]);
    store.create(&written).unwrap();
    let seen = store.update(written.id, |definition| {
        definition.paused = true;
        Ok(store.get(written.id)?.map(|saved| saved.paused))
    });
    assert_eq!(seen.unwrap(), Some(false));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.update(written.id, |_| -> Result<Option<()>> {
            panic!("in a change")
        })
    }));
    assert!(panicked.is_err());
    assert!(
        store
            .update(written.id, |_| Ok(Some(())))
            .unwrap()
            .is_some()
    );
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
    assert_eq!(store.get(definition.id).unwrap().unwrap().cursor, 41);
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
    let version = journal
        .with(WAIT, |connection| Ok(version(connection)?))
        .unwrap();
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

fn count(journal: &Journal, table: &str) -> i64 {
    let query = format!("SELECT count(*) FROM {table}");
    journal
        .read(|transaction| Ok(transaction.query_row(&query, [], |row| row.get(0))?))
        .unwrap()
}

#[test]
fn each_review_is_kept_once() {
    let (_root, _, journal) = journal();
    let definition = definition("a", &[]);
    journal.create(&definition).unwrap();
    let edit = |change: &dyn Fn(&mut crate::state::Review)| {
        journal
            .update(definition.id, true, |definition| {
                change(definition.last_review.as_mut().unwrap());
                Ok(Some(()))
            })
            .unwrap();
        let saved = journal.get(definition.id).unwrap().unwrap();
        saved.last_review.unwrap().warnings
    };
    // The same review with other fields, as another build would write it.
    assert_eq!(edit(&|review| review.warnings = vec!["x".into()]), ["x"]);
    assert_eq!(count(&journal, "reviews"), 1);
    let next = |review: &mut crate::state::Review| {
        review.id = Some(Uuid::new_v4());
        review.warnings = vec!["next".into()];
    };
    assert_eq!(edit(&next), ["next"]);
    assert_eq!(count(&journal, "reviews"), 2);
}

#[test]
fn a_removed_follower_keeps_its_history() {
    let (_root, _, journal) = journal();
    let definition = definition("a", &["one"]);
    journal.create(&definition).unwrap();
    assert!(journal.exists(definition.id).unwrap());
    journal.remove(definition.id).unwrap();
    assert!(!journal.exists(definition.id).unwrap());
    assert_eq!(count(&journal, "items"), 1);
    assert_eq!(count(&journal, "reviews"), 1);
}

#[test]
fn a_hook_skips_an_unreadable_follower() {
    let (_root, path, journal) = journal();
    let definition = definition("a", &[]);
    journal.create(&definition).unwrap();
    Connection::open(path)
        .unwrap()
        .execute(
            "UPDATE followers SET doc = json_remove(doc, '$.reviewer')",
            [],
        )
        .unwrap();
    let change = |_: &mut Definition| Ok(Some(()));
    assert!(
        journal
            .update(definition.id, false, change)
            .unwrap()
            .is_none()
    );
    assert!(journal.update(definition.id, true, change).is_err());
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
