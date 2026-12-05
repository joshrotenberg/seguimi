use std::collections::BTreeMap;

use schemars::{JsonSchema, generate::SchemaSettings};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    config::{ReviewerSelection, Severity},
    coverage::Coverage,
    health::{ErrorClass, Failures, LastOutcome},
    items::{Attribution, Evidence, Id, Note, Range, Record, Status},
    session::Provider,
    state::{Review, SessionKey, UpdateEvent},
    turns::{Budget, Held, ReviewNow},
};

impl Record {
    pub fn document(&self, id: Id, session: &SessionKey, view: &View) -> serde_json::Value {
        let item = &self.item;
        let session = self.origin_session.as_ref().unwrap_or(session);
        let notes = &self.notes[self
            .notes
            .len()
            .saturating_sub(view.comments_limit.unwrap_or(5))..];
        view.apply(
            serde_json::to_value(ItemDocument {
                id: id.to_string(),
                follower: id.follower,
                session,
                kind: &item.kind,
                severity: item.rating(),
                title: &item.title,
                detail: &item.detail,
                evidence: &item.evidence,
                fingerprint: &item.fingerprint,
                status: self.status(),
                created_at: self.created_at,
                updated_at: self.updated_at,
                review: self.review.as_ref(),
                range: self.range,
                comments: notes,
                reopens: self.reopens,
                comments_remaining: self.notes.len() - notes.len(),
                truncated: None,
            })
            .expect("item document is serializable"),
        )
    }
}

#[derive(Default)]
pub struct View {
    pub fields: Option<Vec<String>>,
    pub max_chars: Option<usize>,
    pub comments_limit: Option<usize>,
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

/// The names in older builds still select their field.
fn field_name(field: &str) -> &str {
    match field {
        "notes" => "comments",
        "notes_remaining" => "comments_remaining",
        field => field,
    }
}

impl View {
    pub fn select(&mut self, fields: Vec<String>) -> crate::Result<()> {
        let schema = named_schema("item");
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
            if let Some(comments) = object.get_mut("comments").and_then(Value::as_array_mut) {
                for comment in comments {
                    if let Some(length) =
                        comment.get_mut("text").and_then(|value| cut(value, limit))
                    {
                        comment["truncated"] = true.into();
                        comment["full_length"] = length.into();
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
    /// Short description of the problem, as last reported.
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
    /// Most recent comments, oldest first. Defaults to five. A new report of the item
    /// replaces its title, detail and evidence, and the earlier text becomes a comment.
    pub comments: &'a [Note],
    /// Number of earlier comments omitted.
    pub comments_remaining: usize,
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
            kind: &record.item.kind,
            severity: record.item.rating(),
            status: record.status(),
            title: &record.item.title,
            uri: id.uri(),
        }
    }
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
    /// The follower is not running. Nothing is marked as read, so pass the cursor
    /// as `after` to continue.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub inactive: bool,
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
    /// Items that nobody dealt with in time, when there are any.
    #[serde(default, skip_serializing_if = "crate::state::is_zero")]
    pub expired: usize,
    /// New items, and delivered findings that the session has not closed.
    pub open: usize,
    /// Items with events after the shared cursor. Closed ones do not count, except a
    /// resolved one that waits for the user's decision.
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
    /// The reviewer had more to report than the limit of a review allows.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct FollowerTarget<'a> {
    #[serde(flatten)]
    pub session: &'a SessionKey,
    /// The directory that reviews cover, or with `repository` the one that the
    /// session is in.
    pub cwd: Option<&'a std::path::Path>,
    /// The repository that reviews cover, when the session was put back outside Git.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<&'a std::path::Path>,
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
    /// False when only review_now starts a review.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automatic: Option<bool>,
    /// Reason the saved follower could not be restored, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_error: Option<&'a str>,
    /// Whether another server holds the lease, omitted in compact output when false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leased_elsewhere: Option<bool>,
    /// Provider that runs the reviews.
    #[schemars(with = "String")]
    pub reviewer_provider: Provider,
    /// Target provider, session ID and working directory.
    pub target: FollowerTarget<'a>,
    /// The first 120 characters of the review focus. A detailed view has all of it
    /// in settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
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
    /// The settings in force, with the effective model and effort. A null
    /// model or effort is left to the reviewer CLI.
    pub settings: Value,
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
    /// Retired settings that were ignored, and problems with the journal, when present.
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
    /// The item already had this status.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unchanged: bool,
    /// Change time in Unix milliseconds.
    pub updated_at: u64,
    /// Reviewer chosen by follow or configure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<ResolvedReviewer>,
    /// Retired settings that were ignored, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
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
    /// Its status after the action.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// The item already had this status.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unchanged: bool,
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
    /// The start of its error text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Automatic reviews wait for `configure` or `review_now`.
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
    /// Closed points that it raised again and that were dropped.
    #[serde(skip_serializing_if = "crate::state::is_zero")]
    pub repeats: usize,
    /// Items beyond the limit of a review that were dropped.
    #[serde(skip_serializing_if = "crate::state::is_zero")]
    pub dropped: usize,
    /// The reviewer had more to report than the limit of a review allows.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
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

pub const SCHEMAS: [&str; 4] = ["item", "follower", "update", "review"];

/// The schema of what seguimi writes. A field that it can leave out is optional.
pub fn schema<T: JsonSchema>() -> Value {
    let settings = SchemaSettings::default().for_serialize();
    let schema = settings.into_generator().into_root_schema_for::<T>();
    schema.into()
}

pub fn named_schema(name: &str) -> Value {
    match name {
        "item" => schema::<ItemDocument<'static>>(),
        "follower" => schema::<FollowerDocument<'static>>(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_that_can_be_left_out_is_optional() {
        for (schema, required) in [
            (
                schema::<UpdatesPage>(),
                json!(["id", "cursor", "more", "updates"]),
            ),
            (schema::<Confirmation>(), json!(["id", "updated_at"])),
        ] {
            assert_eq!(schema["required"], required);
        }
    }
}
