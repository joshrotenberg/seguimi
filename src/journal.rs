//! Follower state in SQLite.
//!
//! Current state is one JSON document per row, with generated columns for what
//! is queried. History is append-only.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::{
    Result,
    state::{Definition, SessionKey, now_ms},
};

/// Each entry moves the schema one version forward. Entries never change after
/// a release.
const MIGRATIONS: &[&str] = &[include_str!("journal/v1.sql")];
const VERSION: i64 = MIGRATIONS.len() as i64;

const OPEN_WAIT: Duration = Duration::from_secs(5);
const WRITE_WAIT: Duration = Duration::from_millis(100);

pub struct Journal {
    path: PathBuf,
    connection: Mutex<Connection>,
}

/// The rows a definition was read from, to write back only what changed.
#[derive(Default)]
struct Stored {
    items: BTreeMap<usize, String>,
    review: Option<String>,
}

impl Journal {
    /// Opens the journal for a server, creating or migrating it as needed.
    pub fn open(path: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        create_private(&path)?;
        let deadline = Instant::now() + OPEN_WAIT;
        let connection = loop {
            // Switching to write-ahead logging can report a busy database
            // without waiting for it.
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
            connection: Mutex::new(connection),
        })
    }

    pub fn create(&self, definition: &Definition) -> Result<()> {
        if !SessionKey::valid_id(&definition.target.key.id) {
            return Err("invalid target session ID".into());
        }
        self.write(true, |transaction| {
            transaction.execute(
                "INSERT INTO followers (id, doc, updated_at, schema_seen) VALUES (?1, '{}', 0, ?2)",
                params![definition.id.to_string(), VERSION],
            )?;
            save(transaction, definition, &Stored::default())?;
            Ok(Some(()))
        })?
        .ok_or_else(|| "follower was not created".into())
    }

    pub fn get(&self, id: Uuid) -> Result<Option<Definition>> {
        self.read(|transaction| Ok(load(transaction, id)?.map(|(definition, _)| definition)))
    }

    pub fn exists(&self, id: Uuid) -> Result<bool> {
        self.read(|transaction| {
            Ok(transaction.query_row(
                "SELECT EXISTS (SELECT 1 FROM followers WHERE id = ?1 AND removed_at IS NULL)",
                [id.to_string()],
                |row| row.get(0),
            )?)
        })
    }

    pub fn ids(&self) -> Result<Vec<Uuid>> {
        self.read(|transaction| {
            let mut query = transaction
                .prepare("SELECT id FROM followers WHERE removed_at IS NULL ORDER BY id")?;
            uuids(query.query([])?)
        })
    }

    pub fn session_followers(&self, key: &SessionKey) -> Result<Vec<Uuid>> {
        self.read(|transaction| {
            let mut query = transaction.prepare(
                "SELECT id FROM followers WHERE target_provider = ?1 AND target_session = ?2 \
                 AND removed_at IS NULL ORDER BY id",
            )?;
            uuids(query.query([key.provider.name(), &key.id])?)
        })
    }

    /// Changes a follower when `change` returns a value. Without `blocking` a
    /// busy journal is left alone, like a missing follower.
    pub fn update<T>(
        &self,
        id: Uuid,
        blocking: bool,
        change: impl FnOnce(&mut Definition) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.write(blocking, |transaction| {
            let Some((mut definition, stored)) = load(transaction, id)? else {
                return Ok(None);
            };
            let result = change(&mut definition)?;
            if result.is_some() {
                save(transaction, &definition, &stored)?;
            }
            Ok(result)
        })
    }

    /// Hides a follower from every read. Its history stays for the report.
    pub fn remove(&self, id: Uuid) -> Result<()> {
        self.write(true, |transaction| {
            let removed = transaction.execute(
                "UPDATE followers SET removed_at = ?2 WHERE id = ?1 AND removed_at IS NULL",
                params![id.to_string(), now_ms() as i64],
            )?;
            Ok((removed > 0).then_some(()))
        })?
        .ok_or_else(|| "unknown follower ID".into())
    }

    fn read<T>(&self, work: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut connection = self.connection.lock().unwrap();
        // One transaction, so a follower and its items are from the same commit.
        let transaction = connection
            .transaction()
            .map_err(|error| explain(&self.path, error.into()))?;
        work(&transaction).map_err(|error| explain(&self.path, error))
    }

    /// Commits when `work` returns a value and rolls back otherwise.
    fn write<T>(
        &self,
        blocking: bool,
        work: impl FnOnce(&Transaction) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut connection = self.connection.lock().unwrap();
        let wait = if blocking { WRITE_WAIT } else { Duration::ZERO };
        let result = (|| {
            connection.busy_timeout(wait)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Another server can migrate the journal while this one runs.
            let version = version(&transaction)?;
            if version != VERSION {
                return Err(newer(version));
            }
            let result = work(&transaction)?;
            if result.is_some() {
                transaction.commit()?;
            }
            Ok(result)
        })();
        match result {
            Err(error) if !blocking && code(&error) == Some(ErrorCode::DatabaseBusy) => Ok(None),
            result => result.map_err(|error| explain(&self.path, error)),
        }
    }
}

/// SQLite gives the `-wal` and `-shm` files the mode of the database file.
fn create_private(path: &Path) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path).map(drop)
}

fn connect(path: &Path) -> Result<Connection> {
    let mut connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(OPEN_WAIT)?;
    let mode: String = connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if mode != "wal" {
        return Err(format!(
            "The journal at {} cannot use write-ahead logging. Put the state directory on a local disk.",
            path.display()
        )
        .into());
    }
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    migrate(&mut connection)?;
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

fn newer(version: i64) -> crate::Error {
    format!(
        "The journal has schema version {version} and this server knows version {VERSION}. Reload the session to use the installed build."
    )
    .into()
}

fn code(error: &crate::Error) -> Option<ErrorCode> {
    error
        .downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
}

fn explain(path: &Path, error: crate::Error) -> crate::Error {
    match code(&error) {
        // Callers retry on this kind, as they do for a busy lock file.
        Some(ErrorCode::DatabaseBusy) => {
            io::Error::new(io::ErrorKind::WouldBlock, "follower store stayed busy").into()
        }
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => format!(
            "The journal at {path} is damaged ({error}). Close every session that uses seguimi, move {path}, {path}-wal and {path}-shm to another folder, then start a session to create a new journal. To restore followers as they were when they were imported, first move their files from followers/imported/ back to followers/.",
            path = path.display()
        )
        .into(),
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

fn load(transaction: &Transaction, id: Uuid) -> Result<Option<(Definition, Stored)>> {
    let id = id.to_string();
    let Some(doc) = transaction
        .query_row(
            "SELECT doc FROM followers WHERE id = ?1 AND removed_at IS NULL",
            [&id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut stored = Stored::default();
    let mut items = Map::new();
    let mut query = transaction.prepare("SELECT idx, doc FROM items WHERE follower = ?1")?;
    let mut rows = query.query([&id])?;
    while let Some(row) = rows.next()? {
        let (index, item): (i64, String) = (row.get(0)?, row.get(1)?);
        items.insert(index.to_string(), serde_json::from_str(&item)?);
        stored.items.insert(index as usize, item);
    }
    stored.review = transaction
        .query_row(
            "SELECT doc FROM reviews WHERE follower = ?1 ORDER BY id DESC LIMIT 1",
            [&id],
            |row| row.get(0),
        )
        .optional()?;
    let mut doc: Map<String, Value> = serde_json::from_str(&doc)?;
    doc.insert("findings".into(), items.into());
    if let Some(review) = &stored.review {
        doc.insert("last_review".into(), serde_json::from_str(review)?);
    }
    Ok(Some((serde_json::from_value(doc.into())?, stored)))
}

fn save(transaction: &Transaction, definition: &Definition, stored: &Stored) -> Result<()> {
    let id = definition.id.to_string();
    let Value::Object(mut doc) = serde_json::to_value(definition)? else {
        unreachable!("a definition is an object");
    };
    let items = doc.remove("findings");
    let review = doc.remove("last_review").filter(|review| !review.is_null());
    transaction.execute(
        "UPDATE followers SET doc = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, Value::from(doc).to_string(), now_ms() as i64],
    )?;

    let mut current = BTreeMap::new();
    for (index, item) in items
        .as_ref()
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        current.insert(index.parse::<usize>()?, item.to_string());
    }
    for index in stored
        .items
        .keys()
        .filter(|index| !current.contains_key(index))
    {
        transaction.execute(
            "DELETE FROM items WHERE follower = ?1 AND idx = ?2",
            params![id, *index as i64],
        )?;
    }
    for (index, item) in &current {
        if stored.items.get(index) != Some(item) {
            transaction.execute(
                "INSERT INTO items (follower, idx, doc) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (follower, idx) DO UPDATE SET doc = excluded.doc",
                params![id, *index as i64, item],
            )?;
        }
    }
    if let Some(review) = review.map(|review| review.to_string())
        && stored.review.as_ref() != Some(&review)
    {
        transaction.execute(
            "INSERT INTO reviews (follower, doc) VALUES (?1, ?2)",
            params![id, review],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
