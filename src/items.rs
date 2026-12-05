use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::{Settings, Severity},
    coverage::Coverage,
    journal,
    storage::{ReviewerStart, SessionKey, Unknown},
    text::{CUT, bounded_redaction, head, line, shortened},
};

const FINDING: &str = "finding";

fn finding_kind() -> String {
    FINDING.into()
}

fn is_finding(kind: &str) -> bool {
    kind == FINDING
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Item {
    /// What it is, as the reviewer named it. The first release has `finding`
    /// and `note`.
    #[serde(default = "finding_kind", skip_serializing_if = "is_finding")]
    pub kind: String,
    /// What the delivery settings compare. An item without one has `medium`,
    /// because an older build needs a severity to read the file.
    pub severity: Severity,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unrated: bool,
    pub title: String,
    pub detail: String,
    pub evidence: Evidence,
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_fingerprint: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum Evidence {
    Text(String),
    Locations(Vec<Location>),
}

impl std::fmt::Display for Evidence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(text) => formatter.write_str(text),
            Self::Locations(locations) => {
                for (position, location) in locations.iter().enumerate() {
                    let separator = if position == 0 { "" } else { ", " };
                    write!(formatter, "{separator}{}", location.path)?;
                    if let Some(line) = location.line {
                        write!(formatter, ":{line}")?;
                    }
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct Location {
    /// Path referenced by the evidence.
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Optional line in the referenced path.
    line: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    New,
    // Older builds had a status for an item that failed its rechecks.
    #[serde(alias = "disputed")]
    Delivered,
    Acked,
    Dismissed,
    Resolved,
    /// Nobody dealt with it in time.
    Expired,
}

impl Status {
    /// The status as it is saved.
    pub fn label(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Delivered => "delivered",
            Self::Acked => "acked",
            Self::Dismissed => "dismissed",
            Self::Resolved => "resolved",
            Self::Expired => "expired",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Disposition {
    Open,
    Acknowledged,
    Dismissed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Id {
    pub follower: Uuid,
    pub index: usize,
}

impl std::fmt::Display for Id {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}-{}", self.follower, self.index + 1)
    }
}

impl std::str::FromStr for Id {
    type Err = &'static str;

    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        let invalid = "invalid item ID";
        let (follower, number) = text.rsplit_once('-').ok_or(invalid)?;
        let id = Self {
            follower: follower.parse().map_err(|_| invalid)?,
            index: number
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .ok_or(invalid)?,
        };
        if text != id.to_string() {
            return Err(invalid);
        }
        Ok(id)
    }
}

/// Where the URI of an item starts, and the form in older builds.
pub const ITEMS: &str = "seguimi://items/";
pub const OLD_ITEMS: &str = "seguimi://findings/";

impl Id {
    pub fn uri(self) -> String {
        format!("{ITEMS}{self}")
    }

    /// Reads an ID or the URI of an item.
    pub fn from_reference(text: &str) -> std::result::Result<Self, &'static str> {
        [ITEMS, OLD_ITEMS]
            .iter()
            .find_map(|prefix| text.strip_prefix(prefix))
            .unwrap_or(text)
            .parse()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema)]
pub struct Range {
    /// Starting transcript byte offset.
    pub start_byte: u64,
    /// Ending transcript byte offset.
    pub end_byte: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct Attribution {
    /// Identifier of the review.
    #[schemars(with = "String")]
    pub id: Uuid,
    /// Completion time in Unix milliseconds.
    pub completed_at: u64,
    /// Provider that ran the review.
    #[schemars(with = "Option<String>")]
    pub reviewer_provider: Option<crate::session::Provider>,
    /// Why this reviewer was chosen.
    pub reviewer_selection: Option<crate::config::ReviewerSelection>,
    /// Native reviewer and CLI provenance.
    pub provenance: Option<serde_json::Value>,
    /// Whether the reviewer started fresh or resumed.
    pub reviewer_start: Option<ReviewerStart>,
    /// Reason the native reviewer could not be resumed.
    pub resume_error: Option<String>,
    /// How the transcript checkpoint was recovered.
    pub transcript_note: Option<String>,
    #[serde(default)]
    /// Diagnostics from parsing the reviewer output.
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct Note {
    /// Redacted text.
    text: String,
    /// The action that the text explains, when it came with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action: Option<String>,
    /// The item already had the status that the action gives.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    repeated: bool,
    /// Creation time in Unix milliseconds.
    created_at: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Record {
    #[serde(flatten)]
    pub item: Item,
    // These two fields let existing logs retain their status after an upgrade.
    #[serde(skip_serializing_if = "Option::is_none")]
    disposition: Option<Disposition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivered: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<Status>,
    /// It waits for `updates`, because it is from a time when hooks did not push the
    /// follower's items. Older builds cannot read an item without this field.
    #[serde(rename = "offered")]
    pub held_back: bool,
    #[serde(default)]
    pub reopens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolved_at: Option<u64>,
    /// When a hook last put it into the session, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed_at: Option<u64>,
    /// When the text of `item` was reported, if that was not the first report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reported_at: Option<u64>,
    /// Note creation time in Unix milliseconds.
    pub created_at: Option<u64>,
    pub updated_at: Option<u64>,
    pub review: Option<Attribution>,
    pub range: Option<Range>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_session: Option<SessionKey>,
    #[serde(default)]
    pub notes: Vec<Note>,
    /// What the current change adds to the item's history, and who made it.
    #[serde(skip)]
    pub events: Vec<(&'static str, journal::Event)>,
    #[serde(flatten)]
    unknown: Unknown,
}

pub const FOLLOWER: &str = "follower";
pub const SESSION: &str = "session";
pub const HOOK: &str = "hook";
const SERVER: &str = "server";

impl Record {
    pub fn new(item: Item, review: &Attribution, range: Range) -> Self {
        let mut record = Self {
            item,
            status: Some(Status::New),
            disposition: None,
            delivered: None,
            held_back: false,
            reopens: 0,
            resolved_at: None,
            pushed_at: None,
            reported_at: None,
            created_at: Some(review.completed_at),
            updated_at: Some(review.completed_at),
            range: Some(range),
            review: Some(review.clone()),
            origin_session: None,
            notes: Vec::new(),
            events: Vec::new(),
            unknown: Unknown::default(),
        };
        record.log(FOLLOWER, "created", review.completed_at);
        record
    }

    fn log(&mut self, actor: &'static str, name: &'static str, at: u64) {
        let text = None;
        self.events.push((actor, journal::Event { at, name, text }));
    }

    pub fn status(&self) -> Status {
        self.status.unwrap_or(match self.disposition {
            Some(Disposition::Acknowledged) => Status::Acked,
            Some(Disposition::Dismissed) => Status::Dismissed,
            _ if self.delivered == Some(true) => Status::Delivered,
            _ => Status::New,
        })
    }

    /// Replaces the fields that older builds kept the status in. An item of an
    /// early build has no time and gets `at`.
    pub fn upgrade(&mut self, at: u64) {
        if self.updated_at() == 0 {
            self.updated_at = Some(at);
        }
        self.status = Some(self.status());
        self.disposition = None;
        self.delivered = None;
    }

    pub fn set_status(&mut self, status: Status, at: u64) {
        let previous = self.status();
        if previous == status {
            return;
        }
        let (actor, name) = match status {
            Status::New if self.reopens > 0 => (FOLLOWER, "reopened"),
            Status::New => (SESSION, "reopened"),
            Status::Delivered if self.pushed_at == Some(at) => (HOOK, "delivered"),
            Status::Delivered => (SESSION, "read"),
            Status::Acked => (SESSION, "acked"),
            Status::Dismissed => (SESSION, "dismissed"),
            Status::Resolved => (SESSION, "resolved"),
            Status::Expired => (SERVER, "expired"),
        };
        self.log(actor, name, at);
        self.status = Some(status);
        self.disposition = None;
        self.delivered = None;
        self.updated_at = Some(at);
        self.resolved_at = (status == Status::Resolved).then_some(at);
        if status == Status::New {
            self.held_back = false;
        }
    }

    /// Records that a hook put it into the session.
    pub fn pushed(&mut self, at: u64) {
        self.pushed_at = Some(at);
        self.set_status(Status::Delivered, at);
    }

    /// When it was pushed, if it needs an answer and got none.
    pub fn untouched_since(&self) -> Option<u64> {
        self.pushed_at.filter(|at| {
            self.status() == Status::Delivered && self.is_open() && self.updated_at() <= *at
        })
    }

    pub fn reopen(&mut self, at: u64) {
        self.reopens = 0;
        self.set_status(Status::New, at);
        self.updated_at = Some(at);
    }

    /// Whether it waits for the session. Only a finding still does after it was
    /// delivered.
    pub fn is_open(&self) -> bool {
        match self.status() {
            Status::New => true,
            Status::Delivered => is_finding(&self.item.kind),
            _ => false,
        }
    }

    /// Whether the session closed it.
    pub fn is_closed(&self) -> bool {
        matches!(
            self.status(),
            Status::Acked | Status::Dismissed | Status::Resolved
        )
    }

    /// Whether a new report of a resolved point means that it is not fixed. The
    /// review may not have seen a fix that came after it started.
    pub fn is_unfixed(&self, read_at: u64) -> bool {
        self.status() == Status::Resolved
            && self
                .resolved_at
                .or(self.updated_at)
                .is_none_or(|at| at <= read_at)
    }

    pub fn reopen_by_itself(&mut self, at: u64) {
        self.reopens = self.reopens.saturating_add(1);
        self.set_status(Status::New, at);
    }

    /// A resolved item that cannot reopen by itself any more stays resolved.
    pub fn raise_again(&mut self, at: u64) {
        self.log(FOLLOWER, "raised_again", at);
    }

    /// Makes a new report of the point the current one. The earlier one becomes a
    /// comment at the time it was made, so older builds can show both.
    pub fn report_again(&mut self, item: Item, review: Uuid, at: u64) {
        if let Some((_, event)) = self.events.last_mut() {
            event.text = Some(format!(
                "Review {review} reported this again. {}",
                item.detail
            ));
        }
        let earlier = std::mem::replace(&mut self.item, item);
        let text = earlier.text();
        let reported_at = self.reported_at.replace(at).or(self.created_at);
        if text != self.item.text() {
            let created_at = reported_at.unwrap_or_default();
            let later = |note: &Note| note.created_at > created_at;
            let position = self.notes.iter().position(later);
            let note = Note {
                text: format!("Earlier report: {text}"),
                action: None,
                repeated: false,
                created_at,
            };
            self.notes
                .insert(position.unwrap_or(self.notes.len()), note);
        }
        // A new report never lowers the item, or the session could miss that it is open.
        if is_finding(&earlier.kind) {
            self.item.kind = earlier.kind;
        }
        if self.item.unrated || earlier.severity > self.item.severity {
            self.item.severity = earlier.severity;
            self.item.unrated = earlier.unrated;
        }
        // Later reports are compared with the first name of the point.
        self.item.fingerprint = earlier.fingerprint;
        self.item.original_fingerprint = earlier.original_fingerprint;
        self.updated_at = Some(at);
    }

    /// Records that a hook sent it again, to ask for the user's decision.
    pub fn sent_again(&mut self, at: u64) {
        self.updated_at = Some(at);
        self.log(HOOK, "delivered", at);
    }

    /// Adds a comment of the session, or the reason for the change just made.
    pub fn add_note(&mut self, text: String, action: Option<&str>, at: u64) {
        if self.events.is_empty() {
            self.log(SESSION, "comment", at);
        }
        if let Some((_, event)) = self.events.last_mut() {
            event.text = Some(text.clone());
        }
        self.notes.push(Note {
            text,
            action: action.map(str::to_owned),
            repeated: false,
            created_at: at,
        });
        self.updated_at = Some(at);
    }

    /// Marks the last note as one of an action that changed nothing.
    pub fn mark_repeated(&mut self) {
        if let Some(note) = self.notes.last_mut() {
            note.repeated = true;
        }
    }

    pub fn updated_at(&self) -> u64 {
        self.updated_at.or(self.created_at).unwrap_or_default()
    }

    /// The text that came with a dismissal, unless another closing action gave
    /// one later.
    pub fn dismissal_reason(&self) -> Option<&str> {
        let note = self.notes.iter().rfind(|note| note.action.is_some())?;
        (note.action.as_deref() == Some("dismiss")).then_some(&note.text)
    }

    pub fn created_at(&self) -> Option<u64> {
        self.created_at
    }

    /// Makes a reported item one of the current session.
    pub fn take_over(&mut self, review: &Attribution, range: Range) {
        if self.origin_session.take().is_some() {
            self.review = Some(review.clone());
            self.range = Some(range);
        }
    }

    pub fn is_from_current_target(&self, target: &SessionKey) -> bool {
        self.origin_session
            .as_ref()
            .is_none_or(|origin| origin == target)
    }

    /// The line for the agent. `version` is the one of the saved follower.
    pub fn push_line(&self, id: Id, version: u64, settings: &Settings) -> String {
        let title = line(&self.item.title, 200);
        let from = settings
            .shown_label()
            .map(|label| format!(" from \"{label}\""))
            .unwrap_or_default();
        let severity = self
            .item
            .rating()
            .map(|severity| format!("{}: ", severity.label()))
            .unwrap_or_default();
        let mut line = format!(
            "[seguimi] reviewer {}{from}, verify before acting. {severity}{title} ({})",
            self.item.kind,
            if version == 0 {
                format!("{OLD_ITEMS}{id}")
            } else {
                id.uri()
            }
        );
        // A resolved one is only sent when it was raised again.
        if self.status() == Status::Resolved {
            line.push(' ');
            line.push_str(&self.ask_user());
        }
        line
    }

    /// What to do about an item that cannot reopen by itself any more.
    pub fn ask_user(&self) -> String {
        format!(
            "reopened {} times, ask the user before another fix",
            self.reopens
        )
    }
}

#[derive(Debug, Default)]
pub struct ReviewReply {
    pub items: Vec<Item>,
    pub coverage: Option<Coverage>,
    /// Readable items that were not kept.
    pub dropped: usize,
    /// The reviewer left out items because of the limit.
    pub more: bool,
    pub skipped: usize,
    /// Diagnostics from parsing the reviewer output.
    pub warnings: Vec<String>,
}

impl ReviewReply {
    /// Keeps the first `limit` items and returns how many are dropped.
    pub fn keep(&mut self, limit: usize) -> usize {
        self.dropped += self.items.len().saturating_sub(limit);
        self.items.truncate(limit);
        self.dropped
    }
}

/// The reply format. Both providers accept this subset of JSON Schema. It is
/// strict: every property is required, and an optional one can be null.
pub fn reply_schema() -> serde_json::Value {
    use serde_json::json;

    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["items", "more", "coverage"],
        "properties": {
            "items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "severity", "title", "detail", "evidence", "fingerprint"],
                    "properties": {
                        "kind": {"type": "string", "enum": ["finding", "note"]},
                        "severity": {"anyOf": [
                            {"type": "string", "enum": ["critical", "high", "medium"]},
                            {"type": "null"}
                        ]},
                        "title": {"type": "string"},
                        "detail": {"type": "string"},
                        "evidence": {"anyOf": [
                            {"type": "string"},
                            {"type": "array", "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["path", "line"],
                                "properties": {
                                    "path": {"type": "string"},
                                    "line": {"type": ["integer", "null"]}
                                }
                            }},
                            {"type": "null"}
                        ]},
                        "fingerprint": {"type": ["string", "null"]}
                    }
                }
            },
            "more": {"type": "boolean"},
            "coverage": {
                "type": "object",
                "additionalProperties": false,
                "required": ["level", "reason", "commands"],
                "properties": {
                    "level": {"type": "string", "enum": ["full", "partial", "none"]},
                    "reason": {"type": ["string", "null"]},
                    "commands": {"type": "string", "enum": ["none_tried", "ran", "none_could_run"]}
                }
            }
        }
    })
}

/// Whether the value has the shape of a whole reply.
pub fn is_reply(value: &serde_json::Value) -> bool {
    ITEM_KEYS.iter().any(|key| value[key].is_array())
}

pub fn parse_structured(value: &serde_json::Value) -> Result<ReviewReply, String> {
    if is_reply(value)
        && let Some((reply, _)) = candidate(value)
    {
        return Ok(reply);
    }
    Err("Structured review did not contain a readable items array.".into())
}

/// The second one is the name in older builds.
const ITEM_KEYS: [&str; 2] = ["items", "findings"];

const CORE_FIELDS: [&str; 4] = ["severity", "detail", "evidence", "fingerprint"];

fn weak_item(value: &serde_json::Value) -> bool {
    ["description", "details"]
        .iter()
        .any(|key| value.get(key).is_some())
        && !CORE_FIELDS
            .iter()
            .any(|key| value.get(key).is_some_and(|field| !field.is_null()))
}

fn wrapped(value: &serde_json::Value) -> Option<(&[serde_json::Value], &serde_json::Value)> {
    fn direct(object: &serde_json::Value) -> Option<&[serde_json::Value]> {
        ITEM_KEYS
            .into_iter()
            .find_map(|name| object.get(name)?.as_array().map(Vec::as_slice))
    }
    direct(value).map(|items| (items, value)).or_else(|| {
        value
            .as_object()?
            .values()
            .find_map(|child| direct(child).map(|items| (items, child)))
    })
}

fn fence(line: &str) -> Option<(u8, usize, &str)> {
    let body = line.trim_start_matches(' ');
    let mark = *body.as_bytes().first()?;
    if line.len() - body.len() > 3 || !matches!(mark, b'`' | b'~') {
        return None;
    }
    let width = body.bytes().take_while(|byte| *byte == mark).count();
    (width >= 3).then(|| (mark, width, body[width..].trim()))
}

pub fn parse(text: &str) -> Result<ReviewReply, String> {
    let mut candidates = Candidates::default();
    let mut last_fence = None;
    let mut last_bare = None;
    let mut section = 0;
    let mut offset = 0;
    let mut block = None;

    for line in text.split_inclusive('\n') {
        let end = offset + line.len();
        if let Some((mark, width, info)) = fence(line) {
            match block {
                Some((open, minimum, json))
                    if mark == open && width >= minimum && info.is_empty() =>
                {
                    if json {
                        let body = &text[section..offset];
                        let _ = candidates.scan(body, true);
                        last_fence = Some(body);
                    }
                    section = end;
                    block = None;
                }
                None if mark != b'`' || !info.contains('`') => {
                    scan_bare(&mut candidates, &mut last_bare, &text[section..offset]);
                    block = Some((
                        mark,
                        width,
                        info.split_whitespace()
                            .next()
                            .is_none_or(|word| word.eq_ignore_ascii_case("json")),
                    ));
                    section = end;
                }
                _ => {}
            }
        }
        offset = end;
    }
    match block {
        None => scan_bare(&mut candidates, &mut last_bare, &text[section..]),
        Some((_, _, true)) => {
            let body = &text[section..];
            let _ = candidates.scan(body, true);
            last_fence = Some(body);
        }
        Some((_, _, false)) => {}
    }
    candidates.finish().or_else(|error| {
        if let Some(source) = last_fence.or(last_bare)
            && source.trim_start().starts_with(['[', '{'])
        {
            repair(source)
        } else {
            Err(error)
        }
    })
}

fn scan_bare<'a>(candidates: &mut Candidates, last_bare: &mut Option<&'a str>, text: &'a str) {
    if let Some(first_unclosed) = candidates.scan(text, false) {
        *last_bare = Some(&text[first_unclosed..]);
        return;
    }
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with(['[', '{']) {
            *last_bare = Some(&text[offset..]);
        }
        offset += line.len();
    }
}

#[derive(Default)]
struct Candidates {
    strong: Option<((bool, usize), ReviewReply)>,
    weak: Option<((bool, usize), ReviewReply)>,
    empty: Option<ReviewReply>,
    fenced_empty: bool,
    saw_json: bool,
    malformed: Option<(bool, String)>,
    order: usize,
}

impl Candidates {
    fn scan(&mut self, text: &str, fenced: bool) -> Option<usize> {
        use serde_json::Value;
        const MAX_FAILED_OPENERS: usize = 128;
        const MAX_FAILED_OPENERS_PER_LINE: usize = 8;

        let mut failed = 0;
        let mut line_failures = 0;
        let mut line_end = 0;
        let mut consumed = 0;
        let mut first_unclosed = None;
        let text = text.trim_end_matches(['\r', '\n']);
        for (index, mark) in text.match_indices(['[', '{', '"']) {
            if index < consumed {
                continue;
            }
            let rest = &text[index..];
            if index >= line_end {
                line_end = index + rest.find('\n').unwrap_or(rest.len()) + 1;
                line_failures = 0;
            }
            if line_failures >= MAX_FAILED_OPENERS_PER_LINE {
                continue;
            }
            if mark == "\""
                && !text[..index]
                    .chars()
                    .next_back()
                    .is_none_or(|ch| ch.is_whitespace() || matches!(ch, ':' | ',' | '[' | '{'))
            {
                continue;
            }
            let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
            let Some(result) = stream.next() else {
                continue;
            };
            let error = match result {
                Ok(value) => {
                    let length = stream.byte_offset();
                    if value.is_string()
                        && !rest[length..].chars().next().is_none_or(|ch| {
                            ch.is_whitespace() || matches!(ch, ',' | ']' | '}' | ':')
                        })
                    {
                        continue;
                    }
                    consumed = index + length;
                    self.accept(&value, fenced);
                    continue;
                }
                Err(error) => error,
            };
            failed += 1;
            line_failures += 1;
            let structured = mark != "\"" && json_opener(rest);
            if mark != "\"" && (fenced || structured || text[..index].trim().is_empty()) {
                let tail = JsonTail::scan(rest);
                let first = rest[1..].trim_start().chars().next();
                let container = matches!((mark, first), ("{", Some('"')) | ("[", Some('{' | '[')));
                let line_start = text[..index]
                    .rsplit('\n')
                    .next()
                    .is_some_and(|line| line.trim().is_empty());
                // Do not accept individual children from an invalid answer
                // envelope. A bad opener in prose cannot claim the reply.
                if container && tail.closed() {
                    consumed = index + tail.end;
                } else if error.is_eof() && structured && (fenced || line_start) {
                    consumed = index + tail.end;
                    first_unclosed.get_or_insert(index);
                }
                if fenced || !self.malformed.as_ref().is_some_and(|(inside, _)| *inside) {
                    self.malformed = Some((fenced, syntax_reason(&error, &tail)));
                }
            }
            if failed == MAX_FAILED_OPENERS {
                break;
            }
        }
        first_unclosed
    }

    fn accept(&mut self, value: &serde_json::Value, fenced: bool) {
        self.saw_json = true;
        let Some((reply, weak)) = candidate(value) else {
            return;
        };
        if reply.items.is_empty() {
            self.fenced_empty |= fenced;
            if reply.coverage.is_some() || self.empty.is_none() {
                self.empty = Some(reply);
            }
            return;
        }
        self.order += 1;
        let rank = (fenced, self.order);
        let slot = if weak {
            &mut self.weak
        } else {
            &mut self.strong
        };
        if slot.as_ref().is_none_or(|(previous, _)| rank > *previous) {
            *slot = Some((rank, reply));
        }
    }

    fn finish(self) -> Result<ReviewReply, String> {
        let weak = if self.fenced_empty { None } else { self.weak };
        if let Some((_, reply)) = self
            .strong
            .into_iter()
            .chain(weak)
            .max_by_key(|(rank, _)| *rank)
        {
            return Ok(reply);
        }
        if let Some(empty) = self.empty {
            return Ok(empty);
        }
        Err(match self.malformed {
            Some((_, reason)) => format!("Malformed JSON in reviewer reply: {reason}"),
            None if self.saw_json => "JSON in reviewer reply contained no readable items".into(),
            None => "No JSON in reviewer reply".into(),
        })
    }
}

fn json_opener(text: &str) -> bool {
    let next = text[1..].trim_start().as_bytes().first().copied();
    if text.starts_with('{') {
        matches!(next, None | Some(b'"' | b'}'))
    } else {
        matches!(
            next,
            None | Some(b'"' | b'[' | b']' | b'{' | b'0'..=b'9' | b'-' | b't' | b'f' | b'n')
        )
    }
}

struct Delimiter {
    close: char,
    start: usize,
    comma: Option<usize>,
    items: usize,
}

struct JsonTail {
    end: usize,
    stack: Vec<Delimiter>,
    in_string: bool,
    escaped: bool,
    mismatch: bool,
}

impl JsonTail {
    fn scan(text: &str) -> Self {
        let mut tail = Self {
            end: text.len(),
            stack: Vec::new(),
            in_string: false,
            escaped: false,
            mismatch: false,
        };
        for (index, byte) in text.bytes().enumerate() {
            if tail.in_string {
                if tail.escaped {
                    tail.escaped = false;
                } else if byte == b'\\' {
                    tail.escaped = true;
                } else if byte == b'"' {
                    tail.in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => tail.in_string = true,
                b'{' | b'[' => tail.stack.push(Delimiter {
                    close: if byte == b'{' { '}' } else { ']' },
                    start: index,
                    comma: None,
                    items: 1,
                }),
                b',' => {
                    if let Some(container) = tail.stack.last_mut() {
                        container.comma = Some(index);
                        container.items += 1;
                    }
                }
                b'}' | b']' => {
                    tail.mismatch =
                        tail.stack.pop().map(|open| open.close) != Some(char::from(byte));
                    if tail.mismatch || tail.stack.is_empty() {
                        tail.end = index + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        tail
    }

    fn closed(&self) -> bool {
        self.stack.is_empty() && !self.mismatch
    }

    fn unclosed(&self) -> Option<&'static str> {
        if self.mismatch {
            return None;
        }
        if self.in_string {
            return Some("unclosed string at end of reply");
        }
        match self.stack.last().map(|open| open.close) {
            Some('}') => Some("unclosed object at end of reply"),
            Some(']') => Some("unclosed array at end of reply"),
            _ => None,
        }
    }
}

fn syntax_reason(error: &serde_json::Error, tail: &JsonTail) -> String {
    match tail.unclosed().filter(|_| error.is_eof()) {
        Some(reason) => format!("{reason} ({error})"),
        None => error.to_string(),
    }
}

fn repair(text: &str) -> Result<ReviewReply, String> {
    use serde_json::Value;
    let text = text.trim();
    let error = match serde_json::from_str::<Value>(text) {
        // Strict scanning already found this JSON, but it did not qualify.
        Ok(_) => {
            return Err("JSON in reviewer reply contained no readable items".into());
        }
        Err(error) => error,
    };
    let tail = JsonTail::scan(text);
    let malformed = || {
        format!(
            "Malformed JSON in reviewer reply: {}",
            syntax_reason(&error, &tail)
        )
    };
    if !text.starts_with(['[', '{']) || !error.is_eof() {
        return Err(malformed());
    }
    let Some(problem) = tail.unclosed() else {
        return Err(malformed());
    };
    let closed_candidate = |prefix: &str, open: &[Delimiter]| {
        let mut repaired = prefix.to_owned();
        repaired.extend(open.iter().rev().map(|open| open.close));
        let value = serde_json::from_str(&repaired).ok()?;
        let (reply, _) = candidate(&value)?;
        (!reply.items.is_empty()).then_some(reply)
    };
    let open_array = tail
        .stack
        .iter()
        .enumerate()
        .find(|(_, open)| open.close == ']');
    let inside_item = open_array.is_some_and(|(index, _)| index + 1 < tail.stack.len());
    if !tail.in_string
        && !inside_item
        && let Some(mut reply) = closed_candidate(text, &tail.stack)
    {
        reply
            .warnings
            .push(format!("Repaired reviewer JSON: {problem}."));
        return Ok(reply);
    }
    // Cut at the outer array item boundary so an incomplete item
    // cannot survive by keeping only some of its fields.
    if let Some((index, array)) = open_array {
        let boundary = array.comma.unwrap_or(array.start + 1);
        if let Some(mut reply) = closed_candidate(&text[..boundary], &tail.stack[..=index]) {
            let item = text[boundary..].trim_start_matches(',').trim_start();
            let title = item.split_once(r#""title""#).and_then(|(_, rest)| {
                let value = rest.trim_start().strip_prefix(':')?.trim_start();
                serde_json::Deserializer::from_str(value)
                    .into_iter::<String>()
                    .next()?
                    .ok()
            });
            let title = title.map_or_else(String::new, |title| {
                format!(" ({:?})", bounded_redaction(&title, 200))
            });
            reply.warnings.push(format!(
                "Repaired reviewer JSON: {problem}. Dropped incomplete array item {}{title}.",
                array.items
            ));
            return Ok(reply);
        }
    }
    Err(malformed())
}

fn candidate(value: &serde_json::Value) -> Option<(ReviewReply, bool)> {
    use serde_json::Value;
    let mut reply = ReviewReply::default();
    let coverage = value.get("coverage");
    let (items, coverage) = if let Some((items, container)) = wrapped(value) {
        reply.more = container.get("more") == Some(&Value::Bool(true));
        (items, container.get("coverage").or(coverage))
    } else if let Some(items) = value.as_array() {
        (items.as_slice(), None)
    } else {
        if weak_item(value) {
            return None;
        }
        reply.items.push(parse_item(value).ok()?);
        return Some((reply, false));
    };
    reply.coverage = coverage.and_then(Coverage::parse);
    let mut strong = false;
    for (index, item) in items.iter().enumerate() {
        match parse_item(item) {
            Ok(read) => {
                strong |= !weak_item(item);
                if reply.items.len() < 32 {
                    reply.items.push(read);
                } else {
                    reply.dropped += 1;
                }
            }
            Err(reason) => {
                reply.skipped += 1;
                if reply.warnings.len() < 32 {
                    let title = item
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|title| !title.is_empty());
                    let label = title.map_or_else(
                        || format!("Item {}", index + 1),
                        |title| format!("Item {:?}", bounded_redaction(title, 200)),
                    );
                    reply.warnings.push(format!("{label}: {reason}."));
                }
            }
        }
    }
    (items.is_empty() || !reply.items.is_empty()).then_some((reply, !strong))
}

fn parse_item(value: &serde_json::Value) -> Result<Item, &'static str> {
    use serde_json::Value;

    let object = value.as_object().ok_or("unreadable item field")?;
    let severity = object
        .get("severity")
        .and_then(Value::as_str)
        .and_then(|severity| {
            serde_json::from_value::<Severity>(severity.to_ascii_lowercase().into()).ok()
        });
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .map(|kind| kind.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|kind| !kind.is_empty())
        .map_or_else(finding_kind, |kind| bounded_redaction(&kind, 40));
    // Preserve irregular fields by normalizing them rather than losing the item.
    let title = object
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .ok_or("unreadable title field")?;
    if !CORE_FIELDS
        .iter()
        .chain(["description", "details"].iter())
        .any(|key| object.contains_key(*key))
    {
        return Err("no severity, detail, evidence or fingerprint");
    }
    let mut evidence: Evidence =
        serde_json::from_value(normalize_evidence(object.get("evidence").cloned()))
            .map_err(|_| "unreadable evidence field")?;
    let detail = match object
        .get("detail")
        .filter(|value| !value.is_null())
        .or_else(|| {
            ["description", "details"]
                .into_iter()
                .filter_map(|name| object.get(name))
                .find(|value| {
                    !value.is_null() && !value.as_str().is_some_and(|text| text.trim().is_empty())
                })
        }) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => shortened(text, 1600),
        Some(other) => shortened(&other.to_string(), 1600),
    };
    match &mut evidence {
        Evidence::Text(text) => *text = shortened(text, 1000),
        Evidence::Locations(locations) => {
            locations.truncate(16);
            for location in locations {
                location.path = bounded_redaction(&location.path, 512);
            }
        }
    }
    Ok(Item {
        kind,
        severity: severity.unwrap_or(Severity::Medium),
        unrated: severity.is_none(),
        title: shortened_title(title),
        detail,
        evidence,
        fingerprint: normalize_fingerprint(object.get("fingerprint"), title),
        original_fingerprint: object
            .get("fingerprint")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned),
    })
}

/// Keep a list made only of locations as locations. Anything else becomes
/// text, one entry per line, so a mixed list never costs the item.
fn normalize_evidence(evidence: Option<serde_json::Value>) -> serde_json::Value {
    use serde_json::Value;

    fn location(entry: &Value) -> Option<Value> {
        let object = entry.as_object()?;
        let path = object.get("path")?.as_str()?;
        let line = match object.get("line") {
            Some(Value::Number(line)) => line.as_u64(),
            Some(Value::String(line)) => line.trim().parse().ok(),
            _ => None,
        };
        let mut location = serde_json::Map::new();
        location.insert("path".into(), Value::String(path.to_owned()));
        if let Some(line) = line {
            location.insert("line".into(), Value::from(line));
        }
        Some(Value::Object(location))
    }

    fn line(entry: &Value) -> String {
        match (location(entry), entry) {
            (Some(location), _) => match location.get("line") {
                Some(line) => format!("{}:{line}", location["path"].as_str().unwrap_or_default()),
                None => location["path"].as_str().unwrap_or_default().to_owned(),
            },
            (None, Value::String(text)) => text.clone(),
            (None, other) => other.to_string(),
        }
    }

    match evidence {
        None | Some(Value::Null) => Value::String(String::new()),
        Some(Value::String(text)) => Value::String(text),
        Some(Value::Array(entries)) => {
            let locations: Vec<Value> = entries.iter().filter_map(location).collect();
            if locations.len() == entries.len() {
                Value::Array(locations)
            } else {
                Value::String(entries.iter().map(line).collect::<Vec<_>>().join("\n"))
            }
        }
        Some(other) => Value::String(line(&other)),
    }
}

/// A usable fingerprint: the reviewer's, with other characters replaced, or
/// one derived from the title when it gave none.
fn fingerprint_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn fingerprint_chars(original: &str) -> String {
    original
        .trim()
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte) {
                byte as char
            } else {
                '-'
            }
        })
        .collect()
}

fn clean_fingerprint(original: &str, legacy: bool) -> String {
    let clean = fingerprint_chars(original);
    if clean.len() > 128 || legacy && clean != original {
        let suffix = format!("-{:016x}", fingerprint_hash(original));
        format!("{}{suffix}", head(&clean, 128 - suffix.len()))
    } else {
        clean
    }
}

fn normalize_fingerprint(fingerprint: Option<&serde_json::Value>, title: &str) -> String {
    fingerprint
        .and_then(serde_json::Value::as_str)
        .filter(|original| !original.trim().is_empty())
        .map_or_else(
            || format!("title-{:016x}", fingerprint_hash(title)),
            |original| clean_fingerprint(original, false),
        )
}

impl Item {
    /// The severity, when the reviewer gave one.
    pub fn rating(&self) -> Option<Severity> {
        (!self.unrated).then_some(self.severity)
    }

    /// What was reported, as one text.
    fn text(&self) -> String {
        let parts = [&self.title, &self.detail, &self.evidence.to_string()];
        let parts = parts.into_iter().filter(|part| !part.is_empty());
        parts.map(String::as_str).collect::<Vec<_>>().join("\n\n")
    }

    /// The fingerprint as a reviewer sees it: its own spelling, where that is
    /// safe to show.
    pub fn shown_fingerprint(&self) -> String {
        let original = self.original_fingerprint.as_ref();
        let shown = original.filter(|original| original.len() <= 200);
        bounded_redaction(shown.unwrap_or(&self.fingerprint), 200)
    }

    pub fn same_fingerprint(&self, other: &Self) -> bool {
        match (&self.original_fingerprint, &other.original_fingerprint) {
            (Some(left), Some(right)) => {
                left == right
                    || *left == other.shown_fingerprint()
                    || *right == self.shown_fingerprint()
            }
            (Some(original), None) => {
                self.fingerprint == other.fingerprint
                    || clean_fingerprint(original, true) == other.fingerprint
                    || other.fingerprint == head(&fingerprint_chars(original), 128)
            }
            (None, Some(_)) => other.same_fingerprint(self),
            (None, None) => self.fingerprint == other.fingerprint,
        }
    }
}

fn shortened_title(title: &str) -> String {
    const LIMIT: usize = 200;
    let title = bounded_redaction(title, usize::MAX);
    if title.chars().count() <= LIMIT {
        return title;
    }
    let mut kept: String = title.chars().take(LIMIT - CUT.len()).collect();
    kept.push_str(CUT);
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Level;

    const ITEM: &str =
        r#"{"severity":"high","title":"T","detail":"D","evidence":"E","fingerprint":"id"}"#;

    fn assert_only_real_item(text: &str) {
        let reply = parse(text).unwrap();
        assert_eq!(reply.items.len(), 1);
        assert_eq!(reply.items[0].fingerprint, "id");
    }

    #[test]
    fn python_fence_is_ignored() {
        assert_only_real_item(&format!(
            "```json\n[{ITEM}]\n```\n```python\nitems = []\nexample = {{\"title\":\"Python\",\"detail\":\"Ignored\"}}\n```"
        ));
        assert!(parse("```python\nitems = []\n```").is_err());
    }

    #[test]
    fn fenced_items_win_over_empty_prose() {
        assert_only_real_item(&format!("```json\n[{ITEM}]\n```\nAn empty array is []."));
    }

    #[test]
    fn bare_items_win_over_empty_prose() {
        assert_only_real_item(&format!("[{ITEM}]\nAn empty array is []."));
    }

    #[test]
    fn a_fenced_empty_reply_survives_code_like_prose() {
        let reply = parse("`args[0]` is bounds-checked. No findings.\n```JSON\n[]\n```").unwrap();
        assert!(reply.items.is_empty() && reply.warnings.is_empty());
    }

    #[test]
    fn unrelated_quoted_object_does_not_replace_items() {
        assert_only_real_item(&format!(
            r#"[{ITEM}] Example: {{"title":"my-app","version":"1.0"}}"#
        ));
    }

    #[test]
    fn the_last_items_bearing_fence_wins() {
        assert_only_real_item(&format!(
            "Example:\n```json\n{{\"title\":\"Example\",\"severity\":\"high\"}}\n```\nAnswer:\n```\n[{ITEM}]\n```\n```json\n[]\n```"
        ));
    }

    #[test]
    fn reads_nested_items() {
        assert_only_real_item(&format!(r#"{{"review":{{"findings":[{ITEM}]}}}}"#));
    }

    #[test]
    fn a_description_alone_is_valid_detail() {
        let reply = parse(r#"[{"title":"X","description":"Explanation"}]"#).unwrap();
        assert_eq!(reply.items[0].detail, "Explanation");
        let reply =
            parse(r#"[{"title":"Y","detail":null,"details":"Other explanation"}]"#).unwrap();
        assert_eq!(reply.items[0].detail, "Other explanation");
    }

    #[test]
    fn no_json_is_a_review_error() {
        assert!(parse("No JSON here.").unwrap_err() == "No JSON in reviewer reply");
    }

    #[test]
    fn an_empty_array_alone_is_a_success() {
        assert!(parse("[]").unwrap().items.is_empty());
    }

    #[test]
    fn closed_and_unterminated_json_fences_keep_the_answer() {
        for input in [
            format!(
                "```json\n[{ITEM}]\n```\n{}",
                r#"{"title":"Bare","severity":"high"}"#
            ),
            format!("```JSON title=x\r\n[{ITEM}]\r\n```\r\n"),
            format!("````json\n```\n[{ITEM}]\n````"),
            format!("```json\n[{ITEM}]"),
        ] {
            assert_only_real_item(&input);
        }
        for language in ["json5", "jsonc", "python"] {
            assert!(parse(&format!("```{language}\n[{ITEM}]\n```")).is_err());
        }
    }

    #[test]
    fn bare_json_survives_unmatched_quotes_in_prose() {
        assert_only_real_item(&format!(r#"The 5" case [{ITEM}]"#));
        assert_only_real_item(&format!(r#"The "unusual case [{ITEM}]"#));
    }

    #[test]
    fn unmatched_prose_openers_do_not_consume_later_answers() {
        for prose in [
            "The range [0, 5) is off by one.",
            "The 5\" case is special.",
        ] {
            assert_only_real_item(&format!("{prose}\n[{ITEM}]"));
            assert_only_real_item(&format!("{prose}\n```json\n[{ITEM}]\n```"));
        }
    }

    #[test]
    fn weak_schema_fragments_do_not_override_an_explicit_fenced_empty_answer() {
        let schema = r#"{"title":"Finding","description":"A schema fragment"}"#;
        assert!(parse(schema).is_err());
        for reply in [
            format!("{schema}\n```json\n[]\n```"),
            format!("[{schema}]\n```json\n[]\n```"),
            format!("```json\n`[]`\n```\n```json\n[{schema}]\n```"),
        ] {
            assert!(parse(&reply).unwrap().items.is_empty());
        }
    }

    #[test]
    fn repairs_only_missing_closers() {
        let reply = parse(&format!(r#"{{"items":[{ITEM}]"#)).unwrap();
        assert_eq!(reply.items[0].fingerprint, "id");
        assert!(reply.warnings[0].contains("unclosed object"));
        let truncated =
            format!("```json\n[null,{ITEM},{ITEM},{{\"title\":\"Broken\",\"detail\":\"Text\n```");
        let reply = parse(&truncated).unwrap();
        assert_eq!(reply.items.len(), 2);
        assert!(
            reply
                .warnings
                .iter()
                .any(|warning| warning.contains("Dropped incomplete array item 4"))
        );
        assert!(
            parse(r#"{"coverage":null,"findings":["#)
                .unwrap_err()
                .starts_with("Malformed JSON")
        );
        let error = parse(r#"{"findings":[{"id":}]}"#).unwrap_err();
        assert!(error.starts_with("Malformed JSON") && error.contains("expected value"));
        assert!(
            parse(r#"{"findings":[],"coverage":"#)
                .unwrap_err()
                .contains("unclosed object")
        );
    }

    #[test]
    fn repair_drops_an_item_that_is_missing_its_closing_delimiter() {
        let cut = r#"{"title":"Cut","severity":"high""#;
        for text in [
            format!("[{ITEM},{cut}"),
            format!("Answer:\n[\n{ITEM},\n{cut}"),
        ] {
            let reply = parse(&text).unwrap();
            assert_eq!(reply.items.len(), 1);
            assert!(reply.warnings[0].contains(r#"Dropped incomplete array item 2 ("Cut")"#));
        }
        assert!(
            parse(&format!("[{cut}"))
                .unwrap_err()
                .starts_with("Malformed JSON")
        );
    }

    #[test]
    fn repair_starts_at_the_unclosed_bare_array_even_with_items_at_column_zero() {
        let reply = parse(&format!(
            "Review follows:\n[\n{ITEM},\n{ITEM},\n{{\"title\":\"Cut"
        ))
        .unwrap();
        assert_eq!(reply.items.len(), 2);
        assert!(reply.warnings[0].contains("Dropped incomplete array item 3"));
    }

    #[test]
    fn scan_caps_failed_openers_in_an_adversarial_reply() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let reply = "[\n".repeat(32 * 1024);
        assert!(parse(&reply).is_err());
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_only_real_item(&format!("{}\n[{ITEM}]", "[)".repeat(64)));
    }

    #[test]
    fn bare_arrays_keep_readable_items_and_warn_about_the_rest() {
        let reply = parse(&format!(r#"[{ITEM},{{"title":"X","version":"1.0"}}]"#)).unwrap();
        assert_eq!(reply.items.len(), 1);
        assert_eq!(reply.skipped, 1);
        assert_eq!(
            reply.warnings,
            [r#"Item "X": no severity, detail, evidence or fingerprint."#]
        );
    }

    #[test]
    fn reads_kinds_and_coverage_and_accepts_older_replies() {
        let reply = parse_structured(&serde_json::json!({
            "items": [
                {"kind":"note","severity":null,"title":"N","detail":"D","evidence":null,"fingerprint":null},
                {"kind":"finding","severity":"high","title":"F","detail":"D","evidence":"E","fingerprint":"f"},
                {"kind":"later kind","severity":"low","title":"L","detail":"D","evidence":"E","fingerprint":"l"}
            ],
            "coverage": {"level":"partial","reason":"One file\nwas too long."}
        }))
        .unwrap();
        let kinds = |reply: &ReviewReply| {
            reply
                .items
                .iter()
                .map(|item| (item.kind.clone(), item.rating()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(&reply),
            [
                ("note".into(), None),
                ("finding".into(), Some(Severity::High)),
                ("later kind".into(), Some(Severity::Low)),
            ]
        );
        assert_eq!(
            reply.coverage,
            Some(Coverage {
                level: Level::Partial,
                reason: Some("One file was too long.".into())
            })
        );

        let old = parse(&format!(r#"{{"findings":[{ITEM}],"rechecks":[]}}"#)).unwrap();
        assert_eq!(kinds(&old), [("finding".into(), Some(Severity::High))]);
        assert_eq!(old.coverage, None);

        let nothing =
            parse(r#"{"items":[],"coverage":{"level":"none","reason":null}} No items: []"#)
                .unwrap();
        assert_eq!(nothing.coverage.unwrap().level, Level::None);
        let other = parse(r#"{"items":[],"coverage":{"level":"most"}}"#).unwrap();
        assert_eq!(other.coverage.unwrap().level, Level::Unknown);
    }

    #[test]
    fn the_reply_schema_is_strict() {
        fn strict(schema: &serde_json::Value) {
            if let Some(properties) = schema["properties"].as_object() {
                let names: std::collections::BTreeSet<_> =
                    properties.keys().map(String::as_str).collect();
                let required = schema["required"].as_array().unwrap();
                assert_eq!(
                    names,
                    required.iter().filter_map(|name| name.as_str()).collect()
                );
                assert_eq!(schema["additionalProperties"], false);
                properties.values().for_each(strict);
            }
            if schema["items"].is_object() {
                strict(&schema["items"]);
            }
            for option in schema["anyOf"].as_array().into_iter().flatten() {
                strict(option);
            }
        }
        strict(&reply_schema());
    }

    #[test]
    fn marks_what_storage_cuts() {
        let reply = serde_json::json!([{
            "title": "t".repeat(300), "detail": "d".repeat(2000), "evidence": "e".repeat(2000)
        }]);
        let item = parse(&reply.to_string()).unwrap().items.remove(0);
        let Evidence::Text(evidence) = &item.evidence else {
            panic!("text evidence stays text");
        };
        for (text, length) in [(&item.title, 200), (&item.detail, 1600), (evidence, 1000)] {
            assert_eq!(text.len(), length);
            assert!(text.ends_with(" (cut)"));
        }
    }

    #[test]
    fn an_older_build_can_read_an_item_without_severity() {
        let reply = r#"{"items":[{"kind":"note","title":"N","detail":"D","fingerprint":"n"}]}"#;
        let item = parse(reply).unwrap().items.remove(0);
        let stored = serde_json::to_value(&item).unwrap();
        assert_eq!(stored["severity"], "medium");
        assert_eq!(stored["kind"], "note");
        let read: Item = serde_json::from_value(stored).unwrap();
        assert_eq!(read.rating(), None);
        let old = serde_json::json!({
            "severity":"low","title":"T","detail":"D","evidence":"E","fingerprint":"f"
        });
        let read: Item = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(
            (read.kind.as_str(), read.rating()),
            ("finding", Some(Severity::Low))
        );
        assert_eq!(serde_json::to_value(&read).unwrap(), old);
    }

    #[test]
    fn keeps_fingerprintless_items_and_names_rejected_fields() {
        for text in [
            r#"{"title":"Bare","detail":"D"}"#,
            r#"{"title":"Bare","severity":42}"#,
        ] {
            let item = parse(text).unwrap().items.remove(0);
            assert_eq!(item.rating(), None);
            assert!(item.fingerprint.starts_with("title-"));
        }
        let reply =
            parse(r#"{"findings":[null,{"title":false,"severity":"high"},{"title":"Kept","severity":{}}]}"#)
                .unwrap();
        assert_eq!(reply.items.len(), 1);
        assert_eq!(reply.items[0].rating(), None);
        assert_eq!(
            reply.warnings,
            [
                "Item 1: unreadable item field.",
                "Item 2: unreadable title field.",
            ]
        );
    }

    #[test]
    fn fingerprints_keep_distinct_originals_after_cleanup_or_truncation() {
        let normal = |key: &str| normalize_fingerprint(Some(&serde_json::json!(key)), "Title");
        assert_eq!(normal("a-b"), "a-b");
        assert_eq!(normal("a/b"), normal("a b"));
        let item = |key: &str| {
            parse(
                &serde_json::json!({
                    "title":"T", "fingerprint":key
                })
                .to_string(),
            )
            .unwrap()
            .items
            .remove(0)
        };
        assert!(!item("a/b").same_fingerprint(&item("a b")));
        let path = "src/c.rs: loose";
        let original = item(path);
        assert_eq!(original.fingerprint, "src-c.rs:-loose");
        let mut legacy = item(path);
        legacy.original_fingerprint = None;
        legacy.fingerprint = clean_fingerprint(path, true);
        assert!(original.same_fingerprint(&legacy));
        legacy.fingerprint = "src-c.rs:-loose".into();
        assert!(original.same_fingerprint(&legacy));
        let prefix = "a".repeat(128);
        let first = normal(&format!("{prefix}x"));
        let second = normal(&format!("{prefix}y"));
        assert_ne!(first, second);
        assert_eq!(first.len(), 128);
        assert_eq!(first, normal(&format!("{prefix}x")));
    }

    #[test]
    fn keeps_items_whose_fields_have_other_shapes() {
        // Locations and a text note in one list.
        let mixed = r#"[{"severity":"low","title":"No rows","detail":"D",
            "evidence":[{"path":"src/table.rs","line":40},{"path":"tests/table.rs","line":"12"},
                "Reproduced: (render (rows 0)) => panic"],
            "fingerprint":"no-rows"}]"#;
        let items = parse(mixed).unwrap().items;
        assert_eq!(items.len(), 1);
        let Evidence::Text(text) = &items[0].evidence else {
            panic!("mixed evidence becomes text");
        };
        assert_eq!(
            text,
            "src/table.rs:40\ntests/table.rs:12\nReproduced: (render (rows 0)) => panic"
        );

        let locations = r#"[{"severity":"high","title":"T","detail":"D",
            "evidence":[{"path":"a.rs","line":"12"},{"path":"b.rs"}],"fingerprint":"id"}]"#;
        let items = parse(locations).unwrap().items;
        assert!(matches!(&items[0].evidence, Evidence::Locations(list) if list.len() == 2));

        // No detail, an object as evidence, and a fingerprint with other characters.
        let loose = r#"[{"severity":"medium","title":"Loose fields",
            "evidence":{"path":"c.rs","line":3},"fingerprint":"src/c.rs: loose fields"}]"#;
        let items = parse(loose).unwrap().items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].detail, "");
        assert_eq!(items[0].fingerprint, "src-c.rs:-loose-fields");
        assert!(matches!(&items[0].evidence, Evidence::Text(text) if text == "c.rs:3"));

        // A missing fingerprint is derived from the title and is stable.
        let derived = |title: &str| {
            let reply = format!(r#"[{{"severity":"low","title":"{title}"}}]"#);
            parse(&reply).unwrap().items.remove(0).fingerprint
        };
        assert_eq!(derived("Same title"), derived("Same title"));
        assert_ne!(derived("Same title"), derived("Other title"));
        assert!(derived("Same title").starts_with("title-"));

        // An item still needs a title.
        assert!(parse(r#"[{"severity":"low","title":" ","fingerprint":"x"}]"#).is_err());
    }
}
