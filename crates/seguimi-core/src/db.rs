//! The one SQLite file that every role reads and writes.
//!
//! A hook opens it with a short busy timeout and never migrates. If the file
//! is missing or has another schema version the open fails, and the hook
//! prints nothing and exits 0. The worker, the MCP server and the CLI open it
//! with a longer timeout and migrate it forward.

use std::{
    env,
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior};

#[cfg(test)]
mod tests;

/// The schema version this build reads and writes, kept in `user_version`.
pub const SCHEMA_VERSION: i64 = 1;

/// One script per version step. A released script never changes.
const MIGRATIONS: &[&str] = &[include_str!("db/001_baseline.sql")];

/// The database file inside [`state_dir`].
pub const FILE_NAME: &str = "seguimi.db";

/// Who opens the database, which decides how long it waits and whether it may
/// create or migrate the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// A host hook: 200 ms busy timeout, never creates or migrates.
    Hook,
    /// A CLI command: 5 s busy timeout, never creates or migrates.
    Cli,
    /// The worker, the MCP server or `plugin install`: 5 s busy timeout,
    /// creates the file and migrates forward.
    Full,
}

impl Access {
    pub fn busy_timeout(self) -> Duration {
        match self {
            Access::Hook => Duration::from_millis(200),
            Access::Cli | Access::Full => Duration::from_secs(5),
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Sqlite(rusqlite::Error),
    Io(io::Error),
    /// There is no database file, and this caller may not create one.
    Missing(PathBuf),
    /// The file has a schema version this caller cannot use.
    Version {
        found: i64,
        expected: i64,
    },
}

impl Error {
    /// True when another connection held the lock past the busy timeout.
    pub fn is_busy(&self) -> bool {
        matches!(self, Error::Sqlite(error) if busy(error))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Sqlite(error) => write!(f, "database: {error}"),
            Error::Io(error) => write!(f, "state directory: {error}"),
            Error::Missing(path) => write!(
                f,
                "no database at {}. Run `seguimi plugin install` first.",
                path.display()
            ),
            Error::Version { found, expected } => write!(
                f,
                "database has schema version {found}, this build uses {expected}"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Sqlite(error) => Some(error),
            Error::Io(error) => Some(error),
            Error::Missing(_) | Error::Version { .. } => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Error::Sqlite(error)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Error::Io(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// The directory for the database and the worker lock.
///
/// `SEGUIMI_STATE_DIR` wins, then `$XDG_STATE_HOME/seguimi`, then
/// `~/Library/Application Support/seguimi` on macOS and
/// `~/.local/state/seguimi` elsewhere.
pub fn state_dir() -> Option<PathBuf> {
    resolve_state_dir(|name| env::var_os(name), cfg!(target_os = "macos"))
}

/// The default database path, inside [`state_dir`].
pub fn default_path() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join(FILE_NAME))
}

fn resolve_state_dir(var: impl Fn(&str) -> Option<OsString>, macos: bool) -> Option<PathBuf> {
    let absolute = |name: &str| {
        var(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    if let Some(dir) = absolute("SEGUIMI_STATE_DIR") {
        return Some(dir);
    }
    if let Some(dir) = absolute("XDG_STATE_HOME") {
        return Some(dir.join("seguimi"));
    }
    let home = absolute("HOME")?;
    Some(if macos {
        home.join("Library/Application Support/seguimi")
    } else {
        home.join(".local/state/seguimi")
    })
}

/// An open connection at [`SCHEMA_VERSION`].
#[derive(Debug)]
pub struct Db {
    conn: Connection,
}

impl Db {
    /// Opens the database at `path`.
    ///
    /// With [`Access::Full`] a missing file and its directory are created and
    /// an older schema is migrated. The other kinds create and change nothing:
    /// they fail with [`Error::Missing`] or [`Error::Version`].
    pub fn open(path: &Path, access: Access) -> Result<Self> {
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if access == Access::Full {
            if let Some(dir) = path.parent() {
                create_private_dir(dir)?;
            }
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        } else if !path.exists() {
            return Err(Error::Missing(path.to_owned()));
        }
        let mut conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(access.busy_timeout())?;
        conn.pragma_update(None, "foreign_keys", true)?;
        match access {
            Access::Hook | Access::Cli => {
                let found = user_version(&conn)?;
                if found != SCHEMA_VERSION {
                    return Err(Error::Version {
                        found,
                        expected: SCHEMA_VERSION,
                    });
                }
            }
            Access::Full => migrate(&mut conn, access.busy_timeout())?,
        }
        Ok(Self { conn })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Starts a write transaction. It takes the write lock at once, so what
    /// it reads cannot change before it writes.
    pub fn write(&mut self) -> rusqlite::Result<rusqlite::Transaction<'_>> {
        self.conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
    }
}

fn user_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
}

fn busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Brings the schema to [`SCHEMA_VERSION`]. Never goes backward.
fn migrate(conn: &mut Connection, wait: Duration) -> Result<()> {
    let newer = |found| Error::Version {
        found,
        expected: SCHEMA_VERSION,
    };
    let found = user_version(conn)?;
    if found > SCHEMA_VERSION {
        return Err(newer(found));
    }
    if found == SCHEMA_VERSION {
        return Ok(());
    }
    // The switch to WAL is stored in the file. It cannot run in a transaction,
    // and SQLite does not always wait for the lock it needs, so retry here.
    let deadline = Instant::now() + wait;
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(_) => break,
            Err(error) if busy(&error) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Another process may have migrated while this one waited for the lock.
    let found = user_version(&tx)?;
    if found > SCHEMA_VERSION {
        return Err(newer(found));
    }
    for (index, script) in MIGRATIONS.iter().enumerate() {
        let version = index as i64 + 1;
        if version > found {
            tx.execute_batch(script)?;
            tx.pragma_update(None, "user_version", version)?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}
