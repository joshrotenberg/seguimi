//! Runs the same tests against the follower files and the journal.

use serde_json::{Map, json};

use super::*;

fn open(root: &Path, journal: bool) -> Store {
    Store::with_journal(root.to_owned(), journal)
}

macro_rules! both_stores {
    ($($name:ident),+ $(,)?) => {
        mod files {
            $(#[test] fn $name() { super::$name(false); })+
        }
        mod journal {
            $(#[test] fn $name() { super::$name(true); })+
        }
    };
}

both_stores!(
    a_follower_reads_back_as_written,
    fields_of_another_build_survive_a_rewrite,
    a_change_caps_the_history_and_is_activity,
    a_change_is_kept_only_when_it_returns_a_value,
    findings_can_be_added_changed_and_removed,
    followers_are_listed_by_id_and_by_target_session,
    a_removed_follower_is_gone_from_every_read,
    an_invalid_target_session_is_refused,
    a_store_call_inside_a_change_reads_the_last_commit,
    an_unreadable_follower_is_skipped_without_blocking,
    a_lease_needs_a_saved_follower_and_excludes_others,
    a_changed_finding_list_is_announced,
    concurrent_changes_are_not_lost,
    a_batch_keeps_the_changes_that_return_a_value,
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
        "review": null, "range": null, "pending_recheck": null, "later": 2,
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
        "settings": {"later": 1},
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
        "health": {
            "last_outcome": {"outcome": "failed", "at": 4000},
            "failures": {"count": 2, "class": "network", "at": 4000},
            "failing": {"active": true, "told": true, "told_at": 4500},
            "later": [1, {"x": null}],
        },
        "later": {"kept": true},
        "paused": false,
        "cursor": 1,
        "findings": findings,
        "next_finding": 7,
        "update_base": 3,
        "update_log": [0, 1, 0],
        "update_events": {"4": "reopened"},
        "last_review": {"id": Uuid::new_v4(), "started_at": 5000, "reason": "manual", "warnings": ["w"], "later": "r"},
    }))
    .unwrap()
}

fn document(definition: &Definition) -> Value {
    serde_json::to_value(definition).unwrap()
}

fn a_follower_reads_back_as_written(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let written = definition("a", &["one", "two"]);
    store.create(&written).unwrap();
    let read = store.get(written.id).unwrap().unwrap();
    assert_eq!(document(&read), document(&written));
    assert!(store.get(Uuid::new_v4()).unwrap().is_none());
}

fn fields_of_another_build_survive_a_rewrite(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let written = definition("a", &["one"]);
    store.create(&written).unwrap();
    store
        .update(written.id, true, |_| Ok(Some(())))
        .unwrap()
        .unwrap();
    let read = document(&store.get(written.id).unwrap().unwrap());
    for (pointer, value) in [
        ("/later", json!({"kept": true})),
        ("/settings/later", json!(1)),
        ("/health/later", json!([1, {"x": null}])),
        ("/findings/0/later", json!(2)),
        ("/last_review/later", json!("r")),
    ] {
        assert_eq!(read.pointer(pointer), Some(&value), "{pointer}");
    }
}

fn a_change_caps_the_history_and_is_activity(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let mut written = definition("a", &["one"; MAX_FINDINGS + 1]);
    written.activated_at = None;
    written.last_review = None;
    store.create(&written).unwrap();
    store.update(written.id, true, |_| Ok(Some(()))).unwrap();
    let read = store.get(written.id).unwrap().unwrap();
    assert_eq!(read.findings.len(), MAX_FINDINGS + usize::from(journal));
    assert!(now_ms().abs_diff(store.last_active(&read)) < 60_000);
}

fn a_change_is_kept_only_when_it_returns_a_value(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let written = definition("a", &[]);
    store.create(&written).unwrap();
    let dropped = store.update(written.id, true, |definition| {
        definition.paused = true;
        Ok(None::<()>)
    });
    assert!(dropped.unwrap().is_none());
    assert!(
        store
            .update(written.id, true, |_| -> Result<Option<()>> {
                Err("no".into())
            })
            .is_err()
    );
    assert!(!store.get(written.id).unwrap().unwrap().paused);
    let kept = store.update(written.id, true, |definition| {
        definition.paused = true;
        Ok(Some(7))
    });
    assert_eq!(kept.unwrap(), Some(7));
    assert!(store.get(written.id).unwrap().unwrap().paused);
    assert!(
        store
            .update(Uuid::new_v4(), true, |_| Ok(Some(())))
            .unwrap()
            .is_none()
    );
}

fn findings_can_be_added_changed_and_removed(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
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
            .update(expected.id, true, |definition| {
                change(definition);
                Ok(Some(()))
            })
            .unwrap();
        let read = store.get(expected.id).unwrap().unwrap();
        assert_eq!(document(&read), document(&expected));
    }
}

fn followers_are_listed_by_id_and_by_target_session(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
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
        .update(ids[1], true, |definition| {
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

fn a_removed_follower_is_gone_from_every_read(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let definition = definition("a", &["one"]);
    store.create(&definition).unwrap();
    store.remove(definition.id).unwrap();
    assert!(store.get(definition.id).unwrap().is_none());
    assert!(store.ids().unwrap().is_empty());
    assert!(store.session_followers(&key("a")).unwrap().is_empty());
    assert!(
        store
            .update(definition.id, true, |_| Ok(Some(())))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.remove(definition.id).unwrap_err().to_string(),
        "unknown follower ID"
    );
}

fn an_invalid_target_session_is_refused(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let definition = definition("../a", &[]);
    assert_eq!(
        store.create(&definition).unwrap_err().to_string(),
        "invalid target session ID"
    );
    assert!(store.ids().unwrap().is_empty());
    let definition = self::definition("a", &[]);
    store.create(&definition).unwrap();
    let error = store.update(definition.id, true, |definition| {
        definition.target.key = key("../a");
        Ok(Some(()))
    });
    assert_eq!(error.unwrap_err().to_string(), "invalid target session ID");
    assert_eq!(store.session_followers(&key("a")).unwrap(), [definition.id]);
}

fn a_store_call_inside_a_change_reads_the_last_commit(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let written = definition("a", &[]);
    store.create(&written).unwrap();
    let seen = store.update(written.id, true, |definition| {
        definition.paused = true;
        Ok(store.get(written.id)?.map(|saved| saved.paused))
    });
    assert_eq!(seen.unwrap(), Some(false));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.update(written.id, true, |_| -> Result<Option<()>> {
            panic!("in a change")
        })
    }));
    assert!(panicked.is_err());
    assert!(
        store
            .update(written.id, true, |_| Ok(Some(())))
            .unwrap()
            .is_some()
    );
}

fn concurrent_changes_are_not_lost(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let definition = definition("a", &[]);
    open(root.path(), journal).create(&definition).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                // One handle per thread, as in separate servers.
                let store = open(root.path(), journal);
                for _ in 0..10 {
                    while let Err(error) = store.update(definition.id, true, |definition| {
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
    let store = open(root.path(), journal);
    assert_eq!(store.get(definition.id).unwrap().unwrap().cursor, 41);
}

fn an_unreadable_follower_is_skipped_without_blocking(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let definition = definition("a", &[]);
    store.create(&definition).unwrap();
    if journal {
        let database = rusqlite::Connection::open(root.path().join("journal.db")).unwrap();
        let row = "INSERT INTO items (follower, idx, doc) VALUES (?1, 0, '{}')";
        database.execute(row, [definition.id.to_string()]).unwrap();
    } else {
        fs::write(store.path(definition.id), "{}").unwrap();
    }
    let change = |_: &mut Definition| Ok(Some(()));
    let skipped = store.update(definition.id, false, change).unwrap();
    assert!(skipped.is_none());
    assert!(store.update(definition.id, true, change).is_err());
    assert!(store.get(definition.id).is_err());
    assert!(store.get_readable(definition.id).is_none());
}

fn a_batch_keeps_the_changes_that_return_a_value(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let ids = ["a", "b"].map(|session| {
        let definition = definition(session, &["one", "two"]);
        store.create(&definition).unwrap();
        definition.id
    });
    let seen = store.batch(
        "Stop",
        |_| Default::default(),
        |batch| {
            for id in ids {
                batch.update(id, |definition| {
                    definition.cursor = 5;
                    Ok(Some(()))
                })?;
            }
            batch.update(ids[0], |definition| {
                definition.cursor += 1;
                Ok(None::<()>)
            })?;
            batch.update(ids[0], |definition| {
                definition.paused = true;
                Ok(Some(definition.cursor))
            })
        },
    );
    assert_eq!(seen.unwrap(), Some(Some(5)));
    for id in ids {
        let saved = store.get(id).unwrap().unwrap();
        // A hook does not need to read the items it keeps.
        assert_eq!((saved.cursor, saved.findings.len()), (5, 2));
    }
    assert!(store.get(ids[0]).unwrap().unwrap().paused);
}

#[test]
fn a_hook_waits_for_the_journal_only_to_save_a_change() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), true);
    let definition = definition("a", &[]);
    store.create(&definition).unwrap();
    let other = rusqlite::Connection::open(root.path().join("journal.db")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    for changes in [false, true] {
        let saved = store.batch(
            "Stop",
            |_| Default::default(),
            |batch| batch.update(definition.id, |_| Ok(changes.then_some(()))),
        );
        assert_eq!(saved.unwrap().is_none(), changes);
    }
}

#[test]
fn the_review_log_takes_session_input_that_finds_the_journal_busy() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), true);
    store.create(&definition("a", &[])).unwrap();
    let other = rusqlite::Connection::open(root.path().join("journal.db")).unwrap();
    for lock in ["BEGIN IMMEDIATE", "ROLLBACK"] {
        other.execute_batch(lock).unwrap();
        let size = log::Size::of(lock);
        let tool = "updates".to_owned();
        store.record(log::Entry::new(None, None, log::Event::Tool { tool, size }));
    }
    assert_eq!(store.log().read(0).unwrap().len(), 1);
    assert_eq!(store.entries(0).unwrap().len(), 2);
}

fn a_lease_needs_a_saved_follower_and_excludes_others(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let try_lease = |id| runtime.block_on(store.try_lease(id)).unwrap();
    let definition = definition("a", &[]);
    let lease = store.create(&definition).unwrap();
    assert!(store.is_leased(definition.id).unwrap());
    assert!(try_lease(definition.id).is_none());
    drop(lease);
    drop(try_lease(definition.id).unwrap());
    store.remove(definition.id).unwrap();
    for id in [definition.id, Uuid::new_v4()] {
        assert!(try_lease(id).is_none());
        assert!(!store.lease_path(id).exists());
    }
}

fn a_changed_finding_list_is_announced(journal: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), journal);
    let definition = definition("a", &[]);
    store.create(&definition).unwrap();
    let announced = |notify: &Notify| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_millis(10), notify.notified())
                .await
                .is_ok()
        })
    };
    store
        .update(definition.id, true, |_| Ok(None::<()>))
        .unwrap();
    assert!(!announced(&store.changed));
    for grown in [false, true] {
        store
            .update(definition.id, true, |definition| {
                definition.next_finding += usize::from(grown);
                Ok(Some(()))
            })
            .unwrap();
        assert!(announced(&store.changed));
        assert_eq!(announced(&store.list_changed), grown);
    }
}

#[test]
fn follower_files_move_into_the_journal() {
    let root = tempfile::tempdir().unwrap();
    let files = open(root.path(), false);
    let mut old = definition("a", &["one", "two"]);
    old.activated_at = None;
    old.last_review = None;
    let used = definition("a", &["three"]);
    drop(files.create(&old).unwrap());
    let lease = files.create(&used).unwrap();
    // An older format, last written long ago.
    let mut value = document(&old);
    let mut list: Vec<_> = value["findings"]
        .as_object()
        .unwrap()
        .values()
        .cloned()
        .collect();
    list[0].as_object_mut().unwrap().remove("status");
    list[0]["disposition"] = "dismissed".into();
    value["findings"] = list.into();
    let path = files.path(old.id);
    fs::write(&path, value.to_string()).unwrap();
    let written = UNIX_EPOCH + Duration::from_millis(7000);
    let file = File::options().write(true).open(&path).unwrap();
    file.set_modified(written).unwrap();

    let store = open(root.path(), true);
    let read = |id| store.get(id).unwrap().unwrap();
    store.index_saved_followers().unwrap();
    assert!(!path.exists());
    let imported = read(old.id);
    assert_eq!(imported.findings[&0].status(), Status::Dismissed);
    assert!(document(&imported)["findings"]["0"]["disposition"].is_null());
    assert_eq!(imported.findings[&1].finding.title, "two");
    assert_eq!(store.last_active(&imported), 7000);
    let key = key("a");
    assert_eq!(store.session_followers(&key).unwrap(), [old.id]);
    assert!(store.should_reload(&key).unwrap());
    assert!(!store.should_reload(&key).unwrap());

    // An older server runs the other one.
    assert!(files.path(used.id).exists());
    assert_eq!(document(&read(used.id)), document(&used));
    let mut ids = [old.id, used.id];
    ids.sort_unstable();
    assert_eq!(store.ids().unwrap(), ids);
    let change = |id| store.update(id, true, |_| Ok(Some(())));
    assert!(change(used.id).is_err());
    assert!(change(old.id).unwrap().is_some());
    drop(lease);
    assert!(change(used.id).unwrap().is_some());
    assert!(!files.path(used.id).exists());

    let told = root.path().join("reload-told/claude-a");
    fs::remove_file(&told).unwrap();
    assert!(store.should_reload(&key).unwrap());
    fs::remove_file(&told).unwrap();
    store.session_reloaded(&key).unwrap();
    assert!(!store.should_reload(&key).unwrap());
}

#[test]
fn a_follower_file_replaces_the_journals_copy() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), true);
    let mut definition = definition("a", &["one", "two"]);
    drop(store.create(&definition).unwrap());
    store.remove(definition.id).unwrap();
    definition.findings.remove(&0);
    definition.reviewer_indexed = true;
    write(&store.path(definition.id), &definition).unwrap();
    store.index_saved_followers().unwrap();
    let imported = store.get(definition.id).unwrap().unwrap();
    assert_eq!(document(&imported), document(&definition));
    assert_eq!(store.ids().unwrap(), [definition.id]);
    assert!(!store.path(definition.id).exists());
}

#[test]
fn old_history_is_removed_and_old_open_items_expire() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path(), true);
    let used = definition("a", &["open", "closed", "recent"]);
    let lease = store.create(&used).unwrap();
    let [idle, removed] = ["b", "c"].map(|session| definition(session, &["one"]));
    drop(store.create(&idle).unwrap());
    store.create(&removed).unwrap();
    store.remove(removed.id).unwrap();
    store
        .update(used.id, true, |definition| {
            let mut items: Vec<_> = definition.findings.values_mut().collect();
            items[0].set_status(Status::Delivered, 5);
            items[1].set_status(Status::Dismissed, 5);
            items[2].updated_at = Some(now_ms() + 120_000);
            Ok(Some(()))
        })
        .unwrap();
    let tool = log::Event::Tool {
        tool: "updates".to_owned(),
        size: log::Size::of("one line"),
    };
    store.record(log::Entry::new(None, None, tool));
    let read = |id| store.get(id).unwrap();
    store.remove_before(5).unwrap();
    assert_eq!(store.entries(0).unwrap().len(), 1);
    assert_eq!(read(used.id).unwrap().findings.len(), 3);

    let active = store.last_active(&read(used.id).unwrap());
    store.remove_before(now_ms() + 60_000).unwrap();
    // A server runs the first one.
    assert!(read(idle.id).is_none());
    assert_eq!(store.ids().unwrap(), [used.id]);
    let kept = read(used.id).unwrap();
    let statuses = kept
        .findings
        .iter()
        .map(|(index, item)| (*index, item.status()));
    let expected = [(0, Status::Expired), (2, Status::New)];
    assert!(statuses.eq(expected));
    assert_eq!(kept.next_finding, 7);
    assert_eq!(store.last_active(&kept), active);
    assert!(kept.last_review.is_some());
    drop(lease);
    store.remove_before(now_ms() + 60_000).unwrap();
    assert!(read(used.id).is_none());
    let journal = rusqlite::Connection::open(store.journal_path()).unwrap();
    for table in [
        "followers",
        "items",
        "item_events",
        "reviews",
        "follower_events",
        "session_io",
    ] {
        let query = format!("SELECT count(*) FROM {table}");
        let rows: i64 = journal.query_row(&query, [], |row| row.get(0)).unwrap();
        assert_eq!(rows, 0, "{table}");
    }
}
