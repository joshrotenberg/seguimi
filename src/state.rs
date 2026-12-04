use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::session::Provider;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tempfile::NamedTempFile;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use crate::{
    Result,
    config::{ReviewerPlan, ReviewerSelection, Settings, TellUser},
    coverage::{Coverage, Level},
    findings::{
        Attribution, Finding, Id, Range, Record, ReviewReply, Status, Verdict, bounded_redaction,
    },
    health::{Health, Outcome},
    journal::Journal,
    log::{self, Log},
    process::{self, Identity},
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Target {
    #[serde(flatten)]
    pub key: SessionKey,
    pub transcript_path: PathBuf,
    pub cwd: Option<PathBuf>,
}

impl Target {
    pub fn has_reviewer_prompt(&self) -> bool {
        crate::session::first_prompt(&self.file())
            .ok()
            .flatten()
            .is_some_and(|prompt| crate::prompt::is_reviewer(&prompt))
    }

    pub fn file(&self) -> crate::session::SessionFile {
        crate::session::SessionFile::with_identity(
            self.key.provider,
            &self.key.id,
            &self.transcript_path,
        )
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Owner {
    Session(SessionKey),
    Process(Identity),
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Fields another build wrote. They stay in the file when this one rewrites it.
pub type Unknown = serde_json::Map<String, Value>;

/// The version of the follower files that this build writes.
pub const VERSION: u64 = 1;

#[derive(Debug, Deserialize, Serialize)]
pub struct Definition {
    /// `VERSION` of the server that last started the follower. A server before
    /// version 1 does not know the item URIs.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub version: u64,
    /// `activated_at` when the version was written. An older server keeps both
    /// and only changes `activated_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_at: Option<u64>,
    pub id: Uuid,
    pub owner: Option<Owner>,
    #[serde(default)]
    pub depth: u64,
    pub target: Target,
    /// Where reviews began, after the session has moved to another directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_in: Option<PathBuf>,
    pub settings: Settings,
    pub reviewer: ReviewerPlan,
    pub reviewer_timeout: Option<Duration>,
    #[serde(default, deserialize_with = "saved_reviewer")]
    pub saved_session: Option<SavedReviewer>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub review_generation: u64,
    #[serde(default)]
    pub reviewer_indexed: bool,
    #[serde(default)]
    pub reviewer_reviews: u64,
    /// When the saved conversation last got the "Already raised" block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raised: Option<Raised>,
    pub activated_at: Option<u64>,
    pub transcript: Option<Checkpoint>,
    /// Where the next review starts looking for commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_mark: Option<CommitMark>,
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub attempted_rechecks: HashSet<Uuid>,
    pub paused: bool,
    pub last_review: Option<Review>,
    /// Reviews that `tell_user = "verbose"` has yet to show.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untold: Vec<log::Review>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_error: Option<String>,
    #[serde(default)]
    pub health: Health,
    pub cursor: usize,
    #[serde(deserialize_with = "records")]
    pub findings: BTreeMap<usize, Record>,
    #[serde(default)]
    pub next_finding: usize,
    #[serde(default)]
    pub update_base: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_log: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub update_events: BTreeMap<usize, UpdateEvent>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpdateEvent {
    New,
    Reopened,
    RecheckConfirmed,
    Disputed,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Review {
    #[serde(flatten)]
    pub start: ReviewStartTime,
    /// When the session's activity was read, in Unix milliseconds. A review that
    /// waits for a slot starts later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<u64>,
    /// Review identifier.
    #[schemars(with = "Option<String>")]
    pub id: Option<Uuid>,
    /// Completion time in Unix milliseconds.
    pub completed_at: Option<u64>,
    /// Trigger for this review.
    pub reason: String,
    /// Native conversation identifier.
    pub reviewer_session: Option<String>,
    /// Provider that ran this review.
    #[schemars(with = "Option<String>")]
    pub reviewer_provider: Option<Provider>,
    /// Why this reviewer was selected.
    pub reviewer_selection: Option<ReviewerSelection>,
    /// Whether the conversation started fresh or resumed.
    pub reviewer_start: Option<ReviewerStart>,
    /// Error resuming the previous native conversation.
    pub resume_error: Option<String>,
    /// Transcript recovery or checkpoint diagnostic.
    pub transcript_note: Option<String>,
    /// CLI and reviewer provenance.
    pub provenance: Option<Value>,
    /// Elapsed review time in milliseconds.
    pub duration_ms: Option<u64>,
    /// Whether the reviewer was asked once to correct invalid JSON.
    #[serde(default)]
    pub retried: bool,
    /// Input context of the review's last model call, including cached tokens.
    pub input_tokens: Option<u64>,
    /// Reported output tokens for the review.
    pub output_tokens: Option<u64>,
    /// Size of the prompt in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_bytes: Option<usize>,
    /// Whether the reviewer saw what the review is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    /// Closed points that it raised again and that were dropped.
    #[serde(default)]
    pub repeats: usize,
    /// Items beyond `max_items` that were dropped.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: usize,
    /// Items the review added or changed, by severity, or by kind without one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(rename = "items")]
    pub findings: BTreeMap<String, usize>,
    /// Whether the review ended because its timeout expired.
    #[serde(default)]
    pub timed_out: bool,
    /// Why a fresh reviewer replaced the previous conversation.
    pub rotation_reason: Option<RotationReason>,
    /// Review failure, if any.
    pub error: Option<String>,
    #[serde(default)]
    /// Diagnostics from parsing the reviewer output.
    pub warnings: Vec<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

#[derive(Debug, schemars::JsonSchema)]
pub struct ReviewStartTime {
    /// Review start time in Unix milliseconds.
    pub started_at: u64,
}

impl Serialize for ReviewStartTime {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut fields = serializer.serialize_struct("ReviewStartTime", 2)?;
        fields.serialize_field("started_at", &self.started_at)?;
        fields.serialize_field("at", &(self.started_at / 1000))?;
        fields.end()
    }
}

impl<'de> Deserialize<'de> for ReviewStartTime {
    fn deserialize<D: serde::Deserializer<'de>>(value: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Stored {
            started_at: Option<u64>,
            at: Option<u64>,
        }
        let start = Stored::deserialize(value)?;
        let started_at = start
            .started_at
            .or_else(|| start.at.map(|seconds| seconds.saturating_mul(1000)))
            .ok_or_else(|| serde::de::Error::missing_field("started_at"))?;
        Ok(Self { started_at })
    }
}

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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Raised {
    /// The reviewer's native conversation.
    pub conversation: String,
    /// Unix milliseconds.
    pub at: u64,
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

fn saved_reviewer<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<SavedReviewer>, D::Error> {
    // An obsolete session format can be discarded without losing the follower.
    let value = Option::<Value>::deserialize(input)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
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

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Checkpoint {
    pub position: u64,
    pub file: FileIdentity,
    prefix_hash: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_record_hash: Option<u64>,
}

impl Checkpoint {
    pub fn read(file: &crate::session::SessionFile, position: u64) -> io::Result<Self> {
        Self::read_samples(file, position, true)
    }

    fn read_samples(
        file: &crate::session::SessionFile,
        position: u64,
        sample_first_record: bool,
    ) -> io::Result<Self> {
        const HASH_LIMIT: usize = 4096;
        let start = position.saturating_sub(HASH_LIMIT as u64);
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let mut source = options.open(&file.path)?;
        let identity = FileIdentity::from_metadata(source.metadata()?)?;
        let first_record_hash = if !sample_first_record || position == 0 {
            None
        } else if file.compressed {
            Self::hash_first_record(zstd::Decoder::new(&mut source)?, position)?
        } else {
            Self::hash_first_record(&mut source, position)?
        };
        let bytes = if file.compressed {
            // Archived checkpoints are at the end of the decompressed stream.
            let (tail, tail_start) = crate::session::transcript_tail(file, HASH_LIMIT)?;
            let end = position
                .checked_sub(tail_start)
                .filter(|end| *end <= tail.len() as u64)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "archive checkpoint is outside its tail",
                    )
                })?;
            tail[start.saturating_sub(tail_start) as usize..end as usize].to_vec()
        } else {
            source.seek(SeekFrom::Start(start))?;
            let mut bytes = vec![0; (position - start) as usize];
            source.read_exact(&mut bytes)?;
            bytes
        };
        Ok(Self {
            position,
            file: identity,
            prefix_hash: Some(content_hash(&bytes)),
            first_record_hash,
        })
    }

    fn hash_first_record(source: impl Read, position: u64) -> io::Result<Option<u64>> {
        const FIRST_RECORD_LIMIT: u64 = 64 * 1024;
        let mut bytes = Vec::new();
        BufReader::new(source.take(position.min(FIRST_RECORD_LIMIT)))
            .read_until(b'\n', &mut bytes)?;
        Ok((!bytes.is_empty()).then(|| content_hash(&bytes)))
    }

    pub fn same_samples(&self, file: &crate::session::SessionFile) -> io::Result<bool> {
        if self.prefix_hash.is_none() && self.first_record_hash.is_none() {
            return Ok(true);
        }
        let current = Self::read_samples(file, self.position, self.first_record_hash.is_some())?;
        Ok(self
            .prefix_hash
            .is_none_or(|saved| current.prefix_hash == Some(saved))
            && self
                .first_record_hash
                .is_none_or(|saved| current.first_record_hash == Some(saved)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct FileIdentity {
    size: u64,
    modified_at: Option<SystemTime>,
    device: Option<u64>,
    inode: Option<u64>,
}

impl FileIdentity {
    pub fn read(path: &Path) -> io::Result<Self> {
        Self::from_metadata(path.metadata()?)
    }

    fn from_metadata(metadata: fs::Metadata) -> io::Result<Self> {
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "transcript is not a regular file",
            ));
        }
        #[cfg(unix)]
        let (device, inode) = {
            use std::os::unix::fs::MetadataExt;
            (Some(metadata.dev()), Some(metadata.ino()))
        };
        #[cfg(not(unix))]
        let (device, inode) = (None, None);
        Ok(Self {
            size: metadata.len(),
            modified_at: metadata.modified().ok(),
            device,
            inode,
        })
    }

    pub fn same_file(&self, saved: &Self) -> bool {
        self.device == saved.device && self.inode == saved.inode
    }

    pub fn modified_at_ms(&self) -> Option<u128> {
        Some(
            self.modified_at?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_millis(),
        )
    }

    pub fn continues(&self, saved: &Checkpoint, compressed: bool) -> bool {
        if compressed {
            return self == &saved.file;
        }
        self.same_file(&saved.file)
            && self.size >= saved.position
            && self.size >= saved.file.size
            && (self.size > saved.file.size && self.modified_at >= saved.file.modified_at
                || self.modified_at == saved.file.modified_at)
    }
}

pub type Lease = File;

#[derive(Deserialize, Serialize)]
struct ReviewProcess {
    ticket: Uuid,
    #[serde(default)]
    leader: Option<Identity>,
}

#[derive(Serialize)]
pub struct PendingRecheck {
    id: String,
    title: String,
    #[serde(skip)]
    pub token: Uuid,
}

const MAX_FINDINGS: usize = 500;
const MAX_UPDATES: usize = 2 * MAX_FINDINGS;

fn records<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<BTreeMap<usize, Record>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Records {
        ById(BTreeMap<String, Record>),
        List(Vec<Record>),
    }
    Ok(match Records::deserialize(input)? {
        Records::ById(records) => records
            .into_iter()
            .map(|(index, record)| Ok((index.parse().map_err(serde::de::Error::custom)?, record)))
            .collect::<std::result::Result<_, D::Error>>()?,
        Records::List(records) => records.into_iter().enumerate().collect(),
    })
}

#[derive(Deserialize, Serialize)]
pub struct Registration {
    #[serde(flatten)]
    pub target: Target,
    #[serde(default)]
    pub started_at: u64,
}

impl Definition {
    pub fn finding_id(&self, index: usize) -> Id {
        Id {
            follower: self.id,
            index,
        }
    }

    /// Starts looking for commits now if the snapshot is on and nothing is
    /// saved. With the snapshot off, commits made meanwhile are never sent.
    /// Call it inside the write that changes the settings: hooks skip a
    /// follower whose state is locked, so a write of its own can cost a delivery.
    pub fn track_commits(&mut self) {
        if !self.settings.capture_diff {
            self.commit_mark = None;
        } else if self.commit_mark.is_none() {
            self.commit_mark = Some(CommitMark {
                at: now_ms() / 1000,
                commit: None,
                reflog_entry: None,
            });
        }
    }

    /// Keeps a review for the user until the next hook can show it.
    pub fn tell_later(&mut self, review: log::Review) {
        const LIMIT: usize = 10;
        if self.settings.tell_user == TellUser::Verbose {
            self.untold.push(review);
            if self.untold.len() > LIMIT {
                // Reviews without findings go first.
                let empty = self.untold.iter().position(|old| old.findings.is_empty());
                self.untold.remove(empty.unwrap_or(0));
            }
        }
    }

    /// What `tell_user = "verbose"` shows the user about a review, in `limit` bytes.
    pub fn user_note(&self, review: &log::Review, limit: usize) -> String {
        let mut note = format!(
            "[seguimi] {} review ({}, {} s): ",
            self.reviewer.provider.name(),
            review.trigger,
            review.duration_ms.div_ceil(1000)
        );
        match (review.outcome, review.error) {
            (Outcome::Skipped, _) => note.push_str("skipped, nothing had changed"),
            (Outcome::Cancelled, _) => note.push_str("cancelled"),
            (_, Some(class)) => {
                note.push_str("failed, ");
                note.push_str(class.label());
            }
            _ if review.findings.is_empty() => note.push_str("no items"),
            _ => note.push_str("items"),
        }
        if let Some(level @ (Level::Partial | Level::None)) = review.coverage {
            note.push_str(&format!(", coverage {}", level.label()));
        }
        let findings: BTreeSet<_> = review.findings.iter().collect();
        let each = limit.saturating_sub(note.len()) / findings.len().max(1);
        for record in findings
            .into_iter()
            .filter_map(|index| self.findings.get(index))
        {
            note.push('\n');
            note.push_str(&record.user_text(review.started_at, each.saturating_sub(1)));
        }
        note
    }

    pub fn update_count(&self) -> usize {
        self.update_log
            .as_ref()
            .map_or(self.findings.len(), |log| self.update_base + log.len())
    }

    pub fn updates_after(&self, after: usize) -> impl Iterator<Item = (usize, usize)> {
        (after.max(self.update_base)..self.update_count()).filter_map(|offset| {
            let index = self.update_log.as_ref().map_or(Some(offset), |log| {
                log.get(offset - self.update_base).copied()
            })?;
            self.findings
                .contains_key(&index)
                .then_some((offset + 1, index))
        })
    }

    pub fn unread_count(&self) -> usize {
        self.updates_after(self.cursor)
            .map(|(_, id)| id)
            .collect::<std::collections::HashSet<_>>()
            .len()
    }

    pub fn record_reopen(&mut self, index: usize) {
        self.record_event(index, UpdateEvent::Reopened);
    }

    pub fn event_at(&self, position: usize, index: usize) -> UpdateEvent {
        self.update_events
            .get(&position)
            .copied()
            .unwrap_or_else(|| {
                let repeated = self
                    .updates_after(self.update_base)
                    .take_while(|(prior, _)| *prior < position)
                    .any(|(_, other)| index == other);
                if repeated {
                    UpdateEvent::Reopened
                } else {
                    UpdateEvent::New
                }
            })
    }

    fn record_event(&mut self, index: usize, event: UpdateEvent) {
        self.update_log
            .get_or_insert_with(|| self.findings.keys().copied().collect())
            .push(index);
        self.update_events.insert(self.update_count(), event);
    }

    fn cap_history(&mut self) {
        if self.findings.len() > MAX_FINDINGS {
            self.next_finding = self.next_finding.max(
                self.findings
                    .last_key_value()
                    .map_or(0, |(last, _)| last + 1),
            );
        }
        while self.findings.len() > MAX_FINDINGS {
            let expired = self
                .findings
                .iter()
                .min_by_key(|(_, record)| match record.status() {
                    Status::Dismissed | Status::Resolved => 0,
                    Status::Acked => 1,
                    _ => 2,
                })
                .map(|(index, _)| *index)
                .unwrap();
            self.update_log
                .get_or_insert_with(|| self.findings.keys().copied().collect());
            self.findings.remove(&expired);
        }
        if let Some(log) = &mut self.update_log {
            let excess = log.len().saturating_sub(MAX_UPDATES);
            log.drain(..excess);
            self.update_base += excess;
            self.update_events
                .retain(|position, _| *position > self.update_base);
        }
    }

    /// The version of the server that runs the follower, or 0 for an older one.
    pub fn server_version(&self) -> u64 {
        if self.version_at == self.activated_at {
            self.version
        } else {
            0
        }
    }

    pub fn pending_rechecks(&self) -> Vec<PendingRecheck> {
        self.findings
            .iter()
            .filter(|_| self.settings.rechecks)
            .filter(|(_, record)| record.status() == Status::Resolved)
            .filter_map(|(&index, record)| {
                Some(PendingRecheck {
                    id: self.finding_id(index).to_string(),
                    title: record.finding.title.clone(),
                    token: record.pending_recheck?,
                })
            })
            .collect()
    }

    /// Returns how many closed points were raised again and dropped. `read_at`
    /// is when the review read the session.
    pub fn apply_review(
        &mut self,
        requested: &[PendingRecheck],
        reply: ReviewReply,
        review: &Attribution,
        range: Range,
        read_at: u64,
    ) -> usize {
        for result in reply.rechecks {
            let Some(request) = requested.iter().find(|request| request.id == result.id) else {
                continue;
            };
            let Ok(id) = result.id.parse::<Id>() else {
                continue;
            };
            let Some(record) = self.findings.get_mut(&id.index) else {
                continue;
            };
            // A resolution created while the review ran belongs to a later review.
            if record.pending_recheck != Some(request.token) {
                continue;
            }
            if matches!(result.verdict, Verdict::Pending) {
                continue;
            }
            record.finish_recheck(&result, review);
            if matches!(result.verdict, Verdict::StillOpen) {
                record.recheck_still_open(self.settings.max_reopens, review.completed_at);
                let detail = result
                    .detail
                    .as_deref()
                    .map(|detail| bounded_redaction(detail, 1600));
                let mut note = format!("Recheck {} reported this item still open.", review.id);
                if let Some(detail) = detail.filter(|detail| !detail.trim().is_empty()) {
                    note.push(' ');
                    note.push_str(&detail);
                }
                record.take_over(review, range);
                record.add_note(note, None, review.completed_at);
                let event = if record.status() == Status::Disputed {
                    UpdateEvent::Disputed
                } else {
                    UpdateEvent::Reopened
                };
                self.record_event(id.index, event);
            } else {
                self.record_event(id.index, UpdateEvent::RecheckConfirmed);
            }
        }
        self.add(reply.findings, review, range, read_at)
    }

    fn add(
        &mut self,
        findings: Vec<Finding>,
        review: &Attribution,
        range: Range,
        read_at: u64,
    ) -> usize {
        let mut repeats = 0;
        for finding in findings {
            let known = self
                .findings
                .iter()
                .filter(|(_, record)| finding.same_fingerprint(&record.finding))
                .max_by_key(|(_, record)| record.is_open())
                .map(|(index, _)| *index);
            if let Some(index) = known {
                let limit = self.settings.max_reopens;
                let rechecks = self.settings.rechecks;
                let record = self.findings.get_mut(&index).expect("known item");
                if record.is_open() {
                    continue;
                }
                // The review may not have seen a fix that came after it started.
                if !rechecks && record.can_reopen(limit, read_at) {
                    let detail = bounded_redaction(&finding.detail, 1600);
                    record.reopen_by_itself(review.completed_at);
                    record.take_over(review, range);
                    record.add_note(
                        format!("Review {} reported this again. {detail}", review.id),
                        None,
                        review.completed_at,
                    );
                    self.record_reopen(index);
                } else {
                    repeats += 1;
                }
                continue;
            }
            let index = self.next_finding.max(
                self.findings
                    .last_key_value()
                    .map_or(0, |(last, _)| last + 1),
            );
            self.next_finding = index + 1;
            if let Some(log) = &mut self.update_log {
                log.push(index);
            }
            self.findings
                .insert(index, Record::new(finding, review, range));
        }
        repeats
    }
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    changed: Arc<Notify>,
    list_changed: Arc<Notify>,
    /// Set when followers are stored in the journal instead of files.
    journal: Option<Arc<OnceLock<Journal>>>,
    /// A hook does not create or migrate the journal.
    hook: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct ReviewerRecord {
    followers: BTreeMap<Uuid, u64>,
    seen_at: u64,
}

const REVIEWER_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredReviewer {
    Current(ReviewerRecord),
    Legacy(u64),
}

pub struct ServerRegistration {
    path: PathBuf,
}

impl Drop for ServerRegistration {
    fn drop(&mut self) {
        for path in [&self.path, &self.path.with_extension("limit")] {
            if let Err(error) = remove_file(path) {
                eprintln!("seguimi: could not remove server registration: {error}");
            }
        }
    }
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        let journal = cfg!(debug_assertions)
            && std::env::var_os("SEGUIMI_TEST_STORE").is_some_and(|store| store == "journal");
        Self::with_journal(root, journal)
    }

    fn with_journal(root: PathBuf, journal: bool) -> Self {
        Self {
            root,
            changed: Arc::new(Notify::new()),
            list_changed: Arc::new(Notify::new()),
            journal: journal.then(Default::default),
            hook: false,
        }
    }

    pub fn for_hook(root: PathBuf) -> Self {
        Self {
            hook: true,
            ..Self::new(root)
        }
    }

    pub fn log(&self) -> Log {
        Log::new(&self.root)
    }

    pub fn rotate_log(&self) {
        let rotated = lock_for(&self.root.join("review-log.lock"), Duration::from_secs(3))
            .and_then(|_lock| Ok(self.log().rotate()?));
        if let Err(error) = rotated {
            eprintln!("seguimi: could not start a new review log: {error}");
        }
    }

    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    pub async fn list_changed(&self) {
        self.list_changed.notified().await;
    }

    pub fn enter_server(&self, depth: u64, max_depth: u64) -> Result<Option<ServerRegistration>> {
        let Some(identity) = process::identity() else {
            return Ok(None);
        };
        let dir = self.root.join("servers");
        fs::create_dir_all(&dir)?;
        let _lock = lock_for(&dir.join("registry.lock"), Duration::from_secs(3))?;
        for entry in dir_entries(&dir)? {
            let path = entry.path();
            let registration = if path.extension().is_some_and(|ext| ext == "limit") {
                path.with_extension("json")
            } else {
                path.clone()
            };
            if let Some(identity) = registration
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(registration_host)
                && !process::live(identity)
                && !entry.file_type()?.is_dir()
            {
                remove_file(&path)?;
            }
        }
        let registration = ServerRegistration {
            path: dir.join(format!("{}.json", Self::host_prefix(identity))),
        };
        // The installed reader decodes the primary file directly as a u64.
        write(&registration.path.with_extension("limit"), &max_depth)?;
        write(&registration.path, &depth)?;
        Ok(Some(registration))
    }

    fn reviewer_path(&self, key: &SessionKey) -> Option<PathBuf> {
        SessionKey::valid_id(&key.id).then(|| {
            self.root
                .join("reviewer-sessions")
                .join(key.provider.name())
                .join(format!("{}.json", key.id))
        })
    }

    pub fn reviewer_depth(&self, key: &SessionKey) -> Result<Option<u64>> {
        let Some(path) = self.reviewer_path(key) else {
            return Ok(None);
        };
        Ok(match read(&path)? {
            Some(StoredReviewer::Current(record))
                if record.seen_at >= now_ms().saturating_sub(REVIEWER_RETENTION_MS) =>
            {
                record
                    .followers
                    .into_iter()
                    .filter_map(|(id, depth)| self.may_exist(id).then_some(depth))
                    .max()
            }
            Some(StoredReviewer::Legacy(depth)) => Some(depth),
            _ => None,
        })
    }

    pub fn record_reviewer(&self, follower: Uuid, key: &SessionKey, depth: u64) -> Result<()> {
        let Some(path) = self.reviewer_path(key) else {
            // This ID is also ineligible as a target or host registration.
            return Ok(());
        };
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let _lock = lock_briefly(&dir.join("registry.lock"))?;
        if !self.exists(follower)? {
            return Ok(());
        }
        let mut record = match read(&path)? {
            Some(StoredReviewer::Current(record)) => record,
            Some(StoredReviewer::Legacy(known)) => ReviewerRecord {
                followers: BTreeMap::from([(follower, known)]),
                ..ReviewerRecord::default()
            },
            None => ReviewerRecord::default(),
        };
        let last_depth = record.followers.entry(follower).or_default();
        if *last_depth >= depth && now_ms().saturating_sub(record.seen_at) < 60 * 60 * 1000 {
            return Ok(());
        }
        if self.is_registered(key)? {
            return Ok(());
        }
        *last_depth = (*last_depth).max(depth);
        record.seen_at = now_ms();
        write(&path, &record)
    }

    pub fn record_reviewer_logged(&self, follower: Uuid, key: &SessionKey, depth: u64) -> bool {
        if let Err(error) = self.record_reviewer(follower, key, depth) {
            eprintln!(
                "seguimi: could not record reviewer for follower {follower}: {}",
                bounded_redaction(&error.to_string(), 256)
            );
            return false;
        }
        true
    }

    fn is_registered(&self, key: &SessionKey) -> Result<bool> {
        for entry in dir_entries(&self.hosts())? {
            if let Some(identity) = entry.file_name().to_str().and_then(registration_host)
                && process::live(identity)
                && read_logged::<Registration>(&entry.path()).is_some_and(|registration| {
                    registration.target.key == *key && !registration.target.has_reviewer_prompt()
                })
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn ordinary_session(&self, key: &SessionKey) -> Result<()> {
        if let Some(path) = self.reviewer_path(key)
            && path.parent().unwrap().is_dir()
        {
            let _lock = lock_briefly(&path.parent().unwrap().join("registry.lock"))?;
            remove_file(&path)?;
        }
        Ok(())
    }

    pub fn prune_reviewers(&self) -> Result<()> {
        let cutoff = now_ms().saturating_sub(REVIEWER_RETENTION_MS);
        for provider in [Provider::Claude, Provider::Codex] {
            let dir = self.root.join("reviewer-sessions").join(provider.name());
            if !dir.is_dir() {
                continue;
            }
            let _lock = lock_briefly(&dir.join("registry.lock"))?;
            for entry in dir_entries(&dir)? {
                let path = entry.path();
                if !path
                    .extension()
                    .is_some_and(|extension| extension == "json")
                {
                    continue;
                }
                match read_logged::<StoredReviewer>(&path) {
                    Some(StoredReviewer::Current(mut record)) if record.seen_at >= cutoff => {
                        let previous = record.followers.len();
                        record.followers.retain(|id, _| self.may_exist(*id));
                        if record.followers.is_empty() {
                            remove_file(&path)?;
                        } else if record.followers.len() < previous {
                            write(&path, &record)?;
                        }
                    }
                    Some(_) => remove_file(&path)?,
                    None => {}
                }
            }
        }
        Ok(())
    }

    fn hosts(&self) -> PathBuf {
        self.root.join("hosts")
    }

    fn host_prefix(identity: Identity) -> String {
        format!("{}-{}", identity.pid, identity.start)
    }

    fn host_path(&self, identity: Identity, key: &SessionKey) -> PathBuf {
        self.hosts().join(format!(
            "{}-{}-{}.json",
            Self::host_prefix(identity),
            key.provider,
            key.id
        ))
    }

    pub fn register(&self, identity: Identity, target: Target) -> Result<()> {
        let ordinary = !target.has_reviewer_prompt();
        if !ordinary && self.reviewer_depth(&target.key)?.is_some() {
            return Ok(());
        }
        let hosts = self.hosts();
        fs::create_dir_all(&hosts)?;
        let guard = lock_briefly(&hosts.join("registry.lock"))?;
        let mut live = BTreeMap::new();
        for file in fs::read_dir(&hosts)? {
            let file = file?;
            let name = file.file_name();
            let Some(identity) = name.to_str().and_then(registration_host) else {
                continue;
            };
            let known = *live
                .entry((identity.pid, identity.start))
                .or_insert_with(|| process::live(identity));
            if !known && !file.file_type()?.is_dir() {
                remove_file(&file.path())?;
            }
        }
        let path = self.host_path(identity, &target.key);
        let started_at = read_logged::<Registration>(&path)
            .map_or_else(now_ms, |registration| registration.started_at);
        let key = target.key.clone();
        write(&path, &Registration { target, started_at })?;
        // A Claude Code process has one session at a time, so others missed
        // their SessionEnd. A Codex process can have several.
        if ordinary && key.provider == Provider::Claude {
            for other in self.registered(identity)? {
                if other.target.key.provider == key.provider && other.target.key != key {
                    self.remove_registration(identity, &other.target.key)?;
                }
            }
        }
        drop(guard);
        if ordinary {
            self.ordinary_session(&key)?;
        }
        Ok(())
    }

    pub fn has_registration(&self, identity: Identity, key: &SessionKey) -> bool {
        self.host_path(identity, key).exists()
    }

    pub fn registered(&self, identity: Identity) -> Result<Vec<Registration>> {
        let prefix = Self::host_prefix(identity);
        let legacy = format!("{prefix}.json");
        let prefix = format!("{prefix}-");
        let mut registrations: Vec<Registration> = Vec::new();
        let mut old: Option<Registration> = None;
        for entry in dir_entries(&self.hosts())? {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == legacy {
                old = read_logged(&entry.path());
            } else if name.starts_with(&prefix)
                && name.ends_with(".json")
                && let Some(registration) = read_logged(&entry.path())
            {
                registrations.push(registration);
            }
        }
        if let Some(old) = old
            && !registrations
                .iter()
                .any(|item| item.target.key == old.target.key)
        {
            registrations.push(old);
        }
        registrations.sort_by(|a, b| a.target.key.id.cmp(&b.target.key.id));
        Ok(registrations)
    }

    pub fn registered_cwd(&self, key: &SessionKey) -> Result<Option<PathBuf>> {
        Ok(dir_entries(&self.hosts())?
            .into_iter()
            .filter_map(|entry| {
                let host = registration_host(entry.file_name().to_str()?)?;
                if !process::live(host) {
                    return None;
                }
                let registration = read_logged::<Registration>(&entry.path())?;
                let cwd = registration.target.cwd?;
                (registration.target.key == *key && cwd.is_absolute())
                    .then_some((registration.started_at, cwd))
            })
            .max()
            .map(|(_, cwd)| cwd))
    }

    pub fn unregister(&self, identity: Identity, key: &SessionKey) -> Result<()> {
        let hosts = self.hosts();
        if !hosts.is_dir() {
            return Ok(());
        }
        let _lock = lock_briefly(&hosts.join("registry.lock"))?;
        self.remove_registration(identity, key)
    }

    /// The caller holds the registry lock.
    fn remove_registration(&self, identity: Identity, key: &SessionKey) -> Result<()> {
        remove_file(&self.host_path(identity, key))?;
        let legacy = self
            .hosts()
            .join(format!("{}.json", Self::host_prefix(identity)));
        if read_logged::<Registration>(&legacy).is_some_and(|record| record.target.key == *key) {
            remove_file(&legacy)?;
        }
        Ok(())
    }

    fn followers(&self) -> PathBuf {
        self.root.join("followers")
    }

    fn path(&self, id: Uuid) -> PathBuf {
        self.followers().join(format!("{id}.json"))
    }

    fn lease_path(&self, id: Uuid) -> PathBuf {
        self.followers().join("leases").join(format!("{id}.lock"))
    }

    fn exists(&self, id: Uuid) -> Result<bool> {
        // An import adds the row before it moves the file.
        let file = self.path(id).try_exists()?;
        match self.journal()? {
            Some(journal) if !file => journal.exists(id),
            _ => Ok(file),
        }
    }

    /// A reviewer session stays one while the journal cannot be read.
    fn may_exist(&self, id: Uuid) -> bool {
        self.exists(id).unwrap_or(self.journal.is_some())
    }

    pub async fn try_lease(&self, id: Uuid) -> Result<Option<Lease>> {
        let lease = if let Some(journal) = self.journal()? {
            self.lease_journaled(journal, id)?
        } else {
            let _lock = lock(&self.lock_path(id), true)?;
            if !self.path(id).try_exists()? {
                return Ok(None);
            }
            self.open_lease(id)?
        };
        if lease.is_some() {
            self.finish_review_process(id).await?;
        }
        Ok(lease)
    }

    fn review_path(&self, id: Uuid) -> PathBuf {
        self.lease_path(id).with_extension("review.json")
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

    pub fn is_leased(&self, id: Uuid) -> io::Result<bool> {
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.lease_path(id))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    fn open_lease(&self, id: Uuid) -> Result<Option<Lease>> {
        let path = self.lease_path(id);
        fs::create_dir_all(path.parent().unwrap())?;
        Ok(lock(&path, false)?)
    }

    pub fn lock_auto_follow(&self) -> Result<File> {
        fs::create_dir_all(self.followers())?;
        lock_briefly(&self.followers().join("auto-follow.lock"))
    }

    fn session_dir(&self, key: &SessionKey) -> PathBuf {
        self.followers()
            .join("by-session")
            .join(key.provider.name())
            .join(&key.id)
    }

    fn add_to_index(&self, definition: &Definition) -> Result<()> {
        if !SessionKey::valid_id(&definition.target.key.id) {
            return Err("invalid target session ID".into());
        }
        let dir = self.session_dir(&definition.target.key);
        fs::create_dir_all(&dir)?;
        File::create(dir.join(format!("{}.json", definition.id)))?;
        Ok(())
    }

    pub fn index_saved_followers(&self) -> Result<()> {
        if let Some(journal) = self.journal()? {
            self.import_followers(journal)?;
            self.prune_reviewers_logged();
            return Ok(());
        }
        for id in self.ids()? {
            let Some(_lock) = lock(&self.lock_path(id), false)? else {
                continue;
            };
            if let Some(mut definition) = self.get_readable(id)
                && SessionKey::valid_id(&definition.target.key.id)
            {
                let capped = definition.findings.len() > MAX_FINDINGS
                    || definition
                        .update_log
                        .as_ref()
                        .is_some_and(|log| log.len() > MAX_UPDATES);
                if capped {
                    definition.cap_history();
                }
                let migrated = self.index_reviewer(&definition);
                if migrated || capped {
                    definition.reviewer_indexed |= migrated;
                    write(&self.path(id), &definition)?;
                }
                self.add_to_index(&definition)?;
            }
        }
        self.prune_reviewers_logged();
        Ok(())
    }

    /// Records the saved reviewer of a follower from before reviewer records.
    fn index_reviewer(&self, definition: &Definition) -> bool {
        !definition.reviewer_indexed
            && definition
                .saved_session
                .as_ref()
                .map(SavedReviewer::session_key)
                .is_none_or(|key| {
                    let depth = definition.depth.saturating_add(1);
                    self.record_reviewer_logged(definition.id, &key, depth)
                })
    }

    fn prune_reviewers_logged(&self) {
        if let Err(error) = self.prune_reviewers() {
            eprintln!(
                "seguimi: could not prune reviewer records: {}",
                bounded_redaction(&error.to_string(), 256)
            );
        }
    }

    pub fn create(&self, definition: &Definition) -> Result<Lease> {
        if let Some(journal) = self.journal()? {
            return self.create_journaled(journal, definition);
        }
        fs::create_dir_all(self.followers())?;
        let _lock = lock(&self.lock_path(definition.id), true)?;
        let lease = self
            .open_lease(definition.id)?
            .ok_or("new follower lease is already held")?;
        let published = self
            .add_to_index(definition)
            .and_then(|()| write(&self.path(definition.id), definition));
        if let Err(error) = published {
            let _ = self.remove_from_index(definition.id, &definition.target.key);
            let _ = remove_file(&self.lease_path(definition.id));
            return Err(error);
        }
        Ok(lease)
    }

    pub fn get(&self, id: Uuid) -> Result<Option<Definition>> {
        let file = read(&self.path(id))?;
        match self.journal()? {
            Some(journal) if file.is_none() => {
                journal.get(id)?.map(Definition::from_rows).transpose()
            }
            _ => Ok(file),
        }
    }

    pub fn get_readable(&self, id: Uuid) -> Option<Definition> {
        self.get(id).unwrap_or_else(|error| {
            log_unreadable(&self.saved_at(id), &error);
            None
        })
    }

    /// Where a message says that a follower is stored.
    fn saved_at(&self, id: Uuid) -> PathBuf {
        match &self.journal {
            Some(_) => self.journal_path().join(id.to_string()),
            None => self.path(id),
        }
    }

    pub fn last_active(&self, definition: &Definition) -> u64 {
        definition
            .activated_at
            .into_iter()
            .chain(
                definition
                    .last_review
                    .iter()
                    .map(|review| review.completed_at.unwrap_or(review.start.started_at)),
            )
            .max()
            .or_else(|| {
                if let Some(journal) = self.journal().ok()?
                    && let Some(at) = journal.updated_at(definition.id).ok()?
                {
                    return Some(at);
                }
                modified_ms(&self.path(definition.id))
            })
            .unwrap_or_default()
    }

    pub fn ids(&self) -> Result<Vec<Uuid>> {
        let mut ids = ids(&self.followers())?;
        if let Some(journal) = self.journal()? {
            ids.extend(journal.ids()?);
            ids.sort_unstable();
            ids.dedup();
        }
        Ok(ids)
    }

    pub fn session_followers(&self, key: &SessionKey) -> Result<Vec<Uuid>> {
        match self.journal()? {
            Some(journal) => {
                let mut ids = journal.session_followers(key.provider.name(), &key.id)?;
                ids.retain(|id| !self.path(*id).exists());
                Ok(ids)
            }
            None => ids(&self.session_dir(key)),
        }
    }

    fn lock_path(&self, id: Uuid) -> PathBuf {
        // Fixed stripes avoid unlinking an inode while another process is locking it.
        self.followers()
            .join(format!("stripe-{}.lock", id.as_bytes()[0] % 64))
    }

    fn review_lock_path(&self, id: Uuid) -> PathBuf {
        // Keep the review stripes independent of hook delivery and never unlink them.
        self.followers()
            .join("leases")
            .join(format!("review-stripe-{}.lock", id.as_bytes()[0] % 64))
    }

    pub fn update<T>(
        &self,
        id: Uuid,
        blocking: bool,
        change: impl FnOnce(&mut Definition) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        if let Some(journal) = self.journal()? {
            return self.update_journaled(journal, id, blocking, change);
        }
        let path = self.path(id);
        let Some(_lock) = lock(&self.lock_path(id), blocking)? else {
            return Ok(None);
        };
        let mut definition = match read::<Definition>(&path) {
            Ok(Some(definition)) => definition,
            Ok(None) => return Ok(None),
            Err(error) if !blocking => {
                log_unreadable(&path, &error);
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let previous_target = definition.target.key.clone();
        let previous_next_finding = definition.next_finding;
        let result = change(&mut definition)?;
        if result.is_some() {
            definition.cap_history();
            let retargeted = previous_target != definition.target.key;
            if retargeted {
                self.add_to_index(&definition)?;
            }
            if let Err(error) = write(&path, &definition) {
                if retargeted {
                    let _ = self.remove_from_index(id, &definition.target.key);
                }
                return Err(error);
            }
            if retargeted && SessionKey::valid_id(&previous_target.id) {
                // An obsolete entry is harmless because delivery rechecks the target.
                let _ = self.remove_from_index(id, &previous_target);
            }
            self.changed.notify_one();
            if definition.next_finding > previous_next_finding {
                self.list_changed.notify_one();
            }
        }
        Ok(result)
    }

    /// Like `update`, but tries a busy store again until it is free or the
    /// follower is stopped, which returns `None`. Other work of the server goes
    /// on in between, and `waiting` is set.
    pub async fn update_when_free<T>(
        &self,
        id: Uuid,
        mut stopped: watch::Receiver<bool>,
        waiting: &AtomicBool,
        change: impl FnOnce(&mut Definition) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        // An attempt can block the server for 100 ms.
        const PAUSE: Duration = Duration::from_secs(1);
        let mut change = Some(change);
        let result = loop {
            let result = self.update(id, true, |definition| {
                change.take().expect("runs once")(definition)
            });
            match result {
                Err(error) if is_busy(&error) && change.is_some() => {
                    waiting.store(true, Ordering::Relaxed);
                    let stop = stopped.wait_for(|stopped| *stopped);
                    if tokio::time::timeout(PAUSE, stop).await.is_ok() {
                        break Ok(None);
                    }
                }
                result => break result,
            }
        };
        waiting.store(false, Ordering::Relaxed);
        result
    }

    fn remove_from_index(&self, id: Uuid, key: &SessionKey) -> io::Result<()> {
        let dir = self.session_dir(key);
        remove_file(&dir.join(format!("{id}.json")))
    }

    pub fn remove(&self, id: Uuid) -> Result<()> {
        if let Some(journal) = self.journal()? {
            return self.remove_journaled(journal, id);
        }
        let _lock = lock(&self.lock_path(id), true)?;
        let definition = self.get(id)?.ok_or("unknown follower ID")?;
        fs::remove_file(self.path(id))?;
        // Follower IDs are never reused. Contenders must recheck the definition
        // after acquiring the lease, so the retired lock inode can be unlinked.
        let _ = remove_file(&self.lease_path(id));
        if SessionKey::valid_id(&definition.target.key.id) {
            let _ = self.remove_from_index(id, &definition.target.key);
        }
        self.prune_reviewers_logged();
        Ok(())
    }
}

pub(crate) fn registration_host(name: &str) -> Option<Identity> {
    let mut parts = name.strip_suffix(".json")?.split('-');
    Some(Identity {
        pid: parts.next()?.parse().ok()?,
        start: parts.next()?.parse().ok()?,
    })
}

fn dir_entries(path: &Path) -> io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(path) {
        Ok(entries) => entries.collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn ids(path: &Path) -> Result<Vec<Uuid>> {
    let mut ids: Vec<_> = dir_entries(path)?
        .into_iter()
        .filter_map(|entry| {
            Uuid::parse_str(entry.file_name().to_str()?.strip_suffix(".json")?).ok()
        })
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

pub(crate) fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn is_busy(error: &crate::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::WouldBlock)
}

fn log_unreadable(path: &Path, error: &crate::Error) {
    eprintln!(
        "seguimi: skipping unreadable state {} ({})",
        path.display(),
        bounded_redaction(&error.to_string(), 256)
    );
}

fn read_logged<T: DeserializeOwned>(path: &Path) -> Option<T> {
    match read(path) {
        Ok(value) => value,
        Err(error) => {
            log_unreadable(path, &error);
            None
        }
    }
}

fn lock_briefly(path: &Path) -> Result<File> {
    lock_for(path, Duration::from_millis(75))
}

fn lock_for(path: &Path, timeout: Duration) -> Result<File> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(file) = lock(path, false)? {
            return Ok(file);
        }
        if Instant::now() >= deadline {
            return Err("registry stayed busy".into());
        }
        std::thread::sleep(Duration::from_millis(5));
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

fn lock(path: &Path, blocking: bool) -> io::Result<Option<File>> {
    // Keep the sidecar inode stable across replacement and deletion.
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if !blocking => return Ok(None),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(crate::journal::busy());
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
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

fn modified_ms(path: &Path) -> Option<u64> {
    let modified = path.metadata().ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

mod import;
mod journaled;
pub use journaled::Batch;
#[cfg(test)]
mod store_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviews_with_findings_wait_for_the_user_longest() {
        let mut definition = definition();
        definition.settings.tell_user = TellUser::Verbose;
        for number in 0..30 {
            let review = serde_json::json!({
                "trigger":"interval", "tool_calls":number, "directory":"/", "started_at":1,
                "duration_ms":1, "outcome":"nothing", "findings":if number == 0 { vec![0] } else { vec![] }
            });
            definition.tell_later(serde_json::from_value(review).unwrap());
        }
        let waiting: Vec<_> = definition.untold.iter().map(|old| old.tool_calls).collect();
        assert_eq!(waiting, [0, 21, 22, 23, 24, 25, 26, 27, 28, 29]);
    }

    fn definition() -> Definition {
        Definition {
            version: VERSION,
            version_at: None,
            id: Uuid::new_v4(),
            owner: None,
            depth: 0,
            target: Target {
                key: SessionKey {
                    provider: Provider::Claude,
                    id: "a".into(),
                },
                transcript_path: "a.jsonl".into(),
                cwd: None,
            },
            settings: Settings::default(),
            reviewer: crate::config::Config::default()
                .reviewer(
                    &Settings {
                        reviewer: crate::config::Reviewer::Codex,
                        ..Settings::default()
                    },
                    Provider::Claude,
                )
                .unwrap()
                .0,
            reviewer_timeout: None,
            saved_session: None,
            review_generation: 0,
            reviewer_indexed: true,
            reviewer_reviews: 0,
            raised: None,
            activated_at: None,
            transcript: None,
            commit_mark: None,
            started_in: None,
            attempted_rechecks: Default::default(),
            paused: false,
            last_review: None,
            untold: Vec::new(),
            error: None,
            restore_error: None,
            health: Default::default(),
            cursor: 0,
            findings: BTreeMap::new(),
            next_finding: 0,
            update_base: 0,
            update_log: None,
            update_events: Default::default(),
            unknown: Default::default(),
        }
    }

    #[tokio::test]
    async fn recovering_a_lease_invalidates_a_pending_reviewer_launch() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_owned());
        let definition = definition();
        let id = definition.id;
        let lease = store.create(&definition).unwrap();
        let old_ticket = store.prepare_review_process(id).unwrap();
        drop(lease);

        let _lease = store.try_lease(id).await.unwrap().unwrap();
        let ticket = store.prepare_review_process(id).unwrap();
        let error = store
            .register_review_process(id, old_ticket, std::process::id())
            .unwrap_err();
        assert_eq!(error.to_string(), "Reviewer launch is no longer pending.");
        let record = read::<ReviewProcess>(&store.review_path(id))
            .unwrap()
            .unwrap();
        assert_eq!(record.ticket, ticket);
        assert!(record.leader.is_none());
    }

    fn finding(title: &str) -> Finding {
        Finding {
            kind: "finding".into(),
            unrated: false,
            severity: crate::findings::Severity::High,
            title: title.into(),
            detail: String::new(),
            evidence: crate::findings::Evidence::Text(String::new()),
            fingerprint: "same".into(),
            original_fingerprint: None,
        }
    }

    fn attribution() -> Attribution {
        Attribution {
            id: Uuid::new_v4(),
            completed_at: 1000,
            reviewer_provider: None,
            reviewer_selection: None,
            provenance: None,
            reviewer_start: None,
            resume_error: None,
            transcript_note: None,
            warnings: Vec::new(),
        }
    }

    const RANGE: Range = Range {
        start_byte: 0,
        end_byte: 10,
    };

    #[test]
    fn zero_reopen_limit_keeps_reopening_and_manual_reopen_reenables_rechecks() {
        let mut record = Record::new(finding("repeat"), &attribution(), RANGE);
        for at in 1..5 {
            record.set_status(Status::Resolved, at);
            record.recheck_still_open(0, at);
            assert_eq!(record.status(), Status::New);
        }
        assert_eq!(record.reopens, 4);
        record.set_status(Status::Resolved, 5);
        record.recheck_still_open(2, 5);
        assert_eq!(record.status(), Status::Disputed);
        record.set_status(Status::Acked, 6);
        record.set_status(Status::Resolved, 7);
        assert!(record.pending_recheck.is_none());
        record.reopen(8);
        assert_eq!(record.reopens, 0);
        record.set_status(Status::Resolved, 9);
        assert!(record.pending_recheck.is_some());
    }

    #[test]
    fn a_reviewer_can_repeat_the_fingerprint_it_was_shown() {
        let mut definition = definition();
        let review = attribution();
        for (number, original) in ["a \u{2014} b", &"long ".repeat(50)].iter().enumerate() {
            let mut first = finding("first");
            first.original_fingerprint = Some((*original).to_owned());
            first.fingerprint = format!("clean-{number}");
            let mut again = finding("again");
            again.original_fingerprint = Some(first.shown_fingerprint());
            assert_ne!(again.original_fingerprint, first.original_fingerprint);
            definition.add(vec![first, again], &review, RANGE, 1000);
            assert_eq!(definition.findings.len(), number + 1);
        }
    }

    #[test]
    fn only_the_reason_of_a_dismissal_is_given() {
        let mut definition = definition();
        definition.add(vec![finding("original")], &attribution(), RANGE, 1000);
        let record = definition.findings.get_mut(&0).unwrap();
        record.add_note("It was wrong".into(), Some("dismiss"), 1);
        assert_eq!(record.dismissal_reason(), Some("It was wrong"));
        record.add_note("Added a lock".into(), Some("resolve"), 2);
        assert_eq!(record.dismissal_reason(), None);
    }

    #[test]
    fn dedupes_current_and_previous_findings_by_fingerprint() {
        let mut definition = definition();
        let review = attribution();
        definition.add(
            vec![finding("original"), finding("duplicate")],
            &review,
            RANGE,
            1000,
        );
        definition.add(vec![finding("duplicate again")], &review, RANGE, 1000);
        assert_eq!(definition.findings.len(), 1);
        assert_eq!(definition.findings[&0].finding.title, "original");
    }

    #[test]
    fn a_resolved_point_reopens_up_to_the_limit_and_later_repeats_are_dropped() {
        let mut definition = definition();
        let review = attribution();
        let close = |definition: &mut Definition, status, at| {
            definition
                .findings
                .get_mut(&0)
                .unwrap()
                .set_status(status, at)
        };
        let report = |definition: &mut Definition, read_at| {
            let repeats = definition.add(vec![finding("again")], &review, RANGE, read_at);
            (repeats, definition.findings[&0].status())
        };
        assert_eq!(report(&mut definition, 0), (0, Status::New));
        // The review started before the fix.
        close(&mut definition, Status::Resolved, 5);
        assert_eq!(report(&mut definition, 4), (1, Status::Resolved));
        assert_eq!(report(&mut definition, 5), (0, Status::New));
        close(&mut definition, Status::Resolved, 6);
        assert_eq!(report(&mut definition, 9), (0, Status::New));
        close(&mut definition, Status::Resolved, 7);
        assert_eq!(report(&mut definition, 9), (1, Status::Resolved));
        definition.settings.max_reopens = 0;
        // Resolved in another session before the follower moved to this one. A
        // later comment does not count as a fix.
        let record = definition.findings.get_mut(&0).unwrap();
        record.preserve_origin(&SessionKey {
            provider: Provider::Claude,
            id: "earlier".into(),
        });
        record.add_note("later".into(), None, 12);
        assert_eq!(report(&mut definition, 9), (0, Status::New));
        assert!(definition.findings[&0].is_from_current_target(&definition.target.key));
        close(&mut definition, Status::Dismissed, 8);
        assert_eq!(report(&mut definition, 9), (1, Status::Dismissed));
        assert_eq!(definition.findings.len(), 1);
        assert_eq!(definition.update_count(), 4);
    }

    #[test]
    fn stale_recheck_does_not_overwrite_a_new_resolution() {
        use crate::findings::RecheckResult;
        let mut definition = definition();
        definition.settings.rechecks = true;
        let review = attribution();
        definition.add(vec![finding("original")], &review, RANGE, 1000);
        definition
            .findings
            .get_mut(&0)
            .unwrap()
            .set_status(Status::Resolved, 2000);
        let first_resolution = definition.pending_rechecks();
        definition
            .findings
            .get_mut(&0)
            .unwrap()
            .set_status(Status::New, 2100);
        definition
            .findings
            .get_mut(&0)
            .unwrap()
            .set_status(Status::Resolved, 2200);
        let current_resolution = definition.pending_rechecks();
        let id = definition.finding_id(0).to_string();
        let reply = |verdict| ReviewReply {
            findings: Vec::new(),
            coverage: None,
            dropped: 0,
            skipped: 0,
            warnings: Vec::new(),
            rechecks: vec![RecheckResult {
                id: id.clone(),
                verdict,
                detail: None,
            }],
        };

        definition.apply_review(
            &first_resolution,
            reply(Verdict::StillOpen),
            &review,
            RANGE,
            1000,
        );
        assert_eq!(definition.findings[&0].status(), Status::Resolved);
        assert_eq!(definition.pending_rechecks().len(), 1);
        assert_eq!(definition.update_count(), 1);
        definition.apply_review(
            &current_resolution,
            reply(Verdict::Confirmed),
            &review,
            RANGE,
            1000,
        );
        assert_eq!(definition.findings[&0].status(), Status::Resolved);
        assert!(definition.pending_rechecks().is_empty());
    }
    #[test]
    fn eviction_prefers_closed_findings_and_keeps_stable_ids_and_cursors() {
        let mut definition = definition();
        let review = attribution();
        let items = (0..=MAX_FINDINGS)
            .map(|index| {
                let mut item = finding("item");
                item.fingerprint = index.to_string();
                item
            })
            .collect();
        definition.add(items, &review, RANGE, 1000);
        definition
            .findings
            .get_mut(&1)
            .unwrap()
            .set_status(Status::Dismissed, 2000);
        definition
            .findings
            .get_mut(&2)
            .unwrap()
            .set_status(Status::Resolved, 2000);
        definition.cap_history();
        assert_eq!(definition.findings.len(), MAX_FINDINGS);
        assert!(definition.findings.contains_key(&0));
        assert!(!definition.findings.contains_key(&1));
        assert!(definition.findings.contains_key(&2));
        assert_eq!(definition.updates_after(1).next(), Some((3, 2)));
        let retained = definition.finding_id(MAX_FINDINGS);
        definition.add(vec![finding("new")], &review, RANGE, 1000);
        definition.cap_history();
        assert!(definition.findings.contains_key(&retained.index));
        assert_eq!(
            definition.updates_after(MAX_FINDINGS + 1).next(),
            Some((MAX_FINDINGS + 2, MAX_FINDINGS + 1))
        );
    }
}
