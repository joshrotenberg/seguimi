use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::session::Provider;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use crate::{
    Result,
    backoff::Rejections,
    config::{ReviewerPlan, ReviewerSelection, Settings, TRIGGERS},
    coverage::Coverage,
    delivery::Sent,
    health::Health,
    items::{Attribution, Id, Item, Range, Record, Status},
    journal::{self, Journal},
    limits::limits,
    log::{self, Log},
    process::{self, Identity},
    storage::{
        CommitMark, ReviewProcesses, ReviewerStart, RotationReason, SavedReviewer, Unknown,
        content_hash, lock, log_unreadable, naming, read, read_logged, registration_host,
        remove_file, write,
    },
    text::bounded_redaction,
};

pub use crate::storage::{SessionKey, is_busy, now_ms};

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
            .is_some_and(|prompt| crate::runtime::is_reviewer(&prompt))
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

impl Owner {
    /// The owner of a follower that another session or process cannot use.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Session(_) => "another session",
            Self::Process(_) => "a host process without a registered session",
        }
    }
}

pub fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// The version of the followers that this build writes.
pub const VERSION: u64 = 3;
/// Before this version, hooks could leave the items to the session.
const ALWAYS_PUSHES: u64 = 2;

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
    pub last_review: Option<Review>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_error: Option<String>,
    #[serde(default)]
    pub health: Health,
    /// When the reviews of the last hour started, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub review_starts: VecDeque<u64>,
    #[serde(default)]
    pub rejections: Rejections,
    /// What hooks put into the session.
    #[serde(default)]
    pub sent: Sent,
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
    /// Resolved items that were raised again at the reopen limit. Older
    /// builds keep it as a field that they do not know.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub raised_again: BTreeMap<usize, RaisedAgain>,
    /// The updates that say so. They stay when the item reopens or is raised again in
    /// another session.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub raised_updates: BTreeSet<usize>,
    /// What the current change adds to the follower's history.
    #[serde(skip)]
    pub added: journal::Added,
    #[serde(flatten)]
    pub unknown: Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpdateEvent {
    New,
    #[serde(alias = "disputed")]
    Reopened,
    /// From a build with rechecks. `updates` leaves it out.
    #[schemars(skip)]
    RecheckConfirmed,
    /// Still reported after it reopened as often as it can. It stays resolved, and
    /// the user decides. `update_events` never has it, because older builds cannot
    /// read it.
    RaisedAgain,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RaisedAgain {
    /// Its position in the updates.
    pub position: usize,
    /// Whether the session was told.
    #[serde(default)]
    pub told: bool,
}

/// Closed points that a review raised again and that were dropped.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Repeats {
    pub dropped: usize,
    /// Whether the review raised a point whose item is at the reopen limit. It was
    /// right to do so, and the user decides.
    pub at_limit: bool,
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
    /// Items beyond the limit of a review that were dropped.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: usize,
    /// The reviewer had more to report than the limit of a review allows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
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

/// How the warning about a shortened prompt starts.
pub const SHORTENED: &str = "Shortened in the prompt: ";

impl Review {
    pub fn input_shortened(&self) -> bool {
        self.warnings.iter().any(|it| it.starts_with(SHORTENED))
    }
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Raised {
    /// The reviewer's native conversation.
    pub conversation: String,
    /// Unix milliseconds.
    pub at: u64,
}

fn saved_reviewer<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<SavedReviewer>, D::Error> {
    // An obsolete session format can be discarded without losing the follower.
    let value = Option::<Value>::deserialize(input)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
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
    const FIRST_RECORD_LIMIT: usize = 64 * 1024;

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
            let first = crate::session::first_record(file, Self::FIRST_RECORD_LIMIT)?;
            Self::hash_first_record(&first[..], position)?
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
        let mut bytes = Vec::new();
        BufReader::new(source.take(position.min(Self::FIRST_RECORD_LIMIT as u64)))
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

const MAX_UPDATES: usize = 1000;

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
    /// The session used an item, or wants reviews at the normal pace.
    pub fn stop_backing_off(&mut self, now: u64) {
        self.rejections.clear();
        self.check_back_off(now);
    }

    /// Whether the session that it follows also owns it.
    pub fn is_own(&self) -> bool {
        matches!(&self.owner, Some(Owner::Session(owner)) if *owner == self.target.key)
    }

    /// When the last review that worked started, while rejected reviews slow it down.
    pub fn backs_off(&self) -> Option<u64> {
        let active = self.is_own() && self.rejections.is_active();
        self.review_starts.back().copied().filter(|_| active)
    }

    /// Records whether rejected reviews now slow it down.
    pub fn check_back_off(&mut self, now: u64) {
        let active = self.settings.automatic && self.rejections.is_active();
        if self.health.backed_off(active, now) {
            let name = if active {
                "backing_off"
            } else {
                "back_off_ended"
            };
            self.log(name, None);
        }
    }

    pub fn item_id(&self, index: usize) -> Id {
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

    pub fn log(&mut self, name: &'static str, text: Option<String>) {
        let at = now_ms();
        self.added.events.push(journal::Event { at, name, text });
    }

    /// Adds an attempted review to the history.
    pub fn record_review(&mut self, review: log::Review) {
        let event = log::Event::Review(review);
        let entry = log::Entry::new(Some(&self.target.key), Some(self.id), event);
        self.added.review = Some(json!(entry));
    }

    /// The retired `delivery` of a follower that an older server runs.
    fn old_delivery(&self) -> Option<&str> {
        let delivery = self.settings.unknown.get("delivery")?.as_str();
        delivery.filter(|_| self.server_version() < ALWAYS_PUSHES)
    }

    /// Whether an older server runs it, and the session paused it there.
    pub fn is_paused(&self) -> bool {
        self.unknown.get("paused") == Some(&true.into()) && self.server_version() < VERSION
    }

    pub fn is_quiet(&self) -> bool {
        self.old_delivery() == Some("quiet")
    }

    /// Whether hooks push its items, and do not leave them to the session.
    pub fn pushes(&self) -> bool {
        !matches!(self.old_delivery(), Some("quiet" | "offer"))
    }

    /// Takes the follower over from an older server. Hooks do not push the items that
    /// it left to the session, because there can be many. Returns a warning about
    /// settings that no longer exist.
    pub fn take_over(&mut self) -> Option<String> {
        if self.server_version() >= VERSION {
            return None;
        }
        if self.server_version() < ALWAYS_PUSHES {
            let held_back = !self.pushes();
            for record in self.findings.values_mut() {
                record.held_back = held_back && record.status() == Status::New;
            }
        }
        // The next review can raise these notices again.
        if self.is_quiet() {
            self.raised_again.retain(|_, raised| raised.told);
        }
        if self.is_quiet() || self.is_paused() {
            self.health.drop_notices();
        }
        if self.is_paused() {
            self.health.clear_failures(now_ms());
        }
        self.retired_settings()
    }

    fn retired_settings(&self) -> Option<String> {
        let mut retired = self.settings.retired();
        let timeout = self.unknown.get("reviewer_timeout");
        if timeout.is_some_and(|it| !it.is_null() && it["secs"] != 120) {
            retired.insert("timeout_seconds");
        }
        if retired.is_empty() {
            return None;
        }
        let replaced = retired.iter().any(|key| TRIGGERS.contains(key));
        let names: Vec<_> = retired.into_iter().collect();
        let mut warning = format!(
            "Follower {} was saved with retired settings: {}. They have no effect.",
            self.id,
            names.join(", ")
        );
        if replaced {
            let automatic = self.settings.automatic;
            warning.push_str(&format!(" automatic is {automatic} instead."));
        }
        Some(warning)
    }

    pub fn update_count(&self) -> usize {
        // Without a log, no item was removed. A hook has read only some of them.
        let last = self.findings.last_key_value();
        let next = || last.map_or(0, |(last, _)| last + 1);
        self.update_log
            .as_ref()
            .map_or_else(next, |log| self.update_base + log.len())
    }

    pub fn updates_after(&self, after: usize) -> impl Iterator<Item = (usize, usize)> {
        (after.max(self.update_base)..self.update_count()).filter_map(|offset| {
            let index = self.update_log.as_ref().map_or(Some(offset), |log| {
                log.get(offset - self.update_base).copied()
            })?;
            let event = self.update_events.get(&(offset + 1));
            (self.findings.contains_key(&index) && event != Some(&UpdateEvent::RecheckConfirmed))
                .then_some((offset + 1, index))
        })
    }

    /// Items with changes that `updates` has not read, without the closed ones.
    pub fn unread_count(&self) -> usize {
        self.updates_after(self.cursor)
            .map(|(_, index)| index)
            .filter(|index| self.asks_user(*index) || !self.findings[index].is_closed())
            .collect::<std::collections::HashSet<_>>()
            .len()
    }

    pub fn record_reopen(&mut self, index: usize) {
        self.record_event(index, UpdateEvent::Reopened);
    }

    pub fn event_at(&self, position: usize, index: usize) -> UpdateEvent {
        if self.raised_updates.contains(&position) {
            return UpdateEvent::RaisedAgain;
        }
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
        if matches!(event, UpdateEvent::Reopened) {
            self.raised_again.remove(&index);
        }
        let position = self.add_update(index);
        self.update_events.insert(position, event);
    }

    /// Returns its position.
    fn add_update(&mut self, index: usize) -> usize {
        self.update_log
            .get_or_insert_with(|| self.findings.keys().copied().collect())
            .push(index);
        self.update_count()
    }

    /// Whether the session has yet to hear that the item was raised again.
    pub fn asks_user(&self, index: usize) -> bool {
        let raised = self.raised_again.get(&index);
        raised.is_some_and(|raised| !raised.told)
            && self
                .findings
                .get(&index)
                .is_some_and(|record| record.status() == Status::Resolved)
    }

    /// Its number is not used again.
    fn remove_item(&mut self, index: usize) {
        self.next_finding = self.next_finding.max(
            self.findings
                .last_key_value()
                .map_or(0, |(last, _)| last + 1),
        );
        self.update_log
            .get_or_insert_with(|| self.findings.keys().copied().collect());
        self.findings.remove(&index);
        self.raised_again.remove(&index);
    }

    fn cap_updates(&mut self) {
        if let Some(log) = &mut self.update_log {
            let excess = log.len().saturating_sub(MAX_UPDATES);
            log.drain(..excess);
            self.update_base += excess;
            self.update_events
                .retain(|position, _| *position > self.update_base);
            self.raised_updates
                .retain(|position| *position > self.update_base);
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

    /// Adds what a review returned. `read_at` is when it read the session.
    pub fn add(
        &mut self,
        items: Vec<Item>,
        review: &Attribution,
        range: Range,
        read_at: u64,
    ) -> Repeats {
        let mut repeats = Repeats::default();
        for item in items {
            let known = self
                .findings
                .iter()
                .filter(|(_, record)| item.same_fingerprint(&record.item))
                .max_by_key(|(_, record)| record.is_open())
                .map(|(index, _)| *index);
            if let Some(index) = known {
                let record = self.findings.get_mut(&index).expect("known item");
                if record.is_open() {
                    record.held_back = false;
                    continue;
                }
                let unfixed = record.is_unfixed(read_at);
                let at_limit = unfixed && record.reopens >= limits().max_reopens;
                let reopens = record.status() == Status::Expired || unfixed && !at_limit;
                repeats.at_limit |= at_limit;
                // An item from an earlier session was not raised again in this one.
                let told = self.raised_again.contains_key(&index)
                    && record.is_from_current_target(&self.target.key);
                if !reopens && (!at_limit || told) {
                    repeats.dropped += 1;
                    continue;
                }
                let at = review.completed_at;
                if reopens {
                    record.reopen_by_itself(at);
                } else {
                    record.raise_again(at);
                }
                record.take_over(review, range);
                record.report_again(item, review.id, at);
                if reopens {
                    self.record_reopen(index);
                } else {
                    let position = self.add_update(index);
                    self.raised_updates.insert(position);
                    let told = false;
                    self.raised_again
                        .insert(index, RaisedAgain { position, told });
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
                .insert(index, Record::new(item, review, range));
        }
        repeats
    }
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    journal: Arc<OnceLock<Journal>>,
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
        Self {
            root,
            journal: Default::default(),
            hook: false,
        }
    }

    pub fn for_hook(root: PathBuf) -> Self {
        Self {
            hook: true,
            ..Self::new(root)
        }
    }

    /// It reads the journal if there is one, and does not create it.
    pub fn for_report(root: PathBuf) -> Result<Self> {
        let store = Self::for_hook(root);
        let opened = store.journal().map(drop);
        if opened.is_err_and(|error| error.is::<journal::Unavailable>()) {
            if store.journal_path().exists() {
                eprintln!("seguimi: the journal is left out, because it is for another build.");
            }
            let _ = store.journal.set(Journal::empty()?);
        }
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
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

    pub fn enter_server(&self) -> Result<Option<ServerRegistration>> {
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
        // Older servers read its depth and the depth limit as numbers.
        write(&registration.path.with_extension("limit"), &0)?;
        write(&registration.path, &0)?;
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

    /// The registrations of a session with hosts that still run.
    fn live_registrations(&self, key: &SessionKey) -> Result<Vec<Registration>> {
        Ok(dir_entries(&self.hosts())?
            .into_iter()
            .filter_map(|entry| {
                let host = registration_host(entry.file_name().to_str()?)?;
                if !process::live(host) {
                    return None;
                }
                read_logged::<Registration>(&entry.path())
            })
            .filter(|registration| registration.target.key == *key)
            .collect())
    }

    pub fn registered_cwd(&self, key: &SessionKey) -> Result<Option<PathBuf>> {
        let registrations = self.live_registrations(key)?.into_iter();
        Ok(registrations
            .filter_map(|it| Some((it.started_at, it.target.cwd?)))
            .filter(|(_, cwd)| cwd.is_absolute())
            .max()
            .map(|(_, cwd)| cwd))
    }

    /// When the session last started or was resumed, in Unix milliseconds.
    fn registered_at(&self, key: &SessionKey) -> Result<Option<u64>> {
        let registrations = self.live_registrations(key)?;
        Ok(registrations.iter().map(|it| it.started_at).max())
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
        Ok(self.path(id).try_exists()? || self.journal()?.exists(id)?)
    }

    /// A reviewer session stays one while the journal cannot be read.
    fn may_exist(&self, id: Uuid) -> bool {
        self.exists(id).unwrap_or(true)
    }

    pub async fn try_lease(&self, id: Uuid) -> Result<Option<Lease>> {
        let journal = self.journal()?;
        let Some(lease) = self.open_lease(id)? else {
            return Ok(None);
        };
        self.import(journal, id)?;
        if !journal.seen(id)? {
            remove_file(&self.lease_path(id))?;
            return Ok(None);
        }
        self.review_processes().finish_review_process(id).await?;
        Ok(Some(lease))
    }

    fn review_processes(&self) -> ReviewProcesses {
        ReviewProcesses::new(&self.root)
    }

    pub fn is_leased(&self, id: Uuid) -> io::Result<bool> {
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.lease_path(id))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(naming(&self.lease_path(id), error)),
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

    /// A file that is still there is newer than the journal.
    pub fn get(&self, id: Uuid) -> Result<Option<Definition>> {
        if let Some(doc) = read(&self.path(id))? {
            return Definition::from_doc(doc).map(Some);
        }
        let follower = self.journal()?.get(id)?;
        follower.map(Definition::from_rows).transpose()
    }

    pub fn get_readable(&self, id: Uuid) -> Option<Definition> {
        self.get(id).unwrap_or_else(|error| {
            log_unreadable(&self.saved_at(id), &error);
            None
        })
    }

    /// Where a message says that a follower is stored.
    fn saved_at(&self, id: Uuid) -> PathBuf {
        let file = self.path(id);
        if file.exists() {
            return file;
        }
        self.journal_path().join(id.to_string())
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
                let saved = self.journal().and_then(|it| it.updated_at(definition.id));
                saved
                    .ok()
                    .flatten()
                    .or_else(|| modified_ms(&self.path(definition.id)))
            })
            .unwrap_or_default()
    }

    pub fn ids(&self) -> Result<Vec<Uuid>> {
        let mut ids = ids(&self.followers())?;
        ids.extend(self.journal()?.ids()?);
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    pub fn session_followers(&self, key: &SessionKey) -> Result<Vec<Uuid>> {
        let journal = self.journal()?;
        let mut ids = journal.session_followers(key.provider.name(), &key.id)?;
        ids.retain(|id| !self.path(*id).exists());
        Ok(ids)
    }

    fn lock_path(&self, id: Uuid) -> PathBuf {
        // Fixed stripes avoid unlinking an inode while another process is locking it.
        self.followers()
            .join(format!("stripe-{}.lock", id.as_bytes()[0] % 64))
    }

    /// Like `update`, but tries a busy store again until it is free. `None` also
    /// means that it was still busy after the follower was stopped. Other work of the server goes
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
        let mut stopping = false;
        let result = loop {
            let result = self.update(id, true, |definition| {
                change.take().expect("runs once")(definition)
            });
            match result {
                Err(error) if is_busy(&error) && change.is_some() => {
                    if stopping {
                        break Ok(None);
                    }
                    waiting.store(true, Ordering::Relaxed);
                    let stop = stopped.wait_for(|stopped| *stopped);
                    stopping = tokio::time::timeout(PAUSE, stop).await.is_ok();
                }
                result => break result,
            }
        };
        waiting.store(false, Ordering::Relaxed);
        result
    }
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

fn modified_ms(path: &Path) -> Option<u64> {
    let modified = path.metadata().ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

mod followers;
mod import;
mod retention;
pub use followers::Batch;
#[cfg(test)]
mod store_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::ReviewProcess;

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
                .unwrap(),
            saved_session: None,
            review_generation: 0,
            reviewer_indexed: true,
            reviewer_reviews: 0,
            raised: None,
            activated_at: None,
            transcript: None,
            commit_mark: None,
            started_in: None,
            review_starts: Default::default(),
            rejections: Default::default(),
            sent: Default::default(),
            last_review: None,
            error: None,
            restore_error: None,
            health: Default::default(),
            cursor: 0,
            findings: BTreeMap::new(),
            next_finding: 0,
            update_base: 0,
            update_log: None,
            update_events: Default::default(),
            raised_again: Default::default(),
            raised_updates: Default::default(),
            added: Default::default(),
            unknown: Default::default(),
        }
    }

    #[tokio::test]
    async fn recovering_a_lease_invalidates_a_pending_reviewer_launch() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_owned());
        let definition = definition();
        let id = definition.id;
        let reviews = store.review_processes();
        let lease = store.create(&definition).unwrap();
        let old_ticket = reviews.prepare_review_process(id).unwrap();
        drop(lease);

        let _lease = store.try_lease(id).await.unwrap().unwrap();
        let ticket = reviews.prepare_review_process(id).unwrap();
        let error = reviews
            .register_review_process(id, old_ticket, std::process::id())
            .unwrap_err();
        assert_eq!(error.to_string(), "Reviewer launch is no longer pending.");
        let record = read::<ReviewProcess>(&reviews.review_path(id))
            .unwrap()
            .unwrap();
        assert_eq!(record.ticket, ticket);
        assert!(record.leader.is_none());
    }

    fn item(title: &str) -> Item {
        Item {
            kind: "finding".into(),
            unrated: false,
            severity: crate::config::Severity::High,
            title: title.into(),
            detail: String::new(),
            evidence: crate::items::Evidence::Text(String::new()),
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
    fn a_reviewer_can_repeat_the_fingerprint_it_was_shown() {
        let mut definition = definition();
        let review = attribution();
        for (number, original) in ["a \u{2014} b", &"long ".repeat(50)].iter().enumerate() {
            let mut first = item("first");
            first.original_fingerprint = Some((*original).to_owned());
            first.fingerprint = format!("clean-{number}");
            let mut again = item("again");
            again.original_fingerprint = Some(first.shown_fingerprint());
            assert_ne!(again.original_fingerprint, first.original_fingerprint);
            definition.add(vec![first, again], &review, RANGE, 1000);
            assert_eq!(definition.findings.len(), number + 1);
        }
    }

    #[test]
    fn only_the_reason_of_a_dismissal_is_given() {
        let mut definition = definition();
        definition.add(vec![item("original")], &attribution(), RANGE, 1000);
        let record = definition.findings.get_mut(&0).unwrap();
        record.add_note("It was wrong".into(), Some("dismiss"), 1);
        assert_eq!(record.dismissal_reason(), Some("It was wrong"));
        record.add_note("Added a lock".into(), Some("resolve"), 2);
        assert_eq!(record.dismissal_reason(), None);
    }

    #[test]
    fn dedupes_current_and_previous_items_by_fingerprint() {
        let mut definition = definition();
        let review = attribution();
        definition.add(
            vec![item("original"), item("duplicate")],
            &review,
            RANGE,
            1000,
        );
        definition.add(vec![item("duplicate again")], &review, RANGE, 1000);
        assert_eq!(definition.findings.len(), 1);
        assert_eq!(definition.findings[&0].item.title, "original");
    }

    #[test]
    fn earlier_reports_are_comments_in_the_order_they_were_made() {
        let mut definition = definition();
        let mut review = attribution();
        for (at, title) in [(1000, "first"), (3000, "second"), (5000, "third")] {
            review.completed_at = at;
            definition.add(vec![item(title)], &review, RANGE, at);
            let record = definition.findings.get_mut(&0).unwrap();
            assert_eq!(record.item.title, title);
            record.set_status(Status::Resolved, at + 1000);
            record.add_note(format!("Fixed {title}"), Some("resolve"), at + 1000);
            // It keeps them when it is saved.
            let saved = serde_json::to_value(&*record).unwrap();
            *record = serde_json::from_value(saved).unwrap();
        }
        let notes = json!(definition.findings[&0].notes);
        let texts = notes.as_array().unwrap().iter().map(|note| {
            let text = note["text"].as_str().unwrap();
            text.lines().next().unwrap().to_owned()
        });
        assert_eq!(
            texts.collect::<Vec<_>>(),
            [
                "Earlier report: first",
                "Fixed first",
                "Earlier report: second",
                "Fixed second",
                "Fixed third"
            ]
        );
    }

    #[test]
    fn a_new_report_never_lowers_an_item() {
        use crate::config::Severity::{Critical, High, Medium};
        let mut definition = definition();
        let report = |kind: &str, severity, unrated| Item {
            kind: kind.into(),
            severity,
            unrated,
            ..item("point")
        };
        for (new, kind, rating) in [
            (report("note", Medium, true), "note", None),
            (report("finding", High, false), "finding", Some(High)),
            (report("note", Medium, true), "finding", Some(High)),
            (report("finding", Medium, false), "finding", Some(High)),
            (
                report("finding", Critical, false),
                "finding",
                Some(Critical),
            ),
        ] {
            definition.add(vec![new], &attribution(), RANGE, 1000);
            let record = definition.findings.get_mut(&0).unwrap();
            assert_eq!((&*record.item.kind, record.item.rating()), (kind, rating));
            record.set_status(Status::Expired, 1000);
        }
        assert_eq!(definition.findings.len(), 1);
    }

    #[test]
    fn an_expired_point_reopens_at_any_limit() {
        let mut definition = definition();
        let review = attribution();
        definition.add(vec![item("point")], &review, RANGE, 1000);
        for at in [2000, 3000, 4000] {
            let record = definition.findings.get_mut(&0).unwrap();
            record.set_status(Status::Expired, at);
            let repeats = definition.add(vec![item("point")], &review, RANGE, 1000);
            assert_eq!(repeats, Repeats::default());
            assert_eq!(definition.findings[&0].status(), Status::New);
        }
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
            let repeats = definition.add(vec![item("again")], &review, RANGE, read_at);
            assert!(!repeats.at_limit || repeats.dropped == 0);
            (repeats.dropped, definition.findings[&0].status())
        };
        assert_eq!(report(&mut definition, 0), (0, Status::New));
        // The review started before the fix.
        close(&mut definition, Status::Resolved, 5);
        assert_eq!(report(&mut definition, 4), (1, Status::Resolved));
        assert_eq!(report(&mut definition, 5), (0, Status::New));
        close(&mut definition, Status::Resolved, 6);
        assert_eq!(report(&mut definition, 9), (0, Status::New));
        close(&mut definition, Status::Resolved, 7);
        assert_eq!(report(&mut definition, 6), (1, Status::Resolved));
        assert_eq!(report(&mut definition, 9), (0, Status::Resolved));
        assert!(definition.asks_user(0));
        let again = definition.add(vec![item("again")], &review, RANGE, 9);
        assert_eq!((again.dropped, again.at_limit), (1, true));
        // Resolved in another session before the follower moved to this one. A
        // later comment does not count as a fix.
        let record = definition.findings.get_mut(&0).unwrap();
        record.origin_session = Some(SessionKey {
            provider: Provider::Claude,
            id: "earlier".into(),
        });
        record.add_note("later".into(), None, 12);
        assert_eq!(report(&mut definition, 9), (0, Status::Resolved));
        assert!(definition.findings[&0].is_from_current_target(&definition.target.key));
        assert!(definition.asks_user(0));
        close(&mut definition, Status::Dismissed, 8);
        assert_eq!(report(&mut definition, 9), (1, Status::Dismissed));
        assert_eq!(definition.findings.len(), 1);
        assert_eq!(definition.update_count(), 5);
    }

    #[test]
    fn removed_items_keep_stable_ids_and_cursors() {
        let mut definition = definition();
        let add = |definition: &mut Definition, name: &str| {
            let mut item = item("item");
            item.fingerprint = name.into();
            definition.add(vec![item], &attribution(), RANGE, 1000);
        };
        for name in ["a", "b", "c"] {
            add(&mut definition, name);
        }
        definition.remove_item(1);
        assert_eq!(definition.updates_after(1).next(), Some((3, 2)));
        definition.remove_item(2);
        add(&mut definition, "d");
        assert!(definition.findings.keys().eq(&[0, 3]));
        assert_eq!(definition.updates_after(1).next(), Some((4, 3)));
        for _ in 0..MAX_UPDATES {
            definition.record_reopen(0);
        }
        definition.cap_updates();
        assert_eq!(definition.update_count(), MAX_UPDATES + 4);
        assert_eq!(definition.updates_after(1).next(), Some((5, 0)));
    }
}
