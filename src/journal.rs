//! Follower state in SQLite.
//!
//! Current state is one JSON document per row, with generated columns for what
//! is queried. The journal does not interpret the documents any further.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
    config::DbConfig, params,
};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::{
    Result,
    storage::{busy, naming},
};

/// Each entry moves the schema one version forward. Entries never change after
/// a release.
const MIGRATIONS: &[&str] = &[include_str!("journal/v1.sql")];
const VERSION: i64 = MIGRATIONS.len() as i64;

/// Older than `?1` and not one of the last `?2` answers of its follower.
const OLD_REVIEW: &str = "at < ?1 AND id NOT IN (SELECT kept.id FROM reviews AS kept \
    WHERE kept.follower = reviews.follower AND kept.doc IS NOT NULL \
    ORDER BY kept.id DESC LIMIT ?2)";

const OPEN_WAIT: Duration = Duration::from_secs(5);
const WAIT: Duration = Duration::from_millis(100);
const HOOK_WAIT: Duration = Duration::from_millis(50);

pub struct Journal {
    path: PathBuf,
    hook: bool,
    /// Each operation takes a connection, so a store call made inside an
    /// update reads the last commit instead of waiting for itself. A write
    /// there always finds the journal busy.
    idle: Mutex<Vec<Connection>>,
}

/// A hook finds no journal, or one with another schema version.
#[derive(Debug)]
pub struct Unavailable;

impl fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("The journal is not available.")
    }
}

impl std::error::Error for Unavailable {}

/// A follower as documents.
#[derive(Clone, Default)]
pub struct Follower {
    pub doc: Map<String, Value>,
    pub items: BTreeMap<usize, Value>,
    pub last_review: Option<Value>,
    /// What a save adds to the history. It is empty in a follower that was read.
    pub added: Added,
}

#[derive(Clone, Debug, Default)]
pub struct Added {
    /// The figures of an attempted review.
    pub review: Option<Value>,
    pub events: Vec<Event>,
    /// With the number of the item and who changed it.
    pub item_events: Vec<(usize, &'static str, Event)>,
}

#[derive(Clone, Debug)]
pub struct Event {
    /// Unix milliseconds.
    pub at: u64,
    pub name: &'static str,
    pub text: Option<String>,
}

/// The items to read of a follower.
#[derive(Default)]
pub struct Wanted {
    /// With this status and severity.
    pub kinds: Vec<(&'static str, &'static str)>,
    /// With these numbers.
    pub numbers: BTreeSet<usize>,
}

/// The rows a follower was read from, to write back only what changed.
#[derive(Default)]
struct Stored {
    items: BTreeMap<usize, String>,
    review: Option<(i64, Value)>,
}

impl Journal {
    /// Opens the journal for a server, creating or migrating it as needed.
    pub fn open(path: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| naming(parent, error))?;
        }
        create_private(&path).map_err(|error| naming(&path, error))?;
        let deadline = Instant::now() + OPEN_WAIT;
        let connection = loop {
            match connect(&path) {
                Err(error)
                    if code(&error) == Some(ErrorCode::DatabaseBusy)
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                result => break result.map_err(|error| explain(&path, error))?,
            }
        };
        Ok(Self {
            path,
            hook: false,
            idle: Mutex::new(vec![connection]),
        })
    }

    /// Opens the journal for a hook, which never creates or migrates it.
    pub fn open_for_hook(path: PathBuf) -> Result<Self> {
        let connection = connect_hook(&path).map_err(|error| explain(&path, error))?;
        Ok(Self {
            path,
            hook: true,
            idle: Mutex::new(vec![connection]),
        })
    }

    /// A journal without followers, for a report that has none to read.
    pub fn empty() -> Result<Self> {
        let mut connection = Connection::open_in_memory()?;
        migrate(&mut connection)?;
        Ok(Self {
            path: PathBuf::new(),
            hook: true,
            idle: Mutex::new(vec![connection]),
        })
    }

    /// Fails when a newer server has migrated the journal.
    pub fn check_version(&self) -> Result<()> {
        self.read(|transaction| known(version(transaction)?))
    }

    pub fn create(&self, id: Uuid, follower: &Follower) -> Result<()> {
        self.write(true, |transaction| {
            transaction.execute(
                "INSERT INTO followers (id, doc, updated_at, schema_seen) VALUES (?1, '{}', 0, ?2)",
                params![id.to_string(), VERSION],
            )?;
            save(transaction, id, follower, &Stored::default())?;
            Ok(Some(()))
        })?
        .ok_or_else(|| "follower was not created".into())
    }

    /// Adds or replaces a follower that a server without the journal saved. It
    /// counts as not seen until its session has a server with the journal.
    pub fn import(&self, id: Uuid, follower: &Follower, updated_at: u64) -> Result<()> {
        self.write(false, |transaction| {
            transaction.execute(
                "INSERT INTO followers (id, doc, updated_at, schema_seen) VALUES (?1, '{}', 0, 0) \
                 ON CONFLICT (id) DO UPDATE SET schema_seen = 0, removed_at = NULL",
                [id.to_string()],
            )?;
            let (_, stored) = load(transaction, id)?.ok_or("follower was not imported")?;
            save(transaction, id, follower, &stored)?;
            transaction.execute(
                "UPDATE followers SET updated_at = ?2 WHERE id = ?1",
                params![id.to_string(), i64::try_from(updated_at)?],
            )?;
            Ok(Some(()))
        })?
        .ok_or_else(|| busy().into())
    }

    /// Records that a server of this build takes the follower. Returns whether
    /// the follower exists.
    pub fn seen(&self, id: Uuid) -> Result<bool> {
        let id = id.to_string();
        let seen = self.read(|transaction| {
            let query = "SELECT schema_seen FROM followers WHERE id = ?1 AND removed_at IS NULL";
            Ok(transaction
                .query_row(query, [&id], |row| row.get::<_, i64>(0))
                .optional()?)
        })?;
        if seen.is_some_and(|seen| seen < VERSION) {
            self.write(true, |transaction| {
                let update = "UPDATE followers SET schema_seen = ?2 WHERE id = ?1";
                Ok(Some(transaction.execute(update, params![id, VERSION])?))
            })?;
        }
        Ok(seen.is_some())
    }

    /// Whether a server of this build has seen all followers the session owns.
    pub fn is_session_seen(&self, provider: &str, session: &str) -> Result<bool> {
        self.read(|transaction| {
            Ok(transaction.query_row(
                "SELECT NOT EXISTS (SELECT 1 FROM followers WHERE owner_provider = ?1 \
                 AND owner_session = ?2 AND schema_seen < ?3 AND removed_at IS NULL)",
                params![provider, session, VERSION],
                |row| row.get(0),
            )?)
        })
    }

    pub fn session_seen(&self, provider: &str, session: &str) -> Result<()> {
        if self.is_session_seen(provider, session)? {
            return Ok(());
        }
        self.write(true, |transaction| {
            Ok(Some(transaction.execute(
                "UPDATE followers SET schema_seen = ?3 \
                 WHERE owner_provider = ?1 AND owner_session = ?2 AND schema_seen < ?3",
                params![provider, session, VERSION],
            )?))
        })
        .map(drop)
    }

    pub fn get(&self, id: Uuid) -> Result<Option<Follower>> {
        self.read(|transaction| Ok(load(transaction, id)?.map(|(follower, _)| follower)))
    }

    pub fn exists(&self, id: Uuid) -> Result<bool> {
        Ok(self.updated_at(id)?.is_some())
    }

    /// Time of the last write in Unix milliseconds.
    pub fn updated_at(&self, id: Uuid) -> Result<Option<u64>> {
        self.read(|transaction| {
            Ok(transaction
                .query_row(
                    "SELECT updated_at FROM followers WHERE id = ?1 AND removed_at IS NULL",
                    [id.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .map(|at| at as u64))
        })
    }

    pub fn ids(&self) -> Result<Vec<Uuid>> {
        self.read(|transaction| {
            let mut query = transaction
                .prepare("SELECT id FROM followers WHERE removed_at IS NULL ORDER BY id")?;
            uuids(query.query([])?)
        })
    }

    pub fn session_followers(&self, provider: &str, session: &str) -> Result<Vec<Uuid>> {
        self.read(|transaction| {
            let mut query = transaction.prepare(
                "SELECT id FROM followers WHERE target_provider = ?1 AND target_session = ?2 \
                 AND removed_at IS NULL ORDER BY id",
            )?;
            uuids(query.query([provider, session])?)
        })
    }

    /// The answers of the latest reviews, oldest first.
    pub fn reviews(&self, id: Uuid, limit: u32) -> Result<Vec<Value>> {
        self.read(|transaction| {
            let mut query = transaction.prepare(
                "SELECT doc FROM reviews WHERE follower = ?1 AND doc IS NOT NULL \
                 ORDER BY id DESC LIMIT ?2",
            )?;
            let mut rows = query.query(params![id.to_string(), limit])?;
            let mut reviews = Vec::new();
            while let Some(row) = rows.next()? {
                reviews.insert(0, serde_json::from_str(row.get_ref(0)?.as_str()?)?);
            }
            Ok(reviews)
        })
    }

    /// Replaces a follower when `change` returns one. Without `blocking` a busy
    /// journal is skipped, like a missing follower.
    pub fn update<T>(
        &self,
        id: Uuid,
        blocking: bool,
        change: impl FnOnce(Follower) -> Result<Option<(Follower, T)>>,
    ) -> Result<Option<T>> {
        self.write(blocking, |transaction| {
            let Some((follower, stored)) = load(transaction, id)? else {
                return Ok(None);
            };
            let Some((follower, result)) = change(follower)? else {
                return Ok(None);
            };
            save(transaction, id, &follower, &stored)?;
            Ok(Some(result))
        })
    }

    /// Saves what a hook changed in one transaction. `None` means that the
    /// journal was busy.
    pub fn batch<T>(&self, work: impl FnOnce(&Rows) -> Result<T>) -> Result<Option<T>> {
        self.write(false, |transaction| work(&Rows(transaction)).map(Some))
    }

    /// Reads followers as they are now.
    pub fn view<T>(&self, work: impl FnOnce(&Rows) -> Result<T>) -> Result<T> {
        self.read(|transaction| work(&Rows(transaction)))
    }

    /// Adds what came into a session. Returns `None` when the journal is busy. It does
    /// not wait for the disk, because every tool call does this before it answers. A
    /// power failure can lose the entry.
    pub fn add_io(&self, at: u64, entry: &str) -> Result<Option<()>> {
        self.commit(false, "NORMAL", |transaction| {
            Rows(transaction).add_io(at, entry).map(Some)
        })
    }

    /// What was recorded of reviews and session input since `after`.
    pub fn entries(&self, after: u64) -> Result<Vec<String>> {
        self.read(|transaction| {
            let mut query = transaction.prepare(
                "SELECT entry FROM reviews WHERE at >= ?1 AND entry IS NOT NULL \
                 UNION ALL SELECT entry FROM session_io WHERE at >= ?1",
            )?;
            let entries = query.query_map([i64::try_from(after)?], |row| row.get(0))?;
            Ok(entries.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn remove_io(&self, before: u64) -> Result<()> {
        let before = i64::try_from(before)?;
        let old = "SELECT EXISTS (SELECT 1 FROM session_io WHERE at < ?1)";
        if self.read(|transaction| Ok(transaction.query_row(old, [before], |row| row.get(0))?))? {
            self.write(true, |transaction| {
                let delete = "DELETE FROM session_io WHERE at < ?1";
                Ok(Some(transaction.execute(delete, [before])?))
            })?;
        }
        Ok(())
    }

    /// Hides a follower from every read. Its history stays for the report.
    pub fn remove(&self, id: Uuid) -> Result<()> {
        self.write(true, |transaction| {
            let removed = transaction.execute(
                "UPDATE followers SET removed_at = CAST(unixepoch('subsec') * 1000 AS INTEGER) \
                 WHERE id = ?1 AND removed_at IS NULL",
                [id.to_string()],
            )?;
            Ok((removed > 0).then_some(()))
        })?
        .ok_or_else(|| "unknown follower ID".into())
    }

    /// Followers that were last changed or removed before that time.
    pub fn idle(&self, before: u64) -> Result<Vec<Uuid>> {
        self.read(|transaction| {
            let mut query = transaction.prepare(
                "SELECT id FROM followers WHERE coalesce(removed_at, updated_at) < ?1 ORDER BY id",
            )?;
            uuids(query.query([i64::try_from(before)?])?)
        })
    }

    /// Deletes a follower that is still idle, with its history.
    pub fn delete(&self, id: Uuid, before: u64) -> Result<bool> {
        let deleted = self.write(true, |transaction| {
            let deleted = transaction.execute(
                "DELETE FROM followers WHERE id = ?1 AND coalesce(removed_at, updated_at) < ?2",
                params![id.to_string(), i64::try_from(before)?],
            )?;
            Ok((deleted > 0).then_some(()))
        })?;
        Ok(deleted.is_some())
    }

    /// Followers for which `remove_history` has something to do.
    pub fn with_old_history(&self, before: u64, reviews: u32) -> Result<Vec<Uuid>> {
        self.read(|transaction| {
            let mut query = transaction.prepare(&format!(
                "SELECT id FROM followers WHERE removed_at IS NULL AND id IN (\
                 SELECT follower FROM items WHERE updated_at < ?1 \
                 UNION SELECT follower FROM follower_events WHERE at < ?1 \
                 UNION SELECT follower FROM reviews WHERE {OLD_REVIEW}) ORDER BY id"
            ))?;
            uuids(query.query(params![i64::try_from(before)?, reviews])?)
        })
    }

    /// Deletes a follower's old events and reviews, except its latest reviews,
    /// and replaces the follower when `change` returns one. This does not count
    /// as activity.
    pub fn remove_history(
        &self,
        id: Uuid,
        before: u64,
        reviews: u32,
        change: impl FnOnce(Follower) -> Result<Option<Follower>>,
    ) -> Result<()> {
        self.write(true, |transaction| {
            let Some((follower, stored)) = load(transaction, id)? else {
                return Ok(None);
            };
            let (key, before) = (id.to_string(), i64::try_from(before)?);
            let mut deleted = transaction.execute(
                "DELETE FROM follower_events WHERE at < ?1 AND follower = ?2",
                params![before, key],
            )?;
            deleted += transaction.execute(
                &format!("DELETE FROM reviews WHERE {OLD_REVIEW} AND follower = ?3"),
                params![before, reviews, key],
            )?;
            let Some(follower) = change(follower)? else {
                return Ok((deleted > 0).then_some(()));
            };
            let query = "SELECT updated_at FROM followers WHERE id = ?1";
            let at: i64 = transaction.query_row(query, [&key], |row| row.get(0))?;
            save(transaction, id, &follower, &stored)?;
            let update = "UPDATE followers SET updated_at = ?2 WHERE id = ?1";
            transaction.execute(update, params![key, at])?;
            Ok(Some(()))
        })
        .map(drop)
    }

    fn with<T>(
        &self,
        wait: Duration,
        work: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let idle = self.idle.lock().unwrap().pop();
        let mut connection = match idle {
            Some(connection) => connection,
            None if self.hook => connect_hook(&self.path)?,
            None => connect(&self.path)?,
        };
        connection.busy_timeout(wait)?;
        let result = work(&mut connection);
        self.idle.lock().unwrap().push(connection);
        result
    }

    fn read<T>(&self, work: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        // One transaction, so a follower and its items are from the same commit.
        self.with(WAIT, |connection| work(&connection.transaction()?))
            .map_err(|error| explain(&self.path, error))
    }

    /// Commits when `work` returns a value and rolls back otherwise.
    fn write<T>(
        &self,
        blocking: bool,
        work: impl FnOnce(&Transaction) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.commit(blocking, "FULL", work)
    }

    fn commit<T>(
        &self,
        blocking: bool,
        synchronous: &str,
        work: impl FnOnce(&Transaction) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let wait = if blocking { WAIT } else { HOOK_WAIT };
        let result = self.with(wait, |connection| {
            connection.pragma_update(None, "synchronous", synchronous)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Another server can migrate the journal while this one runs.
            known(version(&transaction)?)?;
            let result = work(&transaction)?;
            if result.is_some() {
                transaction.commit()?;
            }
            Ok(result)
        });
        match result {
            Err(error) if !blocking && code(&error) == Some(ErrorCode::DatabaseBusy) => Ok(None),
            result => result.map_err(|error| explain(&self.path, error)),
        }
    }
}

/// Followers that are read in part, inside one transaction.
pub struct Rows<'a>(&'a Transaction<'a>);

impl Rows<'_> {
    /// A follower without its items and its last review.
    pub fn get(&self, id: Uuid) -> Result<Option<Follower>> {
        let doc = document(self.0, &id.to_string())?;
        Ok(doc.map(|doc| Follower {
            doc,
            ..Follower::default()
        }))
    }

    pub fn items(&self, id: Uuid, wanted: &Wanted) -> Result<BTreeMap<usize, String>> {
        let id = id.to_string();
        let mut items = BTreeMap::new();
        let mut query = self.0.prepare(
            "SELECT idx, doc FROM items WHERE follower = ?1 AND status = ?2 AND severity = ?3",
        )?;
        for (status, severity) in &wanted.kinds {
            texts(query.query([&id, *status, *severity])?, &mut items)?;
        }
        let mut query = self
            .0
            .prepare("SELECT idx, doc FROM items WHERE follower = ?1 AND idx = ?2")?;
        for number in &wanted.numbers {
            texts(
                query.query(params![id, i64::try_from(*number)?])?,
                &mut items,
            )?;
        }
        Ok(items)
    }

    pub fn add_io(&self, at: u64, entry: &str) -> Result<()> {
        let insert = "INSERT INTO session_io (at, entry) VALUES (?1, ?2)";
        self.0.execute(insert, params![i64::try_from(at)?, entry])?;
        Ok(())
    }

    /// Saves a follower. Its items that were not read stay as they are.
    pub fn put(&self, id: Uuid, follower: &Follower) -> Result<()> {
        let wanted = Wanted {
            numbers: follower.items.keys().copied().collect(),
            ..Wanted::default()
        };
        let stored = Stored {
            items: self.items(id, &wanted)?,
            review: None,
        };
        save(self.0, id, follower, &stored)
    }
}

/// SQLite gives the `-wal` and `-shm` files the mode of the database file.
/// An existing file is not opened: closing it would drop this process's locks
/// on a journal it already uses.
fn create_private(path: &Path) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

fn existing(path: &Path, wait: Duration) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(path, flags)?;
    connection.busy_timeout(wait)?;
    Ok(connection)
}

fn connect(path: &Path) -> Result<Connection> {
    let mut connection = existing(path, WAIT)?;
    let mode: String = connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if mode != "wal" {
        return Err(format!(
            "The journal at {} cannot use write-ahead logging. Put the state directory on a local disk.",
            path.display()
        )
        .into());
    }
    // On macOS a plain sync can leave pages in the drive's cache. A power failure
    // while the log moves into the database would then damage it.
    connection.pragma_update(None, "checkpoint_fullfsync", true)?;
    migrate(&mut connection)?;
    Ok(connection)
}

fn connect_hook(path: &Path) -> Result<Connection> {
    if !path.try_exists()? {
        return Err(Unavailable.into());
    }
    let connection = existing(path, HOOK_WAIT)?;
    // Servers move the write-ahead log into the database, so hooks stay short.
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    connection.pragma_update(None, "wal_autocheckpoint", 0)?;
    if version(&connection)? != VERSION {
        return Err(Unavailable.into());
    }
    Ok(connection)
}

fn migrate(connection: &mut Connection) -> Result<()> {
    if version(connection)? >= VERSION {
        return Ok(());
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Another server may have migrated it while this one waited.
    let current = version(&transaction)?;
    for migration in MIGRATIONS.iter().skip(current as usize) {
        transaction.execute_batch(migration)?;
    }
    if current < VERSION {
        transaction.pragma_update(None, "user_version", VERSION)?;
    }
    transaction.commit()?;
    Ok(())
}

fn version(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row("PRAGMA user_version", [], |row| row.get(0))
}

fn known(version: i64) -> Result<()> {
    if version == VERSION {
        return Ok(());
    }
    Err(format!(
        "The journal has schema version {version} and this server knows version {VERSION}. Reload the session to use the installed build."
    )
    .into())
}

fn code(error: &crate::Error) -> Option<ErrorCode> {
    error
        .downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
}

fn explain(path: &Path, error: crate::Error) -> crate::Error {
    match code(&error) {
        Some(ErrorCode::DatabaseBusy) => busy().into(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => format!(
            "The journal at {path} is damaged ({error}). Close every session that uses seguimi, move {path}, {path}-wal and {path}-shm to another folder, then start a session to create a new journal. To restore followers as they were when they were imported, first move their files from followers/imported/ back to followers/.",
            path = path.display()
        )
        .into(),
        Some(ErrorCode::CannotOpen | ErrorCode::PermissionDenied | ErrorCode::ReadOnly) => {
            format!("cannot write {}: {error}", path.display()).into()
        }
        _ => error,
    }
}

fn uuids(mut rows: rusqlite::Rows) -> Result<Vec<Uuid>> {
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        ids.push(row.get_ref(0)?.as_str()?.parse()?);
    }
    Ok(ids)
}

fn document(transaction: &Transaction, id: &str) -> Result<Option<Map<String, Value>>> {
    let query = "SELECT doc FROM followers WHERE id = ?1 AND removed_at IS NULL";
    let doc = transaction
        .query_row(query, [id], |row| row.get::<_, String>(0))
        .optional()?;
    Ok(doc.map(|doc| serde_json::from_str(&doc)).transpose()?)
}

fn texts(mut rows: rusqlite::Rows, items: &mut BTreeMap<usize, String>) -> Result<()> {
    while let Some(row) = rows.next()? {
        items.insert(usize::try_from(row.get::<_, i64>(0)?)?, row.get(1)?);
    }
    Ok(())
}

fn load(transaction: &Transaction, id: Uuid) -> Result<Option<(Follower, Stored)>> {
    let id = id.to_string();
    let Some(doc) = document(transaction, &id)? else {
        return Ok(None);
    };
    let mut stored = Stored::default();
    let mut follower = Follower {
        doc,
        ..Follower::default()
    };
    let mut query = transaction.prepare("SELECT idx, doc FROM items WHERE follower = ?1")?;
    texts(query.query([&id])?, &mut stored.items)?;
    for (index, item) in &stored.items {
        follower.items.insert(*index, serde_json::from_str(item)?);
    }
    stored.review = transaction
        .query_row(
            "SELECT id, doc FROM reviews WHERE follower = ?1 AND doc IS NOT NULL \
             ORDER BY id DESC LIMIT 1",
            [&id],
            |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .map(|(row, doc)| Ok::<_, crate::Error>((row, serde_json::from_str(&doc)?)))
        .transpose()?;
    follower.last_review = stored.review.as_ref().map(|(_, review)| review.clone());
    Ok(Some((follower, stored)))
}

fn save(transaction: &Transaction, id: Uuid, follower: &Follower, stored: &Stored) -> Result<()> {
    let id = id.to_string();
    transaction.execute(
        "UPDATE followers SET doc = ?2, updated_at = CAST(unixepoch('subsec') * 1000 AS INTEGER) WHERE id = ?1",
        params![id, serde_json::to_string(&follower.doc)?],
    )?;
    for index in stored
        .items
        .keys()
        .filter(|index| !follower.items.contains_key(index))
    {
        transaction.execute(
            "DELETE FROM items WHERE follower = ?1 AND idx = ?2",
            params![id, i64::try_from(*index)?],
        )?;
    }
    for (index, item) in &follower.items {
        let item = item.to_string();
        if stored.items.get(index) != Some(&item) {
            transaction.execute(
                "INSERT INTO items (follower, idx, doc) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (follower, idx) DO UPDATE SET doc = excluded.doc",
                params![id, i64::try_from(*index)?, item],
            )?;
        }
    }
    for (index, actor, event) in &follower.added.item_events {
        transaction.execute(
            "INSERT INTO item_events (follower, idx, at, event, actor, text) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                i64::try_from(*index)?,
                i64::try_from(event.at)?,
                event.name,
                actor,
                event.text
            ],
        )?;
    }
    for event in &follower.added.events {
        transaction.execute(
            "INSERT INTO follower_events (follower, at, event, text) VALUES (?1, ?2, ?3, ?4)",
            params![id, i64::try_from(event.at)?, event.name, event.text],
        )?;
    }
    let mut answer = follower.last_review.as_ref();
    // A build that writes other fields must not add a second row.
    if let (Some((row, last)), Some(review)) = (&stored.review, answer)
        && last["id"] == review["id"]
        && last["started_at"] == review["started_at"]
    {
        if last != review {
            transaction.execute(
                "UPDATE reviews SET doc = ?2 WHERE id = ?1",
                params![row, review.to_string()],
            )?;
        }
        answer = None;
    }
    if answer.is_some() || follower.added.review.is_some() {
        transaction.execute(
            "INSERT INTO reviews (follower, at, doc, entry) \
             VALUES (?1, coalesce(?2, CAST(unixepoch('subsec') * 1000 AS INTEGER)), ?3, ?4)",
            params![
                id,
                answer.and_then(|review| review["completed_at"].as_i64()),
                answer.map(Value::to_string),
                follower.added.review.as_ref().map(Value::to_string),
            ],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
