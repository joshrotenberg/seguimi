//! The turns of a session as events: a prompt, a turn's start, a tool, a
//! turn's end. One record at a time goes in and the events it makes come
//! out, so the same steps serve a replay of a whole file and a live follow.
//!
//! Claude Code writes one assistant record for each content block. The
//! records of one message share its id and its `stop_reason`: `tool_use`
//! while the turn goes on, `end_turn` or another reason for the message that
//! ends it. The ending message can span several records, so its end is held
//! until a record of another message, a user record, a system record or a
//! short silence shows that it is complete. A tool result with `toolEndsTurn`
//! ends a turn without another message.
//!
//! A prompt is a user record. One that the user sends during a turn is an
//! attachment of type `queued_command` instead.
//!
//! Codex writes `task_started` when a turn begins and `task_complete`, with
//! the last message, when it ends. `turn_aborted` ends an interrupted turn.

use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde_json::Value;

use crate::session::Provider;

/// One thing that happened in a session. `at` is the time on the record, in
/// milliseconds since 1970, when the record has one.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// A prompt was written. `during` is the turn it was sent into, when one
    /// was open.
    Prompt {
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Short first line for display.
        head: String,
        /// Turn already open when the prompt arrived.
        during: Option<usize>,
        /// The prompt without the reminders and tags the harness wraps it
        /// in.
        text: String,
        /// The first of those tags.
        tag: Option<String>,
        /// How Claude Code's process was started.
        entrypoint: Option<String>,
    },
    /// `trigger` is what Codex says started the turn, such as `composer`
    /// or `exec`.
    Started {
        /// One-based turn number.
        n: usize,
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Codex trigger, when reported.
        trigger: Option<String>,
    },
    /// `input` is what the tool was called with, as JSON or as text.
    Tool {
        /// Native tool name.
        name: String,
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Arguments recorded for the call.
        input: Option<String>,
        /// Native call ID for pairing the call with its result.
        id: Option<String>,
    },
    /// A native tool call returned a result.
    ToolResult {
        /// Native call ID.
        id: String,
        /// Result text or JSON when the transcript carries it.
        output: Option<String>,
    },
    /// Text the model wrote between tool calls, before its answer.
    Note {
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Assistant text before the answer.
        text: String,
    },
    /// The turn finished. `text` is its answer, when it has one. `seen` is
    /// when the follower read the end, in a live follow.
    Ended {
        /// One-based turn number.
        n: usize,
        /// Native completion reason.
        reason: String,
        /// Final answer, if recorded.
        text: Option<String>,
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Elapsed seconds when the start and end are known.
        took_s: Option<f64>,
        /// When a live follower observed the end.
        seen: Option<SystemTime>,
    },
    /// The provider recorded an interrupted turn.
    Interrupted {
        /// One-based turn number.
        n: usize,
        /// Native interruption reason.
        reason: String,
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Elapsed seconds when the start and interruption are known.
        took_s: Option<f64>,
    },
}

/// What a file has held so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Counts {
    /// Turns started.
    pub turns: usize,
    /// Turns that completed.
    pub ended: usize,
    /// Turns that were interrupted.
    pub interrupted: usize,
    /// Ends with no open turn, and Codex starts over an open one.
    pub stray: usize,
    /// Prompts sent while a turn was open.
    pub steers: usize,
    /// A turn is open now.
    pub open: bool,
    /// A prompt is recorded and nothing has answered it yet.
    pub pending: bool,
}

/// A time as a record writes it, `2026-11-28T15:57:33.123Z`, in
/// milliseconds since 1970.
pub(crate) fn instant(text: &str) -> Option<i64> {
    parse_instant::<3>(text)
}

/// Parse a provider's UTC record timestamp to nanoseconds since the Unix epoch.
pub fn record_timestamp_ns(text: &str) -> Option<i64> {
    parse_instant::<9>(text)
}

fn parse_instant<const DIGITS: usize>(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let shape = b"dddd-dd-ddTdd:dd:dd";
    if bytes.len() < shape.len() + 1
        || !shape.iter().zip(bytes).all(|(shape, byte)| match shape {
            b'd' => byte.is_ascii_digit(),
            other => byte == other,
        })
    {
        return None;
    }
    let number = |from: usize, to: usize| text[from..to].parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let rest = text[19..].strip_suffix('Z')?;
    let fraction = match rest.strip_prefix('.') {
        None if rest.is_empty() => 0,
        Some(fraction) if !fraction.is_empty() && fraction.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{fraction:0<DIGITS$}")[..DIGITS]
                .parse::<i64>()
                .ok()?
        }
        _ => return None,
    };
    // Days from a date, by Howard Hinnant's algorithm.
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted = (month + 9) % 12;
    let day_of_year = (153 * shifted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = ((days * 24 + hour) * 60 + minute) * 60 + second;
    i64::try_from(i128::from(seconds) * 10_i128.pow(DIGITS as u32) + i128::from(fraction)).ok()
}

/// The first line of a text that has anything on it, cut to 80 characters.
fn head(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    cut(line, 80)
}

/// A line cut to `units` UTF-16 code units, with `...` when it was longer.
/// The scripts count that way, so a character outside the basic plane, as
/// most emoji are, counts as two. One that the cut would split is shown as
/// `?`, as the scripts print it.
pub(crate) fn cut(line: &str, units: usize) -> String {
    if line.encode_utf16().count() <= units {
        return line.to_owned();
    }
    let mut kept = String::new();
    let mut used = 0;
    for c in line.chars() {
        if used + c.len_utf16() > units {
            if used < units {
                kept.push('?');
            }
            break;
        }
        used += c.len_utf16();
        kept.push(c);
    }
    kept + "..."
}

/// Strip leading wrapper reminders while leaving markup in the user's own text
/// and command arguments intact.
fn without_reminders(said: &str) -> &str {
    let mut plain = trim(said);
    while let Some((_, rest)) = plain
        .strip_prefix("<system-reminder>")
        .and_then(|text| text.split_once("</system-reminder>"))
    {
        plain = trim(rest);
    }
    plain
}

/// Decode Claude's known harness records and slash commands. Other markup
/// can be part of a user's prompt and is preserved.
fn claude_prompt_source(said: &str, details: bool) -> (Option<String>, String) {
    let plain = without_reminders(said);
    if plain.is_empty() {
        return (Some("system-reminder".to_owned()), String::new());
    }
    // A slash command record starts with its command tags in either order.
    // Built-in session commands such as `/compact` or `/model` are not the
    // user's task, so they are tagged and leave the latest ask alone.
    if let Some((command, args)) = claude_command(plain) {
        let builtin = CLAUDE_SESSION_COMMANDS.contains(&command.trim_start_matches('/'));
        let tag = builtin.then(|| "session-command".to_owned());
        let text = if !details {
            String::new()
        } else if args.is_empty() {
            command.to_owned()
        } else {
            format!("{command} {args}")
        };
        return (tag, text);
    }
    let tag = plain
        .strip_prefix('<')
        .and_then(|opening| opening.split_once('>'))
        .and_then(|(opening, _)| opening.split_ascii_whitespace().next())
        .filter(|tag| CLAUDE_HARNESS.contains(tag));
    let Some(tag) = tag else {
        return (
            None,
            if details {
                plain.to_owned()
            } else {
                String::new()
            },
        );
    };
    if !details {
        return (Some(tag.to_owned()), String::new());
    }
    let summary = plain.find("<summary>").and_then(|start| {
        let inner = &plain[start + "<summary>".len()..];
        inner
            .find("</summary>")
            .map(|end| trim(&inner[..end]).to_owned())
    });
    let text = summary.unwrap_or_else(|| {
        // Each tag becomes a space, and runs of white space one space.
        let mut out = String::new();
        let mut rest = plain;
        while let Some(open) = rest.find('<') {
            match rest[open + 1..].find('>') {
                Some(close) if close > 0 => {
                    out.push_str(&rest[..open]);
                    out.push(' ');
                    rest = &rest[open + close + 2..];
                }
                _ => {
                    out.push_str(&rest[..=open]);
                    rest = &rest[open + 1..];
                }
            }
        }
        out.push_str(rest);
        out.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
    });
    (Some(tag.to_owned()), text)
}

/// A text without the white space at its ends, as the scripts trim: a
/// non-breaking space is not white space and stays.
fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| {
        c.is_whitespace() && !matches!(c, '\u{a0}' | '\u{2007}' | '\u{202f}')
    })
}

/// A value is set unless it is missing, null or false.
fn truthy(value: Option<&Value>) -> bool {
    !matches!(value, None | Some(Value::Null | Value::Bool(false)))
}

fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

/// The text of a string or of the text blocks in a list.
fn said(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(said) => Some(said.clone()),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|block| text(block.get("type")) == Some("text"))
                .filter_map(|block| text(block.get("text")))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

/// Whether Claude Code ends the turn at this tool result. It goes on after an
/// error.
fn tool_ends_turn(record: &Value, content: Option<&Value>) -> bool {
    truthy(record.get("toolEndsTurn"))
        && !content
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|block| truthy(block.get("is_error")))
}

struct Open {
    n: usize,
    started: Option<i64>,
    codex_prompt_seen: bool,
}

struct Pending {
    at: Option<i64>,
    offset: Option<u64>,
    /// An assistant record has come after it.
    followed: bool,
}

/// The end of a Claude Code turn that may not be complete yet.
struct Ending {
    message: Option<String>,
    reason: String,
    texts: Vec<String>,
    at: Option<i64>,
    seen: Option<SystemTime>,
}

/// The state between records.
pub(crate) struct Steps {
    provider: Provider,
    details: bool,
    line_offset: Option<u64>,
    started_offset: Option<u64>,
    turns: usize,
    ended: usize,
    interrupted: usize,
    stray: usize,
    steers: usize,
    open: Option<Open>,
    pending: Option<Pending>,
    /// Claude Code: the prompts since the last assistant record, and whether
    /// each was a queued one.
    unanswered: Vec<(bool, String)>,
    ending: Option<Ending>,
    /// Codex: the final answer, for a `task_complete` that carries none.
    last: Option<String>,
    /// The directory in the latest record that names one.
    cwd: Option<PathBuf>,
}

impl Steps {
    pub(crate) fn new(provider: Provider) -> Self {
        Steps {
            provider,
            details: true,
            line_offset: None,
            started_offset: None,
            turns: 0,
            ended: 0,
            interrupted: 0,
            stray: 0,
            steers: 0,
            open: None,
            pending: None,
            unanswered: Vec::new(),
            ending: None,
            last: None,
            cwd: None,
        }
    }

    pub(crate) fn for_turn_starts(provider: Provider) -> Self {
        Self {
            details: false,
            ..Self::new(provider)
        }
    }

    fn record_time(&self, record: &Value) -> Option<i64> {
        let stamp = text(record.get("timestamp"))?;
        if self.details {
            instant(stamp)
        } else {
            record_timestamp_ns(stamp)
        }
    }

    pub(crate) fn counts(&self) -> Counts {
        Counts {
            turns: self.turns,
            ended: self.ended,
            interrupted: self.interrupted,
            stray: self.stray,
            steers: self.steers,
            open: self.open.is_some(),
            pending: self.open.is_none()
                && self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| !pending.followed),
        }
    }

    /// The open turn's number.
    pub(crate) fn open_turn(&self) -> Option<usize> {
        self.open.as_ref().map(|open| open.n)
    }

    pub(crate) fn has_ending(&self) -> bool {
        self.ending.is_some()
    }

    pub(crate) fn mark_seen(&mut self, now: SystemTime) {
        if let Some(ending) = &mut self.ending
            && ending.seen.is_none()
        {
            ending.seen = Some(now);
        }
    }

    fn start(&mut self, at: Option<i64>, trigger: Option<String>, events: &mut Vec<Event>) {
        let n = self.turns + 1;
        // A prompt that the turn before answered did not start this one.
        let pending = self.pending.take().filter(|pending| !pending.followed);
        let started = pending.as_ref().and_then(|pending| pending.at).or(at);
        self.started_offset = pending
            .and_then(|pending| pending.offset)
            .or(self.line_offset);
        self.turns = n;
        self.open = Some(Open {
            n,
            started,
            codex_prompt_seen: false,
        });
        events.push(Event::Started {
            n,
            at: started,
            trigger,
        });
    }

    /// Ends the open turn. An end with no open turn is counted as stray.
    fn close(
        &mut self,
        event: impl FnOnce(usize, Option<f64>) -> Event,
        at: Option<i64>,
        events: &mut Vec<Event>,
    ) -> bool {
        self.ending = None;
        match self.open.take() {
            Some(open) => {
                let took_s = open.started.zip(at).map(|(from, to)| {
                    let units = if self.details {
                        1000.0
                    } else {
                        1_000_000_000.0
                    };
                    (i128::from(to) - i128::from(from)) as f64 / units
                });
                events.push(event(open.n, took_s));
                true
            }
            None => {
                self.stray += 1;
                false
            }
        }
    }

    /// Ends the turn whose end was held. Called on a record of another
    /// message, on a silence, and at the end of a replay.
    pub(crate) fn flush(&mut self, events: &mut Vec<Event>) {
        if let Some(ending) = self.ending.take() {
            let Ending {
                reason,
                texts,
                at,
                seen,
                ..
            } = ending;
            let text = self.details.then(|| texts.join("\n\n"));
            if self.close(
                |n, took_s| Event::Ended {
                    n,
                    reason,
                    text,
                    at,
                    took_s,
                    seen,
                },
                at,
                events,
            ) {
                self.ended += 1;
            }
        }
    }

    /// What one line of the file makes happen.
    pub(crate) fn line(&mut self, line: &str, events: &mut Vec<Event>) {
        // A cheap test before parsing. Both CLIs write compact JSON.
        let relevant = match self.provider {
            Provider::Claude => [
                r#""type":"assistant""#,
                r#""type":"user""#,
                r#""type":"system""#,
                r#""type":"queued_command""#,
            ]
            .iter()
            .any(|kind| line.contains(kind)),
            Provider::Codex => {
                line.contains(r#""event_msg""#)
                    || line.contains(r#""response_item""#)
                    || line.contains(r#""turn_context""#)
            }
        };
        if !relevant {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match self.provider {
            Provider::Claude => self.claude(&record, events),
            Provider::Codex => self.codex(&record, events),
        }
    }

    pub(crate) fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    fn note_cwd(&mut self, cwd: Option<&Value>) {
        if let Some(cwd) = text(cwd).map(Path::new)
            && cwd.is_absolute()
            && self.cwd.as_deref() != Some(cwd)
        {
            self.cwd = Some(cwd.to_owned());
        }
    }

    pub(crate) fn line_at(&mut self, line: &str, offset: u64, events: &mut Vec<Event>) {
        self.line_offset = Some(offset);
        self.line(line, events);
    }

    pub(crate) fn context_offset(&self) -> Option<u64> {
        if self.open.is_none()
            && let Some(pending) = &self.pending
            && !pending.followed
        {
            return pending.offset;
        }
        self.started_offset
    }

    fn claude(&mut self, record: &Value, events: &mut Vec<Event>) {
        if truthy(record.get("isSidechain")) {
            return;
        }
        self.note_cwd(record.get("cwd"));
        let message = record.get("message");
        let content = message.and_then(|message| message.get("content"));
        let at = self.record_time(record);
        match text(record.get("type")) {
            Some("assistant") => {
                let id = message
                    .and_then(|message| text(message.get("id")))
                    .map(str::to_owned);
                let stop = message.and_then(|message| message.get("stop_reason"));
                let blocks = content
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let of = |kind: &str, key: &str| -> Vec<String> {
                    blocks
                        .iter()
                        .filter(|block| text(block.get("type")) == Some(kind))
                        .filter_map(|block| text(block.get(key)).map(str::to_owned))
                        .collect()
                };
                if self
                    .ending
                    .as_ref()
                    .is_some_and(|ending| ending.message != id)
                {
                    self.flush(events);
                }
                if self.open.is_none() {
                    self.start(at, None, events);
                }
                self.unanswered.clear();
                // A prompt sent during a turn has now had an assistant record.
                if let Some(pending) = &mut self.pending {
                    pending.followed = true;
                }
                let ends = match stop {
                    None | Some(Value::Null | Value::Bool(false)) => None,
                    Some(Value::String(reason))
                        if matches!(reason.as_str(), "tool_use" | "pause_turn") =>
                    {
                        None
                    }
                    Some(Value::String(reason)) => Some(reason.clone()),
                    Some(other) => Some(other.to_string()),
                };
                // Tools and notes, in the order of the blocks. Text in the
                // ending message is the answer and not a note.
                if self.details {
                    for block in blocks {
                        match text(block.get("type")) {
                            Some("tool_use") => events.push(Event::Tool {
                                name: text(block.get("name")).unwrap_or_default().to_owned(),
                                at,
                                id: text(block.get("id")).map(str::to_owned),
                                input: block
                                    .get("input")
                                    .filter(|input| !input.is_null())
                                    .map(Value::to_string),
                            }),
                            Some("text") if ends.is_none() => {
                                if let Some(note) =
                                    text(block.get("text")).filter(|note| !trim(note).is_empty())
                                {
                                    events.push(Event::Note {
                                        at,
                                        text: note.to_owned(),
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if let Some(reason) = ends {
                    let ending = self.ending.get_or_insert_with(|| Ending {
                        message: id,
                        reason: String::new(),
                        texts: Vec::new(),
                        at: None,
                        seen: None,
                    });
                    ending.reason = reason;
                    ending.at = at;
                    if self.details {
                        ending.texts.extend(of("text", "text"));
                    }
                }
            }
            Some("user") => {
                self.flush(events);
                if self.details
                    && let Some(Value::Array(blocks)) = content
                {
                    events.extend(blocks.iter().filter_map(|block| {
                        if text(block.get("type")) != Some("tool_result") {
                            return None;
                        }
                        Some(Event::ToolResult {
                            id: text(block.get("tool_use_id"))?.to_owned(),
                            output: tool_value(block.get("content")),
                        })
                    }));
                }
                if self.open.is_some() && tool_ends_turn(record, content) {
                    self.ending = Some(Ending {
                        message: None,
                        reason: "tool".to_owned(),
                        texts: Vec::new(),
                        at,
                        seen: None,
                    });
                    self.flush(events);
                }
                // Tool results, text the CLI wrote itself, compaction
                // summaries.
                let Some(said) = said(content) else { return };
                if truthy(record.get("isMeta")) || truthy(record.get("isCompactSummary")) {
                    return;
                }
                if said.starts_with("[Request interrupted") {
                    // A prompt interrupted before any assistant record has
                    // no turn yet. It gets one here, so the interruption is
                    // reported.
                    let unanswered = self
                        .pending
                        .as_ref()
                        .is_some_and(|pending| !pending.followed);
                    if self.open.is_none() && unanswered {
                        self.start(at, None, events);
                    }
                    if self.open.is_some() {
                        self.close(
                            |n, took_s| Event::Interrupted {
                                n,
                                reason: "interrupted".to_owned(),
                                at,
                                took_s,
                            },
                            at,
                            events,
                        );
                        self.interrupted += 1;
                    }
                    self.pending = None;
                    self.unanswered.clear();
                    return;
                }
                self.claude_prompt(record, &said, false, events);
            }
            Some("attachment") => {
                let Some(queued) = record.get("attachment") else {
                    return;
                };
                let origin = queued.get("origin").and_then(|origin| origin.get("kind"));
                // Task notifications and messages of other agents are queued too.
                if text(queued.get("type")) == Some("queued_command")
                    && text(queued.get("commandMode")) == Some("prompt")
                    && text(origin) == Some("human")
                    && let Some(said) = said(queued.get("prompt"))
                {
                    self.flush(events);
                    self.claude_prompt(record, &said, true, events);
                }
            }
            Some("system") => self.flush(events),
            _ => {}
        }
    }

    fn claude_prompt(&mut self, record: &Value, said: &str, queued: bool, events: &mut Vec<Event>) {
        // The same prompt in both kinds of record counts once.
        let plain = without_reminders(said);
        if let Some(same) = self
            .unanswered
            .iter()
            .position(|(other, text)| *other != queued && text == plain)
        {
            self.unanswered.remove(same);
            return;
        }
        self.unanswered.push((queued, plain.to_owned()));
        let at = self.record_time(record);
        self.pending = Some(Pending {
            at,
            offset: self.line_offset,
            followed: false,
        });
        if self.open.is_some() {
            self.steers += 1;
        }
        let (tag, plain) = claude_prompt_source(said, self.details);
        events.push(Event::Prompt {
            at,
            head: if self.details {
                head(said)
            } else {
                String::new()
            },
            during: self.open_turn(),
            text: plain,
            tag,
            entrypoint: text(record.get("entrypoint")).map(str::to_owned),
        });
    }

    fn codex(&mut self, record: &Value, events: &mut Vec<Event>) {
        let payload = record.get("payload");
        let field = |key: &str| payload.and_then(|payload| payload.get(key));
        let kind = text(field("type"));
        let at = self.record_time(record);
        let said = || -> String {
            field("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|part| matches!(text(part.get("type")), Some("input_text" | "output_text")))
                .filter_map(|part| text(part.get("text")))
                .collect::<Vec<_>>()
                .join("\n")
        };
        match (text(record.get("type")), kind) {
            (Some("turn_context"), _) => self.note_cwd(field("cwd")),
            (Some("event_msg"), Some("task_started")) => {
                if self.open.take().is_some() {
                    self.stray += 1;
                }
                self.last = None;
                let trigger = field("turn_attribution")
                    .and_then(|attribution| text(attribution.get("turn_trigger")))
                    .map(str::to_owned);
                self.start(at, trigger, events);
            }
            (Some("event_msg"), Some("task_complete")) => {
                let answer = if self.details {
                    text(field("last_agent_message"))
                        .map(str::to_owned)
                        .or(self.last.clone())
                } else {
                    None
                };
                if self.close(
                    |n, took_s| Event::Ended {
                        n,
                        reason: "task_complete".to_owned(),
                        text: answer,
                        at,
                        took_s,
                        seen: None,
                    },
                    at,
                    events,
                ) {
                    self.ended += 1;
                }
            }
            (Some("event_msg"), Some("turn_aborted")) => {
                let reason = text(field("reason")).unwrap_or("aborted").to_owned();
                if self.close(
                    |n, took_s| Event::Interrupted {
                        n,
                        reason,
                        at,
                        took_s,
                    },
                    at,
                    events,
                ) {
                    self.interrupted += 1;
                }
            }
            (Some("response_item"), Some("message")) => match text(field("role")) {
                Some("user") => {
                    let said = said();
                    let start = trim(&said);
                    if start.is_empty()
                        || CODEX_OWN.iter().any(|own| start.starts_with(own))
                        || (start.starts_with("<hook_prompt ") && start.ends_with("</hook_prompt>"))
                    {
                        return;
                    }
                    let during = self.open.as_mut().and_then(|open| {
                        std::mem::replace(&mut open.codex_prompt_seen, true).then_some(open.n)
                    });
                    if during.is_some() {
                        self.steers += 1;
                    }
                    events.push(Event::Prompt {
                        at,
                        head: if self.details {
                            head(&said)
                        } else {
                            String::new()
                        },
                        during,
                        text: if self.details {
                            start.to_owned()
                        } else {
                            String::new()
                        },
                        tag: None,
                        entrypoint: None,
                    });
                }
                Some("assistant")
                    if self.details && text(field("phase")) == Some("final_answer") =>
                {
                    self.last = Some(said());
                }
                Some("assistant") if self.details => events.push(Event::Note { at, text: said() }),
                _ => {}
            },
            (
                Some("response_item"),
                Some(call @ ("custom_tool_call" | "function_call" | "local_shell_call")),
            ) if self.details => {
                let input = ["arguments", "input", "action"]
                    .iter()
                    .find_map(|key| field(key).filter(|value| truthy(Some(value))))
                    .map(|value| match value {
                        Value::String(said) => said.clone(),
                        other => other.to_string(),
                    });
                let name = text(field("name")).unwrap_or(call);
                events.push(Event::Tool {
                    // An MCP tool's server is in the namespace.
                    name: text(field("namespace")).map_or_else(
                        || name.to_owned(),
                        |space| format!("{}__{name}", space.trim_end_matches('_')),
                    ),
                    at,
                    id: text(field("call_id"))
                        .or_else(|| text(field("id")))
                        .map(str::to_owned),
                    input,
                });
            }
            (Some("response_item"), Some("function_call_output" | "custom_tool_call_output"))
                if self.details =>
            {
                if let Some(id) = text(field("call_id")) {
                    events.push(Event::ToolResult {
                        id: id.to_owned(),
                        output: tool_value(field("output")),
                    });
                }
            }
            _ => {}
        }
    }
}

/// The command and arguments of a slash command record. Only the elements
/// that open the message count, and only harness output may follow them, so a
/// user's own text around quoted command tags is kept.
fn claude_command(plain: &str) -> Option<(&str, &str)> {
    fn element<'a>(text: &'a str, open: &str, close: &str) -> Option<(&'a str, &'a str)> {
        text.strip_prefix(open)?.split_once(close)
    }
    let mut rest = plain;
    let (mut command, mut args) = (None, "");
    loop {
        if let Some((name, after)) = element(rest, "<command-name>", "</command-name>") {
            command = command.or(Some(trim(name)));
            rest = trim(after);
        } else if let Some((_, after)) = element(rest, "<command-message>", "</command-message>") {
            rest = trim(after);
        } else if let Some((text, after)) = rest
            .strip_prefix("<command-args>")
            .and_then(|text| text.rsplit_once("</command-args>"))
        {
            args = trim(text);
            rest = trim(after);
        } else {
            let harness = rest.is_empty()
                || CLAUDE_HARNESS
                    .iter()
                    .any(|tag| rest.starts_with(&format!("<{tag}>")));
            return command.filter(|_| harness).map(|command| (command, args));
        }
    }
}

fn tool_value(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

/// Claude Code's built-in commands that manage the session rather than ask
/// for work, with their aliases, as of Claude Code 2.1.335. Commands that can
/// carry a request (`/plan`, `/goal`, `/btw`) are left out, and so are names
/// a project's own command is likely to use.
const CLAUDE_SESSION_COMMANDS: &[&str] = &[
    "add-dir",
    "agents",
    "allowed-tools",
    "android",
    "artifacts",
    "autocompact",
    "bashes",
    "branch",
    "brief",
    "bug",
    "cd",
    "checkpoint",
    "chrome",
    "clear",
    "color",
    "compact",
    "config",
    "context",
    "continue",
    "copy",
    "cost",
    "daemon",
    "desktop",
    "diff",
    "doctor",
    "effort",
    "exit",
    "export",
    "extra-usage",
    "fast",
    "feedback",
    "focus",
    "heapdump",
    "help",
    "hooks",
    "ide",
    "install-github-app",
    "install-slack-app",
    "ios",
    "keybindings",
    "list-agents",
    "login",
    "logout",
    "marketplace",
    "mcp",
    "memory",
    "memory-pause",
    "mobile",
    "model",
    "new",
    "output-style",
    "passes",
    "pause-memory",
    "peers",
    "permissions",
    "plugin",
    "plugins",
    "powerup",
    "privacy-settings",
    "quit",
    "rate-limit-options",
    "rc",
    "recap",
    "release-notes",
    "reload-plugins",
    "reload-skills",
    "remote-control",
    "remote-env",
    "rename",
    "reset",
    "resume",
    "rewind",
    "sandbox",
    "scroll-speed",
    "session",
    "settings",
    "setup-bedrock",
    "setup-vertex",
    "skill-doctor",
    "skills",
    "stats",
    "status",
    "statusline",
    "stop",
    "tasks",
    "teleport",
    "terminal-setup",
    "theme",
    "todos",
    "toggle-memory",
    "tp",
    "tui",
    "undo",
    "upgrade",
    "usage",
    "usage-credits",
    "version",
    "vim",
    "voice",
    "web-setup",
    "wellbeing",
    "workflows",
];

const CLAUDE_HARNESS: &[&str] = &[
    "task-notification",
    "bash-input",
    "local-command-stdout",
    "local-command-stderr",
    "local-command-caveat",
    "system-reminder",
    "bash-stdout",
    "bash-stderr",
];

/// How the user messages that Codex writes itself begin.
const CODEX_OWN: [&str; 6] = [
    "<environment_context>",
    "<user_instructions>",
    "<INSTRUCTIONS>",
    "<turn_aborted>",
    "<user_shell_command>",
    "# AGENTS.md instructions",
];

#[cfg(test)]
mod tests {
    use super::*;

    include!("event_tests.rs");

    #[test]
    fn follow_samples_cover_every_event_variant() {
        macro_rules! check_samples {
            ($($variant:ident { $($fields:tt)* }),+ $(,)?) => {
                let kind = |event: &Event| match event {
                    $(Event::$variant { .. } => stringify!($variant),)+
                };
                $(
                    let event = Event::$variant { $($fields)* };
                    assert_eq!(kind(&event), stringify!($variant));
                )+
            };
        }
        follow_event_samples!(check_samples);
    }

    fn run(provider: Provider, lines: &[&str]) -> (Vec<Event>, Counts) {
        let mut steps = Steps::new(provider);
        let mut events = Vec::new();
        for line in lines {
            steps.line(line, &mut events);
        }
        steps.flush(&mut events);
        (events, steps.counts())
    }

    fn names(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                Event::Prompt { head, during, .. } => match during {
                    Some(n) => format!("prompt during {n}: {head}"),
                    None => format!("prompt: {head}"),
                },
                Event::Started { n, .. } => format!("start {n}"),
                Event::Tool { name, .. } => format!("tool {name}"),
                Event::ToolResult { id, .. } => format!("tool result {id}"),
                Event::Note { text, .. } => format!("note {text}"),
                Event::Ended {
                    n, reason, text, ..
                } => format!("ended {n} {reason}: {}", text.as_deref().unwrap_or("-")),
                Event::Interrupted { n, reason, .. } => format!("interrupted {n} {reason}"),
            })
            .collect()
    }

    #[test]
    fn a_time_is_read_to_the_millisecond() {
        assert_eq!(instant("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(instant("2000-02-29T00:00:00.007Z"), Some(951_782_400_007));
        assert_eq!(instant("2026-11-28T00:36:26.631Z"), Some(1_795_826_186_631));
        assert_eq!(
            instant("2026-11-28T00:36:26.6319999Z"),
            Some(1_795_826_186_631)
        );
        assert_eq!(instant("2026-11-28T00:36:26.5Z"), Some(1_795_826_186_500));
        for bad in [
            "",
            "2026-11-28",
            "2026-11-28T00:36:26",
            "2026-13-28T00:36:26Z",
            "2026-11-28T00:36:26.Z",
        ] {
            assert_eq!(instant(bad), None, "{bad}");
        }
    }

    const P1: &str = r#"{"type":"user","timestamp":"2026-11-28T10:00:00.000Z","message":{"content":"Fix the test.\nPlease."}}"#;
    const TOOL: &str = r#"{"type":"assistant","timestamp":"2026-11-28T10:00:02.000Z","message":{"id":"m1","stop_reason":"tool_use","content":[{"type":"text","text":"Looking."},{"type":"tool_use","name":"Bash"}]}}"#;
    const RESULT: &str = r#"{"type":"user","timestamp":"2026-11-28T10:00:03.000Z","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#;
    const END_A: &str = r#"{"type":"assistant","timestamp":"2026-11-28T10:00:05.000Z","message":{"id":"m2","stop_reason":"end_turn","content":[{"type":"text","text":"Done."}]}}"#;
    const END_B: &str = r#"{"type":"assistant","timestamp":"2026-11-28T10:00:05.500Z","message":{"id":"m2","stop_reason":"end_turn","content":[{"type":"text","text":"All green."}]}}"#;
    const INTERRUPT: &str = r#"{"type":"user","timestamp":"2026-11-28T10:00:04.000Z","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#;
    const STEER: &str = r#"{"type":"user","timestamp":"2026-11-28T10:00:02.500Z","message":{"content":"Also the docs."}}"#;

    #[test]
    fn claude_a_turn_runs_from_its_prompt_to_its_last_message() {
        let (events, counts) = run(Provider::Claude, &[P1, TOOL, RESULT, END_A, END_B]);
        assert_eq!(
            names(&events),
            [
                "prompt: Fix the test.",
                "start 1",
                "note Looking.",
                "tool Bash",
                "ended 1 end_turn: Done.\n\nAll green.",
            ]
        );
        assert_eq!(
            counts,
            Counts {
                turns: 1,
                ended: 1,
                ..Counts::default()
            }
        );
        // The turn starts when its prompt was written and ends with the
        // last record of the ending message.
        assert!(matches!(
            events[1],
            Event::Started {
                at: Some(1_795_860_000_000),
                ..
            }
        ));
        match &events[4] {
            Event::Ended { took_s, .. } => assert_eq!(*took_s, Some(5.5)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn claude_an_end_is_held_until_another_record_shows_it_is_complete() {
        let mut steps = Steps::new(Provider::Claude);
        let mut events = Vec::new();
        for line in [P1, END_A] {
            steps.line(line, &mut events);
        }
        assert_eq!(names(&events), ["prompt: Fix the test.", "start 1"]);
        assert!(steps.has_ending());
        assert!(steps.counts().open);
        steps.line(P1, &mut events);
        assert_eq!(names(&events)[2], "ended 1 end_turn: Done.");
    }

    #[test]
    fn claude_an_interruption_ends_the_turn_and_one_before_any_answer_gets_a_turn() {
        let (events, counts) = run(Provider::Claude, &[P1, TOOL, INTERRUPT]);
        assert_eq!(names(&events)[4], "interrupted 1 interrupted");
        assert_eq!(
            (counts.turns, counts.interrupted, counts.open),
            (1, 1, false)
        );

        let (events, counts) = run(Provider::Claude, &[P1, INTERRUPT]);
        assert_eq!(
            names(&events),
            [
                "prompt: Fix the test.",
                "start 1",
                "interrupted 1 interrupted"
            ]
        );
        assert_eq!(
            (counts.turns, counts.interrupted, counts.pending),
            (1, 1, false)
        );
    }

    #[test]
    fn claude_a_prompt_during_a_turn_is_a_steer_and_one_alone_is_pending() {
        let (events, counts) = run(Provider::Claude, &[P1, TOOL, STEER, END_A]);
        assert_eq!(names(&events)[4], "prompt during 1: Also the docs.");
        assert_eq!((counts.turns, counts.steers, counts.ended), (1, 1, 1));

        let (_, counts) = run(Provider::Claude, &[P1]);
        assert_eq!(
            (counts.turns, counts.open, counts.pending),
            (0, false, true)
        );
    }

    #[test]
    fn claude_a_system_record_ends_a_held_turn_and_a_subagents_record_says_nothing() {
        let (events, counts) = run(
            Provider::Claude,
            &[
                P1,
                END_A,
                r#"{"type":"system","subtype":"x"}"#,
                r#"{"type":"user","isSidechain":true,"message":{"content":"sub"}}"#,
            ],
        );
        assert_eq!(names(&events).len(), 3);
        assert_eq!((counts.ended, counts.stray), (1, 0));
    }

    fn queued(mode: &str, origin: &str, prompt: Value) -> String {
        serde_json::json!({
            "type": "attachment",
            "timestamp": "2026-11-28T10:00:03.500Z",
            "attachment": {
                "type": "queued_command",
                "prompt": prompt,
                "commandMode": mode,
                "origin": {"kind": origin},
            },
        })
        .to_string()
    }

    #[test]
    fn claude_a_message_queued_during_a_turn_is_a_steer() {
        let first = queued("prompt", "human", "Also the docs.".into());
        let second = queued(
            "prompt",
            "human",
            serde_json::json!([
                {"type": "text", "text": "<system-reminder>From the host.</system-reminder>"},
                {"type": "image"},
                {"type": "text", "text": "And the tests."},
            ]),
        );
        let (events, counts) = run(
            Provider::Claude,
            &[P1, TOOL, RESULT, &first, &second, END_A],
        );
        let steers: Vec<_> = events[4..6]
            .iter()
            .map(|event| match event {
                Event::Prompt {
                    at,
                    during,
                    text,
                    tag: None,
                    ..
                } => (*at, *during, text.as_str()),
                other => panic!("{other:?}"),
            })
            .collect();
        let at = Some(1_795_860_003_500);
        assert_eq!(
            steers,
            [
                (at, Some(1), "Also the docs."),
                (at, Some(1), "And the tests."),
            ]
        );
        assert_eq!((counts.turns, counts.steers, counts.ended), (1, 2, 1));
    }

    #[test]
    fn claude_a_queued_record_that_is_not_from_the_user_says_nothing() {
        let mut steps = Steps::new(Provider::Claude);
        let mut events = Vec::new();
        for line in [P1, END_A] {
            steps.line(line, &mut events);
        }
        for (mode, origin) in [
            ("task-notification", "task-notification"),
            ("prompt", "peer"),
            ("bash", "human"),
        ] {
            steps.line(&queued(mode, origin, "Not an ask.".into()), &mut events);
        }
        assert_eq!(events.len(), 2);
        assert!(steps.has_ending());
    }

    #[test]
    fn claude_a_prompt_in_both_kinds_of_record_counts_once() {
        let steer = queued("prompt", "human", "Also the docs.".into());
        for both in [[&steer, STEER], [STEER, &steer]] {
            let (_, counts) = run(Provider::Claude, &[P1, TOOL, both[0], both[1], END_A]);
            assert_eq!(counts.steers, 1);
        }
        // The user can send the same text again.
        for again in [
            vec![P1, TOOL, &steer, &steer, END_A],
            vec![P1, TOOL, &steer, TOOL, STEER, END_A],
        ] {
            assert_eq!(run(Provider::Claude, &again).1.steers, 2);
        }
    }

    #[test]
    fn claude_a_steer_that_was_answered_does_not_start_the_next_turn() {
        let next = r#"{"type":"assistant","timestamp":"2026-11-28T11:00:00.000Z","message":{"id":"m3","stop_reason":"tool_use","content":[]}}"#;
        let (events, _) = run(Provider::Claude, &[P1, TOOL, STEER, END_A, next]);
        assert!(matches!(
            events.last(),
            Some(Event::Started {
                n: 2,
                at: Some(1_795_863_600_000),
                ..
            })
        ));
    }

    #[test]
    fn claude_a_tool_result_can_end_the_turn() {
        let result = r#"{"type":"user","toolEndsTurn":true,"message":{"content":[{"type":"tool_result","content":"ok"}]}}"#;
        let (events, counts) = run(Provider::Claude, &[P1, TOOL, result, RESULT, P1]);
        assert_eq!(
            names(&events)[4..],
            ["ended 1 tool: ", "prompt: Fix the test."]
        );
        assert_eq!((counts.ended, counts.stray, counts.steers), (1, 0, 0));

        let failed = result.replace(r#""content":"ok""#, r#""is_error":true"#);
        let (_, counts) = run(Provider::Claude, &[P1, TOOL, &failed, END_A]);
        assert_eq!((counts.turns, counts.ended), (1, 1));
    }

    const STARTED: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:00.000Z","payload":{"type":"task_started"}}"#;
    const PROMPT: &str = r#"{"type":"response_item","timestamp":"2026-11-28T10:00:00.100Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Review the diff."}]}}"#;
    const OWN: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"  <environment_context>x"}]}}"#;
    const CALL: &str = r#"{"type":"response_item","timestamp":"2026-11-28T10:00:01.000Z","payload":{"type":"custom_tool_call","name":"exec"}}"#;
    const SHELL: &str = r#"{"type":"response_item","payload":{"type":"local_shell_call"}}"#;
    const FINAL: &str = r#"{"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"No findings."}]}}"#;
    const COMPLETE: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:09.000Z","payload":{"type":"task_complete","last_agent_message":"No findings at all."}}"#;
    const COMPLETE_BARE: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:09.000Z","payload":{"type":"task_complete"}}"#;
    const ABORTED: &str =
        r#"{"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}"#;

    #[test]
    fn codex_a_turn_runs_from_task_started_to_task_complete() {
        let (events, counts) = run(
            Provider::Codex,
            &[OWN, STARTED, PROMPT, CALL, SHELL, FINAL, COMPLETE],
        );
        assert_eq!(
            names(&events),
            [
                "start 1",
                "prompt: Review the diff.",
                "tool exec",
                "tool local_shell_call",
                "ended 1 task_complete: No findings at all.",
            ]
        );
        assert_eq!((counts.turns, counts.ended, counts.open), (1, 1, false));
        match &events[4] {
            Event::Ended { took_s, .. } => assert_eq!(*took_s, Some(9.0)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn codex_skips_a_hook_block_but_keeps_a_question_after_it() {
        let hook = "<hook_prompt hook_run_id=\"stop:4\">Hook text</hook_prompt>";
        let question = format!("{hook}\nWhat does this mean?");
        let message = |text: String| {
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
                .to_string()
        };
        let block = message(format!("  {hook}\n"));
        let pasted = message(question.clone());
        let (events, _) = run(Provider::Codex, &[&block, &pasted]);
        assert!(matches!(&events[..], [Event::Prompt { text, .. }] if text == &question));
    }

    #[test]
    fn codex_the_final_answer_stands_in_when_the_end_carries_none() {
        let (events, _) = run(Provider::Codex, &[STARTED, FINAL, COMPLETE_BARE]);
        assert_eq!(names(&events)[1], "ended 1 task_complete: No findings.");
    }

    #[test]
    fn codex_aborts_strays_and_open_turns_are_counted() {
        let (events, counts) = run(
            Provider::Codex,
            &[STARTED, ABORTED, ABORTED, STARTED, STARTED],
        );
        assert_eq!(
            names(&events),
            ["start 1", "interrupted 1 interrupted", "start 2", "start 3"]
        );
        assert_eq!(
            counts,
            Counts {
                turns: 3,
                interrupted: 1,
                // an abort with no turn, and a start over an open turn
                stray: 2,
                open: true,
                ..Counts::default()
            }
        );
    }

    #[test]
    fn a_head_is_the_first_line_with_text_cut_to_eighty_characters() {
        assert_eq!(head("\n\n  indented\nmore"), "  indented");
        assert_eq!(head(&"x".repeat(81)), format!("{}...", "x".repeat(80)));
        assert_eq!(head(""), "");
    }

    #[test]
    fn a_prompt_says_who_wrote_it() {
        let by = |said: &str| claude_prompt_source(said, true);
        assert_eq!(by("  Fix it.  "), (None, "Fix it.".to_owned()));
        // A non-breaking space at the end stays, as in the script.
        assert_eq!(by("Fix it.\u{a0}\n"), (None, "Fix it.\u{a0}".to_owned()));
        assert_eq!(
            by("<system-reminder>be brief</system-reminder>\nFix it."),
            (None, "Fix it.".to_owned())
        );
        assert_eq!(
            by("<system-reminder>only this</system-reminder>"),
            (Some("system-reminder".to_owned()), String::new())
        );
        let pasted = "<pasted_content id=\"1\">log</pasted_content>";
        assert_eq!(by(pasted), (None, pasted.to_owned()));
        assert_eq!(
            by("<task-notification><id>7</id><summary> Build done </summary></task-notification>"),
            (
                Some("task-notification".to_owned()),
                "Build done".to_owned()
            )
        );
        assert_eq!(
            by("<command-name>/model</command-name>\n  <command-args>opus</command-args>"),
            (Some("session-command".to_owned()), "/model opus".to_owned())
        );
        assert_eq!(
            by(
                "<command-name>/compact</command-name>\n<command-message>compact</command-message>\n<command-args></command-args>"
            ),
            (Some("session-command".to_owned()), "/compact".to_owned())
        );
        assert_eq!(
            by("<command-message>review</command-message>\n<command-name>/review</command-name>"),
            (None, "/review".to_owned())
        );
        for tag in [
            "task-notification",
            "bash-input",
            "local-command-stdout",
            "local-command-stderr",
            "local-command-caveat",
            "system-reminder",
            "bash-stdout",
            "bash-stderr",
        ] {
            let record = format!("<{tag}>temporary output</{tag}>");
            assert_eq!(by(&record).0.as_deref(), Some(tag));
        }
        for command in ["copy", "reset", "quit", "settings", "allowed-tools"] {
            let record = format!("<command-name>/{command}</command-name>");
            assert_eq!(by(&record).0.as_deref(), Some("session-command"));
        }
        for command in ["plan", "goal", "btw", "init"] {
            let record = format!("<command-name>/{command}</command-name>");
            assert_eq!(by(&record), (None, format!("/{command}")));
        }
        let quoted = "<command-message>copy</command-message> is in my log, then <command-name>/copy</command-name>. Why?";
        assert_eq!(by(quoted), (None, quoted.to_owned()));
        let asked = "<command-name>/copy</command-name>\n<command-args></command-args>\nWhy did this break?";
        assert_eq!(by(asked), (None, asked.to_owned()));
        for markup in [
            "<section class=\"example\">Please review this HTML.</section>",
            "<local-command-stdout-preview>pasted XML</local-command-stdout-preview>",
            "<?xml version=\"1.0\"?><item />",
            "<item><system-reminder>literal example</system-reminder></item>",
        ] {
            assert_eq!(by(markup), (None, markup.to_owned()));
        }
        assert_eq!(
            by("<command-name>/fix-issue</command-name><command-args>123  <item /></command-args>"),
            (None, "/fix-issue 123  <item />".to_owned())
        );
    }

    #[test]
    fn a_cut_counts_as_the_scripts_do() {
        // Each crab is two units: 39 of them and two letters are 80.
        let crabs = "\u{1f980}".repeat(39);
        assert_eq!(cut(&format!("{crabs}ab"), 80), format!("{crabs}ab"));
        assert_eq!(cut(&format!("{crabs}abc"), 80), format!("{crabs}ab..."));
        // The cut falls inside a crab.
        assert_eq!(
            cut(&format!("a{}", "\u{1f980}".repeat(40)), 80),
            format!("a{crabs}?...")
        );
        assert_eq!(cut("short", 80), "short");
    }
}
