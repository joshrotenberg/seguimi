//! What every layer stores and reads with: files and locks, the keys of
//! sessions, and the records of running reviewers.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::{
    Result,
    process::{self, Identity},
    session::Provider,
    text::bounded_redaction,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct SessionKey {
    /// Host CLI provider.
    #[schemars(with = "String")]
    pub provider: Provider,
    /// Native session identifier.
    pub id: String,
}

impl SessionKey {
    pub fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && !id.starts_with('-')
            && id.len() <= 200
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    }
}

/// Fields another build wrote. They stay in the file when this one rewrites it.
pub type Unknown = serde_json::Map<String, Value>;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewerStart {
    Fresh,
    Resumed,
    FreshAfterRestart,
    Rotated,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RotationReason {
    InputTokens,
    Timeout,
}

#[derive(Debug, Serialize)]
pub struct SavedReviewer {
    pub native_id: String,
    pub provider: Provider,
    pub cwd: PathBuf,
}

impl<'de> Deserialize<'de> for SavedReviewer {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Identity {
            provider: Provider,
            cwd: PathBuf,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Format {
            Current {
                native_id: String,
                #[serde(flatten)]
                identity: Identity,
            },
            Legacy {
                native_id: String,
                worker: Identity,
            },
        }

        let (native_id, identity) = match Format::deserialize(input)? {
            Format::Current {
                native_id,
                identity,
            }
            | Format::Legacy {
                native_id,
                worker: identity,
            } => (native_id, identity),
        };
        Ok(Self {
            native_id,
            provider: identity.provider,
            cwd: identity.cwd,
        })
    }
}

impl SavedReviewer {
    pub fn session_key(&self) -> SessionKey {
        SessionKey {
            provider: self.provider,
            id: self.native_id.clone(),
        }
    }
}

/// A point in a worktree's `HEAD` history, with a timestamp for fallback.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CommitMark {
    /// Unix seconds, the resolution of the reflog.
    pub at: u64,
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reflog_entry: Option<u64>,
}

pub(crate) fn content_hash(bytes: &[u8]) -> u64 {
    // FNV-1a is stable across Rust and seguimi releases.
    bytes.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ReviewProcess {
    pub ticket: Uuid,
    #[serde(default)]
    pub leader: Option<Identity>,
}

/// The records of reviewer processes, in the directory of the leases.
pub struct ReviewProcesses {
    leases: PathBuf,
}

impl ReviewProcesses {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            leases: state_dir.join("followers").join("leases"),
        }
    }

    pub fn review_path(&self, id: Uuid) -> PathBuf {
        self.leases.join(format!("{id}.review.json"))
    }

    // Invalidate a pending launch under the same lock its child uses to register.
    fn review_for_recovery(&self, id: Uuid) -> Result<Option<Identity>> {
        let _lock = lock(&self.review_lock_path(id), true)?;
        let path = self.review_path(id);
        let leader = read_logged::<ReviewProcess>(&path).and_then(|review| review.leader);
        if leader.is_none() {
            remove_file(&path)?;
        }
        Ok(leader)
    }

    pub fn prepare_review_process(&self, id: Uuid) -> Result<Uuid> {
        let _lock = lock(&self.review_lock_path(id), true)?;
        let path = self.review_path(id);
        if path.try_exists()? {
            return Err("Previous reviewer process record was not cleared.".into());
        }
        let ticket = Uuid::new_v4();
        write(
            &path,
            &ReviewProcess {
                ticket,
                leader: None,
            },
        )?;
        Ok(ticket)
    }

    pub fn register_review_process(&self, id: Uuid, ticket: Uuid, parent: u32) -> Result<()> {
        let _lock = lock(&self.review_lock_path(id), true)?;
        let path = self.review_path(id);
        let mut review = read::<ReviewProcess>(&path)?
            .filter(|review| review.ticket == ticket && review.leader.is_none())
            .ok_or("Reviewer launch is no longer pending.")?;
        review.leader =
            Some(process::review_leader(parent).ok_or("Cannot identify reviewer process.")?);
        write(&path, &review)
    }

    pub async fn finish_review_process(&self, id: Uuid) -> Result<()> {
        if let Some(leader) = self.review_for_recovery(id)? {
            process::stop_review_group(leader).await?;
            let _lock = lock(&self.review_lock_path(id), true)?;
            remove_file(&self.review_path(id))?;
        }
        Ok(())
    }

    fn review_lock_path(&self, id: Uuid) -> PathBuf {
        // Keep the review stripes independent of hook delivery and never unlink them.
        self.leases
            .join(format!("review-stripe-{}.lock", id.as_bytes()[0] % 64))
    }
}

pub(crate) fn registration_host(name: &str) -> Option<Identity> {
    let mut parts = name.strip_suffix(".json")?.split('-');
    Some(Identity {
        pid: parts.next()?.parse().ok()?,
        start: parts.next()?.parse().ok()?,
    })
}

pub(crate) fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(crate) fn log_unreadable(path: &Path, error: &crate::Error) {
    eprintln!(
        "seguimi: skipping unreadable state {} ({})",
        path.display(),
        bounded_redaction(&error.to_string(), 256)
    );
}

pub(crate) fn read_logged<T: DeserializeOwned>(path: &Path) -> Option<T> {
    match read(path) {
        Ok(value) => value,
        Err(error) => {
            log_unreadable(path, &error);
            None
        }
    }
}

pub(crate) fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    match options.open(path) {
        Ok(file) if file.metadata()?.is_file() => {
            Ok(Some(serde_json::from_reader(BufReader::new(file))?))
        }
        Ok(_) => Err("state path is not a regular file".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Adds the path that could not be written to an error.
pub(crate) fn naming(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("cannot write {}: {error}", path.display()),
    )
}

pub(crate) fn lock(path: &Path, blocking: bool) -> io::Result<Option<File>> {
    // Keep the sidecar inode stable across replacement and deletion.
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| naming(path, error))?;
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if !blocking => return Ok(None),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(busy());
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// Callers retry on this kind of error.
pub(crate) fn busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "The follower store is busy. Try again.",
    )
}

pub fn is_busy(error: &crate::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::WouldBlock)
}

pub(crate) fn write(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut file = NamedTempFile::new_in(path.parent().unwrap())?;
    {
        let mut writer = io::BufWriter::new(file.as_file_mut());
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}
