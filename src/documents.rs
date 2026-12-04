use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    config::{Delivery, ReviewerSelection, Severity},
    coverage::Coverage,
    findings::{Attribution, Evidence, Id, Note, Range, Recheck, Record, Status, Verdict},
    health::{ErrorClass, Failures, LastOutcome},
    session::Provider,
    state::{Review, SessionKey, UpdateEvent},
    turns::{Budget, Held, ReviewNow},
};

impl Record {
    pub fn document(&self, id: Id, session: &SessionKey, view: &View) -> serde_json::Value {
        let finding = &self.finding;
        let session = self.origin_session.as_ref().unwrap_or(session);
        let pending = self.pending_recheck.map(|_| Recheck {
            review: None,
            verdict: Verdict::Pending,
            at: self
                .pending_recheck_at
                .or(self.updated_at)
                .unwrap_or_default(),
            detail: None,
        });
        let rechecks_limit = view.rechecks_limit.unwrap_or(5);
        let historical_limit = rechecks_limit.saturating_sub(usize::from(pending.is_some()));
        let rechecks = self.rechecks[self.rechecks.len().saturating_sub(historical_limit)..]
            .iter()
            .chain(pending.iter().filter(|_| rechecks_limit > 0))
            .collect::<Vec<_>>();
        let notes = &self.notes[self
            .notes
            .len()
            .saturating_sub(view.comments_limit.unwrap_or(5))..];
        let rechecks_remaining =
            self.rechecks.len() + usize::from(pending.is_some()) - rechecks.len();
        view.apply(
            serde_json::to_value(ItemDocument {
                id: id.to_string(),
                follower: id.follower,
                session,
                kind: &finding.kind,
                severity: finding.rating(),
                title: &finding.title,
                detail: &finding.detail,
                evidence: &finding.evidence,
                fingerprint: &finding.fingerprint,
                status: self.status(),
                created_at: self.created_at,
                updated_at: self.updated_at,
                review: self.review.as_ref(),
                range: self.range,
                comments: notes,
                reopens: self.reopens,
                comments_remaining: self.notes.len() - notes.len(),
                rechecks,
                rechecks_remaining,
                truncated: None,
            })
            .expect("finding document is serializable"),
        )
    }
}

#[derive(Default)]
pub struct View {
    pub fields: Option<Vec<String>>,
    pub max_chars: Option<usize>,
    pub comments_limit: Option<usize>,
    pub rechecks_limit: Option<usize>,
}

fn cut(value: &mut Value, limit: usize) -> Option<usize> {
    let text = value.as_str()?;
    let length = text.chars().count();
    if length <= limit {
        return None;
    }
    *value = text.chars().take(limit).collect::<String>().into();
    Some(length)
}

/// The names before round A4 still select their field.
fn field_name(field: &str) -> &str {
    match field {
        "notes" => "comments",
        "notes_remaining" => "comments_remaining",
        "findings" => "items",
        field => field,
    }
}

impl View {
    /// Selects fields of the document that has this schema.
    pub fn select(&mut self, schema: &str, fields: Vec<String>) -> crate::Result<()> {
        let schema = named_schema(schema);
        let known = schema["properties"].as_object().expect("schema has fields");
        if let Some(field) = fields
            .iter()
            .find(|field| !known.contains_key(field_name(field)))
        {
            let known: Vec<_> = known.keys().map(|name| format!("`{name}`")).collect();
            let known = known.join(", ");
            return Err(format!("unknown field `{field}`, expected one of {known}").into());
        }
        self.fields = Some(fields);
        Ok(())
    }

    pub fn apply(&self, mut document: Value) -> Value {
        let object = document.as_object_mut().expect("document is an object");
        if let Some(fields) = &self.fields {
            let fields: Vec<_> = fields.iter().map(|field| field_name(field)).collect();
            object.retain(|key, _| {
                matches!(key.as_str(), "id" | "status" | "state")
                    || fields.contains(&key.as_str())
                    || key
                        .strip_suffix("_remaining")
                        .is_some_and(|key| fields.contains(&key))
            });
        }
        if let Some(limit) = self.max_chars {
            let mut truncated = BTreeMap::new();
            for key in ["detail", "evidence"] {
                if let Some(length) = object.get_mut(key).and_then(|value| cut(value, limit)) {
                    truncated.insert(key, length);
                }
            }
            for (key, text) in [("comments", "text"), ("rechecks", "detail")] {
                if let Some(entries) = object.get_mut(key).and_then(Value::as_array_mut) {
                    for entry in entries {
                        if let Some(length) =
                            entry.get_mut(text).and_then(|value| cut(value, limit))
                        {
                            entry["truncated"] = true.into();
                            entry["full_length"] = length.into();
                        }
                    }
                }
            }
            if !truncated.is_empty() {
                object.insert("truncated".into(), json!(truncated));
            }
        }
        document
    }
}

#[derive(Serialize, JsonSchema)]
pub struct ItemDocument<'a> {
    /// Stable item identifier.
    pub id: String,
    /// Follower that created this item.
    #[schemars(with = "String")]
    pub follower: Uuid,
    /// Session where the item originated.
    pub session: &'a SessionKey,
    /// `finding` or `note`.
    pub kind: &'a str,
    /// Reviewer-assigned severity, or null when it gave none.
    pub severity: Option<Severity>,
    /// Short description of the problem.
    pub title: &'a str,
    /// Explanation supplied by the reviewer.
    pub detail: &'a str,
    /// Supporting text or source locations.
    pub evidence: &'a Evidence,
    /// Deduplication key.
    pub fingerprint: &'a str,
    /// Current lifecycle status.
    pub status: Status,
    /// Creation time in Unix milliseconds.
    pub created_at: Option<u64>,
    /// Last change in Unix milliseconds.
    pub updated_at: Option<u64>,
    /// Review that first identified this item.
    pub review: Option<&'a Attribution>,
    /// Transcript byte range reviewed.
    pub range: Option<Range>,
    /// Most recent comments, oldest first. Defaults to five.
    pub comments: &'a [Note],
    /// Number of earlier comments omitted.
    pub comments_remaining: usize,
    /// Most recent rechecks, oldest first. Defaults to five.
    pub rechecks: Vec<&'a Recheck>,
    /// Number of earlier rechecks omitted.
    pub rechecks_remaining: usize,
    /// Number of automatic reopenings since the last manual reopen.
    pub reopens: u32,
    /// Original character counts for truncated detail and text evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<BTreeMap<String, usize>>,
}

#[derive(Serialize, JsonSchema)]
pub struct Summary<'a> {
    /// Stable item identifier.
    pub id: String,
    /// `finding` or `note`.
    pub kind: &'a str,
    /// Reviewer-assigned severity, or null when it gave none.
    pub severity: Option<Severity>,
    /// Current lifecycle status.
    pub status: Status,
    /// Short description of the problem.
    pub title: &'a str,
    /// Resource URI for the full item.
    pub uri: String,
}

impl<'a> Summary<'a> {
    pub fn new(id: Id, record: &'a Record) -> Self {
        Self {
            id: id.to_string(),
            kind: &record.finding.kind,
            severity: record.finding.rating(),
            status: record.status(),
            title: &record.finding.title,
            uri: id.uri(),
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub struct IndexEntry<'a> {
    #[serde(flatten)]
    pub summary: Summary<'a>,
    /// Time of the most recent recheck verdict in Unix milliseconds.
    pub last_recheck_at: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
pub struct ItemsIndex<'a> {
    /// Owner of these items.
    #[schemars(with = "String")]
    pub follower: Uuid,
    /// Page of items ordered by identifier.
    pub items: Vec<IndexEntry<'a>>,
    /// Item identifier to pass as after for the next page, if available.
    pub next_after: Option<String>,
    /// Latest update cursor, including recheck verdicts.
    pub update_cursor: usize,
}

#[derive(Serialize, JsonSchema)]
pub struct Update<'a> {
    #[serde(flatten)]
    pub summary: Summary<'a>,
    /// What changed since the selected cursor.
    pub event: UpdateEvent,
    /// What to do next, when the item needs the user's decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Reviewer explanation, present when detail is requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<&'a str>,
    /// Supporting text or locations, present when detail is requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<&'a Evidence>,
}

#[derive(Serialize, JsonSchema)]
pub struct UpdatesPage<'a> {
    /// Follower whose changes are reported.
    #[schemars(with = "String")]
    pub id: Uuid,
    /// Name of the follower, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Pass this cursor to continue reading.
    pub cursor: usize,
    /// Number of updates after this page.
    pub more: usize,
    /// Page of item change summaries.
    pub updates: Vec<Update<'a>>,
}

#[derive(Serialize, JsonSchema)]
pub struct Counts {
    /// Number of items retained.
    pub total: usize,
    /// Items awaiting delivery or action.
    pub new: usize,
    /// Items delivered by a hook.
    pub delivered: usize,
    /// Items acknowledged by the session.
    pub acked: usize,
    /// Items intentionally dismissed.
    pub dismissed: usize,
    /// Items marked fixed.
    pub resolved: usize,
    /// Items whose fix has repeatedly failed recheck.
    pub disputed: usize,
    /// Items that nobody dealt with in time, when there are any.
    #[serde(default, skip_serializing_if = "crate::state::is_zero")]
    pub expired: usize,
    /// New items, and delivered findings that the session has not closed. With
    /// rechecks on, disputed ones too.
    pub open: usize,
    /// Distinct items with events after the shared cursor.
    pub unread: usize,
}

#[derive(Serialize, JsonSchema)]
pub struct ReviewSummary<'a> {
    /// Trigger that started the last review.
    pub reason: &'a str,
    /// Completion time in Unix milliseconds, if finished.
    pub completed_at: Option<u64>,
    /// Whether the last review reported an error.
    pub failed: bool,
    /// Whether the reviewer saw what the review is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<&'a Coverage>,
}

#[derive(Serialize, JsonSchema)]
pub struct FollowerTarget<'a> {
    #[serde(flatten)]
    pub session: &'a SessionKey,
    /// Working directory at session registration or discovery.
    pub cwd: Option<&'a std::path::Path>,
    /// Transcript path, present in the detailed view.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<&'a std::path::Path>,
}

#[derive(Serialize, JsonSchema)]
pub struct FollowerDocument<'a> {
    /// Stable follower identifier.
    #[schemars(with = "String")]
    pub id: Uuid,
    /// Name of the follower, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Current follower state.
    pub state: &'static str,
    /// Reason the saved follower could not be restored, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_error: Option<&'a str>,
    /// Whether another server holds the lease, omitted in compact output when false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leased_elsewhere: Option<bool>,
    /// Provider that runs the reviews.
    #[schemars(with = "String")]
    pub reviewer_provider: Provider,
    /// How items reach the session.
    pub delivery: Delivery,
    /// Target provider, session ID and working directory.
    pub target: FollowerTarget<'a>,
    /// Review focus limited to 120 characters in compact output.
    pub focus: String,
    /// Counts grouped by status and cursor.
    pub items: Counts,
    /// Review limit, usage and next available time.
    pub budget: Budget,
    /// How the last review ended, including one that was cancelled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<LastOutcome>,
    /// Failed reviews since the last one that worked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failures: Option<Failures>,
    /// A trigger that has not started a review yet, and why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<Held>,
    /// Last review summary, or its complete record in a detailed view.
    pub last_review: LastReview<'a>,
    /// Unix milliseconds when a manual review was last skipped because nothing was new.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_review_skip_at: Option<u64>,
    /// Configuration, reviewer choices, ownership and runtime details.
    #[serde(flatten)]
    pub detail: Option<FollowerDetail>,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub enum LastReview<'a> {
    Detail(Option<PublicReview<'a>>),
    Summary(Option<ReviewSummary<'a>>),
}

#[derive(JsonSchema)]
#[schemars(transparent)]
pub struct PublicReview<'a>(pub &'a Review);

impl Serialize for PublicReview<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut document = serde_json::to_value(self.0).map_err(serde::ser::Error::custom)?;
        document
            .as_object_mut()
            .expect("review object")
            .retain(|key, _| key != "at" && !self.0.unknown.contains_key(key));
        if let Some(items) = document
            .as_object_mut()
            .and_then(|review| review.remove("findings"))
        {
            document["items"] = items;
        }
        document.serialize(serializer)
    }
}

#[derive(Serialize, JsonSchema)]
pub struct FollowerDetail {
    /// Session or host process that owns this follower.
    pub owner: Value,
    /// Distance from an ordinary session.
    pub depth: u64,
    /// Whether reviews are paused.
    pub paused: bool,
    /// Whether the local server holds an active lease.
    pub active: bool,
    /// Whether this activation restored the saved follower.
    pub restored: bool,
    /// Restoration time in Unix milliseconds.
    pub restored_at: Option<u64>,
    /// Completed reviews handled by the current reviewer conversation.
    pub reviewer_reviews: u64,
    /// Runtime failure, if present.
    pub error: Option<String>,
    /// Resolved reviewer provider and settings with their sources.
    pub reviewer: Value,
    /// The settings in force, with the effective model, effort and timeout. A null
    /// model or effort is left to the reviewer CLI.
    pub settings: Value,
    /// Server version and build commit.
    pub build: Value,
}

#[derive(Serialize, JsonSchema)]
pub struct FollowersPage<'a> {
    /// Server version and build, as `seguimi --version` prints it.
    pub version: &'static str,
    /// Followers in scope for the requesting server.
    pub followers: Vec<FollowerDocument<'a>>,
    /// Inactive followers left out of the list, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more_inactive: Option<usize>,
    /// Retired configuration keys that were ignored, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
    /// Server build, present in the detailed view.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<Value>,
}

#[derive(Serialize, JsonSchema)]
pub struct Confirmation {
    /// ID of the follower or item changed.
    pub id: String,
    /// New follower state, when a follower changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// New item status, when an item changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// Change time in Unix milliseconds.
    pub updated_at: u64,
    /// Reviewer chosen by follow or configure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<ResolvedReviewer>,
    /// Candidates to adopt, when explicitly applicable to a new follow.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<Value>,
}

#[derive(Serialize, JsonSchema)]
pub struct ResolvedReviewer {
    #[schemars(with = "String")]
    pub provider: Provider,
    /// Why this provider was chosen.
    pub selection: ReviewerSelection,
}

/// The result for one of several items.
#[derive(Serialize, JsonSchema)]
pub struct ChangedItem {
    pub id: String,
    /// New status, when the item changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// Why the item did not change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct ChangedItems {
    pub items: Vec<ChangedItem>,
}

#[derive(Serialize, JsonSchema)]
pub struct ReviewOutcome {
    /// Trigger for the review.
    pub reason: String,
    /// Completion time in Unix milliseconds.
    pub completed_at: Option<u64>,
    pub failed: bool,
    /// Why it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<ErrorClass>,
    /// Automatic reviews wait for `configure`, `resume` or `review_now`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// Whether the reviewer saw what the review is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    /// Where to read what seguimi shortened in the reviewer's input, if it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_shortened: Option<&'static str>,
    /// Items it added or changed, by severity, or by kind without one.
    pub items: BTreeMap<String, usize>,
    /// Resolved items whose fix it confirmed.
    #[serde(skip_serializing_if = "crate::state::is_zero")]
    pub rechecks_confirmed: usize,
    /// Closed points that it raised again and that were dropped.
    #[serde(skip_serializing_if = "crate::state::is_zero")]
    pub repeats: usize,
    /// Items beyond `max_items` that were dropped.
    #[serde(skip_serializing_if = "crate::state::is_zero")]
    pub dropped: usize,
}

#[derive(Serialize, JsonSchema)]
pub struct ReviewNowConfirmation {
    /// Follower ID.
    pub id: String,
    /// Manual review request outcome.
    pub state: ReviewNow,
    /// The review, when it ended within wait_seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewOutcome>,
    /// Response time in Unix milliseconds.
    pub updated_at: u64,
}

pub const SCHEMAS: [&str; 5] = ["item", "follower", "items-index", "update", "review"];

pub fn schema<T: JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T)).expect("schema is JSON")
}

pub fn named_schema(name: &str) -> Value {
    match name {
        "item" => schema::<ItemDocument<'static>>(),
        "follower" => schema::<FollowerDocument<'static>>(),
        "items-index" => schema::<ItemsIndex<'static>>(),
        "update" => schema::<Update<'static>>(),
        "review" => schema::<Review>(),
        _ => unreachable!("unknown schema resource"),
    }
}

pub fn item_tool_schema() -> Value {
    let mut items = schema::<ChangedItems>();
    let mut schema = named_schema("item");
    // A call with ids returns one entry for each item instead of a document.
    schema["required"] = json!([]);
    schema["properties"]["items"] = items["properties"]["items"].take();
    schema["$defs"]["ChangedItem"] = items["$defs"]["ChangedItem"].take();
    schema
}
