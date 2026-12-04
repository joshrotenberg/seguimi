//! Tests of the follower store.

use serde_json::{Map, json};

use super::*;

fn open(root: &Path) -> Store {
    Store::new(root.to_owned())
}

/// Saves a follower as a build without the journal does.
fn save_file(store: &Store, definition: &Definition) {
    fs::create_dir_all(store.followers()).unwrap();
    write(&store.path(definition.id), definition).unwrap();
}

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

fn automatic(store: &Store, id: Uuid) -> bool {
    store.get(id).unwrap().unwrap().settings.automatic
}

fn document(definition: &Definition) -> Value {
    serde_json::to_value(definition).unwrap()
}

#[test]
fn a_follower_reads_back_as_written() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let written = definition("a", &["one", "two"]);
    store.create(&written).unwrap();
    let read = store.get(written.id).unwrap().unwrap();
    assert_eq!(document(&read), document(&written));
    assert!(store.get(Uuid::new_v4()).unwrap().is_none());
}

#[test]
fn fields_of_another_build_survive_a_rewrite() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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

#[test]
fn a_change_is_activity_and_keeps_every_item() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let mut written = definition("a", &["one"; 501]);
    written.activated_at = None;
    written.last_review = None;
    store.create(&written).unwrap();
    store.update(written.id, true, |_| Ok(Some(()))).unwrap();
    let read = store.get(written.id).unwrap().unwrap();
    assert_eq!(read.findings.len(), 501);
    assert!(now_ms().abs_diff(store.last_active(&read)) < 60_000);
}

#[test]
fn a_change_is_kept_only_when_it_returns_a_value() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let written = definition("a", &[]);
    store.create(&written).unwrap();
    let dropped = store.update(written.id, true, |definition| {
        definition.settings.automatic = false;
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
    assert!(automatic(&store, written.id));
    let kept = store.update(written.id, true, |definition| {
        definition.settings.automatic = false;
        Ok(Some(7))
    });
    assert_eq!(kept.unwrap(), Some(7));
    assert!(!automatic(&store, written.id));
    assert!(
        store
            .update(Uuid::new_v4(), true, |_| Ok(Some(())))
            .unwrap()
            .is_none()
    );
}

#[test]
fn findings_can_be_added_changed_and_removed() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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

#[test]
fn followers_are_listed_by_id_and_by_target_session() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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

#[test]
fn a_removed_follower_is_gone_from_every_read() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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

#[test]
fn an_invalid_target_session_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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

#[test]
fn a_store_call_inside_a_change_reads_the_last_commit() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let written = definition("a", &[]);
    store.create(&written).unwrap();
    let seen = store.update(written.id, true, |definition| {
        definition.settings.automatic = false;
        Ok(store.get(written.id)?.map(|saved| saved.settings.automatic))
    });
    assert_eq!(seen.unwrap(), Some(true));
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

#[test]
fn concurrent_changes_are_not_lost() {
    let root = tempfile::tempdir().unwrap();
    let definition = definition("a", &[]);
    open(root.path()).create(&definition).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                // One handle per thread, as in separate servers.
                let store = open(root.path());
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
    let store = open(root.path());
    assert_eq!(store.get(definition.id).unwrap().unwrap().cursor, 41);
}

#[test]
fn an_unreadable_follower_is_skipped_without_blocking() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let definition = definition("a", &[]);
    store.create(&definition).unwrap();
    let database = rusqlite::Connection::open(root.path().join("journal.db")).unwrap();
    let row = "INSERT INTO items (follower, idx, doc) VALUES (?1, 0, '{}')";
    database.execute(row, [definition.id.to_string()]).unwrap();
    let change = |_: &mut Definition| Ok(Some(()));
    let skipped = store.update(definition.id, false, change).unwrap();
    assert!(skipped.is_none());
    assert!(store.update(definition.id, true, change).is_err());
    assert!(store.get(definition.id).is_err());
    assert!(store.get_readable(definition.id).is_none());
}

#[test]
fn a_batch_keeps_the_changes_that_return_a_value() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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
                definition.settings.automatic = false;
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
    assert!(!automatic(&store, ids[0]));
}

#[test]
fn a_hook_waits_for_the_journal_only_to_save_a_change() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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
    let store = open(root.path());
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

#[test]
fn a_lease_needs_a_saved_follower_and_excludes_others() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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

#[test]
fn a_changed_finding_list_is_announced() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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
    let store = open(root.path());
    let mut old = definition("a", &["one", "two"]);
    old.activated_at = None;
    old.last_review = None;
    let used = definition("a", &["three"]);
    save_file(&store, &old);
    save_file(&store, &used);
    let lease = store.open_lease(used.id).unwrap().unwrap();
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
    let path = store.path(old.id);
    fs::write(&path, value.to_string()).unwrap();
    let written = UNIX_EPOCH + Duration::from_millis(7000);
    let file = File::options().write(true).open(&path).unwrap();
    file.set_modified(written).unwrap();

    let read = |id| store.get(id).unwrap().unwrap();
    store.import_followers().unwrap();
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
    assert!(store.path(used.id).exists());
    assert_eq!(document(&read(used.id)), document(&used));
    let mut ids = [old.id, used.id];
    ids.sort_unstable();
    assert_eq!(store.ids().unwrap(), ids);
    let change = |id| store.update(id, true, |_| Ok(Some(())));
    assert!(change(used.id).is_err());
    assert!(change(old.id).unwrap().is_some());
    drop(lease);
    assert!(change(used.id).unwrap().is_some());
    assert!(!store.path(used.id).exists());

    let told = root.path().join("reload-told/claude-a");
    fs::remove_file(&told).unwrap();
    assert!(store.should_reload(&key).unwrap());
    fs::remove_file(&told).unwrap();
    store.session_reloaded(&key).unwrap();
    assert!(!store.should_reload(&key).unwrap());

    let kept = |id| store.followers().join(format!("imported/{id}.json"));
    store.remove(old.id).unwrap();
    assert!(!kept(old.id).exists() && kept(used.id).exists());
}

#[test]
fn a_follower_file_replaces_the_journals_copy() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let mut definition = definition("a", &["one", "two"]);
    drop(store.create(&definition).unwrap());
    store.remove(definition.id).unwrap();
    definition.findings.remove(&0);
    definition.reviewer_indexed = true;
    write(&store.path(definition.id), &definition).unwrap();
    store.import_followers().unwrap();
    let imported = store.get(definition.id).unwrap().unwrap();
    assert_eq!(document(&imported), document(&definition));
    assert_eq!(store.ids().unwrap(), [definition.id]);
    assert!(!store.path(definition.id).exists());
}

#[test]
fn old_history_is_removed_and_old_open_items_expire() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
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

/// Whether a build before `automatic` starts reviews for a saved follower.
fn older_build_reviews(doc: &Value) -> bool {
    let settings = &doc["settings"];
    let off = |key: &str| settings[key] == false || settings[key] == 0;
    doc["paused"] == false
        && !["turn_end", "interval_seconds", "tool_calls"]
            .iter()
            .all(|it| off(it))
}

#[test]
fn older_builds_and_this_one_agree_on_automatic_reviews() {
    let off = json!({"turn_end":false, "interval_seconds":0, "tool_calls":0, "max_items":9});
    for (paused, settings, expected) in [
        (false, json!({}), true),
        (true, json!({}), false),
        (false, off.clone(), false),
        (true, off, false),
        (false, json!({"turn_end":false, "interval_seconds":0}), true),
        (
            false,
            json!({"turn_end":false, "interval_seconds":0, "tool_calls":5}),
            true,
        ),
        (true, json!({"turn_end":true, "max_items":9}), false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let store = open(root.path());
        let id = {
            let written = definition("a", &[]);
            store.create(&written).unwrap();
            written.id
        };
        let journal = rusqlite::Connection::open(store.journal_path()).unwrap();
        let saved = || {
            let doc: String = journal
                .query_row("SELECT doc FROM followers", [], |row| row.get(0))
                .unwrap();
            serde_json::from_str::<Value>(&doc).unwrap()
        };
        let mut old = saved();
        old["paused"] = paused.into();
        old["settings"] = settings.clone();
        journal
            .execute("UPDATE followers SET doc = ?1", [old.to_string()])
            .unwrap();
        assert_eq!(automatic(&store, id), expected, "{paused} {settings}");

        store.update(id, true, |_| Ok(Some(()))).unwrap();
        let kept = saved();
        assert_eq!(kept["paused"], paused);
        for (key, value) in settings.as_object().unwrap() {
            assert_eq!(kept["settings"][key], *value, "{paused} {settings}");
        }
        for switched in [!expected, expected] {
            let switch = |definition: &mut Definition| {
                definition.settings.automatic = switched;
                Ok(Some(()))
            };
            store.update(id, true, switch).unwrap();
            assert_eq!(automatic(&store, id), switched);
            let saved = saved();
            assert_eq!(older_build_reviews(&saved), switched, "{saved}");
            assert!(saved["settings"].get("automatic").is_none());
            assert_eq!(
                saved["settings"].get("max_items"),
                settings.get("max_items")
            );
        }
    }
}

/// A follower as an older server left it.
fn left_by(version: u64, changes: &Value) -> Definition {
    let mut doc = document(&definition("a", &["waiting"]));
    doc["version"] = version.into();
    doc["version_at"] = doc["activated_at"].clone();
    for (key, value) in changes.as_object().unwrap() {
        match (value.as_object(), doc[key].as_object_mut()) {
            (Some(new), Some(old)) => old.extend(new.clone()),
            _ => doc[key] = value.clone(),
        }
    }
    let Value::Object(doc) = doc else {
        unreachable!()
    };
    Definition::from_doc(doc).unwrap()
}

#[test]
fn notices_that_quiet_kept_back_can_be_raised_again() {
    let untold = json!({"active":true, "told":false});
    let left = |delivery| {
        let mut definition = left_by(
            0,
            &json!({
                "settings":{"delivery":delivery}, "health":{"blind":untold},
                "raised_again":{"0":{"position":1,"told":false}, "1":{"position":2,"told":true}},
            }),
        );
        definition.take_over();
        document(&definition)
    };
    let quiet = left("quiet");
    assert_eq!(
        quiet["raised_again"],
        json!({"1":{"position":2,"told":true}})
    );
    assert_eq!(quiet["health"]["blind"]["active"], false);
    assert_eq!(quiet["health"]["blind"]["told"], false);
    let offered = left("offer");
    assert_eq!(offered["raised_again"]["0"]["told"], false);
    assert_eq!(offered["health"]["blind"]["active"], true);
}

#[test]
fn items_that_the_last_build_held_back_stay_held_back() {
    for (version, delivery, before, after) in [
        (0, "offer", false, true),
        (0, "push", false, false),
        (2, "offer", true, true),
        (2, "offer", false, false),
    ] {
        let settings = json!({"settings":{"delivery":delivery}});
        let mut definition = left_by(version, &settings);
        definition.findings.get_mut(&0).unwrap().held_back = before;
        definition.take_over();
        assert_eq!(
            definition.findings[&0].held_back, after,
            "{version} {delivery}"
        );
    }
}

#[test]
fn a_follower_names_the_retired_settings_that_it_was_saved_with() {
    let warning = |version, changes: Value| left_by(version, &changes).take_over();
    assert_eq!(
        warning(2, json!({"settings":{"turn_end":true, "max_items":3}})),
        None
    );
    let text = warning(2, json!({"settings":{"tool_calls":5, "max_items":9}})).unwrap();
    assert!(
        text.contains("retired settings: max_items, tool_calls."),
        "{text}"
    );
    assert!(text.ends_with("automatic is true instead."), "{text}");
    let text = warning(2, json!({"reviewer_timeout":{"secs":60,"nanos":0}})).unwrap();
    assert!(
        text.contains("retired settings: timeout_seconds."),
        "{text}"
    );
    assert_eq!(warning(VERSION, json!({"settings":{"max_items":9}})), None);
}
